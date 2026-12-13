# Command Cheat Sheet

## Repository

```bash
git status --short
git diff --check
git rev-parse HEAD
```

## Rust

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p q-pack
cargo test -p q-router
cargo test -p q-engine-quickjs
cargo test -p q-http
cargo test -p q-bridge
cargo test -p q-schema-runtime
cargo test -p q-capabilities
cargo test -p velqu-runtime
```

## TypeScript

```bash
bun test
bun run typecheck
```

## Project gates

```bash
./scripts/verify
./scripts/validate-okf
./scripts/validate-production-plan
bun run benchmark:all
```

Run only the targeted command during implementation. Run full verification in verification/evidence/gate packets.

Run `bun run benchmark:all` from a clean checkout of the commit being measured, using the pinned toolchains and a quiet Linux host. The default warm stage alone uses 50 minutes of timed sampling; leave additional time for builds and the other stages. For reduced runs, use the individual harnesses in a disposable checkout so the captured reports and raw data stay separate. The native suite does not refresh the separate ramp or browser-WASM evidence.

New warm v5 results retain the successful-request count, total latency, and mean for each repetition. The generated report pools the totals and counts for its mean; its percentiles are medians of repetition percentiles, not percentiles of pooled requests. Timing ends when `fetch()` returns an HTTP 200 response; the timed loop does not read or compare response bodies. If a repetition has no successful responses, its latency statistics are null and the official evidence validator rejects the cell.
