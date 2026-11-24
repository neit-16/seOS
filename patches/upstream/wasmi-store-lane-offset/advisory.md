# Draft: private vulnerability report to Wasmi

Channel: https://github.com/wasmi-labs/wasmi/security/advisories/new (SECURITY.md). Post it yourself, under your name: Wasmi's AGENTS.md says agents never open issues or reports. Edit and shorten as you see fit, and check the impact yourself before sending.

---

**Title:** Valid Wasm makes `v128.store8_lane`/`store16_lane` misdecode and hit `unreachable_unchecked` without the `memory64` feature

**Affected:** `wasmi`/`wasmi_ir` 2.0.0-beta.4 (the first version whose encoder writes `Offset`; beta.3 encoded and decoded `u64`) to 2.0.2, and `main` at 05d2de3, built with `simd` and **without** `memory64`. The default features include `memory64`, so default builds are not affected.

**Symptom.** Valid modules (they pass `wasm-tools validate`) that run `v128.store8_lane` or `v128.store16_lane` with the vector in a slot (a local or a parameter, not a constant) and either:
- an offset of 65,536 or more on memory 0, or
- any offset on another memory (multi-memory).

Results:
- **Debug builds:** `panicked at crates/wasmi/src/engine/executor/handler/state.rs:455`: "internal error: entered unreachable code: failed to decode `OpCode` or op-handler: encountered invalid bit pattern".
- **Release builds:** undefined behaviour (`unreachable_unchecked`). Observed on macOS aarch64:
  - an in-bounds store traps with `MemoryOutOfBounds` and leaves memory unchanged;
  - the multi-memory case exits without returning a result;
  - four fuzzer-generated modules end with SIGSEGV (exit 139).

**Cause.** Without `memory64`, `Offset` is 4 bytes (`OffsetRepr = u32`), and the encoder writes the `offset` field of `V128StoreLane{8,16}_{Rs,Ss}` as `Offset`. The decoder's `StoreLaneOp` declares `offset: u64` and reads 8 bytes, so every later field and the next instruction are read 4 bytes off:
https://github.com/wasmi-labs/wasmi/blob/05d2de3057c323a3f807ef23eb19e0c2ab58d2a8/crates/ir/src/decode/op.rs#L270-L276

`StoreOp` (L216-L221) and `StoreLaneOpMem0Offset16` declare the right types, which is why other stores and offsets under 65,536 on memory 0 work.

CI tests only default features and `--all-features`, both with `memory64`, so this configuration is built but never tested.

**Reproduction** (attached `store8-lane-offset-65536.wat`): a 2-page memory, `i32.const 0`, a local vector, `v128.store8_lane offset=65536 3`. Byte 65,536 must become `0x11`. `store8-lane-memory1.wat` is the multi-memory case. `runner.rs` runs them with `wasmi = { version = "2.0.2", default-features = false, features = ["validate", "libm", "simd"] }`.

**Fix.** `offset: Offset` in `StoreLaneOp`. The executor already turns `Offset` into `u64` (`GetValue<u64> for Offset`), as it does for `StoreOp`. I have a patch with a round-trip regression test in `wasmi_ir`, which fails without the fix (`OutOfBytes`). I can send it as a PR in the advisory's private fork.

**Found by:** differential fuzzing of Wasmi against Wasmtime (wasm-smith modules) in seOS, an open-source OS that runs Wasmi with `simd` and without `memory64`.

**LLM use:** an AI coding agent (Claude) found, minimised and analysed this, and drafted this report and the patch. I checked the results and the patch.
