use std::{env, path::PathBuf, process::Command};

fn main() {
    const SOURCE: &str = "../caor-verify-runner/src/main.rs";
    println!("cargo:rerun-if-changed={SOURCE}");

    // Compile the standalone verifier before building caor-runtime so callers
    // can embed the exact same sandbox executable via `WRAPPER`.
    let output =
        PathBuf::from(env::var_os("OUT_DIR").expect("Cargo OUT_DIR")).join("verification-runner");
    let status = Command::new(env::var_os("RUSTC").expect("Cargo RUSTC"))
        .args([
            "--edition=2024",
            "--crate-name",
            "verification_runner",
            "--target",
        ])
        .arg(env::var_os("TARGET").expect("Cargo TARGET"))
        .args(["-C", "opt-level=s", "-C", "strip=symbols", "-o"])
        .arg(output)
        .arg(SOURCE)
        .status()
        .expect("launch rustc for verification runner");
    assert!(status.success(), "compile standalone verification runner");
}
