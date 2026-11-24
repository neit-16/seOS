(module
  (memory 1)
  (memory $m1 (export "memory") 1)
  (func (export "_start") (local v128)
    (local.set 0 (v128.const i32x4 0x11223344 0x55667788 0x99aabbcc 0xddeeff00))
    i32.const 0
    local.get 0
    v128.store8_lane $m1 offset=4 3))
