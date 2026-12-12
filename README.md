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

## Port differences and verification

Rust compiler and Cargo were unavailable in the authoring environment. Build and tests are unverified. JSON field layout differs from Go. `cargo test` replaces `--self-test`; watch uses default OS signal termination. No HTTP exporter, sysfs topology, or anomaly detector. Terminal appearance has not been tested. Source is shorter than the requested 1000 lines; no artificial padding was added.
