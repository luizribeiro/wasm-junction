(component
  (type $tools
    (instance
      (export "paused-call" (type (sub resource)))
      (type $owned-call (own 0))
      (type $resume (func (param "call" $owned-call) (result string)))
      (export "resume" (func (type $resume)))
    )
  )
  (import "example:hooks/tools@0.1.0" (instance $tools (type $tools)))
  (alias export $tools "paused-call" (type $paused-call))
  (alias export $tools "resume" (func $resume))

  (core module $memory
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      i32.const 0
    )
  )
  (core instance $memory-instance (instantiate $memory))
  (alias core export $memory-instance "memory" (core memory $memory-export))
  (alias core export $memory-instance "realloc" (core func $realloc))

  (core func $lowered-resume
    (canon lower (func $resume) (memory $memory-export) (realloc $realloc)))
  (core instance $tools-core
    (export "resume" (func $lowered-resume))
  )

  (core module $tricks
    (import "tools" "resume" (func $resume (param i32 i32)))
    (func (export "forge") (result i32)
      i32.const 1
    )
    (func (export "steal") (param i32)
      local.get 0
      i32.const 0
      call $resume
    )
    (func (export "keep") (param i32))
  )
  (core instance $tricks-instance
    (instantiate $tricks
      (with "tools" (instance $tools-core))
    )
  )

  (type $owned-call (own $paused-call))
  (type $borrowed-call (borrow $paused-call))
  (func $forge (result $owned-call)
    (canon lift (core func $tricks-instance "forge")))
  (func $steal (param "call" $borrowed-call)
    (canon lift (core func $tricks-instance "steal")))
  (func $keep (param "call" $borrowed-call)
    (canon lift (core func $tricks-instance "keep")))
  (instance $tricks-export
    (export "forge" (func $forge))
    (export "steal" (func $steal))
    (export "keep" (func $keep))
  )
  (export "example:hooks/tricks@0.1.0" (instance $tricks-export))
)
