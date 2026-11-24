# Draft: pull request for the fix

Open it only after the private report (`advisory.md`): either in the private fork GitHub creates for the advisory, or publicly once the maintainers agree. Post it yourself, and commit `fix.patch` yourself with your own signature: Wasmi's AGENTS.md asks for human-owned commits with no AI co-author lines.

```sh
git clone https://github.com/wasmi-labs/wasmi && cd wasmi
git switch -c fix-store-lane-offset
git apply /path/to/fix.patch
git commit -S -am "Fix decoding of store-lane offsets without memory64"
```

---

**Title:** Fix decoding of `v128.store{8,16}_lane` offsets without `memory64`

Without the `memory64` feature, `Offset` is a `u32`, and the encoder writes the `offset` of `V128StoreLane{8,16}_{Rs,Ss}` as an `Offset`. `decode::StoreLaneOp` declared it as `u64` and read 8 bytes, so the remaining fields and the next instruction were read 4 bytes off.

The result is the `unreachable_unchecked!` in `Ip::decode`: a panic in debug builds, undefined behaviour in release builds. Affected are valid modules using `v128.store8_lane`/`store16_lane` with the vector in a slot, and an offset of 65,536 or more, or a memory other than 0.

This PR uses `Offset`, as `StoreOp` does. The executor already converts it with `GetValue<u64> for Offset`, so no handler changes.

**Test:** `decode::op::tests::store_lane_with_offset_round_trips` encodes `V128StoreLane8_Ss` and `V128StoreLane16_Ss` with offset 65,536 and decodes them back. Without the fix it fails under `cargo test -p wasmi_ir --features simd` (`OutOfBytes`). It is a Rust test because `wasmi_wast` always enables `memory64`, which hides the bug.

**Checked:**
- `cargo test --workspace` and `cargo test --workspace --all-features` (stable): pass.
- `cargo test -p wasmi -p wasmi_ir --no-default-features --features wasmi/std,wasmi/simd,wasmi/wat,wasmi/validate,wasmi_ir/simd`: pass.
- `cargo +nightly fmt --check` and `cargo +nightly clippy --workspace --all-targets --all-features -- -D warnings`: pass.
- `wasmi` with `simd` and without `memory64`, debug and release, also with `unstable`:
  - the minimal module stores `0x11` at 65,536 (was a panic, or a wrong `MemoryOutOfBounds` trap);
  - the multi-memory case stores correctly;
  - four fuzzer modules trap `MemoryOutOfBounds` as Wasmtime does (were a panic, or SIGSEGV);
  - `v128.store{8,16,32,64}_lane` at offsets 0, 65,535, 65,536, 2^31 and 2^32-1 now behave the same.

**Possible follow-up (separate PR):** a CI test job for `simd` without `memory64`, a configuration that is currently built but never tested.

**LLM use:** an AI coding agent (Claude) wrote the test and this description, and ran the checks above. I reviewed the change.
