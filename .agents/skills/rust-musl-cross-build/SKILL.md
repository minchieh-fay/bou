---
name: rust-musl-cross-build
description: Build this Rust project as a Linux x86_64 musl binary from macOS or another host, especially for deployment in a minimal Linux container.
---

# Rust musl cross build

Use this skill when producing a Linux x86_64 binary that must not depend on the target host's glibc or other system shared libraries.

Run commands from the project root and preserve the lockfile:

```sh
rustup target add x86_64-unknown-linux-musl
cargo zigbuild --locked --release --target x86_64-unknown-linux-musl
```

`cargo-zigbuild` and Zig must be installed and available on `PATH`. If `cargo zigbuild` is missing, install the Cargo subcommand with `cargo install cargo-zigbuild`; install Zig using the host's normal package manager. Confirm availability with `command -v cargo-zigbuild` and `zig version` before building.

Do not assume `cargo build --target x86_64-unknown-linux-musl` works just because Rust has the target installed. Dependencies such as `ring` compile native C code and need a musl cross C toolchain; without one, Cargo fails with a missing `x86_64-linux-musl-gcc`. For this project, `cargo zigbuild` successfully supplied the cross toolchain and produced a static binary.

The output is `target/x86_64-unknown-linux-musl/release/bou`. Check it before deployment:

```sh
file target/x86_64-unknown-linux-musl/release/bou
```

The output should be an x86-64 ELF executable reported as statically linked. If `readelf` is available, `readelf -l` should show no `INTERP` program header. Rebuild after source changes and deploy only this target's artifact, not the host's `target/release/bou` binary.
