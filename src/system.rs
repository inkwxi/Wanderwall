use std::path::Path;
use std::process::Command;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
use windows::core::{HSTRING, Interface};
use windows::Storage::{IStorageFile, StorageFile};
use windows::System::UserProfile::LockScreen;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SPI_SETDESKWALLPAPER,
};

/// 单实例检测结果：区分「成功拿到互斥体」「已有实例」「创建失败」。
pub enum SingleInstance {
    Acquired(HANDLE),
    AlreadyRunning,
    Failed(String),
}

/// 单实例检测：命名互斥体。
pub fn acquire_single_instance() -> SingleInstance {
    let name = HSTRING::from("Wanderwall_SingleInstance_Mutex_7b3f");
    unsafe {
        let handle = match CreateMutexW(None, true, &name) {
            Ok(handle) => handle,
            Err(e) => return SingleInstance::Failed(e.to_string()),
        };
        // ERROR_ALREADY_EXISTS (183) 表示互斥体已存在 → 已有实例。
        if windows::Win32::Foundation::GetLastError() == windows::Win32::Foundation::ERROR_ALREADY_EXISTS {
            let _ = windows::Win32::Foundation::CloseHandle(handle);
            return SingleInstance::AlreadyRunning;
        }
        SingleInstance::Acquired(handle)
    }
}

/// 显示器布局信息（物理像素）。
pub struct ScreenLayout {
    pub monitors: Vec<(u32, u32, bool)>,
    pub primary: (u32, u32),
}

impl ScreenLayout {
    /// 主屏宽高比。
    pub fn primary_ratio(&self) -> f32 {
        self.primary.0 as f32 / self.primary.1.max(1) as f32
    }

    /// 供 UI 展示的屏幕比例说明，如「16:9 (1.778) · 2 块屏」。
    pub fn describe(&self) -> String {
        format!(
            "{} ({:.3}) · {} 块屏",
            ratio_label(self.primary_ratio()),
            self.primary_ratio(),
            self.monitors.len()
        )
    }
}

/// 把宽高比转成常见比例的近似文字。
fn ratio_label(ratio: f32) -> &'static str {
    const CANDS: &[(f32, &str)] = &[
        (1.0, "1:1"),
        (4.0 / 3.0, "4:3"),
        (3.0 / 2.0, "3:2"),
        (16.0 / 10.0, "16:10"),
        (16.0 / 9.0, "16:9"),
        (21.0 / 9.0, "21:9"),
        (0.75, "3:4"),
        (0.5625, "9:16"),
    ];
    CANDS
        .iter()
        .min_by(|a, b| (a.0 - ratio).abs().partial_cmp(&(b.0 - ratio).abs()).unwrap())
        .map(|(_, name)| *name)
        .unwrap_or("屏幕比例")
}

/// 枚举所有显示器。返回 None 表示枚举失败（调用方应回退到主屏尺寸）。
pub fn detect_screens() -> Option<ScreenLayout> {
    use windows::Win32::Foundation::{BOOL, LPARAM, RECT, TRUE};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };
    /// MONITORINFOF_PRIMARY = 0x00000001
    const MONITORINFOF_PRIMARY: u32 = 1;

    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = &mut *(data.0 as *mut Vec<(u32, u32, bool)>);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let w = (info.rcMonitor.right - info.rcMonitor.left).max(1) as u32;
            let h = (info.rcMonitor.bottom - info.rcMonitor.top).max(1) as u32;
            let is_primary = info.dwFlags & MONITORINFOF_PRIMARY != 0;
            list.push((w, h, is_primary));
        }
        TRUE
    }

    let mut list: Vec<(u32, u32, bool)> = Vec::new();
    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut list as *mut _ as isize),
        )
    };
    if !ok.as_bool() || list.is_empty() {
        return None;
    }
    let primary = list
        .iter()
        .find(|(_, _, p)| *p)
        .map(|(w, h, _)| (*w, *h))
        .unwrap_or((list[0].0, list[0].1));
    Some(ScreenLayout { monitors: list, primary })
}

/// 按当前显示器布局计算目标壁纸尺寸。
///
pub fn target_resolution(cap_4k: bool, scale: f32) -> (u32, u32) {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let Some(layout) = detect_screens() else {
        return if cap_4k { (3840, 2160) } else { (2560, 1440) };
    };
    let ratio = layout.primary_ratio().max(0.1);
    let need_w = layout
        .monitors
        .iter()
        .map(|(_, h, _)| *h as f32 * ratio)
        .fold(layout.primary.0 as f32, f32::max);
    let mut target_w = need_w * scale;
    if cap_4k && target_w > 3840.0 {
        target_w = 3840.0;
    }
    let target_w = target_w.round().max(640.0) as u32;
    let target_h = (target_w as f32 / ratio).round().max(360.0) as u32;
    (target_w, target_h)
}

/// 以物理像素返回工作区 (left, top, width, height)，不含任务栏。
pub fn work_area() -> (i32, i32, i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };
    #[repr(C)]
    struct RECT {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut r as *mut _ as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    if ok.is_ok() && r.right > r.left && r.bottom > r.top {
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    } else {
        (0, 0, 1280, 720)
    }
}

/// 主窗口当前是否可见。
pub fn is_window_visible() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    match find_main_window() {
        Some(hwnd) => unsafe { IsWindowVisible(hwnd).as_bool() },
        None => false,
    }
}

/// 把主窗口按「外框」精确铺满工作区。
pub fn fit_window_to_work_area() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOP, SWP_NOACTIVATE, SWP_NOZORDER,
    };
    let Some(hwnd) = find_main_window() else {
        return false;
    };
    let (left, top, width, height) = work_area();
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOP,
            left,
            top,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOZORDER,
        );
    }
    true
}

fn find_main_window() -> Option<windows::Win32::Foundation::HWND> {
    use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
    let title = HSTRING::from("随遇壁纸 - Wanderwall");
    unsafe { FindWindowW(None, &title).ok() }
}

/// 窗口当前是否处于「已显示」状态（由 hide/show 维护，与 Win32 可见位解耦）。
static WINDOW_SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// winit 会因 `WindowFlags::ON_TASKBAR` 自动加上 `WS_EX_APPWINDOW`。
/// 它与 `WS_EX_TOOLWINDOW` 冲突时 APPWINDOW 优先，导致隐藏后仍出现在任务栏和 Alt+Tab。
const WS_EX_APPWINDOW_BIT: isize = 0x0004_0000;

/// 隐藏到托盘：不再用 SW_HIDE。
/// SW_HIDE 会让 winit 的重绘请求失效，eframe 的事件循环退化成忙等（单核跑满）。
/// 改为保持窗口可见、移出屏幕外，并加 TOOLWINDOW / 去掉 APPWINDOW 使其不出现在任务栏和 Alt+Tab。
pub fn hide_window() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_RESTORE,
        SW_SHOWNOACTIVATE, WS_EX_TOOLWINDOW,
    };
    let Some(hwnd) = find_main_window() else { return false };
    let (_, _, width, height) = work_area();
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let _ = SetWindowLongPtrW(
            hwnd,
            GWL_EXSTYLE,
            (ex | WS_EX_TOOLWINDOW.0 as isize) & !WS_EX_APPWINDOW_BIT,
        );
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetWindowPos(
            hwnd,
            None,
            -32000,
            -32000,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    WINDOW_SHOWN.store(false, std::sync::atomic::Ordering::Release);
    set_background_priority(true);
    trim_working_set();
    false
}

/// 让系统回收本进程的工作集（任务管理器里的「内存」会明显下降）。
/// 只在窗口隐藏后 / 隐藏期间换完图后调用：把暂时不用的页面换出，重新显示时再按需换入。
pub fn trim_working_set() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

pub fn show_window() -> bool {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        AnimateWindow, GetWindowLongPtrW, GetWindowPlacement, IsWindowVisible,
        SetForegroundWindow, SetWindowLongPtrW, SetWindowPlacement, ShowWindow, GWL_EXSTYLE,
        SW_HIDE, SW_MAXIMIZE, SW_SHOW, SW_SHOWMAXIMIZED, WINDOWPLACEMENT, WS_EX_TOOLWINDOW,
        AW_ACTIVATE, AW_BLEND,
    };
    let Some(hwnd) = find_main_window() else { return false };
    let (left, top, width, height) = work_area();
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let _ = SetWindowLongPtrW(
            hwnd,
            GWL_EXSTYLE,
            (ex & !(WS_EX_TOOLWINDOW.0 as isize)) | WS_EX_APPWINDOW_BIT,
        );

        // 隐藏状态下先置为最大化并铺满工作区，随后一次性淡入，避免中间态跳变。
        let mut place = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut place).is_ok() {
            place.showCmd = SW_SHOWMAXIMIZED.0 as u32;
            place.rcNormalPosition = RECT {
                left,
                top,
                right: left + width as i32,
                bottom: top + height as i32,
            };
            let _ = SetWindowPlacement(hwnd, &place);
        }

        // 淡入；失败（如系统关闭动画）时退回直接显示，保证窗口一定会出现。
        let blended =
            AnimateWindow(hwnd, 180, AW_BLEND | AW_ACTIVATE).is_ok() && IsWindowVisible(hwnd).as_bool();
        if !blended {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
    WINDOW_SHOWN.store(true, std::sync::atomic::Ordering::Release);
    set_background_priority(false);
    true
}

pub fn toggle_window() -> bool {
    if WINDOW_SHOWN.load(std::sync::atomic::Ordering::Acquire) {
        hide_window()
    } else {
        show_window()
    }
}

pub fn set_wallpaper(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    let mut wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        SystemParametersInfoW(
            SPI_SETDESKWALLPAPER,
            0,
            Some(wide.as_mut_ptr() as *mut core::ffi::c_void),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
        .is_ok()
    }
}

pub fn set_lock_screen(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("图片不存在".into());
    }
    let text = path.to_string_lossy().to_string();
    let hstring = HSTRING::from(text.as_str());
    let operation = StorageFile::GetFileFromPathAsync(&hstring).map_err(|e| e.to_string())?;
    let file = operation.get().map_err(|e| e.to_string())?;
    let interface: IStorageFile = file.cast().map_err(|e| e.to_string())?;
    let operation = LockScreen::SetImageFileAsync(&interface).map_err(|e| e.to_string())?;
    operation.get().map_err(|e| e.to_string())
}

/// 在后台线程设置锁屏，避免 WinRT 异步等待阻塞 UI 线程。
pub fn set_lock_screen_async(path: &Path) {
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        let _ = set_lock_screen(&path);
    });
}

/// 开机启动：在用户 Startup 文件夹放一个指向当前 exe + --tray 的快捷方式。
/// 不写注册表（注册表在部分安全策略下会被拦），
const SHORTCUT_NAME: &str = "Wanderwall.lnk";

fn startup_folder() -> Option<std::path::PathBuf> {
    // %APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup
    dirs::config_dir().map(|p| p.join(r"Microsoft\Windows\Start Menu\Programs\Startup"))
}

fn startup_shortcut() -> Option<std::path::PathBuf> {
    startup_folder().map(|p| p.join(SHORTCUT_NAME))
}

/// 创建/删除启动快捷方式。返回是否成功。
pub fn set_startup(enable: bool) -> bool {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    let path = match startup_shortcut() {
        Some(p) => p,
        None => return false,
    };
    if !enable {
        // 删除快捷方式；不存在也算成功。
        return match std::fs::remove_file(&path) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        };
    }

    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(_) => return false,
    };
    if let Some(dir) = path.parent() {
        if std::fs::create_dir_all(dir).is_err() {
            return false;
        }
    }
    let wide = |s: &std::ffi::OsStr| -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    };
    let exe_w = wide(exe.as_os_str());
    let dir_w = exe.parent().map(|d| wide(d.as_os_str()));
    let arg_w = wide(std::ffi::OsStr::new("--tray"));

    /// COM 初始化守卫：无论正常返回还是提前 return，离开作用域都会 CoUninitialize。
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    windows::Win32::System::Com::CoUninitialize();
                }
            }
        }
    }

    unsafe {
        // COM 初始化（本线程），创建 ShellLink 对象。
        let _com = ComGuard(
            windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
            )
            .is_ok(),
        );
        let link: IShellLinkW = match CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) {
            Ok(l) => l,
            Err(_) => return false,
        };
        if link.SetPath(windows::core::PCWSTR(exe_w.as_ptr())).is_err() {
            return false;
        }
        if link.SetArguments(windows::core::PCWSTR(arg_w.as_ptr())).is_err() {
            return false;
        }
        if let Some(d) = &dir_w {
            let _ = link.SetWorkingDirectory(windows::core::PCWSTR(d.as_ptr()));
        }
        let file: IPersistFile = match link.cast() {
            Ok(f) => f,
            Err(_) => return false,
        };
        // 先写临时文件再替换：直接覆盖已存在的 .lnk 时 Save 在部分环境下会失败
        // （启动自检每次都会重写快捷方式以跟随 exe 移动，必须能稳定覆盖旧文件）。
        let tmp = path.with_extension("lnk.tmp");
        let tmp_w = wide(tmp.as_os_str());
        if let Err(e) = file.Save(windows::core::PCWSTR(tmp_w.as_ptr()), true) {
            crate::log::warn(&format!("开机自启快捷方式写入失败：{}", e));
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        match std::fs::rename(&tmp, &path) {
            Ok(()) => true,
            Err(e) => {
                crate::log::warn(&format!("开机自启快捷方式替换失败：{}", e));
                let _ = std::fs::remove_file(&tmp);
                false
            }
        }
    }
}

/// 启动时自检：若设置里开启了开机自启，每次都重写快捷方式以跟随 exe 移动；
/// 若关闭了但快捷方式残留，则删除。返回实际状态。
pub fn sync_startup_registry(enabled: bool) -> bool {
    set_startup(enabled)
}

pub fn open_folder(path: &Path) {
    let _ = Command::new("explorer.exe").arg(path).spawn();
}

/// 后台驻留时的资源策略：
pub fn set_background_priority(background: bool) {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_LOW,
        MEMORY_PRIORITY_NORMAL, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
        ProcessMemoryPriority, ProcessPowerThrottling, SetProcessInformation,
    };

    let memory = MEMORY_PRIORITY_INFORMATION {
        MemoryPriority: if background {
            MEMORY_PRIORITY_LOW
        } else {
            MEMORY_PRIORITY_NORMAL
        },
    };
    unsafe {
        let process = GetCurrentProcess();
        let _ = SetProcessInformation(
            process,
            ProcessMemoryPriority,
            &memory as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        );

        // 2) EcoQoS：background 时控制执行速度；关闭时 ControlMask=0 交还 Windows 决定。
        let throttle = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: if background {
                PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            } else {
                0
            },
            StateMask: if background {
                PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            } else {
                0
            },
        };
        let _ = SetProcessInformation(
            process,
            ProcessPowerThrottling,
            &throttle as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );

        // 进入后台时主动把工作集交还给系统，任务管理器的内存占用立即下降。
        // 页面会被换到 pagefile，下次显示窗口时按需换入。
        if background {
            use windows::Win32::System::Threading::SetProcessWorkingSetSize;
            let _ = SetProcessWorkingSetSize(process, usize::MAX, usize::MAX);
        }
    }
}
