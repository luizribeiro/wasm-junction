//! Call representation and typed-view tests.

mod support;

use support::{Delete, NOTES, Read, read_call};
use wasm_junction::{Call, CallError, CallErrorKind, Caller, TypeError, TypedCall, Val};

#[test]
fn clone_preserves_call_metadata_and_arguments() {
    let call = read_call("daily");
    let clone = call.clone();
    assert_eq!(clone.caller, call.caller);
    assert_eq!(clone.callee, call.callee);
    assert_eq!(clone.interface, call.interface);
    assert_eq!(clone.function, call.function);
    assert_eq!(clone.args, call.args);
    assert!(std::ptr::eq(clone.signature(), call.signature()));
    assert_eq!(call.signature().function(), "read");
    assert_eq!(
        call.to_string(),
        "summarizer → notebook example:journal/notes@0.1.0.read"
    );
}

#[test]
fn routing_accessors_use_the_shared_signature() {
    let call = read_call("daily");

    assert_eq!(
        call.caller(),
        &Caller::Component(std::sync::Arc::from("summarizer"))
    );
    assert_eq!(call.callee(), "notebook");
    assert_eq!(call.interface(), NOTES);
    assert_eq!(call.function(), "read");
    assert_eq!(call.signature().function(), call.function());
}

#[test]
fn rerouting_replaces_the_function_signature() {
    let mut call = read_call("daily");
    let signature = std::sync::Arc::new(wasm_junction::Signature::new(
        NOTES,
        "delete",
        false,
        [(std::sync::Arc::from("name"), wasm_junction::ValType::String)],
        None,
    ));

    call.reroute(signature.clone());

    assert_eq!(call.function(), "delete");
    assert!(std::ptr::eq(call.signature(), signature.as_ref()));
    assert_eq!(call.callee(), "notebook");
    assert_eq!(call.args, [Val::from("daily")]);
}

#[test]
fn type_errors_become_boundary_traps() {
    let trap = CallError::from(TypeError::new("wrong argument shape"));
    assert_eq!(trap.kind(), CallErrorKind::Trap);
    assert_eq!(trap.to_string(), "wrong argument shape");
}

#[test]
fn typed_arguments_encode_and_decode() {
    let call = read_call("daily");
    let read = Read::from_vals(&call.args).unwrap();
    assert_eq!(read.name, "daily");
    assert_eq!(read.into_vals(), vec![Val::from("daily")]);
}

#[test]
fn typed_outputs_encode_and_decode() {
    let values = Read::output(String::from("buy tea"));
    assert_eq!(Read::decode_output(&values).unwrap(), "buy tea");
    assert!(Read::decode_output(&[]).is_err());
    assert!(Read::decode_output(&[Val::U32(3)]).is_err());
    Delete::decode_output(&Delete::output(())).unwrap();
}

#[test]
fn typed_views_decode_only_their_function() {
    let call = read_call("daily");
    assert_eq!(
        call.view::<Read>().unwrap(),
        Some(Read {
            name: String::from("daily")
        })
    );
    assert_eq!(call.view::<Delete>().unwrap(), None);

    let malformed = Call::new(
        Caller::Host,
        "notebook",
        std::sync::Arc::new(wasm_junction::Signature::new(
            NOTES,
            "read",
            false,
            [(std::sync::Arc::from("name"), wasm_junction::ValType::String)],
            Some(wasm_junction::ValType::String),
        )),
        Vec::new(),
    );
    assert!(malformed.view::<Read>().is_err());
}

#[test]
fn typed_views_rewrite_arguments_only_for_their_function() {
    let mut call = read_call("daily");
    call.set_view(Read {
        name: String::from("weekly"),
    })
    .unwrap();
    assert_eq!(call.args, vec![Val::from("weekly")]);

    let unchanged = call.args.clone();
    assert!(
        call.set_view(Delete {
            name: String::from("daily")
        })
        .is_err()
    );
    assert_eq!(call.args, unchanged);
}
