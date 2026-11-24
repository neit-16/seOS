;; wasmi 2.0.2 bug: v128.store8_lane/store16_lane with an offset
;; of 65536 or more and the value in a local. Valid and in bounds: must write 0x11 at 65536.
(module
  (memory (export "memory") 2)
  (func (export "_start") (local v128)
    (local.set 0 (v128.const i32x4 0x11223344 0x55667788 0x99aabbcc 0xddeeff00))
    i32.const 0
    local.get 0
    v128.store8_lane offset=65536 3))
