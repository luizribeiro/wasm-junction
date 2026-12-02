//! Engine-neutral fixtures shared by wasm-junction engine implementations.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod cancel;
mod consent;
mod evolve;
mod hooks;
mod host;
mod host_values;
mod instantiations;
mod parked;
mod relink;
mod reload;
mod resources;
mod rewrite;
mod runner;
mod settlement;
mod stream_host;
mod stream_lifecycle;
mod trace;
mod unavailable;
mod unloaded;
mod value_stream_host;
mod within;

wasm_junction::bindgen!({ path: "wit" });

mod stream_bindings {
    wasm_junction::bindgen!({ path: "stream-wit", interfaces: ["example:streams/host"] });
}

mod value_stream_bindings {
    wasm_junction::bindgen!({
        path: "value-stream-wit",
        interfaces: ["example:value-streams/host@0.1.0"]
    });
}

mod reload_bindings {
    wasm_junction::bindgen!({ path: "reload-wit", interfaces: ["example:reload/gate@0.1.0"] });
}

mod relink_bindings {
    wasm_junction::bindgen!({
        path: "relink-wit",
        interfaces: [
            "example:keys/gate@0.1.0",
            "example:keys/store@0.1.0",
            "example:keys/sessions@0.1.0",
            "example:keys/session-client@0.1.0"
        ]
    });
}

pub use cancel::{
    ReadJournal, run_dropped_call, run_dropped_session_holder, run_dropped_sessions_in_flight,
    run_dropped_stream_transfer, run_guest_abandoned_import, run_session_refused_after_opening,
};
pub use consent::ConsentGate;
pub use evolve::{
    run_incompatible_resource_versions, run_newer_guest_on_older_provider,
    run_older_guest_on_newer_provider, run_older_guest_with_newer_resources,
    run_typed_handles_across_releases,
};
pub use hooks::{PausedCall, ToolHost};
pub use host::{FixtureHost, RoutedHost, sample_note, sample_summary};
pub use host_values::{
    run_given_host_values, run_host_value_results_by_issuer, run_host_values_of_failed_calls,
    run_lent_host_values, run_returned_host_values, run_unconsumed_host_values,
};
pub use parked::{
    run_dropped_nested_call, run_many_parked_async_calls, run_many_parked_sync_calls,
    run_middleware_calling_the_app_while_a_call_waits,
};
pub use relink::{KeyStore, OpenGate, SessionKeys};
pub use reload::{ReloadGreeter, ReloadHost};
pub use resources::ResourceHost;
pub use rewrite::{run_rerouted_result_type, run_rewritten_result};
pub use runner::run_lifecycle_stress;
pub use runner::{
    Fixture, FixtureError, LifecycleStressShape, ResourceFixture, RoutedFixture, StreamFixture,
    run, run_chain_relink_then_unload, run_component_link_signature_mismatch, run_consent_gate,
    run_consumer_reload_signature_mismatch, run_cycle, run_default, run_dropped_reload,
    run_failed_relinks, run_failed_reloads, run_forced_break_and_heal, run_guest_resource_forgery,
    run_host_owned_resource_lending, run_lent_borrow_bound_to_issuer, run_name_reuse_during_call,
    run_pinned_caller_imports, run_pinned_import_signature, run_relink, run_relink_refusal,
    run_relink_signature_validation, run_reload, run_reload_all_atomicity,
    run_reload_between_imports, run_reload_function_shape_change, run_resource_refusal,
    run_resources, run_routed, run_session_bound_to_issuer, run_session_cleanup_after_link_removed,
    run_session_refusals_drop_at_issuer, run_session_signing, run_streams, run_typed_handles,
};
pub use settlement::run_settled_export_handles;
pub use stream_host::{PoisonHost, RetainHost, StreamHost};
pub use stream_lifecycle::{
    ForcedUnloadEnd, run_dropped_stream_reader_after_reload, run_stream_across_forced_unload,
};
pub use trace::{
    EXPECTED_CHAIN_RELINK_TRACE, EXPECTED_PINNED_RELOAD_TRACE, EXPECTED_RELINK_TRACE,
    EXPECTED_RELOAD_TRACE, EXPECTED_RESOURCE_REFUSAL_TRACE, EXPECTED_RESOURCE_TRACE,
    EXPECTED_ROUTED_TRACE, EXPECTED_STREAM_TRACE, EXPECTED_TRACE,
    EXPECTED_UNAVAILABLE_RESOURCE_TRACE, EXPECTED_UNAVAILABLE_TRACE, Trace,
};
pub use unavailable::{run_unavailable_interface, run_unavailable_resources};
pub use unloaded::{
    run_dropped_call_into_a_reloaded_component,
    run_forced_reload_while_parked_before_instantiation, run_many_parked_async_calls_then_unload,
    run_many_parked_sync_calls_then_unload, run_parked_hop_keeps_its_link_across_a_relink,
    run_parked_hop_to_unloaded_component, run_parked_host_call_to_unloaded_component,
    run_reload_while_parked_before_instantiation, run_stored_next_after_outer_drop,
    run_stored_next_after_outer_drop_and_unload,
};
pub use value_stream_host::ValueStreamHost;
pub use within::{
    run_dropped_call_awaited_by_a_provider, run_dropped_call_cancelling_a_kept_nested_call,
    run_provider_continuing_its_invocation, run_provider_starting_a_fresh_invocation,
};

/// The fixture's types-only interface.
pub const TYPES: &str = types::INTERFACE;
/// The fixture's imported host interface.
pub const NOTES: &str = notes::INTERFACE;
/// The fixture's exported plugin interface.
pub const SUMMARIZER: &str = summarizer::INTERFACE;
/// The routed fixture's imported host interface.
pub const DECORATION: &str = decoration::INTERFACE;
/// The interface exported by the component that gives up on a note read.
pub const ABANDONER: &str = abandoner::INTERFACE;
/// The interface exported by the routed fixture's translator.
pub const TRANSLATOR: &str = translator::INTERFACE;
/// The interface exported by the routed fixture's writer.
pub const WRITER: &str = writer::INTERFACE;
/// The first exported interface in the cyclic fixture.
pub const CYCLE_A: &str = cycle_a::INTERFACE;
/// The second exported interface in the cyclic fixture.
pub const CYCLE_B: &str = cycle_b::INTERFACE;
/// The host-resource fixture's imported interface.
pub const RESOURCE_HOST: &str = "example:resources/host@1.0.0";
/// The host-resource fixture's exported interface.
pub const RESOURCE_CLIENT: &str = "example:resources/client@1.0.0";
/// The resource fixture that attempts a method call with an unheld handle.
pub const RESOURCE_FORGER: &str = "example:resources/forger@1.0.0";
/// The byte-stream fixture's imported host interface.
pub const STREAM_HOST: &str = "example:streams/host@0.1.0";
/// The byte-stream fixture's exported interface.
pub const STREAM_PROBE: &str = "example:streams/probe@0.1.0";
/// The value-stream fixture's imported host interface.
pub const VALUE_STREAM_HOST: &str = "example:value-streams/host@0.1.0";
/// The value-stream fixture's exported interface.
pub const VALUE_STREAM_PROBE: &str = "example:value-streams/probe@0.1.0";
/// The named-value stream fixture's exported interface.
pub const NAMED_VALUE_STREAM_PROBE: &str = "example:named-value-streams/probe@0.1.0";
/// The reload fixture's host gate interface.
pub const RELOAD_GATE: &str = "example:reload/gate@0.1.0";
/// The interface replaced by a breaking reload.
pub const RELOAD_GREETER: &str = "example:reload/greeter@0.1.0";
/// The reload fixture's routed caller interface.
pub const RELOAD_WRITER: &str = "example:reload/writer@0.1.0";
/// The gate interface imported by the relink fixtures.
pub const KEY_GATE: &str = "example:keys/gate@0.1.0";
/// The interface imported by the relink fixture.
pub const KEY_STORE: &str = "example:keys/store@0.1.0";
/// The interface exported by the relink fixture.
pub const KEY_SUMMARIES: &str = "example:keys/summaries@0.1.0";
/// The session-issuing interface imported by the session signer.
pub const SESSION_KEYS: &str = "example:keys/sessions@0.1.0";
/// The interface exported by the session signer.
pub const SESSION_CLIENT: &str = "example:keys/session-client@0.1.0";
/// The dispatch fixture's imported host interface.
pub const DISPATCH_PINGER: &str = "example:dispatch/pinger@0.1.0";
/// The dispatch fixture's exported loop interface.
pub const DISPATCH_RUNNER: &str = "example:dispatch/runner@0.1.0";
/// The interface exported by the guest-trap fixture.
pub const TRAP_PROBE: &str = "example:traps/probe@0.1.0";
/// The user interface the assistant fixture imports.
pub const ASSISTANT_UI: &str = "example:assistant/ui@0.1.0";
/// The tasks the assistant fixture exports.
pub const ASSISTANT_TASKS: &str = "example:assistant/tasks@0.1.0";

#[derive(Clone, Copy)]
pub(crate) struct SessionId(pub u32);
#[derive(Clone, Copy)]
pub(crate) struct TranslatorHop;

/// Returns the notes-summary fixture component.
#[must_use]
pub fn component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/notes-summary.wasm"))
}

/// Returns a component with exports that raise common guest traps.
#[must_use]
pub fn trap_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/trap-component.wasm"))
}

/// Returns the fixture that repeatedly calls a plain host import.
#[must_use]
pub fn dispatch_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/dispatch.wasm"))
}

/// Returns a component that gives up on a note read it started and reads another note instead.
#[must_use]
pub fn abandoner_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/abandoner.wasm"))
}

/// Returns the routed fixture's translator component.
#[must_use]
pub fn translator_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/translator.wasm"))
}

/// Returns the replacement translator used by lifecycle stress scenarios.
#[must_use]
pub fn translator_v2_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/translator-v2.wasm"))
}

/// Returns the routed fixture's writer component.
#[must_use]
pub fn writer_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/writer.wasm"))
}

/// Returns the first component in the cyclic routed-call fixture.
#[must_use]
pub fn cycle_a_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/cycle-a.wasm"))
}

/// Returns the replacement generation for the first cyclic component.
#[must_use]
pub fn cycle_a_v2_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/cycle-a-v2.wasm"))
}

/// Returns the second component in the cyclic routed-call fixture.
#[must_use]
pub fn cycle_b_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/cycle-b.wasm"))
}

/// Returns an assistant that summarises its inbox without its user interface, and whose other
/// tasks use it.
#[must_use]
pub fn assistant_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/assistant.wasm"))
}

/// Returns the component that imports and uses a host resource.
#[must_use]
pub fn resource_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/resource-client.wasm"))
}

/// Returns a component that attempts to use an unheld guest resource handle.
#[must_use]
pub fn resource_forger_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/resource-forger.wasm"))
}

/// Returns a component that defines and exports a guest-owned resource.
#[must_use]
pub fn owned_resource_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/owned-resource.wasm"))
}

/// Returns the hook that rules on paused tool calls its host lends or gives it.
#[must_use]
pub fn hook_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/hook.wasm"))
}

/// Returns a hook that forges a paused call, and steals or keeps one it borrows.
#[must_use]
pub fn hook_tricks_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/hook-tricks.wasm"))
}

/// Returns a hook whose instance traps while it starts, so no call reaches its guest.
#[must_use]
pub fn unstartable_hook_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/unstartable-hook.wasm"))
}

/// Returns the component that exchanges resource streams with its host.
#[must_use]
pub fn resource_stream_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/resource-stream.wasm"))
}

/// Returns the component that exchanges byte streams with its host.
#[must_use]
pub fn stream_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/streams.wasm"))
}

/// Returns the component that exchanges value streams with its host.
#[must_use]
pub fn value_stream_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/value-streams.wasm"))
}

/// Returns the component that echoes streams of records.
#[must_use]
pub fn named_value_stream_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/named-value-streams.wasm"))
}

/// Returns the first reload fixture generation.
#[must_use]
pub fn reload_v1_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/reload-v1.wasm"))
}

/// Returns the second reload fixture generation.
#[must_use]
pub fn reload_v2_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/reload-v2.wasm"))
}

/// Returns the third reload fixture generation.
#[must_use]
pub fn reload_v3_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/reload-v3.wasm"))
}

/// Returns a reload fixture generation without the greeter interface.
#[must_use]
pub fn reload_breaking_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/reload-breaking.wasm"))
}

/// Returns a reload fixture with an incompatible greeter function shape.
#[must_use]
pub fn reload_shape_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/reload-shape.wasm"))
}

/// Returns a writer fixture that imports an incompatible greeter function shape.
#[must_use]
pub fn reload_shape_writer_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/reload-shape-writer.wasm"))
}

/// Returns the reload fixture's routed caller.
#[must_use]
pub fn reload_writer_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/reload-writer.wasm"))
}

/// Returns the relink fixture's summariser.
#[must_use]
pub fn relink_summariser_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/relink-summariser.wasm"))
}

/// Returns a summariser whose `store@0.1.2` signing call takes a length limit.
#[must_use]
pub fn relink_summariser_v2_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/relink-summariser-v2.wasm"))
}

/// Returns a summariser built against `example:evolve@0.5.0`.
#[must_use]
pub fn evolve_summariser_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/evolve-summariser.wasm"))
}

/// Returns a summariser that calls the `count` function added in `example:evolve@0.5.1`.
#[must_use]
pub fn evolve_counter_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/evolve-counter.wasm"))
}

/// Returns a summariser that calls the `body` method added in `example:evolve@0.5.1`.
#[must_use]
pub fn evolve_reader_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/evolve-reader.wasm"))
}

/// Returns the signer that holds a host session across a gate.
#[must_use]
pub fn session_signer_component() -> &'static [u8] {
    include_bytes!(concat!(env!("OUT_DIR"), "/session-signer.wasm"))
}

#[cfg(test)]
mod tests {
    use wasm_junction::Component;

    use super::*;

    #[test]
    fn component_has_only_declared_component_imports() {
        let component = Component::from_bytes(component()).unwrap();
        assert_eq!(component.imports(), [NOTES]);
        assert_eq!(
            wasm_junction::__engine::component_type_imports(&component),
            [TYPES]
        );
        assert_eq!(component.exports(), [SUMMARIZER]);
    }

    #[test]
    fn routed_components_have_complementary_interfaces() {
        let translator = Component::from_bytes(translator_component()).unwrap();
        assert_eq!(translator.imports(), [DECORATION]);
        assert_eq!(translator.exports(), [TRANSLATOR]);
        let writer = Component::from_bytes(writer_component()).unwrap();
        assert_eq!(writer.imports(), [TRANSLATOR]);
        assert_eq!(writer.exports(), [WRITER]);
    }

    #[test]
    fn dispatch_component_has_one_import_and_one_export() {
        let component = Component::from_bytes(dispatch_component()).unwrap();
        assert_eq!(component.imports(), [DISPATCH_PINGER]);
        assert_eq!(component.exports(), [DISPATCH_RUNNER]);
    }

    #[test]
    fn cyclic_components_import_each_other() {
        let a = Component::from_bytes(cycle_a_component()).unwrap();
        assert_eq!(a.imports(), [CYCLE_B]);
        assert_eq!(a.exports(), [CYCLE_A]);
        let b = Component::from_bytes(cycle_b_component()).unwrap();
        assert_eq!(b.imports(), [CYCLE_A]);
        assert_eq!(b.exports(), [CYCLE_B]);
    }

    #[test]
    fn relink_summariser_imports_the_gate_and_key_store() {
        let component = Component::from_bytes(relink_summariser_component()).unwrap();
        assert_eq!(component.imports(), ["example:keys/gate@0.1.0", KEY_STORE]);
        assert_eq!(component.exports(), [KEY_SUMMARIES]);
    }

    #[test]
    fn evolve_summariser_imports_the_first_notes_release() {
        let component = Component::from_bytes(evolve_summariser_component()).unwrap();
        assert_eq!(component.imports(), ["example:evolve/notes@0.5.0"]);
        assert_eq!(component.exports(), ["example:evolve/plugin@0.5.0"]);
    }

    #[test]
    fn evolve_counter_and_reader_import_the_second_notes_release() {
        for bytes in [evolve_counter_component(), evolve_reader_component()] {
            let component = Component::from_bytes(bytes).unwrap();
            assert_eq!(component.imports(), ["example:evolve/notes@0.5.1"]);
            assert_eq!(component.exports(), ["example:evolve/plugin@0.5.1"]);
        }
    }

    #[test]
    fn session_signer_imports_the_gate_and_session_keys() {
        let component = Component::from_bytes(session_signer_component()).unwrap();
        assert_eq!(
            component.imports(),
            ["example:keys/gate@0.1.0", SESSION_KEYS]
        );
        assert_eq!(component.exports(), [SESSION_CLIENT]);
    }

    #[test]
    fn reload_writer_imports_the_gate_and_greeter() {
        let component = Component::from_bytes(reload_writer_component()).unwrap();
        assert_eq!(
            component.imports(),
            ["example:reload/gate@0.1.0", RELOAD_GREETER]
        );
        assert_eq!(component.exports(), [RELOAD_WRITER]);
    }

    #[test]
    fn reload_callable_generations_import_the_gate() {
        for bytes in [
            reload_v1_component(),
            reload_v2_component(),
            reload_v3_component(),
        ] {
            let component = Component::from_bytes(bytes).unwrap();
            assert_eq!(component.imports(), ["example:reload/gate@0.1.0"]);
        }
        assert!(
            Component::from_bytes(reload_breaking_component())
                .unwrap()
                .imports()
                .is_empty()
        );
    }

    #[test]
    fn resource_component_imports_only_the_host_resource() {
        let component = Component::from_bytes(resource_component()).unwrap();
        assert_eq!(component.imports(), [RESOURCE_HOST]);
        assert_eq!(component.exports(), [RESOURCE_CLIENT]);
    }

    #[test]
    fn assistant_component_imports_the_user_interface() {
        let component = Component::from_bytes(assistant_component()).unwrap();
        assert_eq!(component.imports(), [ASSISTANT_UI]);
        assert_eq!(component.exports(), [ASSISTANT_TASKS]);
    }

    #[test]
    fn resource_stream_component_uses_the_resource_interfaces() {
        let component = Component::from_bytes(resource_stream_component()).unwrap();
        assert_eq!(component.imports(), [RESOURCE_HOST]);
        assert_eq!(component.exports(), [RESOURCE_CLIENT]);
    }

    #[test]
    fn hook_component_imports_the_tools_it_rules_on() {
        let component = Component::from_bytes(hook_component()).unwrap();
        assert_eq!(component.imports(), [hooks::tools::INTERFACE]);
        assert_eq!(component.exports(), [hooks::hooks::INTERFACE]);
    }

    #[test]
    fn hook_tricks_component_imports_the_tools_it_abuses() {
        let component = Component::from_bytes(hook_tricks_component()).unwrap();
        assert_eq!(component.imports(), [hooks::tools::INTERFACE]);
        assert_eq!(component.exports(), [hooks::tricks::INTERFACE]);
    }

    #[test]
    fn stream_component_has_complementary_interfaces() {
        let component = Component::from_bytes(stream_component()).unwrap();
        assert_eq!(component.imports(), [STREAM_HOST]);
        assert_eq!(component.exports(), [STREAM_PROBE]);
    }

    #[test]
    fn value_stream_component_has_complementary_interfaces() {
        let component = Component::from_bytes(value_stream_component()).unwrap();
        assert_eq!(component.imports(), [VALUE_STREAM_HOST]);
        assert_eq!(component.exports(), [VALUE_STREAM_PROBE]);
    }

    #[test]
    fn named_value_stream_component_exports_its_probe() {
        let component = Component::from_bytes(named_value_stream_component()).unwrap();
        assert!(component.imports().is_empty());
        assert_eq!(component.exports(), [NAMED_VALUE_STREAM_PROBE]);
    }
}
