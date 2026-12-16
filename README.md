<h1 align="center">nanocode</h1>

<p align="center">
  <strong>Frontier harness for durable agents.</strong>
</p>

<p align="center">
  <a href="https://nanocode.xyz">Site</a> · <a href="https://nanocode.xyz/docs/introduction/getting-started">Docs</a> · <a href="https://nanocode.xyz/experiments">Experiments</a> · <a href="https://nanocode.xyz/cloudflare">Cloudflare Demo</a> · <a href="https://nanocode.xyz/vercel">Vercel Demo</a> · <a href="https://github.com/nanocodexyz/nanocode-durability-bench">Benchmarks</a> · <a href="https://github.com/nanocodexyz/nanocode-eval-results">Evals</a>
</p>

Nanocode 1.0 is an open-source durable agent harness you can run directly as a single binary (`nc`, no Rust required) or embed in the cloud. Sign in with your existing ChatGPT, Claude, or Google subscriptions (or API keys and Tempo Machine Payments) to orchestrate Codex, Claude, Antigravity, and Pi in one place, switch harnesses mid-thread, spawn cross-model subagents, and pair your browser tab (`nanocode --tab`) or remote devices (`nanocode hand`). Across frontier models on [Terminal Bench 4.1](https://github.com/nanocodexyz/nanocode-eval-results), Nanocode is competitive with each lab's own frontier harness while outperforming existing harnesses by orders of magnitude on durability, resource usage, and cost. It is built in Rust, compiles to [TypeScript/WASM](https://github.com/nanocodexyz/nanocode-ts), and runs in production across Pyramid (Tempo's internal agent platform) and [Centaur](https://github.com/paradigmxyz/centaur) (Paradigm's open-source agentic infrastructure).

<p align="center">
  <img alt="nc in a terminal: a question about this workspace, one Code Mode cell that reads it, and the answer after 10.5 seconds" src="assets/nc.gif" width="100%" />
</p>

```sh
# CLI (SQLite durable sessions; set NANOCODE_NC=0 to skip the nc alias)
curl -fsSL https://nanocode.xyz/install | sh
nc

# Rust
cargo add --git https://github.com/nanocodexyz/nanocode nanocode
```

Nanocode 1.0 is built around six ideas:

1. **[Harness-model co-design](#harness-model-co-design):** Ride each lab's native harness-model co-design (Codex, Claude, Antigravity) or keep the loop minimal like Pi.
2. **[Cloud agents are a database problem](#cloud-agents-are-a-database-problem):** Store session state in one append-only log in SQLite, Postgres, or Durable Objects so any stateless worker can resume a session in milliseconds.
3. **[Code Mode](#code-mode-compose-tools-in-code-not-context):** Compose tools, parallel fan-out, and subagent swarms inside a single embedded JavaScript cell so only the reduced answer enters context.
4. **[Lazy sandboxes](#lazy-sandboxes-zero-containers-by-default):** Compile the shell, git, JS, and Python sandbox stack to WebAssembly to run turns in-process against a virtual filesystem, and boot a container only when a turn actually needs one.
5. **[The Hands protocol](#the-hands-protocol-cloud-brain-any-device-as-a-hand):** Keep the brain and secrets in the cloud, and let any laptop, build box, or GPU machine dial outbound as a Hand with zero open ports and no Tailscale or VPN required.
6. **[Built for Machine Payments](#built-for-machine-payments):** Native HTTP `402` support via [MPP](https://mpp.dev) so agents pay for models, APIs, and compute on [Tempo](https://tempo.xyz) under strict policy caps.

## Harness-model co-design

Frontier labs spend huge amounts of money tuning their models to their deployed harnesses: system prompts, tool schemas, thinking styles, and error formats. Wrapping every model in one generic prompt leaves real capability on the table.

Nanocode ships native backends for Codex, Claude, Antigravity (Google's agent harness), and Pi, all sharing one durable runtime and tool layer. You can run each model the way its lab trained it, or swap in a minimal loop like Pi, and switch harnesses mid-thread as models evolve.

Below are our [Terminal Bench 4.1](https://github.com/nanocodexyz/nanocode-eval-results) results (`thinking: max`), generated and reproducible with [`nanoeval`](https://github.com/nanocodexyz/nanoeval). Nanocode matches or edges out each lab's official harness at comparable or lower cost per pass while staying durable end to end.

<p align="center">
  <img alt="Terminal Bench 4.1 pass rate (avg@5) and cost per pass comparing Nanocode, Pi 1.8, Codex, and Claude Code across GPT-6.2 Astra, GPT-6.2 Sol, and Claude Opus 5.5" src="assets/tb41.svg" width="100%" />
</p>

## Cloud agents are a database problem

Most agent harnesses store sessions as growing JSONL files or per-step SQLite rows on a single machine. As sessions get longer, storage and write volume grow quickly, and resuming a session requires replaying its full history.

Our durability backend **GateLog** models an agent session as a single append-only log backed by SQLite, Postgres, or [Cloudflare Durable Objects](https://github.com/nanocodexyz/durable-cloudflare). Each turn writes one compressed row, moves large tool outputs to side blobs, and writes periodic snapshots, keeping storage, per-turn writes, and resume latency flat even at 6,400 turns ([benchmarks](https://github.com/nanocodexyz/nanocode-durability-bench)). Keeping writers and readers off each other's path lets stateless workers pick up a turn, commit one row, and exit while live UIs and search tail the log asynchronously.

<p align="center">
  <img alt="Disk size, durable log writes per turn, and cold and warm resume latency from 100 to 6,400 turns comparing Nanocode SQLite and Postgres against Codex, Claude Code, and Pi-Durable 1.7" src="assets/durability.svg" width="100%" />
</p>

The same design carries straight over to [Cloudflare Durable Objects](https://github.com/nanocodexyz/durable-cloudflare). Instead of running the entire harness inside a Durable Object and paying wall-clock duration while waiting on an LLM, we treat the Durable Object as a sharded database per agent. Stateless Workers run the harness (billing CPU time rather than idle LLM wait), waking the Durable Object only long enough to append one row (`0.55 ms/turn` DO active time, `$0.0009 / 1M turns` DO duration) before it hibernates.

<p align="center">
  <img alt="Cloudflare Durable Objects comparison: Nanocode 1.0 versus Pi-Durable 1.8 across rows written per turn (1.01 vs 148), DO SQLite database size (2.6 MB vs 37.3 MB at 6,400 turns), and billable DO time per turn" src="assets/do-durability.svg" width="100%" />
</p>

The gap widens further against [other durable agent harnesses](https://github.com/nanocodexyz/nanocode-durability-bench/tree/main/results/2026-12-10-durable-frameworks-w) (log scale):

<p align="center">
  <img alt="Durable agent harnesses comparison (100 to 1,000 turns): Nanocode 1.0 DO versus Pi 1.8 DO, Tardigrade 0.61, and durable-fx 0.0.18 across mean turn time, on-disk state, and cold resume latency" src="assets/durable-frameworks.svg" width="100%" />
</p>

To achieve these numbers, GateLog makes two conscious tradeoffs:

1. **No in-place tree forking:** Each session is a single linear append-only log rather than a branching tree of per-message rows. That is what lets GateLog write one row per turn instead of ~148 normalized rows per turn (forking starts a new session from a snapshot instead of branching in place).
2. **No mid-stream or read-only commits:** If a worker crashes mid-stream or while running read-only tool calls, GateLog drops the partial stream and replays those reads on resume instead of flushing every token or read to disk. External side effects (like posting a comment or sending a payment) remain fenced so they never run twice.

## Code Mode: compose tools in code, not context

Suppose an agent needs to [scan 20 service logs](https://nanocode.xyz/experiments/code-mode-is-necessary) for the highest error count, or check CI across a dozen open PRs. Parallel tool calls save round trips, but still dump every raw tool response straight into context. Either the harness truncates data, or the model pays to carry hundreds of thousands of noisy tokens into every later turn.

Nanocode supports **Code Mode** out of the box. Every tool is exposed as an async JavaScript function inside a minimal embedded JS runtime. The model writes one short script that fans out with `Promise.all`, filters and aggregates locally, and emits only the answer via `text()`. That same JS cell scales to an entire multi-agent swarm: a parent agent spawns clean-room subagents with typed `output_contract` schemas, awaits them with `wait_agent`, and reduces their structured results while keeping every subagent's state durable in GateLog.

<p align="center">
  <img alt="Code Mode versus direct tool calling on 20 service logs: direct calls dump ~321k raw tokens into context while one embedded JavaScript cell reduces locally and emits ~172 tokens" src="assets/code-mode.svg" width="100%" />
</p>

## Lazy sandboxes: zero containers by default

Most agent turns do not need a Linux container: searching repos, editing files, querying databases, calling APIs, or analyzing spreadsheets should not pay a multi-second container cold start or leave an idle VM burning money while the model thinks.

Nanocode runs these turns in-process against a database-backed virtual filesystem with read-only GitHub mounts and copy-on-write edits. The sandbox stack (a POSIX shell with `rg`, `jq`, `awk`, `sed`, and `git`, the Code Mode JS runtime, and Python) compiles to WebAssembly for Cloudflare Workers and Durable Objects, and runs natively on Rust hosts. Only when a turn needs a native toolchain (`cargo test`, Docker, a browser, or a GPU) does Nanocode wake a remote Hand, sync the modified files, run the command, and let the Hand go back to idle.

<p align="center">
  <img alt="Lazy Sandboxes execution model: fast path runs shell, git, JS Code Mode, and Python compiled to WebAssembly over a SQL-backed Virtual FS with zero containers booted; escalation path wakes a remote Hand and syncs edited files only for native toolchains, Docker, or GPU" src="assets/lazy-sandboxes.svg" width="100%" />
</p>

## The Hands protocol: cloud brain, any device as a hand

Running the agent loop on a laptop means it dies when you close the lid; running it only in a cloud container cuts it off from your local repos, browser sessions, and hardware.

Nanocode splits the **brain** (model loop, GateLog, API keys) from the **Hands** (execution nodes). Any machine behind any NAT or firewall (a laptop, an ephemeral cloud container, or a build/GPU box) joins as a Hand by dialing outbound to the brain over WebSocket with zero open ports and no Tailscale or VPN required; if you already run a Tailscale mesh, the brain can optionally lazy-dial Hands over it too. API keys stay on the brain, Hands never talk to model providers directly, and a single Code Mode cell can target multiple devices at once by passing `hand: "<name>"`.

<p align="center">
  <img alt="The Hands protocol: Cloud Brain holds the model loop, GateLog, and API keys while laptops and remote build/GPU Hands behind NAT or firewalls dial outbound over WSS with zero open ports and no Tailscale or VPN required" src="assets/hands-protocol.svg" width="100%" />
</p>

## Built for Machine Payments

Agents running autonomously in the cloud need to pay for what they use without an operator copying API keys or credit cards into every sandbox.

Nanocode speaks HTTP `402` natively via the [Machine Payments Protocol (MPP)](https://mpp.dev) on [Tempo](https://tempo.xyz), alongside ChatGPT/Claude subscriptions and API keys. Every model call, spawned tool, subagent, or Code Mode cell runs behind Nanocode's MPP proxy with zero wallet keys or payment code: streaming inference opens a pay-as-you-go `session` signing off-chain vouchers as tokens arrive, while an agent can `curl` a paid `402` endpoint for a one-time `charge` and get a plain `200` response back. The proxy enforces spend caps, retries with `Payment-Authorization`, and journals every `payment-receipt` in GateLog.

<p align="center">
  <img alt="Built for Machine Payments: Nanocode MPP Proxy handles both streaming inference sessions and one-time tool charges with zero wallet keys in sandboxes" src="assets/mpp-payments.svg" width="100%" />
</p>

## The CLI

```sh
curl -fsSL https://nanocode.xyz/install | sh
nc
```

`nc` shadows netcat. To keep netcat, install with `curl -fsSL https://nanocode.xyz/install | NANOCODE_NC=0 sh` (Nix: `nanocode-no-nc`) and run `nanocode`.

`nc default` saves the harness, model, thinking and tier every new session starts with: `nc default claude opus high fast`. `nc default` alone shows them and where they come from, and `nc default reset` clears them. `--model`, `--harness`, `--thinking`, `--tier` and `NANOCODE_MODEL` still win for one run. In the terminal UI, `/default` saves the selected settings and `/default show` displays them.

### Stop a run

On Unix, a single `nanocode exec` run stops its managed commands on `SIGTERM`, `SIGINT`, or `SIGHUP`. Deliberately detached commands can outlive the run. `SIGKILL` cannot run cleanup; on Linux, supervisors can run `nanocode` in a dedicated cgroup and stop that cgroup to stop the entire local process tree.

### Pair a hand

Start with two terminals on one machine. In the nanocode session, enter `/hands listen 127.0.0.1:0` to open a listener on an available port. In the other terminal, substitute the printed URL and token (`--name` sets the hand's name, `-C` sets its starting directory):

```sh
NANOCODE_RUNNER_TOKEN='<printed-token>' nanocode hand '<printed-url>' --name dev -C "$PWD"
```

Use `/hands` to check the connection, `/hands select dev` to run the session's exec cells on that hand, and `/hands select` to switch back to local execution. For a hand on another machine, use a `wss://` endpoint through a TLS proxy. To pair a browser tab, start with `nanocode --tab` and open the printed link.

## Bindings and ecosystem

```toml
[dependencies]
nanocode = { git = "https://github.com/nanocodexyz/nanocode" }
```

| Component | Repository |
| --- | --- |
| TypeScript / WebAssembly | [nanocode-ts](https://github.com/nanocodexyz/nanocode-ts) |
| Swift, for macOS and iOS | [nanocode-swift](https://github.com/nanocodexyz/nanocode-swift) |
| C, for a game engine or any other host | [libnanocode](https://github.com/nanocodexyz/libnanocode) |
| Cloudflare Workers + Durable Objects deployment | [durable-cloudflare](https://github.com/nanocodexyz/durable-cloudflare) |
| Vercel Workflow deployment | [durable-vercel](https://github.com/nanocodexyz/durable-vercel) |
| Multi-tenant cloud deployment | [nanocloud](https://github.com/nanocodexyz/nanocloud) |
| Evaluation runner (Terminal Bench 4.1) | [nanoeval](https://github.com/nanocodexyz/nanoeval) |
| Autonomous harness optimization | [nanoevolve](https://github.com/nanocodexyz/nanoevolve) |

[The crate layout](crates/README.md) describes the workspace; git history records what each change established.

## What's next

- **Cloud deployment:** [`durable-cloudflare`](https://github.com/nanocodexyz/durable-cloudflare), [`durable-vercel`](https://github.com/nanocodexyz/durable-vercel), and [`nanocloud`](https://github.com/nanocodexyz/nanocloud) are live today; we are hardening multi-tenant deployment and Hands orchestration across them.
- **Self-improving harnesses:** [`nanoevolve`](https://github.com/nanocodexyz/nanoevolve) runs autonomous evolutionary optimization over harnesses, prompts, and tools, evaluating thousands of variants in parallel on Nanocode's durable runtime.
- **Rebuilding the stack for agent swarms:** Scaling hundreds of parallel agents turns compilers, version control, and compute orchestration into database problems. We are working on:
  - [`nanorust`](https://github.com/nanocodexyz/nanorust): hosted Rust compiler with no LLVM and a shared content-addressed build cache.
  - [`nanoversion`](https://github.com/nanocodexyz/nanoversion): server-native version control over object storage, like Anthropic's Scion and OpenAI's Pando.
  - **A Kubernetes replacement for agent fleets:** deterministic scheduling over a signed S3 log and WireGuard mesh, built for 1M+ instant pods.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
