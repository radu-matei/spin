(component
  (import "log" (func $log (param "request" u32) (param "stage" u32)))
  (import "pause" (func $pause))
  (core func $log (canon lower (func $log)))
  (core func $pause (canon lower (func $pause)))
  (core func $return (canon task.return))
  (core module $guest
    (import "host" "log" (func $log (param i32 i32)))
    (import "host" "pause" (func $pause))
    (import "host" "return" (func $return))
    (func (export "run") (param $id i32)
      local.get $id i32.const 0 call $log
      call $pause
      local.get $id i32.const 1 call $log
      call $return
      ;; The result is available before this tail work is finished.
      call $pause
      local.get $id i32.const 2 call $log)
  )
  (core instance $host
    (export "log" (func $log))
    (export "pause" (func $pause))
    (export "return" (func $return)))
  (core instance $guest (instantiate $guest (with "host" (instance $host))))
  (func (export "run") async (param "id" u32)
    (canon lift (core func $guest "run") async))
)
