//! Call representation and typed-view tests.

mod support;

use support::{Delete, NOTES, Read, read_call};
use wasm_junction::{
    ArgErrorKind, Call, CallError, CallErrorKind, Caller, TypeError, TypedCall, Val,
};

#[derive(Debug, PartialEq)]
struct WasiSend {
    request: Val,
}

impl TypedCall for WasiSend {
    type Output = ();

    const INTERFACE: &'static str = "wasi:http/client@0.3.0";
    const FUNCTION: &'static str = "send";

    fn from_vals(values: &[Val]) -> Result<Self, TypeError> {
        let [request] = values else {
            return Err(TypeError::new("send expected one request"));
        };
        Ok(Self {
            request: request.clone(),
        })
    }

    fn into_vals(self) -> Vec<Val> {
        vec![self.request]
    }

    fn output((): Self::Output) -> Vec<Val> {
        Vec::new()
    }

    fn decode_output(values: &[Val]) -> Result<Self::Output, TypeError> {
        if values.is_empty() {
            Ok(())
        } else {
            Err(TypeError::new("send expected no results"))
        }
    }
}

#[test]
fn clone_preserves_call_metadata_and_arguments() {
    let call = read_call("daily");
    let clone = call.clone();
    assert_eq!(clone.caller(), call.caller());
    assert_eq!(clone.callee(), call.callee());
    assert_eq!(clone.interface(), call.interface());
    assert_eq!(clone.function(), call.function());
    assert!(clone.args().values().eq(call.args().values()));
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

    call.reroute(signature.clone()).unwrap();

    assert_eq!(call.function(), "delete");
    assert!(std::ptr::eq(call.signature(), signature.as_ref()));
    assert_eq!(call.callee(), "notebook");
    assert!(call.args().values().eq([&Val::from("daily")]));
}

#[test]
fn rerouting_rejects_arguments_for_another_signature() {
    let mut call = read_call("daily");
    let signature = std::sync::Arc::new(wasm_junction::Signature::new(
        NOTES,
        "delete",
        false,
        [(std::sync::Arc::from("id"), wasm_junction::ValType::U32)],
        None,
    ));

    let error = call.reroute(signature).unwrap_err();

    assert!(error.to_string().contains("argument id"));
    assert_eq!(call.function(), "read");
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
    let read = call.view::<Read>().unwrap().unwrap();
    assert_eq!(read.name, "daily");
    assert_eq!(read.into_vals(), vec![Val::from("daily")]);
}

#[test]
fn arguments_are_read_and_replaced_by_wit_name() {
    let mut call = read_call("daily");
    assert_eq!(call.args().get("name").unwrap(), &Val::from("daily"));
    assert_eq!(call.args().get_as::<String>("name").unwrap(), "daily");

    call.args_mut().set("name", "weekly").unwrap();

    assert_eq!(
        call.args().iter().collect::<Vec<_>>(),
        [("name", &Val::from("weekly"))]
    );
    let unknown = call.args().get("missing").unwrap_err();
    assert_eq!(unknown.kind(), ArgErrorKind::UnknownName);
    assert!(
        unknown
            .to_string()
            .contains("example:journal/notes@0.1.0.read: unknown argument `missing`")
    );
    assert_eq!(
        call.args_mut().set("missing", "value").unwrap_err().kind(),
        ArgErrorKind::UnknownName
    );
    let error = call.args_mut().set("name", Val::U32(7)).unwrap_err();
    assert_eq!(error.kind(), ArgErrorKind::TypeMismatch);
    assert!(error.to_string().contains("argument `name`"));
    assert!(error.to_string().contains("expected string, found u32"));
    assert_eq!(call.args().get("name").unwrap(), &Val::from("weekly"));
}

#[test]
fn named_access_reports_a_missing_declared_value() {
    let call = Call::new(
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

    assert_eq!(
        call.args().get("name").unwrap_err().kind(),
        ArgErrorKind::MissingValue
    );
}

#[test]
fn positional_iteration_retains_engine_added_values() {
    let call = Call::new(
        Caller::Host,
        "notebook",
        std::sync::Arc::new(wasm_junction::Signature::new(
            NOTES,
            "read",
            false,
            [(std::sync::Arc::from("name"), wasm_junction::ValType::String)],
            Some(wasm_junction::ValType::String),
        )),
        vec![Val::from("daily"), Val::from("/data")],
    );

    assert_eq!(call.args().iter().count(), 1);
    assert_eq!(call.args().values().count(), 2);
    assert_eq!(call.args().appended(), [Val::from("/data")]);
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
    let mut call = Call::new(
        Caller::Host,
        "notebook",
        std::sync::Arc::new(wasm_junction::Signature::new(
            NOTES,
            "read",
            false,
            [(std::sync::Arc::from("name"), wasm_junction::ValType::String)],
            Some(wasm_junction::ValType::String),
        )),
        vec![Val::from("daily"), Val::from("/data")],
    );
    assert_eq!(
        call.view::<Read>().unwrap(),
        Some(Read {
            name: String::from("daily")
        })
    );
    call.set_view(Read {
        name: String::from("weekly"),
    })
    .unwrap();
    assert!(
        call.args()
            .values()
            .eq([&Val::from("weekly"), &Val::from("/data")])
    );
    assert_eq!(call.args().appended(), [Val::from("/data")]);

    let unchanged = call.args().values().cloned().collect::<Vec<_>>();
    assert!(
        call.set_view(Delete {
            name: String::from("daily")
        })
        .is_err()
    );
    assert!(call.args().values().eq(&unchanged));
}

#[test]
fn typed_views_preserve_gated_wasi_context() {
    let request = Val::Resource(wasm_junction::Resource::__owned(
        WasiSend::INTERFACE,
        "request",
        7,
    ));
    let replacement = Val::Resource(wasm_junction::Resource::__owned(
        WasiSend::INTERFACE,
        "request",
        8,
    ));
    let appended = vec![
        Val::Variant {
            case: "post".to_owned(),
            value: None,
        },
        Val::Option(None),
        Val::Option(Some(Box::new(Val::from("example.test")))),
        Val::Option(Some(Box::new(Val::from("/notes")))),
        Val::List(Vec::new()),
    ];
    let signature = std::sync::Arc::new(wasm_junction::Signature::new(
        WasiSend::INTERFACE,
        WasiSend::FUNCTION,
        true,
        [(
            std::sync::Arc::from("request"),
            wasm_junction::ValType::Resource {
                interface: std::sync::Arc::from(WasiSend::INTERFACE),
                name: std::sync::Arc::from("request"),
                ownership: wasm_junction::ResourceOwnership::Own,
            },
        )],
        None,
    ));
    let mut values = vec![request.clone()];
    values.extend(appended.clone());
    let mut call = Call::new(Caller::Host, "http", signature, values);

    assert_eq!(call.view::<WasiSend>().unwrap(), Some(WasiSend { request }));
    call.set_view(WasiSend {
        request: replacement.clone(),
    })
    .unwrap();

    assert_eq!(call.args().get("request").unwrap(), &replacement);
    assert_eq!(call.args().appended(), appended);
}
