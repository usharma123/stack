# Development and validation

Install Rust and Node.js 22.14 or newer. CI uses Rust 1.93.1. Some service tests need real PostgreSQL and Valkey builds, and skip, saying why, without them; the Docker suite needs Docker.

```sh
cargo build --locked --release
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
node --test tests/*.test.mjs
```

## Examples and service tests

```sh
cargo test                       # unit + integration tests (real git repos in temp dirs)
cargo run -- -C examples/app inspect
tests/e2e/run.sh                 # Docker: Stack's store and supervisor + OCI registry, all scenarios
tests/e2e/native.sh target/release/stack   # same scenarios on this macOS/Linux host
python3 eval/harness/pilot.py --stack target/release/stack   # scripted concurrency pilot
```

The end-to-end scenarios use [loopback_http.py](../../tests/e2e/loopback_http.py) for Python
HTTP services. This skips a reverse DNS lookup that can exhaust the readiness timeout on Intel macOS.
Run `node --test --test-name-pattern="loopback HTTP" tests/harness.test.mjs` to check the
generated services offline with reverse lookups disabled.

The competitor evaluation (Flox, devbox, devenv and other tool managers) that shaped this design was
made with Stack 0.1.x. It was removed from `main` after 0.3.1: [read it at the v0.3.1 tag](https://github.com/usharma123/stack/blob/v0.3.1/eval/archive/REPORT.md).

## Architecture and releases

Read the [design](../DESIGN.md) for the composition and session model, and the [release guide](../RELEASING.md) for packaging and publishing.

[All docs](../README.md)
