//! Trace and origin policy local to this example.

use wasm_junction::{Call, CallError, Caller, Middleware, Next, Response, wasi};

/// Prints application calls and the outgoing request boundary.
pub struct Trace;

impl Middleware for Trace {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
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
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() != "wasi:http/client@0.3.0" || call.function() != "send" {
            return next.run(call).await;
        }
        let Some(request) = call.facts().get::<wasi::http::OutgoingRequest>() else {
            return Err(CallError::trap("send request fact is missing"));
        };
        let method = request.method.to_string();
        let authority = request
            .authority
            .clone()
            .ok_or_else(|| CallError::trap("request had no authority"))?;
        let path = request.path_with_query.clone().unwrap_or_default();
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
        let request = call
            .fact_mut::<wasi::http::OutgoingRequest>()
            .ok_or_else(|| CallError::trap("send request fact disappeared"))?;
        request
            .headers
            .push(("x-policy".to_owned(), b"allowed".to_vec()));
        next.run(call).await
    }
}
