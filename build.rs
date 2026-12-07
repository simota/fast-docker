use std::process::Command;

fn main() {
    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let target = std::env::var("TARGET").expect("TARGET");
    println!("cargo:rerun-if-changed=init/docker_init.rs");
    let status = Command::new(rustc)
        .args(["--edition", "2021", "-C", "opt-level=s", "-C", "panic=abort", "-C", "strip=symbols", "-C", "target-feature=+crt-static", "--target", &target, "-o"])
        .arg(format!("{}/docker-init", out))
        .arg("init/docker_init.rs")
        .status()
        .expect("run rustc for docker-init");
    assert!(status.success(), "building the static docker-init failed");
}
