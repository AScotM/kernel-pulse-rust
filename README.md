# Kernel Pulse — Rust Edition

A standalone, read-only Linux telemetry observatory, ported from the Go 1.1 release. GPLv3 or later. No third-party crates. Rust 1.70+ target.

## Build

On Fedora or Rocky Linux, install `rust` and `cargo` if needed (`sudo dnf install rust cargo`).

```sh
cargo build --release
cargo test
cargo run --release -- --watch --interval 1s
cargo run --release -- --format json
cargo run --release -- --format prometheus
cargo run --release -- --doctor
```

The executable is `target/release/kernel-pulse-rust`. Use `--no-color` to disable ANSI colors and `--proc PATH` to select a fixture directory. JSON watch output is newline-delimited. Prometheus is a single text snapshot. CPU busy excludes idle and iowait. VM counters retain native kernel units. Missing counters are omitted; errors are reported. No root needed for core metrics.

