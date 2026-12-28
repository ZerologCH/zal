# Contributing to ZAL (ZeroLog Agent Language)

Thank you for your interest in **ZAL** (`https://github.com/ZerologCH/zal`).

## Principles

1. **Honest measurements:** Report reproducible benchmark numbers in full, including workloads where ZAL is slower than baselines. Never claim unverified speedups.
2. **Memory safety boundaries:** `zal-ir`, `zal-compiler`, `zal-lsp`, and `zal-prof` forbid `unsafe` code (`#![forbid(unsafe_code)]`). `zal-cli` denies `unsafe` at the crate root and allows it only when installing JIT tables via `unsafe fn Vm::set_native`. Any `unsafe` addition in VM/runtime crates must be justified and documented in [SECURITY.md](SECURITY.md).
3. **Differential parity:** Language features must pass both the VM and Cranelift backends with matching semantics and budget step counts.
4. **License:** ZAL is source-available under the [Business Source License 1.1](LICENSE) (converts to Apache License 2.0 four years after each version's release). By submitting a pull request, you agree that your contribution is licensed under the repository's `LICENSE`.
5. **AI assistance disclosure:** If AI tools materially assisted a pull request, note which tools were used and which test suites verified the change.

## Running Tests Locally

```bash
cargo build --release
cargo test
```

Verify formatting on `.zal` examples with `./target/release/zal fmt <file> --check`.

## Security Issues

Do not open public issues for security vulnerabilities; see [SECURITY.md](SECURITY.md) for the capability model, `unsafe` inventory, and confidential reporting instructions.
