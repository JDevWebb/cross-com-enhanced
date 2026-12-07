//! With `embed-dlls`, copies the client DLLs from CROSSCOM_CLIENT_DIR into the build, for
//! `client::files` to include. And the release number (CROSSCOM_RELEASE), which the launcher tells servers as it signs in.

include!("../build/release.rs");

fn main() {
    release();
    println!("cargo:rerun-if-env-changed=CROSSCOM_SERVER_DIR");
    if std::env::var_os("CARGO_FEATURE_EMBED_SERVER").is_some() {
        let dir = std::env::var_os("CROSSCOM_SERVER_DIR").expect("embed-server needs CROSSCOM_SERVER_DIR: the folder with crosscom-server(.exe)");
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
        // The server for the platform the launcher is built for (named as the target names it).
        let name = if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            "crosscom-server.exe"
        } else {
            "crosscom-server"
        };
        let from = std::path::Path::new(&dir).join(name);
        println!("cargo:rerun-if-changed={}", from.display());
        std::fs::copy(&from, out.join("crosscom-server.exe")).unwrap_or_else(|e| panic!("{}: {e}", from.display()));
    }

    println!("cargo:rerun-if-env-changed=CROSSCOM_CLIENT_DIR");
    if std::env::var_os("CARGO_FEATURE_EMBED_DLLS").is_none() {
        return;
    }
    let dir = std::env::var_os("CROSSCOM_CLIENT_DIR").expect("embed-dlls needs CROSSCOM_CLIENT_DIR: the folder with the client DLLs");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    for dll in ["ubiorbitapi_r2_loader.dll", "uplay_r1_loader.dll"] {
        let from = std::path::Path::new(&dir).join(dll);
        println!("cargo:rerun-if-changed={}", from.display());
        std::fs::copy(&from, out.join(dll)).unwrap_or_else(|e| panic!("{}: {e}", from.display()));
    }
}
