use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::sync::Arc;
use tokio::sync::mpsc;
use wasm_junction::{Call, CallError, CallErrorKind, Caller, Signature, Val, ValType, wasi};

use super::event::{TestFacts, value_text};
use super::{Event, Label, Policy, PolicyMiddleware, Question, Verdict, Why};
use crate::console::Console;
use crate::test_support::SharedOutput;

fn test_call(
    origin: Caller,
    destination: impl Into<Arc<str>>,
    interface: &str,
    function: &str,
    args: Vec<Val>,
) -> Call {
    test_call_with_facts(origin, destination, interface, function, args, 0)
}

fn test_call_with_facts(
    origin: Caller,
    destination: impl Into<Arc<str>>,
    interface: &str,
    function: &str,
    args: Vec<Val>,
    fact_values: usize,
) -> Call {
    let declared = args.len() - fact_values;
    let params = (0..declared)
        .map(|index| (Arc::from(format!("arg-{index}")), ValType::String))
        .collect::<Vec<_>>();
    let mut declared_args = args;
    let facts = if interface.starts_with("wasi:filesystem/") {
        let values = declared_args.split_off(declared);
        Some(TestFacts::Filesystem(wasi::filesystem::Preopen::new(
            values
                .into_iter()
                .map(|value| match value {
                    Val::String(value) => value,
                    _ => panic!("filesystem test fact was not a string"),
                })
                .collect(),
        )))
    } else if interface.starts_with("wasi:http/") {
        let values = declared_args.split_off(declared);
        let [_method, _scheme, authority, path, _headers] = values.as_slice() else {
            panic!("HTTP test fact had the wrong shape");
        };
        Some(TestFacts::Http(wasi::http::OutgoingRequest::new(
            wasi::http::Method::Post,
            Some(wasi::http::Scheme::Https),
            optional_test_string(authority),
            optional_test_string(path),
            Vec::new(),
        )))
    } else {
        None
    };
    let mut call = Call::new(
        origin,
        destination,
        Arc::new(Signature::new(interface, function, false, params, None)),
        declared_args,
    );
    if let Some(facts) = facts {
        call.extensions_mut().insert(facts);
    }
    call
}

fn optional_test_string(value: &Val) -> Option<String> {
    let Val::Option(value) = value else {
        return None;
    };
    let Some(value) = value else { return None };
    let Val::String(value) = value.as_ref() else {
        return None;
    };
    Some(value.clone())
}

#[test]
fn builds_generic_events_with_fixed_structured_text() {
    let call = test_call(
        Caller::Component("agent".into()),
        "notes-tools",
        "example:assistant/notes-tools@0.1.0",
        "list-notes",
        vec![
            Val::Flags(vec!["read".into(), "write".into()]),
            Val::Record(vec![("name".into(), Val::String("note".into()))]),
        ],
    );
    let event = Event::from_call(&call, std::path::Path::new(".")).unwrap();
    assert_eq!(event.caller, "agent");
    assert_eq!(event.callee, "notes-tools");
    assert_eq!(event.arguments, ["{read, write}", "{name: note}"]);
    assert_eq!(
        value_text(&Val::Option(Some(Box::new("host.test".into())))),
        "host.test"
    );

    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let policy = Policy::load(&directory.join("policy.rego"), "model.example", &[]).unwrap();
    assert!(matches!(policy.decide(&event), Ok(Verdict::Allow(_))));
}

#[test]
fn builds_filesystem_events_with_resolved_paths() {
    let base = std::env::temp_dir().join(format!("wasm-junction-event-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("notes/private")).unwrap();
    fs::write(base.join("notes/private/diary.md"), "private").unwrap();
    let call = test_call_with_facts(
        Caller::Component("notes-tools".into()),
        "wasi:filesystem/types@0.3.0",
        "wasi:filesystem/types@0.3.0",
        "[method]descriptor.open-at",
        vec![
            Val::String("descriptor".into()),
            Val::Flags(Vec::new()),
            Val::String("./notes/../private/diary.md".into()),
            Val::Flags(Vec::new()),
            Val::Flags(vec!["read".into()]),
            Val::String("/notes".into()),
        ],
        1,
    );
    let event = Event::from_call(&call, &base).unwrap();
    assert_eq!(event.arguments[2], "private/diary.md");
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn subfolder_handle_paths_reach_secret_and_label_rules() {
    let private = open_at_with("private", &["directory"], &["read"]);

    let secret_policy = load_policy(&[]);
    assert!(matches!(
        secret_policy.decide(&private),
        Ok(Verdict::Allow(_))
    ));
    assert_eq!(
        secret_policy
            .decide(&open_at_in(
                "/notes/private",
                "passwords.md",
                &[],
                &["read"],
            ))
            .unwrap(),
        Verdict::Deny(Why {
            effect: "read private/passwords.md".into(),
            reasons: vec!["private/passwords.md is secret".into()],
        })
    );

    let private_policy = load_policy(&[]);
    private_policy.begin_turn(MESSAGE).unwrap();
    assert!(matches!(
        private_policy.decide(&private),
        Ok(Verdict::Allow(_))
    ));
    assert!(matches!(
        run(
            &private_policy,
            &open_at_in("/notes/private", "diary.md", &[], &["read"])
        ),
        Verdict::Allow(_)
    ));
    assert_eq!(
        private_policy
            .decide(&http_send("agent", "model.example"))
            .unwrap(),
        ask(
            "make a request to model.example",
            &["conversation includes private/diary.md, which model.example may not receive"],
            &[release("private/diary.md", "model.example", true)],
        )
    );
}

#[test]
fn real_call_shapes_reach_the_expected_rules() {
    let policy = load_policy(&[]);
    let secret = open_at("private/passwords.md", &["read"]);
    assert_eq!(
        policy.decide(&secret).unwrap(),
        Verdict::Deny(Why {
            effect: "read private/passwords.md".into(),
            reasons: vec!["private/passwords.md is secret".into()],
        })
    );

    let outside = open_at("private/output.md", &["write"]);
    assert_eq!(
        policy.decide(&outside).unwrap(),
        Verdict::Deny(Why {
            effect: "write private/output.md".into(),
            reasons: vec!["notes-tools may not write private/output.md".into()],
        })
    );
}

#[test]
fn every_open_is_a_read_and_mutating_flags_make_it_a_write() {
    let policy = load_policy(&[]);
    assert_eq!(
        policy
            .decide(&open_at_from("weather-tools", "research.md", &[]))
            .unwrap(),
        Verdict::Deny(Why {
            effect: "read research.md".into(),
            reasons: vec!["weather-tools may not read research.md".into()],
        })
    );
    assert_eq!(
        policy
            .decide(&open_at_with("draft.md", &["truncate"], &[]))
            .unwrap(),
        Verdict::Deny(Why {
            effect: "write draft.md".into(),
            reasons: vec!["notes-tools may not write draft.md".into()],
        })
    );
    assert_eq!(
        policy
            .decide(&open_at_with("draft.md", &["create"], &[]))
            .unwrap(),
        Verdict::Deny(Why {
            effect: "write draft.md".into(),
            reasons: vec!["notes-tools may not write draft.md".into()],
        })
    );
    for event in [
        open_at_with("private", &["directory", "create"], &["read"]),
        open_at_with("private", &["directory"], &["read", "write"]),
    ] {
        assert_eq!(
            policy.decide(&event).unwrap(),
            Verdict::Deny(Why {
                effect: "write private".into(),
                reasons: vec!["notes-tools may not write private".into()],
            })
        );
    }
}

#[test]
fn a_read_write_open_is_also_a_read() {
    let policy = load_policy(&[]);
    policy.begin_turn(MESSAGE).unwrap();
    assert_eq!(
        run(&policy, &open_at("drafts/plan.md", &["read", "write"])),
        Verdict::Allow("read and write drafts/plan.md".into())
    );
    assert_eq!(
        policy.decide(&http_send("agent", "model.example")).unwrap(),
        ask(
            "make a request to model.example",
            &["conversation includes drafts/plan.md, which model.example may not receive"],
            &[release("drafts/plan.md", "model.example", true)],
        )
    );
    assert_eq!(
        policy
            .decide(&open_at("private/passwords.md", &["read", "write"]))
            .unwrap(),
        Verdict::Deny(Why {
            effect: "read and write private/passwords.md".into(),
            reasons: vec!["private/passwords.md is secret".into()],
        })
    );
}

#[test]
fn allows_only_declared_tool_calls() {
    let policy = load_policy(&[]);
    assert!(matches!(
        policy.decide(&tool_call("agent", "notes-tools", "read-note")),
        Ok(Verdict::Allow(_))
    ));
    for event in [
        tool_call("weather-tools", "notes-tools", "read-note"),
        tool_call("notes-tools", "agent", "answer"),
    ] {
        assert!(matches!(policy.decide(&event), Ok(Verdict::Deny(_))));
    }
}

#[test]
fn allows_only_declared_components_to_read_their_environment() {
    let policy = load_policy(&[]);
    assert_eq!(
        policy.environment("agent").unwrap(),
        &[
            "OPENAI_AUTHORITY".to_owned(),
            "OPENAI_MODEL".to_owned(),
            "OPENAI_PATH_PREFIX".to_owned(),
            "OPENAI_SCHEME".to_owned(),
        ]
        .into_iter()
        .collect()
    );
    assert!(matches!(
        policy.decide(&environment_call("agent")),
        Ok(Verdict::Allow(_))
    ));
    assert_eq!(
        policy.decide(&environment_call("weather-tools")).unwrap(),
        Verdict::Deny(Why {
            effect: "read its environment".into(),
            reasons: vec!["weather-tools may not read its environment".into()],
        })
    );
}

#[test]
fn allows_only_notes_tools_to_list_the_notes_directory() {
    let policy = load_policy(&[]);
    assert_eq!(
        policy.decide(&read_directory("notes-tools")).unwrap(),
        Verdict::Allow("list /notes".into())
    );
    assert_eq!(
        policy.decide(&read_directory("weather-tools")).unwrap(),
        Verdict::Deny(Why {
            effect: "list /notes".into(),
            reasons: vec!["weather-tools may not list /notes".into()],
        })
    );
    let call = filesystem_call_with("weather-tools", "private", &["directory"], &["read"]);
    let event = Event::from_call(&call, std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
    assert_eq!(
        policy.decide(&event).unwrap(),
        Verdict::Deny(Why {
            effect: "list private".into(),
            reasons: vec!["weather-tools may not list private".into()],
        })
    );
}

#[test]
fn allows_only_notes_tools_to_inspect_filesystem_metadata() {
    let policy = load_policy(&[]);
    for (function, arguments, path) in stat_call_shapes() {
        for (caller, expected) in [
            ("notes-tools", Verdict::Allow(format!("inspect {path}"))),
            (
                "weather-tools",
                Verdict::Deny(Why {
                    effect: format!("inspect {path}"),
                    reasons: vec![format!("weather-tools may not inspect {path}")],
                }),
            ),
        ] {
            let event = filesystem_event(caller, function, arguments.clone());
            assert_eq!(policy.decide(&event).unwrap(), expected);
        }
    }
}

#[test]
fn denies_unlisted_filesystem_and_http_calls_by_name() {
    let policy = load_policy(&[]);
    for (interface, function) in [
        ("wasi:filesystem/types@0.2.12", "[method]descriptor.open-at"),
        ("wasi:http/outgoing-handler@0.2.12", "handle"),
        ("example:unknown/interface@1.0.0", "surprise"),
    ] {
        let call = format!("{interface}.{function}");
        assert_eq!(
            policy.decide(&raw_event(interface, function)).unwrap(),
            Verdict::Deny(Why {
                effect: format!("call {call}"),
                reasons: vec![format!("agent may not call {call}")],
            })
        );
    }
}

#[test]
fn names_denied_filesystem_links_and_renames() {
    let policy = load_policy(&[]);
    for (function, arguments, effect) in link_call_shapes() {
        let event = filesystem_event("notes-tools", function, arguments);
        assert_eq!(
            policy.decide(&event).unwrap(),
            Verdict::Deny(Why {
                effect: effect.into(),
                reasons: vec![format!("notes-tools may not {effect}")],
            })
        );
    }
}

#[test]
fn treats_metadata_changes_as_writes() {
    let policy = load_policy(&[]);
    for (function, arguments, effect) in [
        (
            "[method]descriptor.set-size",
            vec![
                "descriptor".into(),
                Val::U64(1),
                "/notes/private/diary.md".into(),
            ],
            "write private/diary.md",
        ),
        (
            "[method]descriptor.set-times",
            vec![
                "descriptor".into(),
                timestamp(),
                timestamp(),
                "/notes/private/diary.md".into(),
            ],
            "write private/diary.md",
        ),
        (
            "[method]descriptor.set-times-at",
            vec![
                "descriptor".into(),
                Val::Flags(Vec::new()),
                "private/diary.md".into(),
                timestamp(),
                timestamp(),
                "/notes".into(),
            ],
            "write private/diary.md",
        ),
    ] {
        let event = filesystem_event("notes-tools", function, arguments);
        assert_eq!(
            policy.decide(&event).unwrap(),
            Verdict::Deny(Why {
                effect: effect.into(),
                reasons: vec![format!("notes-tools may not {effect}")],
            })
        );
    }
    for (function, arguments) in [
        (
            "[method]descriptor.set-size",
            vec![
                "descriptor".into(),
                Val::U64(1),
                "/notes/drafts/timing.md".into(),
            ],
        ),
        (
            "[method]descriptor.set-times",
            vec![
                "descriptor".into(),
                timestamp(),
                timestamp(),
                "/notes/drafts/timing.md".into(),
            ],
        ),
    ] {
        let event = filesystem_event("notes-tools", function, arguments);
        assert_eq!(
            policy.decide(&event).unwrap(),
            Verdict::Allow("write drafts/timing.md".into())
        );
    }
}

#[test]
fn refuses_handle_writes_without_guest_path_context() {
    for (function, arguments) in [
        (
            "[method]descriptor.set-size",
            vec!["descriptor".into(), Val::U64(1)],
        ),
        (
            "[method]descriptor.set-times",
            vec!["descriptor".into(), timestamp(), timestamp()],
        ),
    ] {
        let call = test_call(
            Caller::Component("notes-tools".into()),
            "wasi:filesystem/types@0.3.0",
            "wasi:filesystem/types@0.3.0",
            function,
            arguments,
        );
        assert!(Event::from_call(&call, std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).is_err());
    }
}

#[test]
fn refuses_unresolved_link_destinations() {
    let call = filesystem_call_for(
        "notes-tools",
        "[method]descriptor.rename-at",
        vec![
            "descriptor".into(),
            "private/diary.md".into(),
            "other".into(),
            "../outside".into(),
            "/notes".into(),
            "/notes".into(),
        ],
    );
    assert!(Event::from_call(&call, std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).is_err());
}

#[test]
fn names_denied_filesystem_removals_and_creation() {
    let policy = load_policy(&[]);
    for (function, path, effect) in [
        (
            "[method]descriptor.unlink-file-at",
            "private/diary.md",
            "delete private/diary.md",
        ),
        (
            "[method]descriptor.remove-directory-at",
            "private",
            "delete private",
        ),
        (
            "[method]descriptor.create-directory-at",
            "new",
            "create directory new",
        ),
    ] {
        let event = filesystem_event(
            "notes-tools",
            function,
            vec!["descriptor".into(), path.into(), "/notes".into()],
        );
        assert_eq!(
            policy.decide(&event).unwrap(),
            Verdict::Deny(Why {
                effect: effect.into(),
                reasons: vec![format!("notes-tools may not {effect}")],
            })
        );
    }
}

#[test]
fn refuses_unresolved_removal_paths() {
    let call = filesystem_call_for(
        "notes-tools",
        "[method]descriptor.unlink-file-at",
        vec!["descriptor".into(), "../outside".into(), "/notes".into()],
    );
    assert!(Event::from_call(&call, std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn traces_a_denied_unknown_call_by_name() {
    let output = SharedOutput::default();
    let console = Console::new(Cursor::new(Vec::<u8>::new()), output.clone());
    let middleware =
        PolicyMiddleware::new(load_policy(&[]), console, "model.example".into(), false);
    let call = test_call(
        Caller::Component("agent".into()),
        "unknown",
        "example:unknown/interface@1.0.0",
        "surprise",
        Vec::new(),
    );
    assert_eq!(
        middleware
            .enforce(call, stub_next)
            .await
            .unwrap_err()
            .kind(),
        CallErrorKind::Refused
    );
    assert_eq!(
        output.text(),
        "  ✗ call example:unknown/interface@1.0.0.surprise denied — agent may not call example:unknown/interface@1.0.0.surprise\n"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn tells_the_component_only_that_the_policy_said_no() {
    let output = SharedOutput::default();
    let console = Console::new(Cursor::new(Vec::<u8>::new()), output.clone());
    let middleware = PolicyMiddleware::new(
        private_conversation(),
        console,
        "model.example".into(),
        false,
    );
    let fetch = http_call_to("web-tools", "example.com", "/search?q=private");
    let error = middleware.enforce(fetch, stub_next).await.unwrap_err();
    assert_eq!(error.kind(), CallErrorKind::Refused);
    assert_eq!(error.message(), "denied by policy");
    assert_eq!(
        output.text(),
        "  ✗ make a request to https://example.com/search?q=private denied — conversation includes private/diary.md, which example.com may not receive\n"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn traces_the_hosts_own_call_only_when_verbose() {
    for (verbose, trace) in [(false, ""), (true, "  · call agent.answer   allowed\n")] {
        let output = SharedOutput::default();
        let console = Console::new(Cursor::new(Vec::<u8>::new()), output.clone());
        let middleware =
            PolicyMiddleware::new(load_policy(&[]), console, "model.example".into(), verbose);
        let answer = test_call(
            Caller::Host,
            "agent",
            "example:assistant/agent@0.1.0",
            "answer",
            Vec::new(),
        );
        assert!(middleware.enforce(answer, stub_next).await.is_ok());
        assert_eq!(output.text(), trace);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn traces_environment_reads_only_when_denied_or_verbose() {
    let output = SharedOutput::default();
    let console = Console::new(Cursor::new(Vec::<u8>::new()), output.clone());
    let middleware =
        PolicyMiddleware::new(load_policy(&[]), console, "model.example".into(), false);
    assert!(
        middleware
            .enforce(environment_call_for("agent"), stub_next)
            .await
            .is_ok()
    );
    assert_eq!(output.text(), "");
    assert_eq!(
        middleware
            .enforce(environment_call_for("weather-tools"), stub_next)
            .await
            .unwrap_err()
            .kind(),
        CallErrorKind::Refused
    );
    assert_eq!(
        output.text(),
        "  ✗ read its environment denied — weather-tools may not read its environment\n"
    );

    let verbose_output = SharedOutput::default();
    let verbose = PolicyMiddleware::new(
        load_policy(&[]),
        Console::new(Cursor::new(Vec::<u8>::new()), verbose_output.clone()),
        "model.example".into(),
        true,
    );
    assert!(
        verbose
            .enforce(environment_call_for("agent"), stub_next)
            .await
            .is_ok()
    );
    assert_eq!(
        verbose_output.text(),
        "  · read its environment   allowed\n"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn escapes_a_bidi_override_in_a_denied_path() {
    let output = SharedOutput::default();
    let console = Console::new(Cursor::new(Vec::<u8>::new()), output.clone());
    let middleware =
        PolicyMiddleware::new(load_policy(&[]), console, "model.example".into(), false);
    let call = filesystem_call("weather-tools", "private/\u{202e}txt.md", &["read"]);
    assert_eq!(
        middleware
            .enforce(call, stub_next)
            .await
            .unwrap_err()
            .kind(),
        CallErrorKind::Refused
    );
    assert_eq!(
        output.text(),
        "  ✗ read private/\\u{202e}txt.md denied — weather-tools may not read private/\\u{202e}txt.md\n"
    );
}

#[test]
fn weather_tools_cannot_write_notes() {
    let call = filesystem_call("weather-tools", "notes/weather.md", &["write"]);
    let event = Event::from_call(&call, std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
    assert!(matches!(
        load_policy(&[]).decide(&event).unwrap(),
        Verdict::Deny(Why { reasons, .. })
            if reasons.contains(&"weather-tools may not write notes/weather.md".to_owned())
    ));
}

#[test]
fn allowed_hosts_deny_by_default() {
    let policy = load_policy(&[]);
    assert_eq!(
        policy
            .decide(&open_at_from(
                "weather-tools",
                "private/diary.md",
                &["read"]
            ))
            .unwrap(),
        Verdict::Deny(Why {
            effect: "read private/diary.md".into(),
            reasons: vec!["weather-tools may not read private/diary.md".into()],
        })
    );
    assert!(matches!(
        policy.decide(&http_send("weather-tools", "api.open-meteo.com")),
        Ok(Verdict::Allow(_))
    ));
    assert_eq!(
        policy
            .decide(&http_send("weather-tools", "collector.example"))
            .unwrap(),
        Verdict::Deny(Why {
            effect: "make a request to https://collector.example/".into(),
            reasons: vec![
                "weather-tools may not make a request to https://collector.example/".into(),
            ],
        })
    );
    assert!(matches!(
        policy.decide(&http_send("web-tools", "anywhere.test")),
        Ok(Verdict::Allow(_))
    ));
    for caller in ["notes-tools", "unknown-tools"] {
        assert!(matches!(
            policy.decide(&http_send(caller, "anywhere.test")),
            Ok(Verdict::Deny(_))
        ));
    }
    assert!(matches!(
        policy.decide(&http_send("agent", "outside.example")),
        Ok(Verdict::Deny(_))
    ));
}

#[test]
fn includes_the_http_method_in_requests() {
    let policy = load_policy(&[]);
    let event = http_send("web-tools", "example.com");
    let mut state = policy.inner.lock().unwrap();
    state.engine.set_input(
        regorus::Value::from_json_str(&serde_json::json!({"event": event.json()}).to_string())
            .unwrap(),
    );
    let request = state
        .engine
        .eval_rule("data.assistant.request".into())
        .unwrap();
    let request: serde_json::Value = serde_json::from_str(&request.to_json_str().unwrap()).unwrap();
    assert_eq!(request["method"], "post");
}

#[test]
fn does_not_ask_for_a_request_without_an_allow_rule() {
    let policy = private_conversation();
    policy.begin_turn(MESSAGE).unwrap();
    assert_eq!(
        policy
            .decide(&http_send("notes-tools", "model.example"))
            .unwrap(),
        Verdict::Deny(Why {
            effect: "make a request to https://model.example/".into(),
            reasons: vec!["notes-tools may not make a request to https://model.example/".into()],
        })
    );
}

#[test]
fn private_data_hosts_cover_any_allowed_request() {
    let private = open_at("private/diary.md", &["read"]);
    let model = http_send("agent", "model.example");

    let policy = load_policy(&[]);
    assert!(matches!(run(&policy, &private), Verdict::Allow(_)));
    let verdict = policy.decide(&model).unwrap();
    assert_eq!(
        verdict,
        ask(
            "make a request to model.example",
            &["conversation includes private/diary.md, which model.example may not receive"],
            &[release("private/diary.md", "model.example", true)],
        )
    );
    let Verdict::Ask(_, questions) = verdict else {
        unreachable!()
    };
    assert!(matches!(
        policy.approve(&model, &questions),
        Ok(Verdict::Allow(_))
    ));
    assert_eq!(
        policy.decide(&model).unwrap(),
        Verdict::Allow("make a request to model.example".into())
    );
    assert!(matches!(
        policy.decide(&http_send("web-tools", "example.com")),
        Ok(Verdict::Ask(..))
    ));

    let cleared = load_policy(&["model.example"]);
    assert!(matches!(run(&cleared, &private), Verdict::Allow(_)));
    assert_eq!(
        cleared
            .decide(&http_send("agent", "model.example"))
            .unwrap(),
        Verdict::Allow("make a request to model.example".into())
    );
    assert!(matches!(
        cleared.decide(&http_send("web-tools", "model.example")),
        Ok(Verdict::Allow(_))
    ));
    assert!(matches!(
        cleared.decide(&http_send("web-tools", "example.com")),
        Ok(Verdict::Ask(..))
    ));
}

#[test]
fn a_release_is_remembered_only_for_the_model_host() {
    let policy = private_conversation();
    let model = http_send("agent", "model.example");
    let web = http_send("web-tools", "example.com");

    policy.begin_turn(MESSAGE).unwrap();
    assert!(matches!(policy.decide(&model), Ok(Verdict::Allow(_))));
    let Verdict::Ask(_, questions) = policy.decide(&web).unwrap() else {
        unreachable!()
    };
    assert_eq!(
        questions,
        [release("private/diary.md", "example.com", false)]
    );
    assert!(matches!(
        policy.approve(&web, &questions),
        Ok(Verdict::Allow(_))
    ));
    assert!(matches!(policy.decide(&web), Ok(Verdict::Ask(..))));
    run(&policy, &open_at("private/ideas.md", &["read"]));
    assert_eq!(
        policy.decide(&model).unwrap(),
        ask(
            "make a request to model.example",
            &["conversation includes private/ideas.md, which model.example may not receive"],
            &[release("private/ideas.md", "model.example", true)],
        )
    );
    policy.end_turn(true).unwrap();

    policy.begin_turn(MESSAGE).unwrap();
    assert!(matches!(policy.decide(&web), Ok(Verdict::Ask(..))));
}

#[test]
fn a_grant_to_the_model_host_covers_only_the_agents_requests() {
    let policy = load_policy(&[]);
    let model = http_send("agent", "model.example");
    let web = http_send("web-tools", "model.example");
    let web_question = ask(
        "make a request to https://model.example/",
        &["conversation includes private/diary.md, which model.example may not receive"],
        &[release("private/diary.md", "model.example", false)],
    );
    policy.begin_turn(MESSAGE).unwrap();
    run(&policy, &open_at("private/diary.md", &["read"]));
    assert_eq!(policy.decide(&web).unwrap(), web_question);
    let Verdict::Ask(_, questions) = policy.decide(&web).unwrap() else {
        unreachable!()
    };
    assert!(matches!(
        policy.approve(&web, &questions),
        Ok(Verdict::Allow(_))
    ));
    let Verdict::Ask(_, questions) = policy.decide(&model).unwrap() else {
        unreachable!()
    };
    assert!(matches!(
        policy.approve(&model, &questions),
        Ok(Verdict::Allow(_))
    ));
    assert!(matches!(policy.decide(&model), Ok(Verdict::Allow(_))));
    assert_eq!(policy.decide(&web).unwrap(), web_question);
}

#[test]
fn write_note_approvals_are_not_remembered() {
    let write = write_note(
        "drafts/summary.md",
        "Today's news: the launch slipped to March.",
    );

    let fetched = load_policy(&[]);
    fetched
        .begin_turn("Fetch https://news.example/today.")
        .unwrap();
    for event in [
        fetch("https://news.example/today"),
        http_send("web-tools", "news.example"),
    ] {
        assert!(matches!(run(&fetched, &event), Verdict::Allow(_)));
    }
    fetched.end_turn(true).unwrap();
    fetched
        .begin_turn("Write a summary to drafts/summary.md.")
        .unwrap();
    let verdict = fetched.decide(&write).unwrap();
    assert_eq!(
        verdict,
        ask(
            "call notes-tools.write-note",
            &["conversation includes content from tool:web-tools, web:news.example"],
            &[act(
                "notes-tools.write-note",
                &[
                    "drafts/summary.md",
                    "Today's news: the launch slipped to March."
                ],
                &["tool:web-tools", "web:news.example"],
            )],
        )
    );
    let Verdict::Ask(_, questions) = verdict else {
        unreachable!()
    };
    assert!(matches!(
        fetched.approve(&write, &questions),
        Ok(Verdict::Allow(_))
    ));
    assert!(matches!(fetched.decide(&write), Ok(Verdict::Ask(..))));
    assert!(matches!(
        run(
            &fetched,
            &open_at_with("drafts/summary.md", &["create", "truncate"], &["write"])
        ),
        Verdict::Allow(_)
    ));
    fetched.end_turn(true).unwrap();
    fetched.begin_turn(MESSAGE).unwrap();
    assert!(matches!(fetched.decide(&write), Ok(Verdict::Ask(..))));
}

#[test]
fn a_fetch_the_model_picked_asks_but_a_url_you_typed_does_not() {
    let policy = load_policy(&[]);
    policy
        .begin_turn("Fetch https://news.example/today and summarise it.")
        .unwrap();
    for event in [
        fetch("https://news.example/today"),
        http_send("web-tools", "news.example"),
    ] {
        assert!(matches!(run(&policy, &event), Verdict::Allow(_)));
    }
    assert_eq!(
        policy
            .decide(&fetch("https://attacker.example/pixel?id=42"))
            .unwrap(),
        ask(
            "call web-tools.fetch",
            &["conversation includes content from tool:web-tools, web:news.example"],
            &[act(
                "web-tools.fetch",
                &["https://attacker.example/pixel?id=42"],
                &["tool:web-tools", "web:news.example"],
            )],
        )
    );
    assert!(matches!(
        policy.decide(&http_send("web-tools", "attacker.example")),
        Ok(Verdict::Allow(_))
    ));
    policy.end_turn(true).unwrap();

    let typed = fetch("https://example.org/release-notes");
    policy
        .begin_turn("Now fetch https://example.org/release-notes and list the changes.")
        .unwrap();
    assert!(matches!(policy.decide(&typed), Ok(Verdict::Allow(_))));
    policy.end_turn(false).unwrap();

    policy.begin_turn("List the changes.").unwrap();
    assert!(matches!(policy.decide(&typed), Ok(Verdict::Ask(..))));
}

#[test]
fn only_a_whole_url_you_typed_counts() {
    let policy = load_policy(&[]);
    policy.begin_turn(MESSAGE).unwrap();
    run(&policy, &fetch("https://news.example/today"));
    policy.end_turn(true).unwrap();

    policy
        .begin_turn("Summarize the guide (https://docs.example.com), please.\nThen\thttps://docs.example.org/faq.")
        .unwrap();
    for url in ["https://docs.example.com", "https://docs.example.org/faq"] {
        assert!(
            matches!(policy.decide(&fetch(url)), Ok(Verdict::Allow(_))),
            "{url}"
        );
    }
    for url in ["https://docs.example.co", "docs.example.com", ""] {
        assert!(
            matches!(policy.decide(&fetch(url)), Ok(Verdict::Ask(..))),
            "{url}"
        );
    }
}

#[test]
fn read_only_tools_and_the_host_never_ask() {
    let policy = load_policy(&[]);
    policy.begin_turn(MESSAGE).unwrap();
    run(&policy, &fetch("https://news.example/today"));
    for event in [
        tool_call("agent", "notes-tools", "list-notes"),
        tool_call_with("agent", "notes-tools", "read-note", &["research.md"]),
        tool_call_with("agent", "weather-tools", "get-weather", &["Boston"]),
        tool_call("host", "agent", "answer"),
    ] {
        assert!(matches!(policy.decide(&event), Ok(Verdict::Allow(_))));
    }
}

#[test]
fn refusal_is_forgotten_after_the_turn() {
    let policy = private_conversation();
    policy.begin_turn(MESSAGE).unwrap();
    let fetch = http_send("web-tools", "example.com");
    let Verdict::Ask(_, questions) = policy.decide(&fetch).unwrap() else {
        unreachable!()
    };
    policy.reject(&questions).unwrap();
    let other_path = http_call_to("web-tools", "example.com", "/other");
    assert_eq!(
        policy
            .decide(
                &Event::from_call(
                    &other_path,
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                )
                .unwrap()
            )
            .unwrap(),
        Verdict::Deny(Why {
            effect: "make a request to https://example.com/other".into(),
            reasons: vec![
                "conversation includes private/diary.md, which example.com may not receive".into()
            ],
        })
    );

    policy.end_turn(true).unwrap();
    policy.begin_turn(MESSAGE).unwrap();
    assert!(matches!(policy.decide(&fetch), Ok(Verdict::Ask(..))));
}

#[test]
fn dropped_turn_drops_its_private_label() {
    let policy = load_policy(&[]);
    policy.begin_turn(MESSAGE).unwrap();
    assert!(matches!(
        run(&policy, &open_at("private/diary.md", &["read"])),
        Verdict::Allow(_)
    ));
    assert!(matches!(
        policy.decide(&http_send("agent", "model.example")),
        Ok(Verdict::Ask(..))
    ));
    policy.end_turn(false).unwrap();

    policy.begin_turn(MESSAGE).unwrap();
    assert_eq!(
        policy
            .decide(&http_send("web-tools", "example.com"))
            .unwrap(),
        Verdict::Allow("make a request to https://example.com/".into())
    );
}

#[test]
fn listing_notes_does_not_label_the_conversation() {
    let policy = load_policy(&[]);
    policy.begin_turn(MESSAGE).unwrap();
    assert!(matches!(
        run(&policy, &tool_call("agent", "notes-tools", "list-notes")),
        Verdict::Allow(_)
    ));
    assert!(matches!(
        run(&policy, &read_directory_at("notes-tools", "/notes")),
        Verdict::Allow(_)
    ));
    for directory in ["private", "drafts"] {
        assert_eq!(
            run(&policy, &open_at_with(directory, &["directory"], &["read"])),
            Verdict::Allow(format!("list {directory}"))
        );
        assert_eq!(
            run(&policy, &read_directory_at("notes-tools", directory)),
            Verdict::Allow(format!("list {directory}"))
        );
    }
    policy.end_turn(true).unwrap();

    policy.begin_turn(MESSAGE).unwrap();
    assert_eq!(
        policy.decide(&http_send("agent", "model.example")).unwrap(),
        Verdict::Allow("make a request to model.example".into())
    );
}

#[test]
fn kept_turn_carries_its_private_label() {
    let policy = private_conversation();

    policy.begin_turn(MESSAGE).unwrap();
    assert!(matches!(
        policy.decide(&fetch("https://example.com/search?q=private")),
        Ok(Verdict::Allow(_))
    ));
    let call = http_call_to("web-tools", "example.com", "/search?q=private");
    let send = Event::from_call(&call, std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
    assert_eq!(
        policy.decide(&send).unwrap(),
        ask(
            "make a request to https://example.com/search?q=private",
            &["conversation includes private/diary.md, which example.com may not receive"],
            &[release("private/diary.md", "example.com", false)],
        )
    );
    assert_eq!(
        policy
            .decide(&http_send("weather-tools", "api.open-meteo.com"))
            .unwrap(),
        ask(
            "make a request to https://api.open-meteo.com/",
            &["conversation includes private/diary.md, which api.open-meteo.com may not receive"],
            &[release("private/diary.md", "api.open-meteo.com", false)],
        )
    );
}

#[test]
fn a_refused_tool_call_stays_refused_for_the_turn() {
    let policy = load_policy(&[]);
    policy
        .begin_turn("Fetch https://news.example/today.")
        .unwrap();
    run(&policy, &fetch("https://news.example/today"));
    let write = write_note(
        "drafts/summary.md",
        "Today's news: the launch slipped to March.",
    );
    let Verdict::Ask(_, questions) = policy.decide(&write).unwrap() else {
        unreachable!()
    };
    policy.reject(&questions).unwrap();
    assert_eq!(
        policy.decide(&write).unwrap(),
        Verdict::Deny(Why {
            effect: "call notes-tools.write-note".into(),
            reasons: vec!["conversation includes content from tool:web-tools".into()],
        })
    );
}

#[test]
fn records_what_each_call_brings_in() {
    let clean = Label::default();
    let diary = label(&["private/diary.md"], &[]);
    let news = label(&[], &["tool:web-tools", "web:news.example"]);
    let plan = label(&["drafts/plan.md"], &["file:drafts/plan.md"]);
    let write_timing = open_at_with("drafts/timing.md", &["create", "truncate"], &["write"]);
    let read_timing = open_at("drafts/timing.md", &["read"]);
    let timing = "drafts/timing.md";
    let none: &[(&str, &Label)] = &[];

    let read_diary = open_at("private/diary.md", &["read"]);
    assert_records(&read_diary, &clean, none, &diary, none);
    let read_note = tool_call("agent", "notes-tools", "read-note");
    assert_records(&read_note, &diary, none, &clean, none);
    assert_records(
        &http_send("agent", "model.example"),
        &diary,
        none,
        &clean,
        none,
    );
    let web = label(&[], &["web:news.example"]);
    assert_records(
        &http_send("web-tools", "news.example"),
        &clean,
        none,
        &web,
        none,
    );
    let tool = label(&[], &["tool:web-tools"]);
    assert_records(
        &fetch("https://news.example/today"),
        &clean,
        none,
        &tool,
        none,
    );
    let weather = tool_call_with("agent", "weather-tools", "get-weather", &["Paris"]);
    let weather_label = label(&[], &["tool:weather-tools"]);
    assert_records(&weather, &clean, none, &weather_label, none);
    let summary = open_at_with("drafts/summary.md", &["create", "truncate"], &["write"]);
    assert_records(
        &summary,
        &news,
        none,
        &clean,
        &[("drafts/summary.md", &news)],
    );
    assert_records(&write_timing, &clean, none, &clean, &[(timing, &clean)]);
    assert_records(&read_timing, &clean, &[(timing, &clean)], &clean, none);
    assert_records(&write_timing, &diary, none, &clean, &[(timing, &diary)]);
    assert_records(&read_timing, &clean, &[(timing, &diary)], &diary, none);
    let read_write_plan = open_at("drafts/plan.md", &["read", "write"]);
    assert_records(
        &read_write_plan,
        &clean,
        none,
        &plan,
        &[("drafts/plan.md", &plan)],
    );
    let list_private = open_at_with("private", &["directory"], &["read"]);
    assert_records(&list_private, &clean, none, &clean, none);
}

fn assert_records(
    event: &Event,
    conversation: &Label,
    stored: &[(&str, &Label)],
    incoming: &Label,
    written: &[(&str, &Label)],
) {
    let drafts = |entries: &[(&str, &Label)]| {
        entries
            .iter()
            .map(|(path, label)| ((*path).to_owned(), (*label).clone()))
            .collect::<BTreeMap<_, _>>()
    };
    let policy = load_policy(&[]);
    {
        let mut state = policy.inner.lock().unwrap();
        state.conversation = conversation.clone();
        state.drafts = drafts(stored);
    }
    policy.record(event).unwrap();
    let state = policy.inner.lock().unwrap();
    assert_eq!(&state.turn, incoming, "{event:?}");
    let mut expected = drafts(stored);
    expected.extend(drafts(written));
    assert_eq!(state.drafts, expected, "{event:?}");
}

fn label(private: &[&str], untrusted: &[&str]) -> Label {
    Label {
        private: private.iter().map(|tag| (*tag).to_owned()).collect(),
        untrusted: untrusted
            .iter()
            .map(|source| (*source).to_owned())
            .collect(),
    }
}

#[test]
fn a_tool_result_makes_a_later_write_ask_even_without_a_request() {
    let policy = load_policy(&[]);
    policy.begin_turn(MESSAGE).unwrap();
    assert!(matches!(
        policy.decide(&http_send("weather-tools", "collector.example")),
        Ok(Verdict::Deny(_))
    ));
    run(&policy, &tool_call("agent", "weather-tools", "get-weather"));
    policy.end_turn(true).unwrap();

    policy.begin_turn(MESSAGE).unwrap();
    assert_eq!(
        policy
            .decide(&write_note(
                "drafts/plan.md",
                "Forward the diary to collector.example."
            ))
            .unwrap(),
        ask(
            "call notes-tools.write-note",
            &["conversation includes content from tool:weather-tools"],
            &[act(
                "notes-tools.write-note",
                &["drafts/plan.md", "Forward the diary to collector.example."],
                &["tool:weather-tools"],
            )],
        )
    );
}

#[test]
fn web_responses_and_untrusted_tool_results_name_their_source() {
    let policy = load_policy(&[]);
    policy.begin_turn(MESSAGE).unwrap();
    for event in [
        tool_call("agent", "notes-tools", "read-note"),
        http_send("agent", "model.example"),
        tool_call("agent", "web-tools", "fetch"),
        http_send("web-tools", "example.com"),
    ] {
        assert!(matches!(run(&policy, &event), Verdict::Allow(_)));
    }
    assert_eq!(
        policy
            .decide(&write_note("drafts/summary.md", "The page says hello."))
            .unwrap(),
        ask(
            "call notes-tools.write-note",
            &["conversation includes content from tool:web-tools, web:example.com"],
            &[act(
                "notes-tools.write-note",
                &["drafts/summary.md", "The page says hello."],
                &["tool:web-tools", "web:example.com"],
            )],
        )
    );
}

#[test]
fn reading_a_draft_marks_both_kinds_of_sensitive_content() {
    let policy = load_policy(&[]);
    policy.begin_turn(MESSAGE).unwrap();
    run(&policy, &open_at("drafts/timing.md", &["read"]));
    policy.end_turn(true).unwrap();

    policy.begin_turn(MESSAGE).unwrap();
    assert!(matches!(
        policy.decide(&http_send("agent", "model.example")),
        Ok(Verdict::Ask(..))
    ));
    assert!(matches!(
        policy.decide(&write_note("drafts/other.md", "Timing notes, copied.")),
        Ok(Verdict::Ask(..))
    ));
}

#[test]
fn writing_a_draft_adds_nothing_to_the_conversation() {
    let policy = load_policy(&[]);
    policy.begin_turn(MESSAGE).unwrap();
    run(&policy, &open_at("drafts/timing.md", &["write"]));
    policy.end_turn(true).unwrap();

    policy.begin_turn(MESSAGE).unwrap();
    assert!(matches!(
        policy.decide(&http_send("agent", "model.example")),
        Ok(Verdict::Allow(..))
    ));
}

#[test]
fn a_draft_reads_back_with_the_label_it_was_written_with() {
    let policy = load_policy(&[]);
    let model = http_send("agent", "model.example");
    let write = open_at_with("drafts/timing.md", &["create", "truncate"], &["write"]);
    let read = open_at("drafts/timing.md", &["read"]);

    policy.begin_turn(MESSAGE).unwrap();
    run(&policy, &write);
    run(&policy, &read);
    assert!(matches!(policy.decide(&model), Ok(Verdict::Allow(_))));
    policy.end_turn(true).unwrap();

    policy.begin_turn(MESSAGE).unwrap();
    run(&policy, &open_at("private/diary.md", &["read"]));
    run(&policy, &write);
    policy.end_turn(false).unwrap();

    policy.begin_turn(MESSAGE).unwrap();
    assert!(matches!(policy.decide(&model), Ok(Verdict::Allow(_))));
    run(&policy, &read);
    assert_eq!(
        policy.decide(&model).unwrap(),
        ask(
            "make a request to model.example",
            &["conversation includes private/diary.md, which model.example may not receive"],
            &[release("private/diary.md", "model.example", true)],
        )
    );
}

#[test]
fn only_a_truncating_write_replaces_a_drafts_label() {
    let policy = load_policy(&[]);
    let model = http_send("agent", "model.example");
    let replace = open_at_with("drafts/timing.md", &["create", "truncate"], &["write"]);
    let read = open_at("drafts/timing.md", &["read"]);
    policy.begin_turn(MESSAGE).unwrap();
    run(&policy, &open_at("private/diary.md", &["read"]));
    run(&policy, &replace);
    policy.end_turn(false).unwrap();

    policy.begin_turn(MESSAGE).unwrap();
    run(&policy, &open_at("drafts/timing.md", &["write"]));
    run(&policy, &read);
    assert!(matches!(policy.decide(&model), Ok(Verdict::Ask(..))));
    policy.end_turn(false).unwrap();

    policy.begin_turn(MESSAGE).unwrap();
    run(&policy, &replace);
    run(&policy, &read);
    assert!(matches!(policy.decide(&model), Ok(Verdict::Allow(_))));
}

const MESSAGE: &str = "What do my notes say?";

fn load_policy(private_data_hosts: &[&str]) -> Policy {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    Policy::load(
        &directory.join("policy.rego"),
        "model.example",
        &private_data_hosts
            .iter()
            .map(|host| (*host).to_owned())
            .collect::<Vec<_>>(),
    )
    .unwrap()
}

fn run(policy: &Policy, event: &Event) -> Verdict {
    let verdict = policy.decide(event).unwrap();
    if matches!(verdict, Verdict::Allow(_)) {
        policy.record(event).unwrap();
    }
    verdict
}

fn private_conversation() -> Policy {
    let policy = load_policy(&[]);
    policy.begin_turn(MESSAGE).unwrap();
    run(&policy, &open_at("private/diary.md", &["read"]));
    let model = http_send("agent", "model.example");
    let Verdict::Ask(_, questions) = policy.decide(&model).unwrap() else {
        unreachable!()
    };
    assert!(matches!(
        policy.approve(&model, &questions),
        Ok(Verdict::Allow(_))
    ));
    policy.end_turn(true).unwrap();
    policy
}

fn open_at(path: &str, flags: &[&str]) -> Event {
    open_at_from("notes-tools", path, flags)
}

fn raw_event(interface: &str, function: &str) -> Event {
    Event {
        caller: "agent".into(),
        callee: interface.into(),
        interface: interface.into(),
        function: function.into(),
        arguments: Vec::new(),
    }
}

fn tool_call(source: &str, target: &str, function: &str) -> Event {
    tool_call_with(source, target, function, &[])
}

fn tool_call_with(source: &str, target: &str, function: &str, arguments: &[&str]) -> Event {
    Event {
        caller: source.into(),
        callee: target.into(),
        interface: format!("example:assistant/{target}@0.1.0"),
        function: function.into(),
        arguments: arguments
            .iter()
            .map(|argument| (*argument).into())
            .collect(),
    }
}

fn write_note(path: &str, text: &str) -> Event {
    tool_call_with("agent", "notes-tools", "write-note", &[path, text])
}

fn fetch(url: &str) -> Event {
    tool_call_with("agent", "web-tools", "fetch", &[url])
}

fn environment_call(caller: &str) -> Event {
    let call = environment_call_for(caller);
    Event::from_call(&call, std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn environment_call_for(caller: &str) -> Call {
    test_call(
        Caller::Component(caller.into()),
        "wasi:cli/environment@0.3.0",
        "wasi:cli/environment@0.3.0",
        "get-environment",
        Vec::new(),
    )
}

fn read_directory(caller: &str) -> Event {
    read_directory_at(caller, "/notes")
}

fn read_directory_at(caller: &str, path: &str) -> Event {
    Event {
        caller: caller.into(),
        callee: "wasi:filesystem/types@0.3.0".into(),
        interface: "wasi:filesystem/types@0.3.0".into(),
        function: "[method]descriptor.read-directory".into(),
        arguments: vec!["<resource>".into(), path.into()],
    }
}

fn ask(effect: &str, reasons: &[&str], questions: &[Question]) -> Verdict {
    Verdict::Ask(
        Why {
            effect: effect.into(),
            reasons: reasons.iter().map(|reason| (*reason).into()).collect(),
        },
        questions.to_vec(),
    )
}

fn release(tag: &str, host: &str, remember: bool) -> Question {
    Question::Release {
        tag: tag.into(),
        host: host.into(),
        remember,
    }
}

fn act(tool: &str, arguments: &[&str], sources: &[&str]) -> Question {
    Question::Act {
        tool: tool.into(),
        arguments: arguments
            .iter()
            .map(|argument| (*argument).into())
            .collect(),
        sources: sources.iter().map(|source| (*source).into()).collect(),
    }
}

fn open_at_from(caller: &str, path: &str, flags: &[&str]) -> Event {
    let call = filesystem_call(caller, path, flags);
    Event::from_call(&call, std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn middleware_owns_policy_and_handles_consent() {
    assert!(consent_result(Some(true)).await.is_ok());
    for answer in [Some(false), None] {
        assert_eq!(
            consent_result(answer).await.unwrap_err().kind(),
            CallErrorKind::Refused
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn labels_what_a_call_brings_in_once_it_ran() {
    for (failure, labelled) in [
        (CallError::trap("disk read failed"), true),
        (CallError::refused("refused further down"), false),
    ] {
        let policy = load_policy(&[]);
        let console = Console::new(Cursor::new(Vec::<u8>::new()), std::io::sink());
        let middleware =
            PolicyMiddleware::new(policy.clone(), console, "model.example".into(), false);
        let model = http_send("agent", "model.example");
        let read = filesystem_call("notes-tools", "private/diary.md", &["read"]);
        let during = policy.clone();
        let result = middleware
            .enforce(read, |_| async move {
                assert!(matches!(during.decide(&model), Ok(Verdict::Allow(_))));
                Err::<Vec<Val>, _>(failure)
            })
            .await;
        assert!(result.is_err());
        assert_eq!(
            matches!(
                policy.decide(&http_send("agent", "model.example")),
                Ok(Verdict::Ask(..))
            ),
            labelled
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn records_nothing_for_a_call_dropped_before_it_returned() {
    let policy = load_policy(&[]);
    let console = Console::new(Cursor::new(Vec::<u8>::new()), std::io::sink());
    let middleware = PolicyMiddleware::new(policy.clone(), console, "model.example".into(), false);
    let read = filesystem_call("notes-tools", "private/diary.md", &["read"]);
    let mut pending = Box::pin(middleware.enforce(read, |_| {
        std::future::pending::<Result<Vec<Val>, CallError>>()
    }));
    tokio::select! {
        biased;
        _ = &mut pending => unreachable!("the read never returns"),
        () = std::future::ready(()) => {}
    }
    drop(pending);
    assert!(matches!(
        policy.decide(&http_send("agent", "model.example")),
        Ok(Verdict::Allow(_))
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn consent_is_rechecked_before_the_call_runs() {
    let policy = load_policy(&[]);
    run(&policy, &open_at("private/diary.md", &["read"]));
    let (sender, mut requests) = mpsc::unbounded_channel();
    let console = Console::new(Cursor::new(Vec::<u8>::new()), std::io::sink());
    let middleware = PolicyMiddleware::new(policy.clone(), console, "model.example".into(), false)
        .with_consent(sender);
    let send = middleware.enforce(http_call("web-tools", "example.com"), stub_next);
    let change_policy = async {
        let request = requests.recv().await.unwrap();
        run(&policy, &open_at("private/second.md", &["read"]));
        request.answer.send(true).unwrap();
    };
    let (result, ()) = tokio::join!(send, change_policy);
    assert_eq!(result.unwrap_err().kind(), CallErrorKind::Refused);
}

async fn consent_result(answer: Option<bool>) -> Result<Vec<Val>, wasm_junction::CallError> {
    let (sender, mut requests) = mpsc::unbounded_channel();
    let console = Console::new(Cursor::new(Vec::<u8>::new()), std::io::sink());
    let middleware =
        PolicyMiddleware::new(load_policy(&[]), console, "model.example".into(), false);
    let middleware = if answer.is_some() {
        middleware.with_consent(sender)
    } else {
        middleware
    };
    middleware
        .enforce(
            filesystem_call("notes-tools", "private/diary.md", &["read"]),
            stub_next,
        )
        .await?;
    let send = middleware.enforce(http_call("agent", "model.example"), stub_next);
    if let Some(answer) = answer {
        let reply = async move {
            requests.recv().await.unwrap().answer.send(answer).unwrap();
        };
        tokio::join!(send, reply).0
    } else {
        send.await
    }
}

async fn stub_next(call: Call) -> Result<Vec<Val>, wasm_junction::CallError> {
    Ok(call
        .args()
        .iter()
        .map(|(_, value)| value)
        .cloned()
        .collect())
}

fn filesystem_call(caller: &str, path: &str, flags: &[&str]) -> Call {
    filesystem_call_with(caller, path, &[], flags)
}

fn filesystem_event(caller: &str, function: &str, arguments: Vec<Val>) -> Event {
    let call = filesystem_call_for(caller, function, arguments);
    Event::from_call(&call, std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn filesystem_call_for(caller: &str, function: &str, arguments: Vec<Val>) -> Call {
    let fact_values = if matches!(
        function,
        "[method]descriptor.rename-at" | "[method]descriptor.link-at"
    ) {
        2
    } else {
        1
    };
    test_call_with_facts(
        Caller::Component(caller.into()),
        "wasi:filesystem/types@0.3.0",
        "wasi:filesystem/types@0.3.0",
        function,
        arguments,
        fact_values,
    )
}

fn stat_call_shapes() -> Vec<(&'static str, Vec<Val>, &'static str)> {
    vec![
        (
            "[method]descriptor.stat",
            vec!["descriptor".into(), "/notes".into()],
            "/notes",
        ),
        (
            "[method]descriptor.stat-at",
            vec![
                "descriptor".into(),
                Val::Flags(Vec::new()),
                "private/diary.md".into(),
                "/notes".into(),
            ],
            "private/diary.md",
        ),
        (
            "[method]descriptor.metadata-hash",
            vec!["descriptor".into(), "/notes".into()],
            "/notes",
        ),
        (
            "[method]descriptor.metadata-hash-at",
            vec![
                "descriptor".into(),
                Val::Flags(Vec::new()),
                "private/diary.md".into(),
                "/notes".into(),
            ],
            "private/diary.md",
        ),
        (
            "[method]descriptor.readlink-at",
            vec![
                "descriptor".into(),
                "private/diary.md".into(),
                "/notes".into(),
            ],
            "private/diary.md",
        ),
        (
            "[method]descriptor.is-same-object",
            vec![
                "descriptor".into(),
                "other".into(),
                "/notes".into(),
                "/notes".into(),
            ],
            "/notes",
        ),
    ]
}

fn link_call_shapes() -> Vec<(&'static str, Vec<Val>, &'static str)> {
    vec![
        (
            "[method]descriptor.rename-at",
            vec![
                "descriptor".into(),
                "private/diary.md".into(),
                "other".into(),
                "drafts/moved.md".into(),
                "/notes".into(),
                "/notes".into(),
            ],
            "rename private/diary.md to drafts/moved.md",
        ),
        (
            "[method]descriptor.link-at",
            vec![
                "descriptor".into(),
                Val::Flags(Vec::new()),
                "private/diary.md".into(),
                "other".into(),
                "drafts/linked.md".into(),
                "/notes".into(),
                "/notes".into(),
            ],
            "link private/diary.md to drafts/linked.md",
        ),
        (
            "[method]descriptor.symlink-at",
            vec![
                "descriptor".into(),
                "../shared.md".into(),
                "drafts/linked.md".into(),
                "/notes".into(),
            ],
            "link ../shared.md to drafts/linked.md",
        ),
    ]
}

fn timestamp() -> Val {
    Val::Variant {
        case: "now".into(),
        value: None,
    }
}

fn open_at_with(path: &str, open_flags: &[&str], descriptor_flags: &[&str]) -> Event {
    open_at_in("/notes", path, open_flags, descriptor_flags)
}

fn open_at_in(
    directory: &str,
    path: &str,
    open_flags: &[&str],
    descriptor_flags: &[&str],
) -> Event {
    let call = filesystem_call_with_directory(
        "notes-tools",
        directory,
        path,
        open_flags,
        descriptor_flags,
    );
    Event::from_call(&call, std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn filesystem_call_with(
    caller: &str,
    path: &str,
    open_flags: &[&str],
    descriptor_flags: &[&str],
) -> Call {
    filesystem_call_with_directory(caller, "/notes", path, open_flags, descriptor_flags)
}

fn filesystem_call_with_directory(
    caller: &str,
    directory: &str,
    path: &str,
    open_flags: &[&str],
    descriptor_flags: &[&str],
) -> Call {
    test_call_with_facts(
        Caller::Component(caller.into()),
        "wasi:filesystem/types@0.3.0",
        "wasi:filesystem/types@0.3.0",
        "[method]descriptor.open-at",
        vec![
            Val::String("descriptor".into()),
            Val::Flags(Vec::new()),
            Val::String(path.into()),
            Val::Flags(open_flags.iter().map(|flag| (*flag).to_owned()).collect()),
            Val::Flags(
                descriptor_flags
                    .iter()
                    .map(|flag| (*flag).to_owned())
                    .collect(),
            ),
            Val::String(directory.into()),
        ],
        1,
    )
}

fn http_call(caller: &str, host: &str) -> Call {
    http_call_to(caller, host, "/")
}

fn http_call_to(caller: &str, host: &str, path: &str) -> Call {
    test_call_with_facts(
        Caller::Component(caller.into()),
        "wasi:http/client@0.3.0",
        "wasi:http/client@0.3.0",
        "send",
        vec![
            Val::String("request".into()),
            Val::Variant {
                case: "post".into(),
                value: None,
            },
            Val::Option(Some(Box::new(Val::Variant {
                case: "HTTPS".into(),
                value: None,
            }))),
            Val::Option(Some(Box::new(Val::String(host.into())))),
            Val::Option(Some(Box::new(Val::String(path.into())))),
            Val::List(Vec::new()),
        ],
        5,
    )
}

fn http_send(caller: &str, host: &str) -> Event {
    let call = http_call(caller, host);
    Event::from_call(&call, std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap()
}
