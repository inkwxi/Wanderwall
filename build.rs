//! 把新图标嵌入 exe 资源（资源管理器、任务栏显示）。

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/icon.rc");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "gnu" {
        return;
    }

    let out = std::env::var("OUT_DIR").unwrap_or_default();
    let obj = std::path::Path::new(&out).join("icon.o");
    let ico = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon.ico");
    println!("cargo:rerun-if-changed={}", ico.display());

    let status = std::process::Command::new("windres")
        .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets"))
        .arg("-i")
        .arg("icon.rc")
        .arg("-o")
        .arg(&obj)
        .arg("-O")
        .arg("coff")
        .status();

    match status {
        Ok(s) if s.success() => println!("cargo:rustc-link-arg={}", obj.display()),
        _ => println!("cargo:warning=windres 未能编译图标资源，exe 文件图标将保持默认"),
    }
}
