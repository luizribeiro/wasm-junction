wit_bindgen::generate!({
    path: "../wit",
    world: "filesystem-fixture",
    generate_all,
});

struct Component;

impl exports::test::wasi_reload::probe::Guest for Component {
    fn read() -> String {
        use crate::wasi::filesystem::types::{DescriptorFlags, OpenFlags, PathFlags};

        let _ = crate::wasi::cli::environment::get_environment();
        let Some((directory, _)) = crate::wasi::filesystem::preopens::get_directories()
            .into_iter()
            .find(|(_, path)| path == "/notes")
        else {
            return String::new();
        };
        let Ok(file) = directory.open_at(
            PathFlags::empty(),
            "note.txt",
            OpenFlags::empty(),
            DescriptorFlags::READ,
        ) else {
            return String::new();
        };
        let Ok((contents, _)) = file.read(64 * 1024, 0) else {
            return String::new();
        };
        String::from_utf8(contents).unwrap_or_default()
    }
}

export!(Component);
