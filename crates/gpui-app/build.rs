use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=../../assets/icons/icon.ico");
    embed_resource::compile("app.rc", embed_resource::NONE)
        .manifest_optional()
        .expect("Embed the application icon");

    // The service reads upload templates, language packs and the translation guide next to the
    // executable, as an installation lays them out.
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let profile = out
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == "build"))
        .and_then(Path::parent)
        .expect("Cargo profile directory");
    let upload = profile.join("upload");
    println!("cargo:rerun-if-changed=../../upload");
    std::fs::create_dir_all(&upload).expect("Create upload template directory");
    for entry in std::fs::read_dir("../../upload").expect("Read bundled upload templates") {
        let template = entry.expect("Read upload template entry").path();
        if template.is_file() && template.extension().is_some_and(|ext| ext == "js") {
            let bundled = upload.join(template.file_name().expect("Template file name"));
            // Keep a user-edited copy in the build folder.
            if !bundled.exists() {
                std::fs::copy(&template, bundled).expect("Copy bundled upload template");
            }
        }
    }
    let languages = profile.join("languages");
    std::fs::create_dir_all(&languages).expect("Create languages directory");
    for name in ["EN.json", "SV.json"] {
        let source = format!("../../assets/languages/{name}");
        println!("cargo:rerun-if-changed={source}");
        std::fs::copy(source, languages.join(name)).expect("Copy bundled language pack");
    }
    println!("cargo:rerun-if-changed=../../TRANSLATIONS.md");
    std::fs::copy("../../TRANSLATIONS.md", languages.join("TRANSLATIONS.md"))
        .expect("Copy translation README");
}
