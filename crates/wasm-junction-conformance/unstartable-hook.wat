(component
  (type $tools
    (instance
      (export "paused-call" (type (sub resource)))
    )
  )
  (import "example:hooks/tools@0.1.0" (instance $tools (type $tools)))
  (alias export $tools "paused-call" (type $paused-call))

  (core module $hook
    (func $start unreachable)
    (start $start)
    (func (export "abandon") (param i32))
  )
  (core instance $hook-instance (instantiate $hook))

  (type $owned-call (own $paused-call))
  (func $abandon (param "call" $owned-call)
    (canon lift (core func $hook-instance "abandon")))
  (instance $hooks-export
    (export "abandon" (func $abandon))
  )
  (export "example:hooks/hooks@0.1.0" (instance $hooks-export))
)
