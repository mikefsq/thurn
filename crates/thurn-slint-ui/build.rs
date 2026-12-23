use std::{env, path::Path};

/// One generated file per area, so a build can leave the others out.
const AREAS: [&str; 7] = ["mail", "compose", "calendar", "tasks", "contacts", "settings", "tools"];

fn main() {
    let out = env::var("OUT_DIR").unwrap();
    // Tests find elements by ID.
    let config = || slint_build::CompilerConfiguration::new().with_edition((1, 19)).with_debug_info(true);
    for area in ["dialogs"].into_iter().chain(AREAS) {
        let on = area == "dialogs" || env::var_os(format!("CARGO_FEATURE_{}", area.to_uppercase())).is_some();
        if !on { continue; }
        let source = format!("ui/{area}.slint");
        let files = slint_build::compile_with_output_path(&source, Path::new(&out).join(format!("{area}.rs")), config())
            .unwrap_or_else(|e| panic!("{source}: {e}"));
        for file in files { println!("cargo:rerun-if-changed={}", file.display()); }
    }
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-env-changed=SLINT_STYLE");
}
