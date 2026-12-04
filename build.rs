//! 把新图标嵌入 exe 资源（资源管理器、任务栏显示）。

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/icon.rc");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let out = std::env::var("OUT_DIR").unwrap_or_default();
    let obj = std::path::Path::new(&out).join("icon.o");
    let ico = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon.ico");
    println!("cargo:rerun-if-changed={}", ico.display());

    // GitHub Actions 的 windows runner 未把 windres 加入 PATH，尝试几个常见安装位置。
    let candidates = [
        "windres".to_string(),
        "C:\\ProgramData\\chocolatey\\bin\\windres.exe".to_string(),
        "C:\\msys64\\mingw64\\bin\\windres.exe".to_string(),
        "C:\\mingw64\\bin\\windres.exe".to_string(),
    ];
    let mut status = None;
    for tool in candidates {
        if let Ok(s) = std::process::Command::new(&tool)
            .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets"))
            .arg("-i")
            .arg("icon.rc")
            .arg("-o")
            .arg(&obj)
            .arg("-O")
            .arg("coff")
            .status()
        {
            if s.success() {
                status = Some(s);
                break;
            }
        }
    }

    match status {
        Some(_) => println!("cargo:rustc-link-arg={}", obj.display()),
        None => println!("cargo:warning=windres 未能编译图标资源，exe 文件图标将保持默认"),
    }
}
