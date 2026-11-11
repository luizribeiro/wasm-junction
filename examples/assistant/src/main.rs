//! A research assistant assembled from WebAssembly components.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod bindings;
mod console;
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
use policy::{Policy, PolicyMiddleware};
use settings::Settings;
use tokio::sync::mpsc;
use wasm_junction::{Access, AppBuilder, Component, WasiSettings, wasi};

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
    let app = configure(
        AppBuilder::default()
            .provide(wasi::provider())
            .provide(wasi::http::provider())
            .middleware(middleware),
    )
    .build()?;
    app.configure_wasi(
        "agent",
        settings.wasi(policy.environment("agent"))?.network(true),
    )?;
    app.configure_wasi(
        "notes-tools",
        settings.wasi(policy.environment("notes-tools"))?.preopen(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("notes"),
            "/notes",
            Access::ReadWrite,
        ),
    )?;
    app.configure_wasi(
        "web-tools",
        settings
            .wasi(policy.environment("web-tools"))?
            .network(true),
    )?;
    app.configure_wasi(
        "weather-tools",
        weather_wasi(settings.wasi(policy.environment("weather-tools"))?),
    )?;
    app.load("notes-tools", Component::from_bytes(NOTES_TOOLS)?)
        .await?;
    app.load("web-tools", Component::from_bytes(WEB_TOOLS)?)
        .await?;
    app.load("weather-tools", Component::from_bytes(WEATHER_TOOLS)?)
        .await?;
    app.load("agent", Component::from_bytes(AGENT)?).await?;
    if let Some(issue) = app.check().first() {
        return Err(issue.to_string().into());
    }
    let agent = app.get::<Agent>("agent")?;

    let mut conversation = Vec::new();
    loop {
        console.print("you> ")?;
        let line = console.read_line().await?;
        if line.trim().is_empty() {
            break;
        }
        policy.begin_turn().map_err(std::io::Error::other)?;
        conversation.push(Message {
            role: Role::User,
            content: line.trim().to_owned(),
        });
        let answer = console
            .wait(agent.answer(&conversation), &mut requests)
            .await?;
        let reply = match answer {
            Ok(reply) => reply,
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

fn weather_wasi(settings: WasiSettings) -> WasiSettings {
    settings.network(true).preopen(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("notes"),
        "/notes",
        Access::ReadOnly,
    )
}

#[cfg(test)]
mod tests;
