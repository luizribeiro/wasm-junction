(component
  (type $tools
    (instance
      (export "paused-call" (type (sub resource)))
    )
  )
  (import "example:hooks/tools@0.1.0" (instance $tools (type $tools)))
  (alias export $tools "paused-call" (type $paused-call))

  (core module $hook
    (memory (export "memory") 1)
    (func $start unreachable)
    (start $start)
    (func (export "abandon") (param i32))
    (func (export "abandon-both") (param i32 i32))
    (func (export "review") (param i32) (result i32)
      unreachable
    )
  )
  (core instance $hook-instance (instantiate $hook))
  (alias core export $hook-instance "memory" (core memory $memory))

  (type $owned-call (own $paused-call))
  (type $borrowed-call (borrow $paused-call))
  (func $abandon (param "call" $owned-call)
    (canon lift (core func $hook-instance "abandon")))
  (func $abandon-both (param "first" $owned-call) (param "second" $owned-call)
    (canon lift (core func $hook-instance "abandon-both")))
  (func $review (param "call" $borrowed-call) (result string)
    (canon lift (core func $hook-instance "review") (memory $memory)))
  (instance $hooks-export
    (export "abandon" (func $abandon))
    (export "abandon-both" (func $abandon-both))
    (export "review" (func $review))
  )
  (export "example:hooks/hooks@0.1.0" (instance $hooks-export))
)
