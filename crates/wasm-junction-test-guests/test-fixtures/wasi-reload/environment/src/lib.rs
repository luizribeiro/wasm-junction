wit_bindgen::generate!({
    path: "../wit",
    world: "environment-fixture",
    generate_all,
});

struct Component;

impl exports::test::wasi_reload::probe::Guest for Component {
    fn read() -> String {
        crate::wasi::cli::environment::get_environment()
            .into_iter()
            .find_map(|(name, value)| (name == "NOTE").then_some(value))
            .unwrap_or_default()
    }
}

export!(Component);
