//! Shared by all area crates. Crate name picks the ui file.
use std::{env, path::Path};

fn main() {
    let package = env::var("CARGO_PKG_NAME").unwrap();
    let area = package.strip_prefix("thurn-slint-ui-").unwrap();
    // Slint reports only absolute paths as dependencies.
    let ui = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("../../ui").canonicalize().unwrap();
    let source = ui.join(format!("{area}.slint"));
    // Tests find elements by ID.
    let config = slint_build::CompilerConfiguration::new().with_edition((1, 19)).with_debug_info(true);
    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("area.rs");
    let files = slint_build::compile_with_output_path(&source, out, config)
        .unwrap_or_else(|e| panic!("{}: {e}", source.display()));
    for file in files { println!("cargo:rerun-if-changed={}", file.display()); }
    println!("cargo:rerun-if-env-changed=SLINT_STYLE");
}
