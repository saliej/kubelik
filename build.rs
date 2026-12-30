//! Generates the client for the container runtime, and includes the runtime in the binary.
//!
//! `KUBELIK_PAYLOAD_DIR` names the directory with the output of `scripts/build-payload.sh`. Without
//! it, the binary contains no runtime and cannot run Pods, which is fine for most development.

use std::path::PathBuf;
use std::{env, fs};

fn main() {
    println!("cargo:rerun-if-changed=proto/cri.proto");
    let definitions = protox::compile(["cri.proto"], ["proto"]).expect("parse proto/cri.proto");
    tonic_prost_build::configure()
        .build_server(false)
        .build_transport(false)
        .compile_fds(definitions)
        .expect("generate the runtime client");

    println!("cargo:rerun-if-env-changed=KUBELIK_PAYLOAD_DIR");
    println!("cargo:rustc-check-cfg=cfg(kubelik_payload)");
    let Some(directory) = env::var_os("KUBELIK_PAYLOAD_DIR") else {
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
    println!("cargo:rustc-cfg=kubelik_payload");
    println!("cargo:rustc-env=KUBELIK_PAYLOAD={}", archive.display());
    println!("cargo:rustc-env=KUBELIK_PAYLOAD_ID={}", id.trim());
}
