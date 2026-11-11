//! Component inspection tests.

mod support;

use wasm_junction::{Component, ComponentError};

fn component_bytes() -> Vec<u8> {
    support::component_bytes(
        r"
                package example:journal@0.1.0;
                interface notes { read: func(name: string) -> string; }
                interface summaries { summarize: func(text: string) -> string; }
                world plugin { import notes; export summaries; }
            ",
        "plugin",
    )
}

fn with_custom_section(mut bytes: Vec<u8>, name: &str, data: &[u8]) -> Vec<u8> {
    let payload_len = 1 + name.len() + data.len();
    assert!(payload_len < 128);
    bytes.extend([
        0,
        u8::try_from(payload_len).unwrap(),
        u8::try_from(name.len()).unwrap(),
    ]);
    bytes.extend(name.as_bytes());
    bytes.extend(data);
    bytes
}

#[test]
fn bytes_expose_versioned_interfaces_without_an_engine() {
    let bytes = with_custom_section(component_bytes(), "journal:needs", b"notes");
    let component = Component::from_bytes(bytes).unwrap().named("summarizer");

    assert_eq!(component.name(), Some("summarizer"));
    assert_eq!(component.imports(), ["example:journal/notes@0.1.0"]);
    assert_eq!(component.exports(), ["example:journal/summaries@0.1.0"]);
    assert_eq!(
        component.section("journal:needs"),
        Some(b"notes".as_slice())
    );
    assert_eq!(component.section("missing"), None);
}

#[test]
fn core_modules_and_malformed_bytes_are_rejected() {
    let module = Component::from_bytes(b"\0asm\x01\0\0\0".as_slice()).unwrap_err();
    assert!(matches!(module, ComponentError::CoreModule));

    let malformed = Component::from_bytes(b"not wasm".as_slice()).unwrap_err();
    let display = malformed.to_string();
    let ComponentError::Parse { message, offset } = malformed else {
        panic!("malformed bytes did not produce a parse error");
    };
    assert!(!message.is_empty());
    assert_eq!(offset, Some(0));
    assert!(display.contains(&message));
    assert!(display.contains("byte offset 0"));

    let without_offset = ComponentError::Parse {
        message: "invalid component section".into(),
        offset: None,
    };
    assert_eq!(
        without_offset.to_string(),
        "could not parse component: invalid component section"
    );
}

#[test]
fn file_stem_supplies_the_default_component_name() {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "wasm-junction-notebook-{}.wasm",
        std::process::id()
    ));
    std::fs::write(&path, component_bytes()).unwrap();

    let component = Component::from_file(&path).unwrap();
    std::fs::remove_file(&path).unwrap();

    assert_eq!(component.name(), path.file_stem().unwrap().to_str());
    assert_eq!(component.exports(), ["example:journal/summaries@0.1.0"]);
}
