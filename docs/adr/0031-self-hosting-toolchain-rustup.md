# ADR-0031: AbyssBSD builds itself with the pinned toolchain, installed by `rustup-init`

- Status: Accepted (the owner, 2026-11-30)
- Date: 2026-11-30

## Context

v1.0 requires AbyssBSD to build itself, and VISION said "using FreeBSD's `rust` package". On
2026-11-30 that package (15.1, quarterly) was 1.98.1, the tree pinned 1.99.0, and on amd64 and
arm64 it carried the standard library for its host and `wasm32` only: none of the four bare-metal
and UEFI targets the tree builds for. Building them from the package's library sources needs
`-Zbuild-std`, which [ADR-0003](0003-stable-rust-builtin-targets.md) rules out.

## Decision

On AbyssBSD, as on both build hosts today, **FreeBSD's `rustup-init` package installs the
toolchain `rust-toolchain.toml` pins**, with its targets. ADR-0003 stands.

## Consequences

- The self-hosted toolchain is exactly the one the project is built and tested with.
- It is downloaded from the Rust project, not from FreeBSD's packages. Rust's 1.99.0 manifest
  lists `rustc` and `cargo` for `x86_64-unknown-freebsd` and `aarch64-unknown-freebsd`. Neither
  has been run on AbyssBSD yet.
- VISION's criterion is reworded.
- FreeBSD's `rust` package is not what builds the tree. It should still work as an application.
