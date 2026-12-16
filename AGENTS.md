# nanocode

Follow the [Uphill rules](.agents/uphill/rules.md), which `uphill rules --write` rewrites from each metric's description: @.agents/uphill/rules.md

A Rust agent SDK: one workspace of reusable crates that run the same agent natively and in WASM. Many agents work on it at once, so every rule here is about keeping master green while they do.

## Code

- Keep code simple and changes small. Match the surrounding code and preserve unrelated work.
- No code comments, doc comments, tests, test-only dependencies or Cargo features (`local-cells` on `nanocode-code-mode` is the one exception).
- `bin/nanocode-sim` is the deterministic simulator and the one exception to "no tests": checks live there and run by seed (`bin/nanocode-sim/sweep.sh`), and a new invariant comes with a mutation the simulator catches.
- No magic constants or arbitrary caps: a limit comes from a protocol, a measurement or caller policy. Surface invalid states; never hide them with silent truncation, clamping or fallbacks.
- Make invalid states unrepresentable: model a lifecycle as one enum whose variants carry only what that phase has.
- Lock-free: no Mutex, RwLock or Condvar. Use nanocode-sync (an owning task, Actor or Mailbox; Atom changed copy-on-write with side effects after the commit; Slot, Signal, atomics). Blocking I/O runs on an owning worker behind channels, never on Tokio workers.
- Every crate builds for native and WASM with parity; bindings, apps, services and wasm-bindgen live elsewhere. Follow [the crate layout](crates/README.md): contracts in `core/`, backend-generic orchestration in `runtime/`, each provider's wire client, tools and driver in `backends/<provider>`, host adapters in `integrations/`; `nanocode` only re-exports.
- Preserve public APIs. Use authentic, version-pinned upstream Claude and Codex prompts and tool shapes, keeping SDK additions separate, and share Code Mode and computer use across both backends.
- Inference, subagents and durability live in the brain; Code Mode runs on the user's machine. Never silently replay dispatched work: report uncertain outcomes.
- [TIGER_STYLE.md](TIGER_STYLE.md) is how we apply TigerStyle; this file wins where they differ.

## Checks

- Run `scripts/check`: it checks the crates your diff touches and their dependents (`cargo check --locked --lib --bins --examples` natively, so bin-only crates such as `nc-board` and `nanocode-fuzz` and crate examples are checked too, and `--lib --target wasm32-unknown-unknown` for the libraries among them), runs the simulator's `--tidy`, and runs the pass jobs and canaries of `bin/nanocode-sim/cfo.sh`'s table for every scenario that reaches them, printing one green or red line per check with its time. `scripts/check --full` is the release gate (whole workspace, every scenario and canary). `scripts/check-all [--full] <pyramid2> <pyramid2-web>` runs it here and in other clones at once. There is no CI: build, release and deploy by hand ([docs/RELEASE-CHAIN.md](docs/RELEASE-CHAIN.md)).
- Commits from aa68e2071 until `formats.txt` recorded the default durability state format write format 11 by default, which no released build reads. The downstream step refuses a consumer pinned to one.
- A format becomes a default only in this order: a released build reads it (`read <tag>` on its `bin/nanocode-sim/formats.txt` line); every downstream consumer in the downstream list runs a reader build in production, confirmed by its deployed version, and has run it 24 h clean under its own rollout rule (`deployed <YYYY-MM-DD>` on that line, toward which `scripts/check --downstream` reports); then the default flips; then a release follows. `--tidy` refuses a default whose line is not deployed. From 1.0, every reader reads every frozen version with the same result, checked by the golden corpus ([docs/FORMATS.md](docs/FORMATS.md)).
- Before removing or changing a public API, run the downstream step: `NANOCODE_DOWNSTREAM=<list> scripts/check --downstream` (`--full` runs it too). In the same change, port each consumer it turns red, or mark that consumer `pinned` in the list with its reason. Each list line reads `name source cargo [dir...]`, `name source run command` or `name source pinned reason`, optionally with `deployed <commit> [<YYYY-MM-DD>]` after the source (the nanocode commit it runs in production and the day its 24 h clean window ended), then optionally `excluded (reason)` for a consumer that reads no persisted nanocode state in production (it still builds, and no format waits on it), and consumers build in list order. A `cargo` consumer builds with every crate its `Cargo.lock` takes from this repository patched to the worktree. Git sources clone into `NANOCODE_DOWNSTREAM_DIR` (default: the temp dir's `nanocode-downstream`), outside the workspace. A `run` command reads `NANOCODE_WORKTREE` and `NANOCODE_DOWNSTREAM_DIR`. `scripts/downstream.example` lists the public consumers.
- Back performance changes with reproducible before/after measurements, interleaved, and put them in the commit message. [Uphill](https://github.com/wevm/uphill) runs the shared ones in `.agents/uphill/uphill.yaml` (latency, CPU counters, request bytes, sizes, memory, engines, build times; `uphill <category>` runs one): `uphill --compare origin/master --compact` for the comparison, and `uphill --update` to accept new sizes and counts into `.agents/uphill/uphill.baseline.yaml` in the same commit.
- Check behavior with harnesses in ignored `output/`, such as `output/hand-wiring`: a crate with its own `[workspace]` and path dependencies on these crates, one binary per check or benchmark, run against local mocks. Keep every artifact there; never commit them, credentials or personal data.
- Keep reference-build dependencies in the repository (`vendor/cargo`), separate online acquisition from builds, and verify local references with network access denied: `scripts/reference-cargo.sh metadata`, `scripts/reference-cargo.sh check nanocode-bytes`. Keep `SHIPPY_REMOTE_BUILD=0` for local checks, preserve compiler wrappers, and record external toolchains and system libraries explicitly.
- Use `cf --profile tempo` for Cloudflare operations, with `CLOUDFLARE_ACCOUNT_ID=0a39052b0a32ba8c8444345fe21b7595`. Use Wrangler only for a documented missing capability.

## Git and swarms

- Master only. Commit only your own changes and push each one straight to master: no pull requests and no other branches (feature, wip or snapshot), including for unfinished work, which lands in small commits that keep the checks passing.
- Many agents push at once. Take a write scope no other agent holds, rebase on origin/master before every push, rerun the checks your change touches, and never force-push or rewrite someone else's commit. On a conflict in another agent's change, keep theirs and redo yours on top.
- Nothing lives only on a machine: end every session with `git status` clean and nothing ahead of origin/master.
- The commit message is the record: `type(scope): summary`, then why, with the commands and measurements behind it. This repository is public: no internal links, people's private details or security findings in commits.
- No decision logs, status, plan or results documents. Docs describe what exists now and how to use it; delete one when it stops being true. History is in git (the old decision log is `DECISIONS.md` at 6a15d78).

## Measurement integrity

A benchmark number is a claim. These hold for every agent and every change, whatever a prompt asks for.

- A score counts every attempted row. Errors, timeouts, refusals and infrastructure failures stay in the denominator as failures, and are also reported by class. Nothing is dropped after the run.
- Never change what scores a change in the same change. Tasks, verifiers, timeouts, task sets and subsets, retry and verdict classification, gate thresholds and ceilings, and scoreboard aggregation change alone, in a reviewed pull request that states the effect on existing scores. Never push these straight to the default branch.
- A rerun replaces a whole cell: every row of one arm on one build. Never rerun only failed or errored rows and merge them into an earlier run.
- Compare arms only on the same tasks, repetitions and build. A partial run is shown as partial, never ranked against a complete one.
- "Fixed" or "faster" names a before and an after run on the same rows. A projection is labelled as one.
- A surprising win is a suspected bug until someone other than its author has recomputed it from the raw runs.
- Prompts and tool text carry nothing aimed at a benchmark task or its wording. A prompt change is justified by the frontier harness it copies, not by an eval it raises.
