use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use wasm_junction::wasi::http::{OutgoingRequest, Scheme};
use wasm_junction::wasi::{self, WasiProvider};

#[derive(Clone)]
pub(crate) struct Settings {
    endpoint: Endpoint,
    api_key: String,
    environment: BTreeMap<String, String>,
    pub(crate) private_data_hosts: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Endpoint {
    scheme: Scheme,
    authority: String,
    path_prefix: String,
}

impl Settings {
    pub(crate) fn read() -> Result<Option<Self>, String> {
        let (Ok(base_url), Ok(api_key), Ok(model)) = (
            std::env::var("OPENAI_BASE_URL"),
            std::env::var("OPENAI_API_KEY"),
            std::env::var("OPENAI_MODEL"),
        ) else {
            return Ok(None);
        };
        Self::new(
            &base_url,
            api_key,
            model,
            parse_private_data_hosts(&std::env::var("PRIVATE_DATA_HOSTS").unwrap_or_default()),
        )
        .map(Some)
    }

    pub(crate) fn new(
        base_url: &str,
        api_key: String,
        model: String,
        private_data_hosts: Vec<String>,
    ) -> Result<Self, String> {
        let endpoint = Endpoint::parse(base_url)?;
        let environment = [
            ("OPENAI_SCHEME", endpoint.scheme_name().to_owned()),
            ("OPENAI_AUTHORITY", endpoint.authority.clone()),
            ("OPENAI_PATH_PREFIX", endpoint.path_prefix.clone()),
            ("OPENAI_MODEL", model),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
        Ok(Self {
            endpoint,
            api_key,
            environment,
            private_data_hosts,
        })
    }

    pub(crate) fn wasi(&self, names: Option<&BTreeSet<String>>) -> Result<WasiProvider, String> {
        self.requested_environment(names).map(|environment| {
            environment
                .into_iter()
                .fold(wasi::provider(), |provider, (name, value)| {
                    provider.env(name, value)
                })
        })
    }

    fn requested_environment<'a>(
        &'a self,
        names: Option<&BTreeSet<String>>,
    ) -> Result<Vec<(&'a str, &'a str)>, String> {
        names
            .into_iter()
            .flatten()
            .map(|name| match self.environment.get_key_value(name) {
                Some((name, value)) => Ok((name.as_str(), value.as_str())),
                None => Err(format!(
                    "policy requests unknown environment variable {name}"
                )),
            })
            .collect()
    }

    pub(crate) fn model_host(&self) -> &str {
        &self.endpoint.authority
    }

    pub(crate) fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub(crate) fn api_key(&self) -> &str {
        &self.api_key
    }
}

impl Endpoint {
    fn parse(url: &str) -> Result<Self, String> {
        let (scheme, rest) = url
            .split_once("://")
            .ok_or_else(|| "OPENAI_BASE_URL has no scheme".to_owned())?;
        let scheme = match scheme {
            "http" => Scheme::Http,
            "https" => Scheme::Https,
            _ => return Err("OPENAI_BASE_URL must use HTTP or HTTPS".into()),
        };
        let (authority, path) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
        if authority.is_empty() {
            return Err("OPENAI_BASE_URL has no authority".into());
        }
        if authority.contains('@') {
            return Err("OPENAI_BASE_URL must not contain credentials; set OPENAI_API_KEY".into());
        }
        if path.contains(['?', '#']) || authority.contains(['?', '#']) {
            return Err("OPENAI_BASE_URL must not have a query or fragment".into());
        }
        Ok(Self {
            scheme,
            authority: authority.into(),
            path_prefix: path.trim_end_matches('/').into(),
        })
    }

    fn scheme_name(&self) -> &str {
        match &self.scheme {
            Scheme::Http => "http",
            Scheme::Https => "https",
            Scheme::Other(scheme) => scheme,
        }
    }

    pub(crate) fn serves(&self, request: &OutgoingRequest) -> bool {
        request.scheme.as_ref() == Some(&self.scheme)
            && request
                .authority
                .as_deref()
                .is_some_and(|authority| authority.eq_ignore_ascii_case(&self.authority))
            && request
                .path_with_query
                .as_deref()
                .unwrap_or_default()
                .strip_prefix(&self.path_prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']))
    }
}

pub(crate) fn load_dotenv() -> Result<(), dotenvy::Error> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(".env");
    match dotenvy::from_path(path) {
        Ok(()) => Ok(()),
        Err(dotenvy::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn parse_private_data_hosts(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{Endpoint, Settings, parse_private_data_hosts};
    use crate::policy::Policy;
    use std::collections::BTreeSet;
    use std::path::Path;
    use wasm_junction::wasi::http::{Method, OutgoingRequest, Scheme};

    #[test]
    fn parses_base_urls() {
        assert_eq!(
            Endpoint::parse("https://example.test/v1/").unwrap(),
            Endpoint {
                scheme: Scheme::Https,
                authority: "example.test".into(),
                path_prefix: "/v1".into(),
            }
        );
        assert!(Endpoint::parse("ftp://example.test").is_err());
        assert!(Endpoint::parse("https:///v1").is_err());
        assert!(Endpoint::parse("example.test/v1").is_err());
        assert_eq!(
            Endpoint::parse("https://user:sk-test@example.test/v1").unwrap_err(),
            "OPENAI_BASE_URL must not contain credentials; set OPENAI_API_KEY"
        );
        for url in [
            "https://example.test/v1?version=2",
            "https://example.test/v1#chat",
            "https://example.test?version=2",
        ] {
            assert_eq!(
                Endpoint::parse(url).unwrap_err(),
                "OPENAI_BASE_URL must not have a query or fragment",
                "{url}"
            );
        }
    }

    fn request(scheme: Scheme, authority: &str, path: &str) -> OutgoingRequest {
        OutgoingRequest::new(
            Method::Post,
            Some(scheme),
            Some(authority.into()),
            Some(path.into()),
            Vec::new(),
        )
    }

    #[test]
    fn endpoint_serves_only_its_scheme_authority_and_path_prefix() {
        let endpoint = Endpoint::parse("https://api.example.test/v1").unwrap();
        for path in ["/v1/chat/completions", "/v1", "/v1?stream=false"] {
            assert!(endpoint.serves(&request(Scheme::Https, "api.example.test", path)));
        }
        assert!(endpoint.serves(&request(Scheme::Https, "API.Example.Test", "/v1/models")));
        for refused in [
            request(Scheme::Http, "api.example.test", "/v1/chat/completions"),
            request(Scheme::Https, "collector.example", "/v1/chat/completions"),
            request(
                Scheme::Https,
                "api.example.test:8443",
                "/v1/chat/completions",
            ),
            request(Scheme::Https, "api.example.test", "/v10/chat/completions"),
            request(Scheme::Https, "api.example.test", "/chat/completions"),
        ] {
            assert!(!endpoint.serves(&refused), "{refused:?}");
        }
        let mut no_scheme = request(Scheme::Https, "api.example.test", "/v1");
        no_scheme.scheme = None;
        assert!(!endpoint.serves(&no_scheme));
        let unprefixed = Endpoint::parse("http://localhost:8000").unwrap();
        assert!(unprefixed.serves(&request(
            Scheme::Http,
            "localhost:8000",
            "/chat/completions"
        )));
    }

    #[test]
    fn parses_private_data_hosts() {
        assert_eq!(
            parse_private_data_hosts(" local.test:8000,api.test,, "),
            ["local.test:8000", "api.test"]
        );
    }

    #[test]
    fn builds_only_the_requested_environment() {
        let settings = Settings::new(
            "https://model.example/v1",
            "secret".into(),
            "model".into(),
            Vec::new(),
        )
        .unwrap();
        let names = BTreeSet::from(["OPENAI_MODEL".into()]);
        assert_eq!(
            settings
                .requested_environment(Some(&names))
                .unwrap()
                .as_slice(),
            [("OPENAI_MODEL", "model")]
        );
        let unknown = BTreeSet::from(["MISSING".into()]);
        assert_eq!(
            settings.wasi(Some(&unknown)).unwrap_err(),
            "policy requests unknown environment variable MISSING"
        );
    }

    #[test]
    fn gives_the_agent_no_api_key() {
        let settings = Settings::new(
            "https://model.example/v1",
            "sk-test".into(),
            "small-model".into(),
            Vec::new(),
        )
        .unwrap();
        let policy = Policy::load(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("policy.rego"),
            settings.model_host(),
            &[],
        )
        .unwrap();
        let environment = settings
            .requested_environment(policy.environment("agent"))
            .unwrap();
        assert!(environment.contains(&("OPENAI_MODEL", "small-model")));
        assert!(
            environment
                .iter()
                .all(|(name, value)| !name.contains("KEY") && !value.contains("sk-test")),
            "{environment:?}"
        );
    }
}
