#[path = "build/oauth.rs"]
mod oauth;

fn main() {
    let root = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    let path = root.join(".cargo/oauth.local.toml");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build/oauth.rs");
    // Watch for creation too, without making every build dirty when the file is absent.
    let watch = if path.exists() { path.clone() } else if root.join(".cargo").exists() { root.join(".cargo") } else { root };
    println!("cargo:rerun-if-changed={}", watch.display());
    for name in oauth::NAMES { println!("cargo:rerun-if-env-changed={name}"); }
    let local = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => panic!("Cannot read .cargo/oauth.local.toml"),
    };
    let values = oauth::values(local.as_deref(), |name| std::env::var(name).ok())
        .unwrap_or_else(|message| panic!("{message}"));
    for (name, value) in values { println!("cargo:rustc-env={name}={value}"); }
}
