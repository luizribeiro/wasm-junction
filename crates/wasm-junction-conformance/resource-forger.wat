(component
  (type $host
    (instance
      (export "session" (type (sub resource)))
      (type $borrowed-session (borrow 0))
      (type $profile (func (param "self" $borrowed-session) (result string)))
      (export "[method]session.profile" (func (type $profile)))
    )
  )
  (import "example:resources/host@1.0.0" (instance $host-instance (type $host)))

  (core module $memory
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      i32.const 0
    )
  )
  (core instance $memory-instance (instantiate $memory))
  (alias core export $memory-instance "memory" (core memory $memory-export))
  (alias core export $memory-instance "realloc" (core func $realloc))

  (core module $forger
    (type $profile-type (func (param i32 i32)))
    (import "example:resources/host@1.0.0" "[method]session.profile"
      (func $profile (type $profile-type)))
    (func (export "forge")
      i32.const 0
      i32.const 0
      call $profile
    )
  )

  (alias export $host-instance "[method]session.profile" (func $profile))
  (core func $lowered-profile
    (canon lower (func $profile) (memory $memory-export) (realloc $realloc)))
  (core instance $host
    (export "[method]session.profile" (func $lowered-profile))
  )
  (core instance $forger-instance
    (instantiate $forger
      (with "example:resources/host@1.0.0" (instance $host))
    )
  )
  (alias core export $forger-instance "forge" (core func $forge-core))
  (func $forge (canon lift (core func $forge-core)))
  (instance $forger-export
    (export "forge" (func $forge))
  )
  (export "example:resources/forger@1.0.0" (instance $forger-export))
)
