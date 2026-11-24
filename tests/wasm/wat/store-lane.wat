;; wasmi 2.0.2 decoded these stores 4 bytes off without `memory64` (docs/deps.md,
;; vendor/wasmi_ir). A lane stored from a local at an offset of 65536 or more, read back:
;; exit 0 if both bytes are right, 3 if not. Built with `wasm-tools parse` (store-lane.wasm).
(module
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (memory (export "memory") 2)
  (func (export "_start") (local $v v128)
    (local.set $v (v128.const i32x4 0x11223344 0x55667788 0x99aabbcc 0xddeeff00))
    (v128.store8_lane offset=65536 3 (i32.const 0) (local.get $v))
    (v128.store16_lane offset=65538 5 (i32.const 0) (local.get $v))
    (if (i32.and
          (i32.eq (i32.load8_u offset=65536 (i32.const 0)) (i32.const 0x11))
          (i32.eq (i32.load16_u offset=65538 (i32.const 0)) (i32.const 0x99aa)))
      (then (call $exit (i32.const 0))))
    (call $exit (i32.const 3))))
