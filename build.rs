use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        // Layered child windows require Windows 8 or later compatibility.
        embed_manifest::embed_manifest(embed_manifest::new_manifest("rxwpe"))
            .expect("embed Windows compatibility manifest");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let dir = "src/display/macos/extension";
    println!("cargo:rerun-if-changed={dir}");
    println!("cargo:rerun-if-env-changed=SWIFTC");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        other => panic!("unsupported macOS architecture: {other}"),
    };
    for name in ["Host", "Extension"] {
        let mut compiler = Command::new(env::var_os("SWIFTC").unwrap_or_else(|| "swiftc".into()));
        compiler
            .current_dir(dir)
            .args(["-parse-as-library", "-O", "-target"])
            .arg(format!("{arch}-apple-macos14.0"))
            .args(["-import-objc-header", "Connection.h", "Provider.swift"])
            .arg(format!("{name}.swift"));
        if name == "Extension" {
            compiler.args([
                "-application-extension",
                "-Xlinker",
                "-e",
                "-Xlinker",
                "_NSExtensionMain",
            ]);
        }
        let status = compiler
            .arg("-o")
            .arg(out.join(name))
            .status()
            .expect("run macOS Swift compiler");
        assert!(status.success(), "failed to build wallpaper {name}");
    }
}
