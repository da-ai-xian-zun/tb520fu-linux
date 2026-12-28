// SPDX-License-Identifier: MIT
use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=csrc/kwin_pw_capture.c");

    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_arch != "x86_64" {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let obj = out_dir.join("kwin_pw_capture.o");
    let lib = out_dir.join("libkwin_pw_capture.a");

    let cc = env::var("CC").unwrap_or_else(|_| "gcc".to_string());
    let status = Command::new(&cc)
        .args([
            "-O3",
            "-fPIC",
            "-Wall",
            "-Wextra",
            "-Wno-unused-parameter",
            "-I/usr/include/pipewire-0.3",
            "-I/usr/include/spa-0.2",
            "-c",
            "csrc/kwin_pw_capture.c",
            "-o",
        ])
        .arg(&obj)
        .status()
        .expect("failed to invoke gcc for kwin_pw_capture.c");
    assert!(status.success(), "gcc failed compiling kwin_pw_capture.c");

    let ar_status = Command::new("ar")
        .arg("crs")
        .arg(&lib)
        .arg(&obj)
        .status()
        .expect("failed to invoke ar for libkwin_pw_capture.a");
    assert!(ar_status.success(), "ar failed creating libkwin_pw_capture.a");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=kwin_pw_capture");
}
