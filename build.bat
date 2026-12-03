@echo off
chcp 65001 >nul
setlocal EnableDelayedExpansion
cd /d "%~dp0"

set "CARGO_HOME=%CD%\.toolchain\cargo"
set "RUSTUP_HOME=%CD%\.toolchain\rustup"
set "MINGW=%CD%\.toolchain\mingw\w64devkit\bin"
set "PATH=%MINGW%;%CARGO_HOME%\bin;%PATH%"

echo ============================================
echo  随遇 Wanderwall - 一键编译
echo ============================================
echo.

if not exist "%CARGO_HOME%\bin\cargo.exe" (
    echo [1/4] 未找到 Rust 工具链，正在安装...
    if not exist "%CD%\.toolchain\rustup-init.exe" (
        curl -L -o "%CD%\.toolchain\rustup-init.exe" "https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe"
    )
    "%CD%\.toolchain\rustup-init.exe" -y --default-toolchain stable-x86_64-pc-windows-gnu --profile minimal --no-modify-path
)

if not exist "%MINGW%\gcc.exe" (
    echo [2/4] 未找到 MinGW 链接器，正在下载 w64devkit 并解压...
    if not exist "%CD%\.toolchain\w64devkit.exe" (
        curl -L -o "%CD%\.toolchain\w64devkit.exe" "https://github.com/skeeto/w64devkit/releases/download/v2.11.0/w64devkit-x64-2.11.0.7z.exe"
    )
    "%CD%\.toolchain\w64devkit.exe" -y -o"%CD%\.toolchain\mingw"
)

echo [3/4] 编译中（首次会下载依赖，请耐心等待）...
"%CARGO_HOME%\bin\cargo.exe" build --release
if errorlevel 1 (
    echo.
    echo 编译失败，请查看上方错误信息。
    pause
    exit /b 1
)

echo [4/4] 复制 exe 到输出目录...
if not exist "%CD%\dist" mkdir "%CD%\dist"
copy /Y "%CD%\target\release\Wanderwall.exe" "%CD%\dist\Wanderwall.exe" >nul
copy /Y "%CD%\assets\icon.ico" "%CD%\dist\Wanderwall.ico" >nul

echo.
echo 完成！exe 已输出到 dist 文件夹。
echo.
pause
