(component
  (type $session (resource (rep i32)))
  (instance $sessions
    (export "session" (type $session))
  )
  (export "example:owned/sessions@1.0.0" (instance $sessions))
)
