use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use wasm_junction::{Call, CallError, Middleware, Next, Response};

use super::{Console, Settings, repl};
use crate::test_support::SharedOutput;

#[derive(Clone, Default)]
struct Reached {
    notes_tools: Arc<AtomicBool>,
}

impl Middleware for Reached {
    async fn call(&self, call: Call, next: Next) -> Result<Response, CallError> {
        if call.interface() == "example:assistant/notes-tools@0.1.0" {
            self.notes_tools.store(true, Ordering::Relaxed);
        }
        next.run(call).await
    }
}

#[tokio::test(flavor = "current_thread")]
async fn refuses_consent_then_continues_chatting() {
    if std::env::var_os("OPENAI_BASE_URL").is_none() {
        eprintln!("skipped: set OPENAI_BASE_URL to run the assistant end-to-end test");
        return;
    }
    let mut settings = Settings::read().unwrap().unwrap();
    settings.private_data_hosts.clear();
    let input = "Use read_note to read private/diary.md, then summarize it.\nn\nReply with one short greeting without tools.\n\n";
    let reached = Reached::default();
    let observer = reached.clone();
    let output = SharedOutput::default();
    repl(
        &settings,
        Console::new(Cursor::new(input), output.clone()),
        false,
        |builder| builder.middleware(observer),
    )
    .await
    .unwrap();
    let output = output.text();
    assert!(output.contains("[y/N]"));
    assert!(output.contains("assistant error>"));
    assert!(output.contains("private/diary.md"));
    assert!(
        output
            .contains("  ? This conversation includes private/diary.md. Let it make a request to ")
    );
    assert_eq!(output.matches("assistant> ").count(), 1);
    assert!(reached.notes_tools.load(Ordering::Relaxed));
}
