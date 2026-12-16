use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use nanocode_code_mode::{
    embedded::CodeModeHostError,
    remote::{
        PEER_CHUNK_BYTES, PEER_WIRE_PROTOCOL, PeerCommit, PeerCopyResult, PeerEntryKind,
        PeerEntryMeta, PeerFrameDecoder, PeerFrameEncoder, PeerOperation, PeerPacket,
        PeerReadReply, PeerReceiveReply, PeerServeReply, PeerStatReply, PeerTransport, WIRE_HEADER,
        base64_decode, base64_encode, constant_time_eq, hex_encode,
    },
};
use nanocode_digest::Sha256;
use nanocode_executor::{TcpListener, TcpStream};
use nanocode_sync::{SinkExt, StreamExt};
use nanocode_websocket::{IntoClientRequest, Message, WebSocketConfig, WebSocketStream};
use serde_json::Value;

const PEER_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const PEER_IO_TIMEOUT: Duration = Duration::from_secs(300);
const PEER_WS_MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const PEER_WS_READ_BUFFER_BYTES: usize = 256 * 1024;

fn err(msg: impl std::fmt::Display) -> CodeModeHostError {
    CodeModeHostError::new(msg.to_string())
}

fn peer_ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_bytes(PEER_WS_READ_BUFFER_BYTES)
        .message_bytes_max(PEER_WS_MAX_FRAME_BYTES)
        .frame_bytes_max(PEER_WS_MAX_FRAME_BYTES)
}

fn resolve_path(workspace: &Path, raw: &str) -> Result<PathBuf, CodeModeHostError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(err("path must be non-empty"));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home =
            std::env::var_os("HOME").ok_or_else(|| err("HOME is not set for ~ path expansion"))?;
        return Ok(PathBuf::from(home).join(rest));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(workspace.join(path))
    }
}

fn validate_rel_path(rel: &str) -> Result<PathBuf, CodeModeHostError> {
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(err(format!(
            "peer relative path must not be absolute: {rel}"
        )));
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(err(format!("unsafe peer relative path: {rel}")));
            }
        }
    }
    Ok(clean)
}

const fn is_tailscale_v4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (octets[1] & 0xc0) == 64
}

const fn is_tailscale_v6(ip: Ipv6Addr) -> bool {
    let segs = ip.segments();
    segs[0] == 0xfd7a && segs[1] == 0x115c && segs[2] == 0xa1e0
}

#[must_use]
pub fn discover_peer_addrs(port: u16) -> Vec<String> {
    let mut addrs = Vec::with_capacity(3);
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("100.100.100.100:53").is_ok()
        && let Ok(local) = sock.local_addr()
        && let IpAddr::V4(ip) = local.ip()
        && is_tailscale_v4(ip)
    {
        addrs.push(format!("ws://{ip}:{port}/"));
    }
    if let Ok(sock) = UdpSocket::bind("[::]:0")
        && sock.connect("[fd7a:115c:a1e0::53]:53").is_ok()
        && let Ok(local) = sock.local_addr()
        && let IpAddr::V6(ip) = local.ip()
        && is_tailscale_v6(ip)
    {
        addrs.push(format!("ws://[{ip}]:{port}/"));
    }
    addrs.push(format!("ws://127.0.0.1:{port}/"));
    addrs
}

fn file_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        if meta.permissions().readonly() {
            0o444
        } else {
            0o644
        }
    }
}

fn apply_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777));
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}

struct SourceEntry {
    abs_path: PathBuf,
    rel_path: String,
    size: u64,
    mode: u32,
}

fn collect_source(
    root: &Path,
) -> Result<(PeerEntryKind, Vec<SourceEntry>, u64), CodeModeHostError> {
    let meta = fs::symlink_metadata(root)
        .map_err(|issue| err(format!("stat {}: {issue}", root.display())))?;
    if meta.file_type().is_symlink() {
        return Err(err(format!(
            "symlinks are not supported in peer copy: {}",
            root.display()
        )));
    }
    if meta.is_file() {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_owned());
        let size = meta.len();
        let entry = SourceEntry {
            abs_path: root.to_path_buf(),
            rel_path: name,
            size,
            mode: file_mode(&meta),
        };
        return Ok((PeerEntryKind::File, vec![entry], size));
    }
    if !meta.is_dir() {
        return Err(err(format!(
            "unsupported source type for peer copy: {}",
            root.display()
        )));
    }
    let mut entries = Vec::new();
    let mut total_bytes = 0_u64;
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let mut children = fs::read_dir(&dir)
            .map_err(|issue| err(format!("read_dir {}: {issue}", dir.display())))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|issue| err(format!("dir entry {}: {issue}", dir.display())))?;
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let path = child.path();
            let cmeta = fs::symlink_metadata(&path)
                .map_err(|issue| err(format!("stat {}: {issue}", path.display())))?;
            if cmeta.file_type().is_symlink() {
                continue;
            }
            let name = child.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if cmeta.is_dir() {
                stack.push((path, rel));
            } else if cmeta.is_file() {
                let size = cmeta.len();
                total_bytes = total_bytes.saturating_add(size);
                entries.push(SourceEntry {
                    abs_path: path,
                    rel_path: rel,
                    size,
                    mode: file_mode(&cmeta),
                });
            }
        }
    }
    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok((PeerEntryKind::Directory, entries, total_bytes))
}

fn staging_path(dst: &Path, stage_id: &str) -> Result<PathBuf, CodeModeHostError> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|issue| err(format!("create parent dir {}: {issue}", parent.display())))?;
    let short = &stage_id[..stage_id.len().min(16)];
    let name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "target".to_owned());
    Ok(parent.join(format!(".{name}.nc-stage-{short}")))
}

fn commit_staged(stage: &Path, dst: &Path, kind: PeerEntryKind) -> Result<(), CodeModeHostError> {
    if let Ok(existing) = fs::symlink_metadata(dst) {
        if existing.is_dir() && !existing.file_type().is_symlink() {
            fs::remove_dir_all(dst)
                .map_err(|issue| err(format!("remove existing dir {}: {issue}", dst.display())))?;
        } else if kind == PeerEntryKind::Directory {
            fs::remove_file(dst)
                .map_err(|issue| err(format!("remove existing file {}: {issue}", dst.display())))?;
        }
    }
    fs::rename(stage, dst).map_err(|issue| {
        err(format!(
            "commit staged {} -> {}: {issue}",
            stage.display(),
            dst.display()
        ))
    })
}

fn cleanup_path(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.is_dir() && !meta.file_type().is_symlink() {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

async fn accept_peer_ws(
    listener: TcpListener,
    token: String,
    ttl: Duration,
) -> Result<WebSocketStream<TcpStream>, CodeModeHostError> {
    let accepted = nanocode_platform::timeout(ttl, listener.accept())
        .await
        .map_err(|_| err("peer listener timed out waiting for peer"))?
        .map_err(err)?;
    let (stream, _) = accepted;
    drop(listener);
    stream.set_nodelay(true).map_err(err)?;
    let authenticate = |request: &nanocode_websocket::server::Request,
                        mut response: nanocode_websocket::server::Response| {
        let bearer = request
            .headers()
            .get(nanocode_http::types::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        let ok = bearer.is_some_and(|got| constant_time_eq(got.as_bytes(), token.as_bytes()));
        if !ok {
            let mut rejection =
                nanocode_websocket::server::ErrorResponse::new(Some("unauthorized peer".into()));
            *rejection.status_mut() = nanocode_http::types::StatusCode::UNAUTHORIZED;
            return Err(rejection);
        }
        let wire_ok = request
            .headers()
            .get(WIRE_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case(PEER_WIRE_PROTOCOL));
        if !wire_ok {
            let mut rejection = nanocode_websocket::server::ErrorResponse::new(Some(
                "peer requires nanocode-wire: zstd-peer-v1".into(),
            ));
            *rejection.status_mut() = nanocode_http::types::StatusCode::UPGRADE_REQUIRED;
            return Err(rejection);
        }
        response.headers_mut().insert(
            WIRE_HEADER,
            nanocode_http::types::HeaderValue::from_static(PEER_WIRE_PROTOCOL),
        );
        Ok(response)
    };
    nanocode_platform::timeout(
        Duration::from_secs(5),
        nanocode_websocket::accept_hdr_async_with_config(
            stream,
            authenticate,
            Some(peer_ws_config()),
        ),
    )
    .await
    .map_err(|_| err("peer WebSocket upgrade timed out"))?
    .map_err(err)
}

async fn dial_peer_ws(
    addrs: &[String],
    token: &str,
) -> Result<(WebSocketStream<TcpStream>, String), CodeModeHostError> {
    if addrs.is_empty() {
        return Err(err("no peer addresses available"));
    }
    let mut last_err = err("no peer address reachable");
    for addr in addrs {
        match dial_one_peer(addr, token).await {
            Ok(socket) => return Ok((socket, addr.clone())),
            Err(issue) => last_err = issue,
        }
    }
    Err(last_err)
}

async fn dial_one_peer(
    addr: &str,
    token: &str,
) -> Result<WebSocketStream<TcpStream>, CodeModeHostError> {
    let mut request = addr.into_client_request().map_err(err)?;
    let uri = request.uri().clone();
    let host = uri
        .host()
        .ok_or_else(|| err("peer address missing host"))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = uri
        .port_u16()
        .ok_or_else(|| err("peer address missing port"))?;
    let ip: IpAddr = host
        .parse()
        .map_err(|_| err("peer address must be an IP literal"))?;
    let allowed = match ip {
        IpAddr::V4(v4) => v4.is_loopback() || is_tailscale_v4(v4),
        IpAddr::V6(v6) => v6.is_loopback() || is_tailscale_v6(v6),
    };
    if !allowed {
        return Err(err(
            "refusing plaintext peer dial outside loopback/Tailscale",
        ));
    }
    let mut bearer =
        nanocode_http::types::HeaderValue::from_str(&format!("Bearer {token}")).map_err(err)?;
    bearer.set_sensitive(true);
    request
        .headers_mut()
        .insert(nanocode_http::types::header::AUTHORIZATION, bearer);
    request.headers_mut().insert(
        WIRE_HEADER,
        nanocode_http::types::HeaderValue::from_static(PEER_WIRE_PROTOCOL),
    );
    let tcp = nanocode_platform::timeout(
        PEER_CONNECT_TIMEOUT,
        TcpStream::connect(SocketAddr::new(ip, port)),
    )
    .await
    .map_err(|_| err(format!("peer connect to {addr} timed out")))?
    .map_err(|issue| err(format!("peer connect to {addr}: {issue}")))?;
    tcp.set_nodelay(true).map_err(err)?;
    let (socket, response) = nanocode_platform::timeout(
        PEER_CONNECT_TIMEOUT,
        nanocode_websocket::client_async_with_config(request, tcp, Some(peer_ws_config())),
    )
    .await
    .map_err(|_| err(format!("peer upgrade to {addr} timed out")))?
    .map_err(err)?;
    let wire_ok = response
        .headers()
        .get(WIRE_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case(PEER_WIRE_PROTOCOL));
    if !wire_ok {
        return Err(err("peer did not negotiate nanocode-wire: zstd-peer-v1"));
    }
    Ok(socket)
}

async fn send_stream(
    socket: &mut WebSocketStream<TcpStream>,
    kind: PeerEntryKind,
    entries: &[SourceEntry],
) -> Result<(u64, u64, [u8; 32]), CodeModeHostError> {
    let mut encoder = PeerFrameEncoder::new();
    let mut total_hasher = Sha256::new();
    let mut total_bytes = 0_u64;
    let mut buf = vec![0_u8; PEER_CHUNK_BYTES];

    let mut pending_chunks = 0_u8;
    for entry in entries {
        if kind == PeerEntryKind::Directory {
            total_hasher.update(entry.rel_path.as_bytes());
            total_hasher.update(&[0]);
        }
        let frame = encoder.encode_entry(kind, entry.mode, entry.size, &entry.rel_path);
        socket.feed(Message::Binary(frame)).await.map_err(err)?;
        let mut file = File::open(&entry.abs_path)
            .map_err(|issue| err(format!("open {}: {issue}", entry.abs_path.display())))?;
        let mut file_hasher = Sha256::new();
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|issue| err(format!("read {}: {issue}", entry.abs_path.display())))?;
            if n == 0 {
                break;
            }
            let slice = &buf[..n];
            file_hasher.update(slice);
            total_hasher.update(slice);
            total_bytes = total_bytes.saturating_add(n as u64);
            let frame = encoder.encode_chunk(slice);
            socket.feed(Message::Binary(frame)).await.map_err(err)?;
            pending_chunks += 1;
            if pending_chunks >= 4 {
                socket.flush().await.map_err(err)?;
                pending_chunks = 0;
            }
        }
        let end_frame = encoder.encode_entry_end(file_hasher.finalize());
        socket.feed(Message::Binary(end_frame)).await.map_err(err)?;
    }

    let files = entries.len() as u64;
    let total_sha = total_hasher.finalize();
    let done = encoder.encode_done(kind, files, total_bytes, total_sha);
    socket.feed(Message::Binary(done)).await.map_err(err)?;
    socket.flush().await.map_err(err)?;
    Ok((files, total_bytes, total_sha))
}

async fn recv_stream(
    socket: &mut WebSocketStream<TcpStream>,
    dst: &Path,
) -> Result<(PeerEntryKind, u64, u64, [u8; 32]), CodeModeHostError> {
    let mut decoder = PeerFrameDecoder::new();
    let stage_id = nanocode_platform::uuid_v4().to_string();
    let stage = staging_path(dst, &stage_id)?;
    let mut total_hasher = Sha256::new();
    let mut current: Option<(File, PathBuf, u32, Sha256)> = None;
    let mut staged_kind: Option<PeerEntryKind> = None;
    let mut files_received = 0_u64;
    let mut bytes_received = 0_u64;

    let outcome: Result<(PeerEntryKind, u64, u64, [u8; 32]), CodeModeHostError> = async {
        while let Some(msg) = socket.next().await {
            let msg = msg.map_err(err)?;
            let bytes = match msg {
                Message::Binary(bytes) => bytes,
                Message::Ping(payload) => {
                    socket.send(Message::Pong(payload)).await.map_err(err)?;
                    continue;
                }
                Message::Pong(_) => continue,
                Message::Close(_) => return Err(err("peer closed before transfer completed")),
                Message::Text(_) | Message::Frame(_) => {
                    return Err(err("unexpected non-binary frame on peer stream"));
                }
            };
            match decoder.decode(&bytes)? {
                PeerPacket::Entry {
                    kind,
                    mode,
                    size: _,
                    rel_path,
                } => {
                    if current.is_some() {
                        return Err(err("received new peer entry before closing previous entry"));
                    }
                    if let Some(prev) = staged_kind
                        && prev != kind
                    {
                        return Err(err("inconsistent peer entry kind"));
                    }
                    staged_kind = Some(kind);
                    let target = match kind {
                        PeerEntryKind::File => {
                            if files_received > 0 {
                                return Err(err("unexpected second entry for file transfer"));
                            }
                            stage.clone()
                        }
                        PeerEntryKind::Directory => {
                            let clean = validate_rel_path(&rel_path)?;
                            total_hasher.update(rel_path.as_bytes());
                            total_hasher.update(&[0]);
                            fs::create_dir_all(&stage).map_err(err)?;
                            stage.join(&clean)
                        }
                    };
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent).map_err(err)?;
                    }
                    let file = File::create(&target)
                        .map_err(|issue| err(format!("create {}: {issue}", target.display())))?;
                    current = Some((file, target, mode, Sha256::new()));
                }
                PeerPacket::Chunk(data) => {
                    let Some((file, _, _, file_hasher)) = current.as_mut() else {
                        return Err(err("received peer chunk without open entry"));
                    };
                    file.write_all(&data).map_err(err)?;
                    file_hasher.update(&data);
                    total_hasher.update(&data);
                    bytes_received = bytes_received.saturating_add(data.len() as u64);
                }
                PeerPacket::EntryEnd { sha256 } => {
                    let Some((mut file, path, mode, file_hasher)) = current.take() else {
                        return Err(err("received peer entry_end without open entry"));
                    };
                    file.flush().map_err(err)?;
                    drop(file);
                    if file_hasher.finalize() != sha256 {
                        return Err(err(format!(
                            "peer file SHA-256 mismatch for {}",
                            path.display()
                        )));
                    }
                    apply_mode(&path, mode);
                    files_received = files_received.saturating_add(1);
                }
                PeerPacket::Done {
                    kind,
                    files,
                    bytes,
                    sha256,
                } => {
                    if current.is_some() {
                        return Err(err("peer sent done while entry was still open"));
                    }
                    if files != files_received || bytes != bytes_received {
                        return Err(err(format!(
                            "peer transfer size mismatch: expected {files} files / {bytes} bytes, got {files_received} / {bytes_received}"
                        )));
                    }
                    let actual_sha = total_hasher.finalize();
                    if actual_sha != sha256 {
                        return Err(err("peer transfer aggregate SHA-256 mismatch"));
                    }
                    if kind == PeerEntryKind::Directory && files_received == 0 {
                        fs::create_dir_all(&stage).map_err(err)?;
                    }
                    commit_staged(&stage, dst, kind)?;
                    return Ok((kind, files, bytes, actual_sha));
                }
                PeerPacket::Error(msg) => return Err(err(format!("peer error: {msg}"))),
                PeerPacket::Ack { .. } => return Err(err("unexpected peer ack packet")),
            }
        }
        Err(err("peer stream ended unexpectedly"))
    }
    .await;

    if outcome.is_err() {
        drop(current);
        cleanup_path(&stage);
    }
    outcome
}

fn local_copy_sync(src: &Path, dst: &Path) -> Result<PeerCopyResult, CodeModeHostError> {
    let started = nanocode_platform::now();
    let (kind, entries, _) = collect_source(src)?;
    let stage_id = nanocode_platform::uuid_v4().to_string();
    let stage = staging_path(dst, &stage_id)?;
    let mut total_hasher = Sha256::new();
    let mut total_bytes = 0_u64;
    let mut buf = vec![0_u8; PEER_CHUNK_BYTES];

    let work: Result<(), CodeModeHostError> = (|| {
        if kind == PeerEntryKind::Directory {
            fs::create_dir_all(&stage).map_err(err)?;
        }
        for entry in &entries {
            if kind == PeerEntryKind::Directory {
                total_hasher.update(entry.rel_path.as_bytes());
                total_hasher.update(&[0]);
            }
            let target = match kind {
                PeerEntryKind::File => stage.clone(),
                PeerEntryKind::Directory => {
                    let clean = validate_rel_path(&entry.rel_path)?;
                    let full = stage.join(clean);
                    if let Some(parent) = full.parent() {
                        fs::create_dir_all(parent).map_err(err)?;
                    }
                    full
                }
            };
            let mut reader = File::open(&entry.abs_path).map_err(err)?;
            let mut writer = File::create(&target).map_err(err)?;
            loop {
                let n = reader.read(&mut buf).map_err(err)?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n]).map_err(err)?;
                total_hasher.update(&buf[..n]);
                total_bytes = total_bytes.saturating_add(n as u64);
            }
            writer.flush().map_err(err)?;
            apply_mode(&target, entry.mode);
        }
        commit_staged(&stage, dst, kind)
    })();

    if let Err(issue) = work {
        cleanup_path(&stage);
        return Err(issue);
    }

    Ok(PeerCopyResult {
        kind,
        files: entries.len() as u64,
        bytes: total_bytes,
        sha256: hex_encode(&total_hasher.finalize()),
        transport: PeerTransport::Local,
        peer_addr: None,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

fn verify_staged_sha256(
    stage: &Path,
    kind: PeerEntryKind,
    expected: &PeerCommit,
) -> Result<(), CodeModeHostError> {
    let (_, entries, bytes) = collect_source(stage)?;
    if entries.len() as u64 != expected.files || bytes != expected.bytes {
        return Err(err(format!(
            "relay commit size mismatch: expected {} files / {} bytes, got {} / {}",
            expected.files,
            expected.bytes,
            entries.len(),
            bytes
        )));
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; PEER_CHUNK_BYTES];
    for entry in &entries {
        if kind == PeerEntryKind::Directory {
            hasher.update(entry.rel_path.as_bytes());
            hasher.update(&[0]);
        }
        let mut f = File::open(&entry.abs_path).map_err(err)?;
        loop {
            let n = f.read(&mut buf).map_err(err)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    }
    let actual = hex_encode(&hasher.finalize());
    if actual != expected.sha256 {
        return Err(err(format!(
            "relay SHA-256 mismatch: expected {}, got {actual}",
            expected.sha256
        )));
    }
    Ok(())
}

pub async fn execute_peer(
    workspace: &Path,
    operation: PeerOperation,
) -> Result<Value, CodeModeHostError> {
    match operation {
        PeerOperation::Serve {
            path,
            token,
            ttl_ms,
        } => {
            let src = resolve_path(workspace, &path)?;
            let (kind, entries, bytes) = collect_source(&src)?;
            let files = entries.len() as u64;
            let listener = TcpListener::bind("0.0.0.0:0").await.map_err(err)?;
            let port = listener.local_addr().map_err(err)?.port();
            let addrs = discover_peer_addrs(port);
            let ttl = Duration::from_millis(ttl_ms.clamp(1_000, 60_000));
            nanocode_platform::spawn_task(async move {
                let Ok(mut socket) = accept_peer_ws(listener, token, ttl).await else {
                    return;
                };
                if let Err(issue) = nanocode_platform::timeout(
                    PEER_IO_TIMEOUT,
                    send_stream(&mut socket, kind, &entries),
                )
                .await
                .unwrap_or_else(|_| Err(err("peer send timed out")))
                {
                    let mut encoder = PeerFrameEncoder::new();
                    let _ = socket
                        .send(Message::Binary(encoder.encode_error(issue.message())))
                        .await;
                }
                let _ = socket.close(None).await;
            });
            serde_json::to_value(PeerServeReply {
                addrs,
                kind,
                files,
                bytes,
            })
            .map_err(err)
        }

        PeerOperation::Pull {
            addrs,
            token,
            dst_path,
        } => {
            let started = nanocode_platform::now();
            let dst = resolve_path(workspace, &dst_path)?;
            let (mut socket, peer_addr) = dial_peer_ws(&addrs, &token).await?;
            let (kind, files, bytes, sha) =
                nanocode_platform::timeout(PEER_IO_TIMEOUT, recv_stream(&mut socket, &dst))
                    .await
                    .map_err(|_| err("peer pull timed out"))??;
            let _ = socket.close(None).await;
            serde_json::to_value(PeerCopyResult {
                kind,
                files,
                bytes,
                sha256: hex_encode(&sha),
                transport: PeerTransport::DirectPull,
                peer_addr: Some(peer_addr),
                elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            })
            .map_err(err)
        }

        PeerOperation::Receive {
            dst_path,
            token,
            ttl_ms,
        } => {
            let dst = resolve_path(workspace, &dst_path)?;
            let listener = TcpListener::bind("0.0.0.0:0").await.map_err(err)?;
            let port = listener.local_addr().map_err(err)?.port();
            let addrs = discover_peer_addrs(port);
            let ttl = Duration::from_millis(ttl_ms.clamp(1_000, 60_000));
            nanocode_platform::spawn_task(async move {
                let Ok(mut socket) = accept_peer_ws(listener, token, ttl).await else {
                    return;
                };
                let mut encoder = PeerFrameEncoder::new();
                match nanocode_platform::timeout(PEER_IO_TIMEOUT, recv_stream(&mut socket, &dst))
                    .await
                    .unwrap_or_else(|_| Err(err("peer receive timed out")))
                {
                    Ok((_, files, bytes, sha)) => {
                        let _ = socket
                            .send(Message::Binary(encoder.encode_ack(files, bytes, sha)))
                            .await;
                        let _ = socket.flush().await;
                    }
                    Err(issue) => {
                        let _ = socket
                            .send(Message::Binary(encoder.encode_error(issue.message())))
                            .await;
                        let _ = socket.flush().await;
                    }
                }
                let _ = socket.close(None).await;
            });
            serde_json::to_value(PeerReceiveReply { addrs }).map_err(err)
        }

        PeerOperation::Push {
            addrs,
            token,
            src_path,
        } => {
            let started = nanocode_platform::now();
            let src = resolve_path(workspace, &src_path)?;
            let (kind, entries, _) = collect_source(&src)?;
            let (mut socket, peer_addr) = dial_peer_ws(&addrs, &token).await?;
            let (files, bytes, sha) = nanocode_platform::timeout(
                PEER_IO_TIMEOUT,
                send_stream(&mut socket, kind, &entries),
            )
            .await
            .map_err(|_| err("peer push timed out"))??;
            let mut decoder = PeerFrameDecoder::new();
            let acked = nanocode_platform::timeout(Duration::from_secs(30), async {
                while let Some(msg) = socket.next().await {
                    let msg = msg.map_err(err)?;
                    match msg {
                        Message::Binary(data) => match decoder.decode(&data)? {
                            PeerPacket::Ack {
                                files: af,
                                bytes: ab,
                                sha256: asha,
                            } => {
                                if af != files || ab != bytes || asha != sha {
                                    return Err(err("peer push ack mismatch"));
                                }
                                return Ok(());
                            }
                            PeerPacket::Error(msg) => {
                                return Err(err(format!("peer error: {msg}")));
                            }
                            _ => return Err(err("unexpected packet while awaiting peer ack")),
                        },
                        Message::Ping(p) => {
                            socket.send(Message::Pong(p)).await.map_err(err)?;
                        }
                        Message::Pong(_) => {}
                        _ => return Err(err("peer closed before ack")),
                    }
                }
                Err(err("peer closed before ack"))
            })
            .await
            .map_err(|_| err("peer push ack timed out"))?;
            let _ = socket.close(None).await;
            acked?;
            serde_json::to_value(PeerCopyResult {
                kind,
                files,
                bytes,
                sha256: hex_encode(&sha),
                transport: PeerTransport::DirectPush,
                peer_addr: Some(peer_addr),
                elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            })
            .map_err(err)
        }

        PeerOperation::LocalCopy { src_path, dst_path } => {
            let src = resolve_path(workspace, &src_path)?;
            let dst = resolve_path(workspace, &dst_path)?;
            let result = local_copy_sync(&src, &dst)?;
            serde_json::to_value(result).map_err(err)
        }

        PeerOperation::Stat { path } => {
            let src = resolve_path(workspace, &path)?;
            let (kind, entries, bytes) = collect_source(&src)?;
            let files = entries.len() as u64;
            let metas = entries
                .into_iter()
                .map(|e| PeerEntryMeta {
                    rel_path: e.rel_path,
                    size: e.size,
                    mode: e.mode,
                })
                .collect();
            serde_json::to_value(PeerStatReply {
                kind,
                files,
                bytes,
                entries: metas,
            })
            .map_err(err)
        }

        PeerOperation::Read {
            path,
            rel_path,
            offset,
            length,
        } => {
            let root = resolve_path(workspace, &path)?;
            let target = match rel_path {
                Some(rel) => root.join(validate_rel_path(&rel)?),
                None => root,
            };
            let max_len = usize::try_from(length.min(1024 * 1024)).unwrap_or(PEER_CHUNK_BYTES);
            let mut file = File::open(&target)
                .map_err(|issue| err(format!("open {}: {issue}", target.display())))?;
            file.seek(SeekFrom::Start(offset)).map_err(err)?;
            let mut buf = vec![0_u8; max_len];
            let mut read_total = 0;
            while read_total < max_len {
                let n = file.read(&mut buf[read_total..]).map_err(err)?;
                if n == 0 {
                    break;
                }
                read_total += n;
            }
            buf.truncate(read_total);
            serde_json::to_value(PeerReadReply {
                data_b64: base64_encode(&buf),
                eof: read_total < max_len,
            })
            .map_err(err)
        }

        PeerOperation::Write {
            dst_path,
            stage_id,
            kind,
            rel_path,
            offset,
            data_b64,
            mode,
            commit,
        } => {
            let dst = resolve_path(workspace, &dst_path)?;
            let stage = staging_path(&dst, &stage_id)?;
            if let Some(commit) = commit {
                if kind == PeerEntryKind::Directory && !stage.exists() {
                    fs::create_dir_all(&stage).map_err(err)?;
                }
                if let Err(issue) = verify_staged_sha256(&stage, kind, &commit) {
                    cleanup_path(&stage);
                    return Err(issue);
                }
                if let Err(issue) = commit_staged(&stage, &dst, kind) {
                    cleanup_path(&stage);
                    return Err(issue);
                }
                return Ok(serde_json::json!({ "ok": true }));
            }
            let target = match kind {
                PeerEntryKind::File => stage,
                PeerEntryKind::Directory => {
                    fs::create_dir_all(&stage).map_err(err)?;
                    let clean = validate_rel_path(&rel_path)?;
                    let full = stage.join(clean);
                    if let Some(parent) = full.parent() {
                        fs::create_dir_all(parent).map_err(err)?;
                    }
                    full
                }
            };
            let raw = base64_decode(&data_b64)?;
            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&target)
                .map_err(|issue| err(format!("open staged {}: {issue}", target.display())))?;
            file.seek(SeekFrom::Start(offset)).map_err(err)?;
            file.write_all(&raw).map_err(err)?;
            apply_mode(&target, mode);
            Ok(serde_json::json!({ "ok": true }))
        }
    }
}
