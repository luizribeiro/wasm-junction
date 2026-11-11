//! Trace and origin policy local to this example.

use wasm_junction::{Call, CallError, Caller, Middleware, Next, Val, Vals};

/// Prints application calls and the outgoing request boundary.
pub struct Trace;

impl Middleware for Trace {
    async fn call(&self, call: Call, next: Next) -> Result<Vals, CallError> {
        if matches!(call.caller(), Caller::Host)
            || (call.interface() == "wasi:http/client@0.3.0" && call.function() == "send")
        {
            println!("call {call}()");
        }
        next.run(call).await
    }
}

/// Allows one origin and refuses all others.
pub struct OriginPolicy {
    allowed: String,
}

impl OriginPolicy {
    /// Creates a policy for one exact HTTP authority.
    pub fn new(allowed: String) -> Self {
        Self { allowed }
    }
}

impl Middleware for OriginPolicy {
    async fn call(&self, call: Call, next: Next) -> Result<Vals, CallError> {
        if call.interface() != "wasi:http/client@0.3.0" || call.function() != "send" {
            return next.run(call).await;
        }
        let [method, _scheme, authority, path, _headers] = call.args().appended() else {
            return Err(CallError::trap("send policy context had the wrong shape"));
        };
        let method = variant_name(method, "method")?;
        let authority = optional_string(authority, "authority")?;
        let path = optional_string(path, "path")?;
        let origin = if authority == self.allowed {
            "local"
        } else {
            authority.as_str()
        };
        if authority != self.allowed {
            println!("policy deny {method} http://{origin}{path}");
            return Err(CallError::refused("origin is not allowed"));
        }
        println!("policy allow {method} http://{origin}{path}");
        next.run(call).await
    }
}

fn variant_name(value: &Val, expected: &str) -> Result<String, CallError> {
    let Val::Variant { case, value: None } = value else {
        return Err(CallError::trap(format!("expected {expected}")));
    };
    Ok(case.to_ascii_uppercase())
}

fn optional_string(value: &Val, expected: &str) -> Result<String, CallError> {
    let Val::Option(Some(value)) = value else {
        return Err(CallError::trap(format!("expected {expected}")));
    };
    let Val::String(value) = value.as_ref() else {
        return Err(CallError::trap(format!("expected {expected}")));
    };
    Ok(value.clone())
}
