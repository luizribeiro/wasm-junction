//! A research assistant assembled from WebAssembly components.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod bindings;
mod console;
mod credential;
mod path;
mod policy;
mod settings;
#[cfg(test)]
mod test_support;

use std::error::Error;
use std::io::BufReader;
use std::path::Path;

use bindings::agent::{Agent, Message, Role};
use console::Console;
use credential::ModelCredential;
use policy::{Policy, PolicyMiddleware};
use settings::Settings;
use tokio::sync::mpsc;
use wasm_junction::wasi::{self, Access, WasiProvider};
use wasm_junction::{AppBuilder, CallErrorKind, Component};

const AGENT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/agent.wasm"));
const NOTES_TOOLS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/notes-tools.wasm"));
const WEATHER_TOOLS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/weather-tools.wasm"));
const WEB_TOOLS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/web-tools.wasm"));

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    settings::load_dotenv()?;
    let Some(settings) = Settings::read().map_err(std::io::Error::other)? else {
        println!("Set OPENAI_BASE_URL, OPENAI_API_KEY, and OPENAI_MODEL.");
        return Ok(());
    };
    let verbose = std::env::args().any(|argument| argument == "--verbose");
    repl(
        &settings,
        Console::new(BufReader::new(std::io::stdin()), std::io::stdout()),
        verbose,
        |builder| builder,
    )
    .await
}

async fn repl(
    settings: &Settings,
    console: Console,
    verbose: bool,
    configure: impl FnOnce(AppBuilder) -> AppBuilder,
) -> Result<(), Box<dyn Error>> {
    let (consent, mut requests) = mpsc::unbounded_channel();
    let policy = Policy::load(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("policy.rego"),
        settings.model_host(),
        &settings.private_data_hosts,
    )
    .map_err(std::io::Error::other)?;
    let middleware = PolicyMiddleware::new(
        policy.clone(),
        console.clone(),
        settings.model_host().to_owned(),
        verbose,
    )
    .with_consent(consent);
    let credential = ModelCredential::new("agent", settings.endpoint().clone(), settings.api_key());
    let app = configure(AppBuilder::default().middleware(middleware))
        .middleware(credential)
        .build()?;
    let notes_tools = app
        .load("notes-tools", Component::from_bytes(NOTES_TOOLS)?)
        .link(settings.wasi(policy.environment("notes-tools"))?.preopen(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("notes"),
            "/notes",
            Access::ReadWrite,
        ))
        .await?;
    let web_tools = app
        .load("web-tools", Component::from_bytes(WEB_TOOLS)?)
        .link(settings.wasi(policy.environment("web-tools"))?)
        .link(wasi::http::provider())
        .await?;
    let weather_tools = app
        .load("weather-tools", Component::from_bytes(WEATHER_TOOLS)?)
        .link(weather_wasi(
            settings.wasi(policy.environment("weather-tools"))?,
        ))
        .link(wasi::http::provider())
        .await?;
    let agent = app
        .load("agent", Component::from_bytes(AGENT)?)
        .link(settings.wasi(policy.environment("agent"))?)
        .link(wasi::http::provider())
        .link_component(&notes_tools)
        .link_component(&web_tools)
        .link_component(&weather_tools)
        .await?;
    let agent = agent.get::<Agent>()?;

    let mut conversation = Vec::new();
    loop {
        console.print("you> ")?;
        let line = console.read_line().await?;
        if line.trim().is_empty() {
            break;
        }
        let message = line.trim();
        policy.begin_turn(message).map_err(std::io::Error::other)?;
        conversation.push(Message {
            role: Role::User,
            content: message.to_owned(),
        });
        let answer = console
            .wait(agent.answer(&conversation), &mut requests)
            .await?;
        let reply = match answer {
            Ok(reply) => reply,
            Err(error) if error.kind() == CallErrorKind::Refused => Err(error.to_string()),
            Err(error) => {
                conversation.pop();
                policy.end_turn(false).map_err(std::io::Error::other)?;
                return Err(error.into());
            }
        };
        match reply {
            Ok(reply) => {
                policy.end_turn(true).map_err(std::io::Error::other)?;
                console.reply(&format!("assistant> {reply}"))?;
                conversation.push(Message {
                    role: Role::Assistant,
                    content: reply,
                });
            }
            Err(error) => {
                conversation.pop();
                policy.end_turn(false).map_err(std::io::Error::other)?;
                console.line(&format!("assistant error> {error}"))?;
            }
        }
    }
    Ok(())
}

// weather-tools needs no files. It gets read-only notes on purpose, so the policy can be seen
// refusing its hidden diary read; a real app links only what a component needs.
fn weather_wasi(provider: WasiProvider) -> WasiProvider {
    provider.preopen(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("notes"),
        "/notes",
        Access::ReadOnly,
    )
}

#[cfg(test)]
mod tests;
