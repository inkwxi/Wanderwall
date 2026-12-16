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
        // 找不到 windres 时直接失败，避免静默产出没有图标的 exe。
        None => panic!(
            "未能找到 windres 编译图标资源；请把 mingw/w64devkit 的 bin 目录加入 PATH（需要 windres.exe）"
        ),
    }
}
