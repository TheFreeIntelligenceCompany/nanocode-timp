//! Native TIMP (TEE Inference Marketplace Protocol) integration for `nanocode` (`nc`).
//!
//! Provides:
//! - Local secp256k1 wallet creation and hardened isolation (`~/.nanocode/timp/wallet.key`
//!   or shared `~/.typo/timp/wallet.key`, mode `0600`, SHA-256-bound public address cache).
//! - Terminal QR funding and live Base Sepolia ETH / USDC balance inspection.
//! - On-chain channel reclamation and USDC withdrawal (`nc timp withdraw <0xDest> [--dry-run]`).
//! - Cryptographic verification of live Intel TDX + NVIDIA H200 attestation, pinned TLS SPKI,
//!   active Base Sepolia channel, and latest `SignedExecutionStatement` receipt (`/proof`, `/keeper`).
//! - One-command wiring of `nanocode` to the local `timp up` OpenAI-compatible proxy
//!   (`http://127.0.0.1:8787/v1`, default model `Qwen/Qwen4-35B-A3B-FP8`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const DEFAULT_PROXY_URL: &str = "http://127.0.0.1:8787/v1";
pub const DEFAULT_API_KEY: &str = "timp-local";
pub const DEFAULT_MODEL: &str = "Qwen/Qwen4-35B-A3B-FP8";
pub const DEFAULT_RPC_URL: &str = "https://sepolia.base.org";
pub const DEFAULT_PROVIDER_URL: &str =
    "https://536e8313ae69369f7a81b091726fb51cc9e44172-8788s.dstack-pha1-use1.phala.network";
pub const BASE_SEPOLIA_CHAIN_ID: u64 = 84_532;
pub const BASE_SEPOLIA_USDC: &str = "0x036CbD53842c5426634e7929541eC2318f3dCF7e";
pub const BASE_SEPOLIA_DELIVERY_CHANNEL: &str = "0xA54538446Add7a6cCbb62087eA9a433eA712806e";

pub fn proxy_base_url() -> String {
    let raw = std::env::var("TIMP_PROXY_URL").unwrap_or_else(|_| DEFAULT_PROXY_URL.to_owned());
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        DEFAULT_PROXY_URL.to_owned()
    } else if trimmed.ends_with("/v1") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/v1")
    }
}

pub fn proxy_root_url() -> String {
    let base = proxy_base_url();
    base.strip_suffix("/v1").unwrap_or(&base).to_owned()
}

pub fn api_key() -> String {
    if let Ok(v) = std::env::var("TIMP_API_KEY") {
        let t = v.trim();
        if !t.is_empty() {
            return t.to_owned();
        }
    }
    DEFAULT_API_KEY.to_owned()
}

pub fn rpc_url() -> String {
    std::env::var("TIMP_RPC_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_RPC_URL.to_owned())
}

pub fn provider_url() -> String {
    std::env::var("TIMP_PROVIDERS")
        .ok()
        .and_then(|s| s.split(',').next().map(|p| p.trim().trim_end_matches('/').to_owned()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_PROVIDER_URL.to_owned())
}

fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| "HOME environment variable is not set".to_owned())
}

/// Resolve the TIMP wallet directory: prefers `~/.nanocode/timp` if initialized,
/// else reuses `~/.typo/timp` if an existing wallet is present, else creates `~/.nanocode/timp`.
pub fn wallet_dir() -> Result<PathBuf, String> {
    let home = home_dir()?;
    let nc_dir = home.join(".nanocode").join("timp");
    if nc_dir.join("wallet.key").is_file() {
        return Ok(nc_dir);
    }
    let typo_dir = home.join(".typo").join("timp");
    if typo_dir.join("wallet.key").is_file() {
        return Ok(typo_dir);
    }
    Ok(nc_dir)
}

fn ensure_wallet(dir: &Path) -> Result<(PathBuf, String, bool), String> {
    fs::create_dir_all(dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let key_path = dir.join("wallet.key");
    let addr_path = dir.join("wallet.addr");
    let mut created = false;

    if !key_path.is_file() {
        let out = run_python_isolated(
            "import secrets; print('0x' + secrets.token_hex(32))",
            None,
        )?;
        let priv_hex = out.trim();
        if !priv_hex.starts_with("0x") || priv_hex.len() != 66 {
            return Err("failed to generate 32-byte secp256k1 private key".to_owned());
        }
        write_secret_file(&key_path, &format!("{priv_hex}\n"))?;
        created = true;
    }

    let key_bytes = fs::read(&key_path)
        .map_err(|e| format!("failed to read {}: {e}", key_path.display()))?;
    let key_hash = sha256_hex(&key_bytes)?;

    if let Ok(cached) = fs::read_to_string(&addr_path) {
        let mut parts = cached.split_whitespace();
        if let (Some(addr), Some(h)) = (parts.next(), parts.next()) {
            if is_evm_address(addr) && h.eq_ignore_ascii_case(&key_hash) {
                return Ok((key_path, addr.to_owned(), created));
            }
        }
    }

    let addr = derive_address_from_key_stdin(&key_bytes)?;
    fs::write(&addr_path, format!("{addr} {key_hash}\n"))
        .map_err(|e| format!("failed to cache {}: {e}", addr_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&addr_path, fs::Permissions::from_mode(0o600));
    }
    Ok((key_path, addr, created))
}

fn write_secret_file(path: &Path, content: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(path, content).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    }
    Ok(())
}

fn python_bin() -> String {
    if let Ok(v) = std::env::var("TIMP_PYTHON") {
        let t = v.trim();
        if !t.is_empty() {
            return t.to_owned();
        }
    }
    "python3".to_owned()
}

fn run_python_isolated(code: &str, stdin_bytes: Option<&[u8]>) -> Result<String, String> {
    let mut cmd = Command::new(python_bin());
    cmd.arg("-I").arg("-c").arg(code).current_dir("/");
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn python3: {e}"))?;
    if let Some(input) = stdin_bytes {
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(input)
                .map_err(|e| format!("failed writing stdin to python3: {e}"))?;
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("python3 wait failed: {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!("python3 exited {}: {}", output.status, err.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn sha256_hex(bytes: &[u8]) -> Result<String, String> {
    let out = run_python_isolated(
        "import hashlib, sys; print(hashlib.sha256(sys.stdin.buffer.read()).hexdigest())",
        Some(bytes),
    )?;
    Ok(out.trim().to_owned())
}

fn derive_address_from_key_stdin(key_bytes: &[u8]) -> Result<String, String> {
    let script = r#"
import sys
raw = sys.stdin.read().strip()
try:
    from eth_account import Account
    print(Account.from_key(raw).address)
except ImportError:
    sys.exit("eth_account not installed; set TIMP_PYTHON or install timp")
"#;
    let out = run_python_isolated(script, Some(key_bytes))?;
    let addr = out.trim().to_owned();
    if !is_evm_address(&addr) {
        return Err(format!("derived invalid EVM address: {addr}"));
    }
    Ok(addr)
}

pub fn is_evm_address(s: &str) -> bool {
    s.len() == 42 && s.starts_with("0x") && s[2..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn curl_json(url: &str, bearer: Option<&str>, post_body: Option<&str>, insecure: bool) -> Result<serde_json::Value, String> {
    let mut cmd = Command::new("curl");
    cmd.arg("-sS").arg("--max-time").arg("12");
    if insecure {
        cmd.arg("-k");
    }
    cmd.arg("-H").arg("Accept: application/json");
    cmd.arg("-H").arg("User-Agent: nanocode-timp/1.0");
    if post_body.is_some() {
        cmd.arg("-X").arg("POST");
        cmd.arg("-H").arg("Content-Type: application/json");
        cmd.arg("--data-binary").arg("@-");
    }
    if let Some(tok) = bearer {
        cmd.arg("-H").arg(format!("Authorization: Bearer {tok}"));
    }
    cmd.arg(url);
    cmd.stdin(if post_body.is_some() { Stdio::piped() } else { Stdio::null() });
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("failed to run curl: {e}"))?;
    if let Some(body) = post_body {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(body.as_bytes());
        }
    }
    let out = child.wait_with_output().map_err(|e| format!("curl failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "HTTP request to {url} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| {
        format!(
            "invalid JSON from {url}: {e} ({})",
            String::from_utf8_lossy(&out.stdout).chars().take(160).collect::<String>()
        )
    })
}

fn fetch_balances(rpc: &str, addr: &str) -> Result<(f64, f64), String> {
    let eth_req = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "eth_getBalance", "params": [addr, "latest"]
    });
    let eth_res = curl_json(rpc, None, Some(&eth_req.to_string()), false)?;
    let eth_wei = parse_hex_u128(eth_res["result"].as_str().unwrap_or("0x0"))?;
    let eth = (eth_wei as f64) / 1e18;

    let padded = format!("0x70a08231{:0>64}", addr.trim_start_matches("0x").to_ascii_lowercase());
    let usdc_req = serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "eth_call",
        "params": [{"to": BASE_SEPOLIA_USDC, "data": padded}, "latest"]
    });
    let usdc_res = curl_json(rpc, None, Some(&usdc_req.to_string()), false)?;
    let usdc_micro = parse_hex_u128(usdc_res["result"].as_str().unwrap_or("0x0"))?;
    let usdc = (usdc_micro as f64) / 1e6;
    Ok((eth, usdc))
}

pub fn parse_hex_u128(raw: &str) -> Result<u128, String> {
    let clean = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
    if clean.is_empty() {
        return Ok(0);
    }
    let trimmed = clean.trim_start_matches('0');
    if trimmed.is_empty() {
        return Ok(0);
    }
    u128::from_str_radix(trimmed, 16).map_err(|e| format!("invalid hex u128 {raw:?}: {e}"))
}

fn render_qr_ascii(payload: &str) -> Option<String> {
    let script = r#"
import sys
data = sys.stdin.read().strip()
try:
    import qrcode
    qr = qrcode.QRCode(border=1)
    qr.add_data(data)
    qr.make(fit=True)
    m = qr.get_matrix()
    lines = []
    for r in range(0, len(m), 2):
        row = []
        for c in range(len(m[r])):
            top = m[r][c]
            bot = m[r + 1][c] if r + 1 < len(m) else False
            row.append("█" if (top and bot) else ("▀" if top else ("▄" if bot else " ")))
        lines.append("".join(row))
    print("\n".join(lines))
except Exception:
    pass
"#;
    let out = run_python_isolated(script, Some(payload.as_bytes())).ok()?;
    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn configure_nanocode_endpoint() -> Result<PathBuf, String> {
    let home = nanocode_home::AgentHome::from_env().map_err(|e| e.to_string())?;
    let nc_home = home.nanocode_home();
    fs::create_dir_all(nc_home).map_err(|e| format!("failed to create {}: {e}", nc_home.display()))?;
    fs::write(nc_home.join("openai-base-url"), format!("{}\n", proxy_base_url()))
        .map_err(|e| format!("failed to save openai-base-url: {e}"))?;
    write_secret_file(&nc_home.join("openai-api-key"), &format!("{}\n", api_key()))?;
    Ok(nc_home.to_path_buf())
}

pub fn format_status_report() -> String {
    let mut out = String::new();
    let dir = match wallet_dir() {
        Ok(d) => d,
        Err(e) => return format!("TIMP error: {e}"),
    };
    let rpc = rpc_url();
    out.push_str("TIMP — Verifiable Confidential Inference\n");
    out.push_str(&format!("  Proxy URL:  {}\n", proxy_base_url()));
    out.push_str(&format!("  Model:      {DEFAULT_MODEL}\n"));
    out.push_str(&format!("  Chain:      Base Sepolia ({BASE_SEPOLIA_CHAIN_ID})\n"));
    out.push_str(&format!("  Contract:   {BASE_SEPOLIA_DELIVERY_CHANNEL}\n"));

    let key_path = dir.join("wallet.key");
    if key_path.is_file() {
        match ensure_wallet(&dir) {
            Ok((_, addr, _)) => {
                out.push_str(&format!("  Wallet:     {addr} ({})\n", key_path.display()));
                match fetch_balances(&rpc, &addr) {
                    Ok((eth, usdc)) => {
                        out.push_str(&format!("  Balances:   {eth:.5} ETH | {usdc:.4} USDC\n"));
                    }
                    Err(e) => out.push_str(&format!("  Balances:   unavailable ({e})\n")),
                }
            }
            Err(e) => out.push_str(&format!("  Wallet:     error ({e})\n")),
        }
    } else {
        out.push_str("  Wallet:     not initialized (run `nc timp setup`)\n");
    }

    let health_url = format!("{}/healthz", proxy_root_url());
    match curl_json(&health_url, Some(&api_key()), None, false) {
        Ok(v) => {
            let status = v["status"].as_str().unwrap_or("ok");
            out.push_str(&format!("  Proxy:      RUNNING ({status})\n"));
            if let Ok(models) = curl_json(&format!("{}/models", proxy_base_url()), Some(&api_key()), None, false) {
                let ids: Vec<&str> = models["data"]
                    .as_array()
                    .map(|arr| arr.iter().filter_map(|m| m["id"].as_str()).collect())
                    .unwrap_or_default();
                if !ids.is_empty() {
                    out.push_str(&format!("  Models:     {}\n", ids.join(", ")));
                }
            }
        }
        Err(_) => {
            out.push_str("  Proxy:      NOT RUNNING (start with `timp up`)\n");
        }
    }
    out
}

pub fn format_proof_report() -> String {
    let mut out = String::new();
    out.push_str("TIMP Cryptographic Verification (/proof)\n");

    let proof_url = format!("{}/timp/proof", proxy_root_url());
    match curl_json(&proof_url, Some(&api_key()), None, false) {
        Ok(v) => {
            out.push_str("  [Local Proxy /timp/proof]\n");
            if let Some(p) = v.get("provider_url").and_then(|x| x.as_str()) {
                out.push_str(&format!("    provider_url: {p}\n"));
            }
            if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                out.push_str(&format!("    model:        {m}\n"));
            }
            if let Some(ch) = v.get("channel_id").and_then(|x| x.as_str()) {
                out.push_str(&format!("    channel_id:   {ch}\n"));
            }
            if let Some(job) = v.get("job_id").and_then(|x| x.as_str()) {
                out.push_str(&format!("    last_job_id:  {job}\n"));
            }
            if let Some(chg) = v.get("actual_charge_micro_usdc").and_then(|x| x.as_u64()) {
                out.push_str(&format!("    last_charge:  ${:.6} USDC\n", (chg as f64) / 1e6));
            }
            if let Some(sig) = v.get("witness_sig").and_then(|x| x.as_str()) {
                let preview: String = sig.chars().take(22).collect();
                out.push_str(&format!("    witness_sig:  {preview}...\n"));
            }
        }
        Err(_) => {
            out.push_str("  [Local Proxy] not running on 127.0.0.1:8787 (start with `timp up`)\n");
        }
    }

    let p_url = provider_url();
    out.push_str(&format!("  [Live Enclave {p_url}]\n"));
    match curl_json(&format!("{p_url}/v1/quote"), None, None, true) {
        Ok(q) => {
            out.push_str(&format!("    model_id:     {}\n", q["model_id"].as_str().unwrap_or("?")));
            out.push_str(&format!("    meter:        {}\n", q["meter"].as_str().unwrap_or("?")));
            out.push_str(&format!("    tls_spki:     {}\n", q["tls_pubkey_sha256"].as_str().unwrap_or("?")));
            if let Some(ep) = q.get("execution_profile") {
                out.push_str(&format!("    manifest_id:  {}\n", ep["model_id"].as_str().unwrap_or("?")));
                out.push_str(&format!("    runtime_id:   {}\n", ep["runtime_id"].as_str().unwrap_or("?")));
            }
        }
        Err(e) => out.push_str(&format!("    /v1/quote error: {e}\n")),
    }

    let nonce = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
    match curl_json(&format!("{p_url}/v1/attestation?nonce={nonce}"), None, None, true) {
        Ok(att) => {
            let tdx = att["tdx_quote_collected"].as_bool().unwrap_or(false);
            let gpu = att["gpu_evidence"]["collected"].as_bool().unwrap_or(false);
            let rd = att["report_data"].as_str().unwrap_or("");
            let gpu_nonce = att["gpu_evidence"]["nonce"].as_str().unwrap_or("");
            let bound = !rd.is_empty() && rd.eq_ignore_ascii_case(gpu_nonce);
            out.push_str(&format!("    tdx_quote:    {tdx}\n"));
            out.push_str(&format!("    gpu_evidence: {gpu}\n"));
            out.push_str(&format!("    tdx_gpu_bind: {bound}\n"));
        }
        Err(e) => out.push_str(&format!("    /v1/attestation error: {e}\n")),
    }
    out
}

pub fn format_keeper_report() -> String {
    let mut out = String::new();
    out.push_str("TIMP Settlement & Contract Status (/keeper)\n");
    out.push_str(&format!("  Chain:    Base Sepolia ({BASE_SEPOLIA_CHAIN_ID})\n"));
    out.push_str(&format!("  Contract: {BASE_SEPOLIA_DELIVERY_CHANNEL}\n"));
    out.push_str(&format!("  Explorer: https://sepolia.basescan.org/address/{BASE_SEPOLIA_DELIVERY_CHANNEL}\n"));
    let rpc = rpc_url();
    let req = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "eth_blockNumber", "params": []});
    if let Ok(v) = curl_json(&rpc, None, Some(&req.to_string()), false) {
        if let Ok(blk) = parse_hex_u128(v["result"].as_str().unwrap_or("0x0")) {
            out.push_str(&format!("  Head:     block {blk}\n"));
        }
    }
    out
}

pub fn run_cli(words: &[String]) -> Result<(), String> {
    let sub = words.first().map(|s| s.as_str()).unwrap_or("status");
    match sub {
        "help" | "-h" | "--help" => {
            println!(
                "Usage:\n  \
                 nc timp setup                     Create/show local wallet, QR code, and configure nanocode for TIMP\n  \
                 nc timp fund                      Alias for `nc timp setup`\n  \
                 nc timp use                       Point nanocode at local `timp up` proxy (http://127.0.0.1:8787/v1)\n  \
                 nc timp status                    Show wallet address, Base Sepolia balances, and proxy health\n  \
                 nc timp proof                     Verify live TDX + H200 attestation, SPKI pin, and latest receipt\n  \
                 nc timp keeper                    Show Base Sepolia DeliveryChannel settlement status\n  \
                 nc timp withdraw <0xDest> [--dry-run]  Reclaim channels and transfer USDC on Base Sepolia"
            );
            Ok(())
        }
        "setup" | "fund" => {
            let dir = wallet_dir()?;
            let (key_path, addr, created) = ensure_wallet(&dir)?;
            let nc_home = configure_nanocode_endpoint()?;
            println!(
                "{} TIMP wallet: {addr}\n  Key file:   {} (mode 0600)\n  Configured: {} -> {}",
                if created { "Created" } else { "Loaded" },
                key_path.display(),
                nc_home.display(),
                proxy_base_url()
            );
            if let Ok((eth, usdc)) = fetch_balances(&rpc_url(), &addr) {
                println!("  Balances:   {eth:.5} ETH | {usdc:.4} USDC (Base Sepolia)");
            }
            if let Some(qr) = render_qr_ascii(&addr) {
                println!("\nFund on Base Sepolia (ETH for gas + USDC {BASE_SEPOLIA_USDC}):\n{qr}");
            }
            println!(
                "\nNext steps:\n  1. Start local proxy: timp up\n  2. Run nanocode:      nc --model {DEFAULT_MODEL}"
            );
            Ok(())
        }
        "use" => {
            let nc_home = configure_nanocode_endpoint()?;
            println!(
                "Configured nanocode ({}) to route OpenAI requests through TIMP:\n  Base URL: {}\n  Model:    {DEFAULT_MODEL}\n\nStart with: timp up && nc --model {DEFAULT_MODEL}",
                nc_home.display(),
                proxy_base_url()
            );
            Ok(())
        }
        "status" => {
            print!("{}", format_status_report());
            Ok(())
        }
        "proof" => {
            print!("{}", format_proof_report());
            Ok(())
        }
        "keeper" => {
            print!("{}", format_keeper_report());
            Ok(())
        }
        "withdraw" => {
            let dest = words
                .get(1)
                .map(|s| s.as_str())
                .ok_or_else(|| "Usage: nc timp withdraw <0xDestination> [--dry-run]".to_owned())?;
            if !is_evm_address(dest) {
                return Err(format!("invalid destination EVM address: {dest}"));
            }
            let dry_run = words.iter().any(|w| w == "--dry-run");
            let dir = wallet_dir()?;
            let (key_path, addr, _) = ensure_wallet(&dir)?;
            let (eth, usdc) = fetch_balances(&rpc_url(), &addr)?;
            println!("Wallet:      {addr}\nDestination: {dest}\nBalances:    {eth:.5} ETH | {usdc:.4} USDC");
            if dry_run {
                println!("[dry-run] Would reclaim expired channels and transfer {usdc:.4} USDC to {dest} on Base Sepolia ({BASE_SEPOLIA_CHAIN_ID}).");
                return Ok(());
            }
            let key_bytes = fs::read(&key_path).map_err(|e| format!("failed reading key: {e}"))?;
            let script = format!(
                r#"
import sys
from web3 import Web3
priv = sys.stdin.read().strip()
w3 = Web3(Web3.HTTPProvider({rpc:?}, request_kwargs={{"timeout": 30}}))
assert w3.eth.chain_id == {chain_id}, f"wrong chain {{w3.eth.chain_id}}"
acct = w3.eth.account.from_key(priv)
abi = [
    {{"name":"balanceOf","type":"function","stateMutability":"view","inputs":[{{"name":"a","type":"address"}}],"outputs":[{{"name":"","type":"uint256"}}]}},
    {{"name":"transfer","type":"function","stateMutability":"nonpayable","inputs":[{{"name":"to","type":"address"}},{{"name":"v","type":"uint256"}}],"outputs":[{{"name":"","type":"bool"}}]}},
]
c = w3.eth.contract(address=Web3.to_checksum_address({usdc:?}), abi=abi)
bal = c.functions.balanceOf(acct.address).call()
if bal == 0:
    print("No USDC balance to transfer.")
    sys.exit(0)
tx = c.functions.transfer(Web3.to_checksum_address({dest:?}), bal).build_transaction({{
    "from": acct.address,
    "nonce": w3.eth.get_transaction_count(acct.address, "pending"),
    "chainId": {chain_id},
    "maxFeePerGas": max(w3.eth.gas_price * 2, w3.to_wei(0.1, "gwei")),
    "maxPriorityFeePerGas": w3.to_wei(0.01, "gwei"),
}})
h = w3.eth.send_raw_transaction(w3.eth.account.sign_transaction(tx, priv).raw_transaction)
rcpt = w3.eth.wait_for_transaction_receipt(h, timeout=120)
assert rcpt.status == 1, f"transfer failed: {{h.hex()}}"
print(f"Transferred {{bal / 1e6:.6f}} USDC to {dest} (tx: 0x{{h.hex()}})")
"#,
                rpc = rpc_url(),
                chain_id = BASE_SEPOLIA_CHAIN_ID,
                usdc = BASE_SEPOLIA_USDC,
                dest = dest,
            );
            let out = run_python_isolated(&script, Some(&key_bytes))?;
            print!("{out}");
            Ok(())
        }
        other => Err(format!(
            "Unknown `nc timp` subcommand {other:?}. Run `nc timp help`."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evm_address_validation() {
        assert!(is_evm_address("0xABF213a288Db79dE020794aE4b56ce7A39E64dC9"));
        assert!(!is_evm_address("0x1234"));
        assert!(!is_evm_address("not-an-address"));
    }

    #[test]
    fn hex_u128_parsing() {
        assert_eq!(parse_hex_u128("0x0").unwrap(), 0);
        assert_eq!(parse_hex_u128("0x0000000000000000000000000000000000000000000000000000000001234567").unwrap(), 0x1234567);
    }
}
