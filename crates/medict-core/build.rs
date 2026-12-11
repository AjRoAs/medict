//! Guards the transcribe.cpp link posture against the `gpu` feature.
//!
//! With `TRANSCRIBE_DIR` set, transcribe-cpp-sys ignores Cargo features and links
//! whatever the prebuilt prefix holds. A cpu prefix under `--features gpu` would
//! silently drop the GPU; a gpu prefix under `--no-default-features` would ship an
//! exe that needs DLLs nobody packages. Fail the build instead.
//! See docs/superpowers/plans/2026-12-10-transcribe-prebuilt.md.

use std::env;
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=TRANSCRIBE_DIR");
    println!("cargo:rerun-if-env-changed=DEP_TRANSCRIBE_CPP_RUNTIME_DIR");

    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    // Mirrors the target tables in Cargo.toml: only these get GPU backends.
    let gpu_target = matches!(
        (os.as_str(), arch.as_str()),
        ("windows", "x86_64") | ("linux", _) | ("macos", "aarch64")
    );
    let want_gpu = gpu_target && env::var_os("CARGO_FEATURE_GPU").is_some();
    let want = if want_gpu { "gpu" } else { "cpu" };

    // Authoritative when present: the posture recorded by `transcribe_prefix.py harvest`.
    if let Some(dir) = env::var_os("TRANSCRIBE_DIR") {
        let meta = Path::new(&dir).join("prefix.json");
        println!("cargo:rerun-if-changed={}", meta.display());
        match std::fs::read_to_string(&meta) {
            Ok(text) => {
                let posture = serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|v| v["posture"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| {
                        fail(&format!(
                            "{} has no string \"posture\" field",
                            meta.display()
                        ))
                    });
                if posture != want {
                    fail(&mismatch(&posture, want));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!(
                    "cargo:warning=TRANSCRIBE_DIR has no prefix.json; checking the posture from link metadata only"
                );
            }
            Err(e) => fail(&format!("cannot read {}: {e}", meta.display())),
        }
    }

    // Cross-check from the link metadata, valid for source and prebuilt builds:
    // Windows/Linux gpu links transcribe.cpp shared (runtime_dir set), cpu static.
    // macOS gpu (Metal) is static too, so the metadata cannot tell them apart there.
    if os != "macos" {
        let shared = env::var_os("DEP_TRANSCRIBE_CPP_RUNTIME_DIR").is_some();
        if shared != want_gpu {
            fail(&mismatch(if shared { "gpu" } else { "cpu" }, want));
        }
    }
}

fn mismatch(have: &str, want: &str) -> String {
    format!(
        "transcribe.cpp is linked with the {have} posture but this build wants {want} \
         (gpu feature {}). Point TRANSCRIBE_DIR at the {want} prefix \
         (`python scripts/transcribe_prefix.py fetch --posture {want}`), build with the \
         matching features, or unset TRANSCRIBE_DIR to build from source",
        if want == "gpu" { "on" } else { "off" }
    )
}

fn fail(msg: &str) -> ! {
    eprintln!("error: {msg}");
    std::process::exit(1);
}
