use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=bpf/file_open.bpf.c");
    println!("cargo:rerun-if-env-changed=CLANG");
    assert_eq!(env::var("CARGO_CFG_TARGET_OS").unwrap(), "linux");
    assert_eq!(env::var("CARGO_CFG_TARGET_POINTER_WIDTH").unwrap(), "64");
    let target = match env::var("CARGO_CFG_TARGET_ENDIAN").unwrap().as_str() {
        "little" => "bpfel",
        _ => "bpfeb",
    };
    let object = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("file_open.o");
    let status = Command::new(env::var_os("CLANG").unwrap_or_else(|| "clang".into()))
        .args([
            "-target",
            target,
            "-O2",
            "-g",
            "-Wall",
            "-Werror",
            "-Qunused-arguments",
            "-c",
            "bpf/file_open.bpf.c",
            "-o",
        ])
        .arg(object)
        .status()
        .expect("run Clang with the BPF target enabled");
    assert!(status.success(), "compiling the Taru BPF program failed");
}
