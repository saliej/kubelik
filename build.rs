//! Includes the container runtime in the binary.
//!
//! `KONEX_PAYLOAD_DIR` names the directory with the output of `scripts/build-payload.sh`. Without
//! it, the binary contains no runtime and cannot run Pods, which is fine for most development.

use std::path::PathBuf;
use std::{env, fs};

fn main() {
    println!("cargo:rerun-if-env-changed=KONEX_PAYLOAD_DIR");
    println!("cargo:rustc-check-cfg=cfg(konex_payload)");
    let Some(directory) = env::var_os("KONEX_PAYLOAD_DIR") else {
        return;
    };
    let architecture = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => "amd64",
        Ok("aarch64") => "arm64",
        other => panic!("there is no container runtime for {other:?}"),
    };
    let archive = PathBuf::from(directory).join(format!("runtime-{architecture}.tar.gz"));
    let checksum = archive.with_extension("gz.sha256");
    let id = fs::read_to_string(&checksum)
        .unwrap_or_else(|error| panic!("{}: {error}", checksum.display()));
    println!("cargo:rerun-if-changed={}", archive.display());
    println!("cargo:rerun-if-changed={}", checksum.display());
    println!("cargo:rustc-cfg=konex_payload");
    println!("cargo:rustc-env=KONEX_PAYLOAD={}", archive.display());
    println!("cargo:rustc-env=KONEX_PAYLOAD_ID={}", id.trim());
}
