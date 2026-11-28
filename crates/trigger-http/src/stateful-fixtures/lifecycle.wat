(component
  (import "pause" (func $pause))
  (core func $pause (canon lower (func $pause)))
  (core func $return (canon task.return))
  (core module $guest
    (import "host" "return" (func $return))
    (import "host" "pause" (func $pause))
    (memory (export "memory") 1)
    (global $snapshots (mut i32) (i32.const 0))
    (func (export "initialize") (param i32 i32) (result i32)
      call $pause
      call $return
      i32.const 0)
    (func (export "snapshot") (result i32)
      global.get $snapshots
      i32.const 1
      i32.add
      global.set $snapshots
      call $pause
      call $return
      i32.const 0)
    (func (export "get") (result i32) global.get $snapshots)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
    (func (export "callback") (param i32 i32 i32) (result i32) unreachable)
  )
  (core instance $host (export "return" (func $return)) (export "pause" (func $pause)))
  (core instance $guest (instantiate $guest (with "host" (instance $host))))
  (func $initialize async (param "id" string)
    (canon lift (core func $guest "initialize") (memory (core memory $guest "memory"))
      (realloc (core func $guest "realloc")) async (callback (core func $guest "callback"))))
  (func $snapshot async
    (canon lift (core func $guest "snapshot") async (callback (core func $guest "callback"))))
  (func (export "get") (result u32) (canon lift (core func $guest "get")))
  (instance $lifecycle
    (export "initialize" (func $initialize))
    (export "snapshot" (func $snapshot)))
  (export "spin:stateful-component/lifecycle@0.2.0" (instance $lifecycle))
)
