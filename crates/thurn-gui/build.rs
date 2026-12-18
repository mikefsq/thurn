fn main() {
    // Cargo features are additive. The default feature can be requested even
    // where the target-specific WebKitGTK dependency is unavailable.
    println!("cargo:rustc-check-cfg=cfg(has_webkit)");
    println!("cargo:rustc-check-cfg=cfg(has_html_view)");
    println!("cargo:rustc-check-cfg=cfg(has_blitz)");
    if cfg!(feature = "blitz") && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-cfg=has_blitz");
        println!("cargo:rustc-cfg=has_html_view");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        if cfg!(feature = "webview2") {
            println!("cargo:rustc-cfg=has_html_view");
        }
        return;
    }
    if cfg!(feature = "webkit") {
        println!("cargo:rustc-cfg=has_html_view");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        #[cfg(target_os = "macos")]
        {
            println!("cargo:rerun-if-changed=src/macos.m");
            cc::Build::new()
                .file("src/macos.m")
                .flag("-fobjc-arc")
                .compile("thurn_macos");
            println!("cargo:rustc-link-lib=framework=AppKit");
            println!("cargo:rustc-link-lib=framework=UserNotifications");
            if cfg!(feature = "webkit") {
                println!("cargo:rerun-if-changed=src/macos_html.m");
                cc::Build::new()
                    .file("src/macos_html.m")
                    .flag("-fobjc-arc")
                    .compile("thurn_html");
                println!("cargo:rustc-link-lib=framework=WebKit");
            }
        }
        // libical is linked directly by vcalendar.rs. Homebrew's lib directory
        // isn't on the macOS linker's default search path.
        println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
        println!("cargo:rerun-if-env-changed=PKG_CONFIG");
        let output = std::process::Command::new(
            std::env::var_os("PKG_CONFIG").unwrap_or_else(|| "pkg-config".into()),
        )
        .args(["--variable=libdir", "libical"])
        .output()
        .expect("pkg-config is required to locate libical");
        let dir = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success() && !dir.trim().is_empty(),
            "Install libical and check PKG_CONFIG_PATH"
        );
        println!("cargo:rustc-link-search=native={}", dir.trim());
    } else if cfg!(feature = "webkit") {
        println!("cargo:rustc-cfg=has_webkit");
    }
}
