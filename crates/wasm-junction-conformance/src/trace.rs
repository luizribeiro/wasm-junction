use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use wasm_junction::{
    Call, CallError, ChannelDirection, Event, Middleware, Next, ResourceOwnership, Response, Val,
};

use crate::{SessionId, TranslatorHop};

#[derive(Debug, Default)]
struct TraceState {
    entries: Vec<String>,
    streams: HashMap<u64, usize>,
}

/// Middleware that records calls, returns, traps, and invocation boundaries.
#[derive(Clone, Debug, Default)]
pub struct Trace(Arc<Mutex<TraceState>>, bool);

impl Trace {
    /// Creates a tracer that also records component lifecycle events.
    #[must_use]
    pub fn with_lifecycle() -> Self {
        Self(Arc::default(), true)
    }

    /// Returns a snapshot of the recorded entries.
    #[must_use]
    pub fn entries(&self) -> Vec<String> {
        self.lock().entries.clone()
    }

    /// Removes all recorded entries.
    pub fn clear(&self) {
        *self.lock() = TraceState::default();
    }

    fn record(&self, entry: String) {
        self.lock().entries.push(entry);
    }

    fn lock(&self) -> MutexGuard<'_, TraceState> {
        match self.0.lock() {
            Ok(entries) => entries,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl Middleware for Trace {
    async fn call(&self, mut call: Call, next: Next) -> Result<Response, CallError> {
        if matches!(call.caller(), wasm_junction::Caller::Component(name) if name.as_ref() == "writer")
            && call.callee() == "translator"
        {
            call.extensions_mut().insert(TranslatorHop);
        }
        let label = format!("{call}{}", call_data(&call));
        self.record(format!("call {label}({})", call_vals(&call)));
        let result = next.run(call).await;
        match &result {
            Ok(response) => self.record(format!(
                "return {label}({})",
                response.get().ok().flatten().map_or_else(String::new, val)
            )),
            Err(error) => self.record(format!("trap {label}({error})")),
        }
        result
    }

    fn event(&self, event: &Event) {
        match event {
            Event::Load {
                component, exports, ..
            } if self.1 => {
                self.record(format!("load {component} [{}]", interfaces(exports)));
            }
            Event::Reload {
                component,
                old_exports,
                new_exports,
                ..
            } if self.1 => self.record(format!(
                "reload {component} [{}] -> [{}]",
                interfaces(old_exports),
                interfaces(new_exports)
            )),
            Event::Relink {
                component,
                interfaces: relinked,
                ..
            } if self.1 => {
                self.record(format!("relink {component} [{}]", interfaces(relinked)));
            }
            Event::Unload { component, .. } if self.1 => {
                self.record(format!("unload {component}"));
            }
            Event::InvocationStart { component, .. } => {
                self.record(format!("invocation start {component}"));
            }
            Event::InvocationEnd { component, .. } => {
                self.record(format!("invocation end {component}"));
            }
            Event::ResourceDrop {
                interface,
                resource,
                id,
                ..
            } => self.record(format!("resource drop {interface}/{resource}#{id}")),
            Event::ChannelOpen {
                stream, direction, ..
            } => {
                self.channel("open", *stream, *direction);
            }
            Event::ChannelClose {
                stream, direction, ..
            } => {
                self.channel("close", *stream, *direction);
            }
            _ => {}
        }
    }
}

fn interfaces(values: &[Arc<str>]) -> String {
    values
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(", ")
}

impl Trace {
    fn channel(&self, action: &str, stream: u64, direction: ChannelDirection) {
        let mut state = self.lock();
        let next = state.streams.len();
        let label = *state.streams.entry(stream).or_insert(next);
        let direction = match direction {
            ChannelDirection::HostToGuest => "host-to-guest",
            ChannelDirection::GuestToHost => "guest-to-host",
        };
        state
            .entries
            .push(format!("channel {action} stream#{label} {direction}"));
    }
}

fn call_data(call: &Call) -> String {
    let mut values = Vec::new();
    if let Some(session) = call.extensions().get::<SessionId>() {
        values.push(format!("session={}", session.0));
    }
    if call.extensions().get::<TranslatorHop>().is_some() {
        values.push("hop=writer-to-translator".to_owned());
    }
    if values.is_empty() {
        String::new()
    } else {
        format!(" [{}]", values.join(", "))
    }
}

fn vals(values: &[Val]) -> String {
    values.iter().map(val).collect::<Vec<_>>().join(", ")
}

fn call_vals(call: &Call) -> String {
    call.args()
        .iter()
        .map(|(name, value)| format!("{name}={}", val(value)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn val(value: &Val) -> String {
    match value {
        Val::Bool(value) => value.to_string(),
        Val::S8(value) => value.to_string(),
        Val::U8(value) => value.to_string(),
        Val::S16(value) => value.to_string(),
        Val::U16(value) => value.to_string(),
        Val::S32(value) => value.to_string(),
        Val::U32(value) => value.to_string(),
        Val::S64(value) => value.to_string(),
        Val::U64(value) => value.to_string(),
        Val::F32(value) => value.to_string(),
        Val::F64(value) => value.to_string(),
        Val::Char(value) => format!("{value:?}"),
        Val::String(value) => format!("{value:?}"),
        Val::Bytes(values) => format!(
            "bytes[{}]",
            values
                .iter()
                .map(|value| format!("{value:02x}"))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        Val::List(values) => format!("[{}]", vals(values)),
        Val::Tuple(values) => format!("({})", vals(values)),
        Val::Record(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(name, value)| format!("{name}: {}", val(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Val::Variant { case, value } => value
            .as_deref()
            .map_or_else(|| case.clone(), |value| format!("{case}({})", val(value))),
        Val::Enum(case) => case.clone(),
        Val::Flags(names) => format!("[{}]", names.join("|")),
        Val::Option(value) => value.as_deref().map_or_else(
            || "none".to_owned(),
            |value| format!("some({})", val(value)),
        ),
        Val::Result(result) => match result {
            Ok(value) => result_value("ok", value.as_deref()),
            Err(value) => result_value("err", value.as_deref()),
        },
        Val::Resource(resource) => format!(
            "{}({}/{}#{})",
            match resource.ownership() {
                ResourceOwnership::Own => "own",
                ResourceOwnership::Borrow => "borrow",
            },
            resource.interface(),
            resource.name(),
            resource.id()
        ),
        Val::Stream(_) => "stream".to_owned(),
        _ => format!("{value:?}"),
    }
}

fn result_value(case: &str, value: Option<&Val>) -> String {
    value.map_or_else(
        || case.to_owned(),
        |value| format!("{case}({})", val(value)),
    )
}

macro_rules! with_note {
    ($prefix:literal, $suffix:literal) => {
        concat!(
            $prefix,
            "{title: \"Daily\", published: true, signed-8: -8, unsigned-8: 8, ",
            "signed-16: -16, unsigned-16: 16, signed-32: -32, unsigned-32: 32, ",
            "signed-64: -64, unsigned-64: 64, score-32: 3.5, score-64: 7.25, ",
            "marker: '§', tags: [\"rust\", \"wasm\"], location: (-71, 42), ",
            "attachment: text(\"diagram\"), mood: upbeat, emphasis: [concise|detailed], ",
            "subtitle: some(\"Engine notes\"), revision: ok(7)}",
            $suffix
        )
    };
}

#[cfg(test)]
const NOTE: &str = with_note!("", "");

/// Exact trace produced by the fixture's successful summary scenario.
pub const EXPECTED_TRACE: &[&str] = &[
    "invocation start summarizer",
    "call host → summarizer example:notes/summarizer@0.1.0.summarize(name=\"daily\")",
    "call summarizer → host example:notes/notes@0.1.0.read(name=\"daily\")",
    with_note!(
        "return summarizer → host example:notes/notes@0.1.0.read(ok(",
        "))"
    ),
    with_note!(
        "call summarizer → host example:notes/notes@0.1.0.normalize(value=",
        ")"
    ),
    with_note!(
        "return summarizer → host example:notes/notes@0.1.0.normalize(",
        ")"
    ),
    with_note!(
        "return host → summarizer example:notes/summarizer@0.1.0.summarize(ok({text: \"Daily: 2 tags\", source: ",
        "}))"
    ),
    "invocation end summarizer",
];

/// Exact trace produced while an old call remains pinned across a reload.
pub const EXPECTED_PINNED_RELOAD_TRACE: &[&str] = &[
    "load greeter [example:reload/greeter@0.1.0, example:reload/legacy@0.1.0]",
    "load writer [example:reload/writer@0.1.0]",
    "invocation start greeter",
    "call host → greeter example:reload/greeter@0.1.0.greet-slow(name=\"Ada\")",
    "call greeter → host example:reload/gate@0.1.0.wait()",
    "reload greeter [example:reload/greeter@0.1.0, example:reload/legacy@0.1.0] -> [example:reload/greeter@0.1.0, example:reload/legacy@0.1.0]",
    "invocation start greeter",
    "call host → greeter example:reload/greeter@0.1.0.greet(name=\"Bob\")",
    "return host → greeter example:reload/greeter@0.1.0.greet(\"v2: hello, Bob\")",
    "invocation end greeter",
    "invocation start writer",
    "call host → writer example:reload/writer@0.1.0.write(name=\"Lin\")",
    "invocation start greeter",
    "call writer → greeter example:reload/greeter@0.1.0.greet(name=\"Lin\")",
    "return writer → greeter example:reload/greeter@0.1.0.greet(\"v2: hello, Lin\")",
    "invocation end greeter",
    "return host → writer example:reload/writer@0.1.0.write(\"v2: hello, Lin\")",
    "invocation end writer",
    "return greeter → host example:reload/gate@0.1.0.wait()",
    "return host → greeter example:reload/greeter@0.1.0.greet-slow(\"v1: hello, Ada\")",
    "invocation end greeter",
];

/// Exact trace produced by reloading a target between two imported calls.
pub const EXPECTED_RELOAD_TRACE: &[&str] = &[
    "load greeter [example:reload/greeter@0.1.0, example:reload/legacy@0.1.0]",
    "load writer [example:reload/writer@0.1.0]",
    "invocation start writer",
    "call host → writer example:reload/writer@0.1.0.write-across-reload(name=\"Lin\")",
    "invocation start greeter",
    "call writer → greeter example:reload/greeter@0.1.0.greet(name=\"Lin\")",
    "return writer → greeter example:reload/greeter@0.1.0.greet(\"v1: hello, Lin\")",
    "invocation end greeter",
    "call writer → host example:reload/gate@0.1.0.wait()",
    "reload greeter [example:reload/greeter@0.1.0, example:reload/legacy@0.1.0] -> [example:reload/greeter@0.1.0, example:reload/legacy@0.1.0]",
    "return writer → host example:reload/gate@0.1.0.wait()",
    "invocation start greeter",
    "call writer → greeter example:reload/greeter@0.1.0.greet(name=\"Lin\")",
    "return writer → greeter example:reload/greeter@0.1.0.greet(\"v2: hello, Lin\")",
    "invocation end greeter",
    "return host → writer example:reload/writer@0.1.0.write-across-reload(\"v1: hello, Lin; v2: hello, Lin\")",
    "invocation end writer",
];

/// Exact trace produced by the live relink scenario.
pub const EXPECTED_RELINK_TRACE: &[&str] = &[
    "invocation start summariser",
    "call host → summariser example:keys/summaries@0.1.0.summarize(value=\"note\")",
    "call summariser → host example:keys/store@0.1.0.sign(value=\"note\")",
    "return summariser → host example:keys/store@0.1.0.sign(\"key-1:note\")",
    "call summariser → host example:keys/gate@0.1.0.wait()",
    "relink summariser [example:keys/store@0.1.0]",
    "return summariser → host example:keys/gate@0.1.0.wait()",
    "call summariser → host example:keys/store@0.1.0.sign(value=\"note\")",
    "return summariser → host example:keys/store@0.1.0.sign(\"key-2:note\")",
    "return host → summariser example:keys/summaries@0.1.0.summarize(\"key-1:note,key-2:note\")",
    "invocation end summariser",
    "invocation start summariser",
    "call host → summariser example:keys/summaries@0.1.0.summarize(value=\"note\")",
    "call summariser → host example:keys/store@0.1.0.sign(value=\"note\")",
    "relink summariser [example:keys/store@0.1.0]",
    "return summariser → host example:keys/store@0.1.0.sign(\"key-2:note\")",
    "call summariser → host example:keys/gate@0.1.0.wait()",
    "return summariser → host example:keys/gate@0.1.0.wait()",
    "call summariser → host example:keys/store@0.1.0.sign(value=\"note\")",
    "return summariser → host example:keys/store@0.1.0.sign(\"key-1:note\")",
    "return host → summariser example:keys/summaries@0.1.0.summarize(\"key-2:note,key-1:note\")",
    "invocation end summariser",
    "invocation start writer",
    "call host → writer example:notes/writer@0.1.0.write(text=\"draft\")",
    "invocation start deepl",
    "call writer → deepl example:notes/translator@0.1.0.translate(text=\"draft\")",
    "call deepl → host example:notes/decoration@0.1.0.decorate(text=\"draft\")",
    "return deepl → host example:notes/decoration@0.1.0.decorate(\"host: draft\")",
    "return writer → deepl example:notes/translator@0.1.0.translate(\"host: draft #1\")",
    "invocation end deepl",
    "return host → writer example:notes/writer@0.1.0.write(\"host: draft #1\")",
    "invocation end writer",
    "relink writer [example:notes/translator@0.1.0]",
    "invocation start writer",
    "call host → writer example:notes/writer@0.1.0.write(text=\"draft\")",
    "invocation start google",
    "call writer → google example:notes/translator@0.1.0.translate(text=\"draft\")",
    "call google → host example:notes/decoration@0.1.0.decorate(text=\"draft\")",
    "return google → host example:notes/decoration@0.1.0.decorate(\"host: draft\")",
    "return writer → google example:notes/translator@0.1.0.translate(\"host: draft #1\")",
    "invocation end google",
    "return host → writer example:notes/writer@0.1.0.write(\"host: draft #1\")",
    "invocation end writer",
];

/// Exact trace produced by relinking and unloading the middle of a call chain.
pub const EXPECTED_CHAIN_RELINK_TRACE: &[&str] = &[
    "invocation start writer",
    "call host → writer example:notes/writer@0.1.0.write-twice(text=\"draft\")",
    "invocation start translator",
    "call writer → translator example:notes/translator@0.1.0.translate-twice [hop=writer-to-translator](text=\"draft\")",
    "call translator → host example:notes/decoration@0.1.0.decorate [hop=writer-to-translator](text=\"draft\")",
    "relink writer [example:notes/translator@0.1.0]",
    "unload translator",
    "return translator → host example:notes/decoration@0.1.0.decorate [hop=writer-to-translator](\"host[session=missing, hop=writer-to-translator]: draft\")",
    "trap writer → translator example:notes/translator@0.1.0.translate-twice [hop=writer-to-translator](import `example:notes/decoration@0.1.0` of component `translator` is unavailable because the component was unloaded)",
    "invocation end translator",
    "trap host → writer example:notes/writer@0.1.0.write-twice(import `example:notes/decoration@0.1.0` of component `translator` is unavailable because the component was unloaded)",
    "invocation end writer",
    "invocation start writer",
    "call host → writer example:notes/writer@0.1.0.write(text=\"draft\")",
    "invocation start replacement",
    "call writer → replacement example:notes/translator@0.1.0.translate(text=\"draft\")",
    "call replacement → host example:notes/decoration@0.1.0.decorate(text=\"draft\")",
    "return replacement → host example:notes/decoration@0.1.0.decorate(\"host: draft\")",
    "return writer → replacement example:notes/translator@0.1.0.translate(\"host: draft #1\")",
    "invocation end replacement",
    "return host → writer example:notes/writer@0.1.0.write(\"host: draft #1\")",
    "invocation end writer",
];

/// Exact trace produced by the successful routed-call scenario.
pub const EXPECTED_ROUTED_TRACE: &[&str] = &[
    "invocation start writer",
    "call host → writer example:notes/writer@0.1.0.write [session=42](text=\"hello\")",
    "invocation start translator",
    "call writer → translator example:notes/translator@0.1.0.translate [session=42, hop=writer-to-translator](text=\"hello\")",
    "call translator → host example:notes/decoration@0.1.0.decorate [session=42, hop=writer-to-translator](text=\"hello\")",
    "return translator → host example:notes/decoration@0.1.0.decorate [session=42, hop=writer-to-translator](\"host[session=42, hop=writer-to-translator]: hello\")",
    "return writer → translator example:notes/translator@0.1.0.translate [session=42, hop=writer-to-translator](\"host[session=42, hop=writer-to-translator]: hello #1\")",
    "invocation end translator",
    "return host → writer example:notes/writer@0.1.0.write [session=42](\"host[session=42, hop=writer-to-translator]: hello #1\")",
    "invocation end writer",
    "invocation start writer",
    "call host → writer example:notes/writer@0.1.0.write-async [session=42](text=\"async\")",
    "invocation start translator",
    "call writer → translator example:notes/translator@0.1.0.translate-async [session=42, hop=writer-to-translator](text=\"async\")",
    "call translator → host example:notes/decoration@0.1.0.decorate-async [session=42, hop=writer-to-translator](text=\"async\")",
    "return translator → host example:notes/decoration@0.1.0.decorate-async [session=42, hop=writer-to-translator](\"host[session=42, hop=writer-to-translator]: async\")",
    "return writer → translator example:notes/translator@0.1.0.translate-async [session=42, hop=writer-to-translator](\"host[session=42, hop=writer-to-translator]: async #1\")",
    "invocation end translator",
    "return host → writer example:notes/writer@0.1.0.write-async [session=42](\"host[session=42, hop=writer-to-translator]: async #1\")",
    "invocation end writer",
];

/// Exact trace produced when the resource guest opens, uses, and drops a host session.
pub const EXPECTED_RESOURCE_TRACE: &[&str] = &[
    "invocation start resource-client",
    "call host → resource-client example:resources/client@1.0.0.run(trap=false)",
    "call resource-client → host example:resources/host@1.0.0.[constructor]session(user=\"Ada\")",
    "return resource-client → host example:resources/host@1.0.0.[constructor]session(own(example:resources/host@1.0.0/session#0))",
    "call resource-client → host example:resources/host@1.0.0.[method]session.profile(self=borrow(example:resources/host@1.0.0/session#0))",
    "return resource-client → host example:resources/host@1.0.0.[method]session.profile(\"profile:Ada\")",
    "resource drop example:resources/host@1.0.0/session#0",
    "return host → resource-client example:resources/client@1.0.0.run(\"profile:Ada\")",
    "invocation end resource-client",
];

/// Exact trace produced when a headless assistant announces through its unavailable user
/// interface, then summarises its inbox.
pub const EXPECTED_UNAVAILABLE_TRACE: &[&str] = &[
    "invocation start headless",
    "call host → headless example:assistant/tasks@0.1.0.announce(text=\"Inbox is up to date\")",
    "call headless → host example:assistant/ui@0.1.0.notify(text=\"Inbox is up to date\")",
    "trap headless → host example:assistant/ui@0.1.0.notify(interface `example:assistant/ui@0.1.0` is unavailable: `notify` was refused)",
    "trap host → headless example:assistant/tasks@0.1.0.announce(interface `example:assistant/ui@0.1.0` is unavailable: `notify` was refused)",
    "invocation end headless",
    "invocation start headless",
    "call host → headless example:assistant/tasks@0.1.0.summarise-inbox(subjects=[\"Lunch on Friday?\", \"Invoice 42\"])",
    "return host → headless example:assistant/tasks@0.1.0.summarise-inbox(\"2 new: Lunch on Friday?; Invoice 42\")",
    "invocation end headless",
];

/// Exact trace of the calls a headless assistant makes to the panels of its unavailable user
/// interface: opening one, counting them, and refreshing one lent by a desktop assistant.
pub const EXPECTED_UNAVAILABLE_RESOURCE_TRACE: &[&str] = &[
    "invocation start headless",
    "call host → headless example:assistant/tasks@0.1.0.open-inbox()",
    "call headless → host example:assistant/ui@0.1.0.[constructor]panel(title=\"Inbox\")",
    "trap headless → host example:assistant/ui@0.1.0.[constructor]panel(interface `example:assistant/ui@0.1.0` is unavailable: `[constructor]panel` was refused)",
    "trap host → headless example:assistant/tasks@0.1.0.open-inbox(interface `example:assistant/ui@0.1.0` is unavailable: `[constructor]panel` was refused)",
    "invocation end headless",
    "invocation start headless",
    "call host → headless example:assistant/tasks@0.1.0.count-panels()",
    "call headless → host example:assistant/ui@0.1.0.[static]panel.open-count()",
    "trap headless → host example:assistant/ui@0.1.0.[static]panel.open-count(interface `example:assistant/ui@0.1.0` is unavailable: `[static]panel.open-count` was refused)",
    "trap host → headless example:assistant/tasks@0.1.0.count-panels(interface `example:assistant/ui@0.1.0` is unavailable: `[static]panel.open-count` was refused)",
    "invocation end headless",
    "invocation start headless",
    "call host → headless example:assistant/tasks@0.1.0.refresh(inbox=borrow(example:assistant/ui@0.1.0/panel#0), text=\"3 unread\")",
    "call headless → host example:assistant/ui@0.1.0.[method]panel.show(self=borrow(example:assistant/ui@0.1.0/panel#0), text=\"3 unread\")",
    "trap headless → host example:assistant/ui@0.1.0.[method]panel.show(resource `example:assistant/ui@0.1.0/panel#0` was not issued by the provider linked to `example:assistant/ui@0.1.0`)",
    "trap host → headless example:assistant/tasks@0.1.0.refresh(resource `example:assistant/ui@0.1.0/panel#0` was not issued by the provider linked to `example:assistant/ui@0.1.0`)",
    "invocation end headless",
];

/// Exact trace produced when an import fails while the guest owns a host resource.
pub const EXPECTED_RESOURCE_REFUSAL_TRACE: &[&str] = &[
    "invocation start resource-client",
    "call host → resource-client example:resources/client@1.0.0.drop-after-refusal()",
    "call resource-client → host example:resources/host@1.0.0.[constructor]session(user=\"refuse\")",
    "return resource-client → host example:resources/host@1.0.0.[constructor]session(own(example:resources/host@1.0.0/session#0))",
    "call resource-client → host example:resources/host@1.0.0.[method]session.profile(self=borrow(example:resources/host@1.0.0/session#0))",
    "trap resource-client → host example:resources/host@1.0.0.[method]session.profile(resource profile refused)",
    "resource drop example:resources/host@1.0.0/session#0",
    "trap host → resource-client example:resources/client@1.0.0.drop-after-refusal(resource profile refused)",
    "invocation end resource-client",
];

/// Exact trace produced by the host-to-guest and guest-to-host stream scenarios.
pub const EXPECTED_STREAM_TRACE: &[&str] = &[
    "invocation start streams",
    "call host → streams example:streams/probe@0.1.0.motd()",
    "call streams → host example:streams/host@0.1.0.motd()",
    "return streams → host example:streams/host@0.1.0.motd(stream)",
    "channel open stream#0 host-to-guest",
    "channel close stream#0 host-to-guest",
    "return host → streams example:streams/probe@0.1.0.motd(\"Have a good day. Stay curious.\")",
    "invocation end streams",
    "invocation start streams",
    "call host → streams example:streams/probe@0.1.0.audit()",
    "channel open stream#1 guest-to-host",
    "call streams → host example:streams/host@0.1.0.audit(lines=stream)",
    "channel close stream#1 guest-to-host",
    "return streams → host example:streams/host@0.1.0.audit()",
    "return host → streams example:streams/probe@0.1.0.audit()",
    "invocation end streams",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{sample_note, sample_summary};

    #[test]
    fn expected_trace_covers_calls_returns_and_boundaries() {
        assert_eq!(val(&sample_note()), NOTE);
        assert_eq!(val(&Val::Bytes(vec![0, 127, 255])), "bytes[00 7f ff]");
        assert!(val(&sample_summary()).starts_with("ok({text:"));
        assert_eq!(EXPECTED_TRACE.len(), 8);
        assert_eq!(EXPECTED_RESOURCE_TRACE.len(), 9);
    }

    #[test]
    fn channel_trace_correlates_opaque_ids_with_stable_labels() {
        let trace = Trace::default();
        let invocation = wasm_junction::InvocationId::__from_counter(1);
        trace.event(&Event::__channel_open(
            invocation,
            91,
            ChannelDirection::HostToGuest,
        ));
        trace.event(&Event::__channel_close(
            invocation,
            91,
            ChannelDirection::HostToGuest,
        ));
        assert_eq!(
            trace.entries(),
            [
                "channel open stream#0 host-to-guest",
                "channel close stream#0 host-to-guest",
            ]
        );
    }

    #[test]
    fn lifecycle_trace_renders_relinked_interfaces() {
        let trace = Trace::with_lifecycle();
        trace.event(&Event::__relink(
            "summariser",
            vec![Arc::from("example:keys/store@0.1.0")],
            wasm_junction::LinkTarget::Host,
        ));

        assert_eq!(
            trace.entries(),
            ["relink summariser [example:keys/store@0.1.0]"]
        );
    }
}
