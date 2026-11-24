# wasi-testsuite's Rust tests, as WASI 0.2 components (vendored source)

The source of the official WASI test suite's Rust tests (`tests/rust/wasm32-wasip1/src`) from
<https://github.com/WebAssembly/wasi-testsuite>, branch `prod/testsuite-base`, commit
`de056c60895ff589996da758c91200cda41feebe` (the commit `../wasi-testsuite` holds built).
Apache-2.0 (`LICENSE`). Unchanged; `Cargo.toml` and `Cargo.lock` are seOS's.

The suite has no Preview 2 tests of its own (its `main` holds `wasm32-wasip1` and
`wasm32-wasip3` only). `cargo xtask test` and `wasi-test` build these for `wasm32-wasip2`: each
is then a component whose Preview 1 calls go through Rust's adapter to `/bin/aot`'s Preview 2
(ADR-43), and they run with the expectations of `../wasi-testsuite/rust/*.json`. The pass rate
is recorded, not a gate.
