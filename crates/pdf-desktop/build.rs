use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=../../assets/icons/pdf-editor.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let rc_path = manifest_dir.join("app.rc");
    let ico_path = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("assets").join("icons").join("pdf-editor.ico"));

    if !rc_path.exists() || !ico_path.is_some_and(|p| p.exists()) {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let obj_path = out_dir.join("app_res.o");

    let windres_candidates = [
        PathBuf::from("windres.exe"),
        env::var("USERPROFILE")
            .map(|u| {
                PathBuf::from(u)
                    .join(".mingw64")
                    .join("mingw64")
                    .join("bin")
                    .join("windres.exe")
            })
            .unwrap_or_else(|_| PathBuf::from("windres.exe")),
    ];

    for windres in &windres_candidates {
        let status = Command::new(windres)
            .current_dir(&manifest_dir)
            .arg("app.rc")
            .arg("-O")
            .arg("coff")
            .arg("-o")
            .arg(&obj_path)
            .status();
        if matches!(status, Ok(s) if s.success()) && obj_path.exists() {
            println!("cargo:rustc-link-arg-bin=pdf-editor={}", obj_path.display());
            break;
        }
    }
}
