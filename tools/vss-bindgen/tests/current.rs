use std::path::Path;

fn read_normalised(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

// Keep this in the default suite so a change to the generator and a stale
// checked-in file fail together. Exact source comparison also checks formatting
// and requires rustfmt from the active toolchain.
#[test]
fn bindings_are_current() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let bindings = dir.join("bindings.rs");
    let names = dir.join("hresult_names.rs");
    vss_bindgen::generate(&bindings, &names);
    assert!(
        read_normalised(&bindings) == read_normalised(&vss_bindgen::bindings_path()),
        "bindings.rs is stale: run `brokkr run vss-bindgen`"
    );
    assert!(
        read_normalised(&names) == read_normalised(&vss_bindgen::names_path()),
        "hresult_names.rs is stale: run `brokkr run vss-bindgen`"
    );
}
