# wasi-testsuite (vendored)

The official WASI test suite's prebuilt Preview 1 tests (Rust, C, AssemblyScript), from
<https://github.com/WebAssembly/wasi-testsuite>, branch `prod/testsuite-base`, commit
`de056c60895ff589996da758c91200cda41feebe`. Apache-2.0 (`LICENSE`).

Copied by `cargo xtask wasi-vendor <clone>`: the `.wasm` files lost their custom
sections (debug information and names), nothing else. Run on seOS by `cargo xtask
wasi-test` and by `cargo xtask test`; the tests that fail by design are listed, with
the reason, in `xtask/src/wasi.rs` (`EXCEPTIONS`) and `docs/user-guide/wasm.md`.
