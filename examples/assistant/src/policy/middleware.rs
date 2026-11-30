use std::future::Future;

use tokio::sync::{mpsc, oneshot};
use wasm_junction::{Call, CallError, CallErrorKind, Middleware, Next, Response};

use super::{Event, Policy, Verdict, Why};
use crate::console::{ConsentRequest, Console};

pub(crate) struct PolicyMiddleware {
    policy: Policy,
    console: Console,
    consent: Option<mpsc::UnboundedSender<ConsentRequest>>,
    model_host: String,
    verbose: bool,
}

impl PolicyMiddleware {
    pub(crate) fn new(policy: Policy, console: Console, model_host: String, verbose: bool) -> Self {
        Self {
            policy,
            console,
            consent: None,
            model_host,
            verbose,
        }
    }

    pub(crate) fn with_consent(mut self, consent: mpsc::UnboundedSender<ConsentRequest>) -> Self {
        self.consent = Some(consent);
        self
    }

    fn trace(&self, line: &str) -> Result<(), CallError> {
        self.console
            .line(line)
            .map_err(|error| CallError::trap(error.to_string()))
    }

    fn refuse<R>(&self, why: &Why, status: &str) -> Result<R, CallError> {
        self.trace(&format!(
            "  ✗ {} {status} — {}",
            why.effect,
            why.reasons.join("; ")
        ))?;
        Err(CallError::refused("denied by policy"))
    }

    fn routine(&self, event: &Event) -> bool {
        event.caller == "host"
            || event.caller == "agent" && event.arguments.get(3) == Some(&self.model_host)
            || event.interface == "wasi:cli/environment@0.3.0"
                && event.function == "get-environment"
            || event.caller == "notes-tools"
                && event.function == "[method]descriptor.read-directory"
            || event.caller == "notes-tools"
                && event
                    .arguments
                    .get(2)
                    .is_some_and(|path| self.policy.base.join("notes").join(path).is_dir())
    }

    pub(super) async fn enforce<F, T, R>(&self, call: Call, next: F) -> Result<R, CallError>
    where
        F: FnOnce(Call) -> T,
        T: Future<Output = Result<R, CallError>>,
    {
        let event = match Event::from_call(&call, &self.policy.base) {
            Ok(event) => event,
            Err(reason) => {
                return self.refuse(
                    &Why {
                        effect: "resolve path".into(),
                        reasons: vec![reason],
                    },
                    "denied",
                );
            }
        };
        match self.policy.decide(&event).map_err(CallError::trap)? {
            Verdict::Allow(effect) => {
                if !effect.is_empty() && (self.verbose || !self.routine(&event)) {
                    self.trace(&format!("  · {effect}   allowed"))?;
                }
                self.run(&event, call, next).await
            }
            Verdict::Deny(why) => self.refuse(&why, "denied"),
            Verdict::Ask(why, questions) => {
                let Some(consent) = &self.consent else {
                    return self.refuse(&why, "denied");
                };
                let (answer, reply) = oneshot::channel();
                consent
                    .send(ConsentRequest {
                        questions: questions.clone(),
                        answer,
                    })
                    .map_err(|_| CallError::trap("consent prompt is unavailable"))?;
                let allowed = reply
                    .await
                    .map_err(|_| CallError::trap("consent prompt closed"))?;
                if !allowed {
                    self.policy.reject(&questions).map_err(CallError::trap)?;
                    return self.refuse(&why, "denied");
                }
                match self
                    .policy
                    .approve(&event, &questions)
                    .map_err(CallError::trap)?
                {
                    Verdict::Allow(_) => self.run(&event, call, next).await,
                    Verdict::Ask(why, _) | Verdict::Deny(why) => self.refuse(&why, "denied"),
                }
            }
        }
    }

    async fn run<F, T, R>(&self, event: &Event, call: Call, next: F) -> Result<R, CallError>
    where
        F: FnOnce(Call) -> T,
        T: Future<Output = Result<R, CallError>>,
    {
        let result = next(call).await;
        if !matches!(&result, Err(error) if error.kind() == CallErrorKind::Refused) {
            self.policy.record(event).map_err(CallError::trap)?;
        }
        result
    }
}

impl Middleware for PolicyMiddleware {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        self.enforce(call, |call| next.run(call)).await
    }
}
