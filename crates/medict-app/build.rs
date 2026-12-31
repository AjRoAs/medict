//! Compiles the Slint UI (with the bundled `es`/`en` translations) and puts
//! the runtime resources next to the binary for dev runs.
//!
//! `Paths::for_app()` looks for resources in `<exe dir>/resources`. For
//! `cargo run -p medict-app` the exe lives in the target profile dir
//! (`<target>/<profile>/medict(.exe)`), which is three levels above
//! `OUT_DIR` (`<target>/<profile>/build/medict-app-<hash>/out`). This script
//! copies there:
//!
//! * `resources/models/silero-vad-v6.2-F32.gguf` from
//!   `crates/medict-app/assets/models/` (the VAD every recording needs),
//! * `resources/catalog.json` (the model list) from `medict-core`,
//! * `resources/*.wav` (feedback sounds) from `crates/medict-app/assets/`.
//!
//! Tray and window icons are embedded with `@image-url`, so they need no copy.
//! Packaging (Task 19) ships the same `resources/` layout next to the exe.

use std::path::{Path, PathBuf};

const VAD_MODEL: &str = "silero-vad-v6.2-F32.gguf";

fn main() {
    // Bundled catalogs are looked up as `i18n/<lang>/LC_MESSAGES/<domain>.po`,
    // where slint-build takes the domain from CARGO_PKG_NAME ("medict-app").
    // The catalogs are named after the binary, `medict.po`.
    std::env::set_var("CARGO_PKG_NAME", "medict");
    // Explorer reads the executable resource independently of Slint's window icon.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .compile()
            .expect("embedding the medict Windows icon");
    }
    let config = slint_build::CompilerConfiguration::new()
        .with_bundled_translations("i18n")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint UI failed to compile");
    println!("cargo:rerun-if-changed=i18n");

    copy_dev_resources();
}

fn copy_dev_resources() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let Some(profile_dir) = out_dir.ancestors().nth(3) else {
        println!("cargo:warning=unexpected OUT_DIR layout; resources not copied");
        return;
    };
    let resources = profile_dir.join("resources");

    let vad = manifest_dir.join("assets/models").join(VAD_MODEL);
    println!("cargo:rerun-if-changed={}", vad.display());
    if vad.exists() {
        copy_if_changed(&vad, &resources.join("models").join(VAD_MODEL));
    } else {
        println!(
            "cargo:warning={} is missing: recordings will fail until it is restored (see BUILD-native.md)",
            vad.display()
        );
    }

    let catalog = manifest_dir.join("../medict-core/src/models/catalog/catalog.json");
    println!("cargo:rerun-if-changed={}", catalog.display());
    copy_if_changed(&catalog, &resources.join("catalog.json"));

    let assets = manifest_dir.join("assets");
    println!("cargo:rerun-if-changed={}", assets.display());
    if let Ok(entries) = std::fs::read_dir(&assets) {
        for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
            if path
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("wav"))
            {
                let name = path.file_name().unwrap();
                copy_if_changed(&path, &resources.join(name));
            }
        }
    }
}

/// Copies unless the destination already has the same contents.
fn copy_if_changed(from: &Path, to: &Path) {
    let same = match (std::fs::read(from), std::fs::read(to)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same {
        return;
    }
    if let Some(dir) = to.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::copy(from, to) {
        println!(
            "cargo:warning=copying {} to {}: {e}",
            from.display(),
            to.display()
        );
    }
}
