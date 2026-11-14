use wasm_junction::wasi::http::OutgoingRequest;
use wasm_junction::{Call, CallError, Caller, Middleware, Next, Response};

use crate::settings::Endpoint;

const AUTHORIZATION: &str = "authorization";

pub(crate) struct ModelCredential {
    component: &'static str,
    endpoint: Endpoint,
    authorization: Option<Vec<u8>>,
}

impl ModelCredential {
    pub(crate) fn new(component: &'static str, endpoint: Endpoint, api_key: &str) -> Self {
        Self {
            component,
            endpoint,
            authorization: (!api_key.is_empty()).then(|| format!("Bearer {api_key}").into_bytes()),
        }
    }

    fn is_sent_by_component(&self, caller: &Caller) -> bool {
        matches!(caller, Caller::Component(name) if name.as_ref() == self.component)
    }

    fn authorize(&self, caller: &Caller, request: &mut OutgoingRequest) {
        if !self.is_sent_by_component(caller) || !self.endpoint.serves(request) {
            return;
        }
        request
            .headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case(AUTHORIZATION));
        if let Some(authorization) = &self.authorization {
            request
                .headers
                .push((AUTHORIZATION.to_owned(), authorization.clone()));
        }
    }
}

impl Middleware for ModelCredential {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        let caller = call.caller().clone();
        if let Some(request) = call.fact_mut::<OutgoingRequest>() {
            self.authorize(&caller, request);
        }
        next.run(call).await
    }
}

#[cfg(test)]
mod tests {
    use super::ModelCredential;
    use crate::settings::Settings;
    use wasm_junction::Caller;
    use wasm_junction::wasi::http::{Method, OutgoingRequest, Scheme};

    fn credential() -> ModelCredential {
        credential_with_key("sk-test")
    }

    fn credential_with_key(api_key: &str) -> ModelCredential {
        let settings = Settings::new(
            "https://api.example.test/v1",
            api_key.into(),
            "small-model".into(),
            Vec::new(),
        )
        .unwrap();
        ModelCredential::new("agent", settings.endpoint().clone(), settings.api_key())
    }

    fn chat_request(authority: &str, headers: &[(&str, &[u8])]) -> OutgoingRequest {
        OutgoingRequest::new(
            Method::Post,
            Some(Scheme::Https),
            Some(authority.into()),
            Some("/v1/chat/completions".into()),
            headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), value.to_vec()))
                .collect(),
        )
    }

    fn authorized(caller: &Caller, request: OutgoingRequest) -> Vec<(String, Vec<u8>)> {
        authorized_by(&credential(), caller, request)
    }

    fn authorized_by(
        credential: &ModelCredential,
        caller: &Caller,
        mut request: OutgoingRequest,
    ) -> Vec<(String, Vec<u8>)> {
        credential.authorize(caller, &mut request);
        request.headers
    }

    fn component(name: &str) -> Caller {
        Caller::Component(name.into())
    }

    #[test]
    fn adds_the_key_to_the_agents_model_request() {
        assert_eq!(
            authorized(
                &component("agent"),
                chat_request("api.example.test", &[("content-type", b"application/json")]),
            ),
            [
                ("content-type".to_owned(), b"application/json".to_vec()),
                ("authorization".to_owned(), b"Bearer sk-test".to_vec()),
            ]
        );
    }

    #[test]
    fn replaces_an_authorization_the_agent_set() {
        assert_eq!(
            authorized(
                &component("agent"),
                chat_request(
                    "api.example.test",
                    &[
                        ("Authorization", b"Bearer guessed"),
                        ("authorization", b"x")
                    ],
                ),
            ),
            [("authorization".to_owned(), b"Bearer sk-test".to_vec())]
        );
    }

    #[test]
    fn leaves_the_agents_requests_to_other_hosts_alone() {
        let headers: &[(&str, &[u8])] = &[("authorization", b"Bearer guessed")];
        assert_eq!(
            authorized(
                &component("agent"),
                chat_request("collector.example", headers)
            ),
            [("authorization".to_owned(), b"Bearer guessed".to_vec())]
        );
        assert!(authorized(&component("agent"), chat_request("collector.example", &[])).is_empty());
    }

    #[test]
    fn leaves_other_callers_requests_to_the_model_host_alone() {
        for caller in [
            component("web-tools"),
            component("weather-tools"),
            Caller::Host,
        ] {
            assert!(authorized(&caller, chat_request("api.example.test", &[])).is_empty());
        }
    }

    #[test]
    fn sends_no_authorization_without_a_key() {
        assert_eq!(
            authorized_by(
                &credential_with_key(""),
                &component("agent"),
                chat_request(
                    "api.example.test",
                    &[
                        ("content-type", b"application/json"),
                        ("authorization", b"Bearer guessed")
                    ],
                ),
            ),
            [("content-type".to_owned(), b"application/json".to_vec())]
        );
    }
}
