fn main() {
    #[cfg(target_os = "macos")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        cc::Build::new().file("src/macos.m").flag("-fobjc-arc").extra_warnings(false).compile("thurn_slint_macos");
        for framework in ["AppKit", "Network", "PDFKit", "UserNotifications"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
    println!("cargo:rerun-if-changed=src/macos.m");
}
