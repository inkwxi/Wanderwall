//!

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

use crate::tray::TrayControl;
use crate::{photo, settings, system, tray::TrayCommand};

/// 通知 UI 层：壁纸已在后台更换，需要刷新画面与状态文字。
pub enum ServiceEvent {
    PhotoChanged {
        title: String,
        photographer: String,
        source: String,
        fallback: bool,
        /// 已解码好的像素，UI 线程只负责上传纹理（8K 图在 UI 线程解码会卡住画面）。
        pixels: eframe::egui::ColorImage,
    },
    Message(String),
    ToggleWindow { visible: bool },
    SettingsChanged,
}

pub fn start(
    tray_rx: Receiver<TrayCommand>,
    event_tx: Sender<ServiceEvent>,
    window_ready: Arc<AtomicBool>,
    window_request: Sender<()>,
    tray_control: Sender<TrayControl>,
) {
    std::thread::spawn(move || {
        let mut last_check = std::time::Instant::now();
        // 手动换图的时间消抖：连点时 channel 里会积压多条 Next，若只靠「正在下载」
        // 标志判断，这些命令会在下载结束后依次执行，串行下好几张。
        let mut last_manual: Option<std::time::Instant> = None;

        loop {
            // 处理托盘命令
            if let Ok(command) = tray_rx.try_recv() {
                match command {
                    TrayCommand::Quit => std::process::exit(0),
                    TrayCommand::ToggleWindow => {
                        if !window_ready.load(Ordering::Acquire) {
                            let _ = window_request.send(());
                        } else {
                            let tx = event_tx.clone();
                            std::thread::spawn(move || {
                                let visible = system::toggle_window();
                                let _ = tx.send(ServiceEvent::ToggleWindow { visible });
                            });
                        }
                    }
                    TrayCommand::OpenFolder => {
                        let settings = settings::Settings::load();
                        system::open_folder(&settings.save_folder);
                    }
                    TrayCommand::Next => {
                        let throttled = last_manual
                            .map(|at| at.elapsed() < Duration::from_secs(3))
                            .unwrap_or(false);
                        if !throttled {
                            last_manual = Some(std::time::Instant::now());
                            let _ = event_tx.send(ServiceEvent::Message("正在换一张…".into()));
                            if let Some(event) = fetch_and_apply() {
                                let _ = event_tx.send(event);
                            }
                        }
                    }
                    TrayCommand::TogglePause => {
                        let mut settings = settings::Settings::load();
                        if settings.interval_minutes == 0 {
                            let saved = settings.interval_before_pause;
                            settings.interval_minutes = if saved > 0 { saved } else { 1440 };
                            settings.interval_before_pause = 0;
                        } else {
                            settings.interval_before_pause = settings.interval_minutes;
                            settings.interval_minutes = 0;
                        }
                        settings.save();
                        let paused = settings.interval_minutes == 0;
                        // 直接通知托盘线程更新菜单文字，不依赖 UI 的 update 循环。
                        let _ = tray_control.send(TrayControl::SetPaused(paused));
                        let text = if paused {
                            "已暂停自动更换"
                        } else {
                            "已继续自动更换"
                        };
                        let _ = event_tx.send(ServiceEvent::SettingsChanged);
                        let _ = event_tx.send(ServiceEvent::Message(text.into()));
                    }
                    TrayCommand::ToggleStartup => {
                        let mut settings = settings::Settings::load();
                        settings.run_at_startup = !settings.run_at_startup;
                        settings.save();
                        let ok = system::set_startup(settings.run_at_startup);
                        let _ = tray_control.send(TrayControl::SetStartup(settings.run_at_startup));
                        let text = if settings.run_at_startup {
                            if ok { "已开启开机自动启动（静默）" } else { "开机自启写入失败" }
                        } else if ok {
                            "已关闭开机自动启动"
                        } else {
                            "开机自启删除失败"
                        };
                        let _ = event_tx.send(ServiceEvent::SettingsChanged);
                        let _ = event_tx.send(ServiceEvent::Message(text.into()));
                    }
                }
            }

            if last_check.elapsed() >= Duration::from_secs(20) {
                last_check = std::time::Instant::now();
                let settings = settings::Settings::load();
                if settings.interval_minutes > 0
                    && settings::now_secs().saturating_sub(settings.last_update)
                        >= settings.interval_minutes * 60
                {
                    if let Some(event) = fetch_and_apply() {
                        let _ = event_tx.send(event);
                    }
                }
            }

            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

/// 取一张新壁纸并应用（壁纸/锁屏），返回给 UI 的事件。
fn fetch_and_apply() -> Option<ServiceEvent> {
    let settings = settings::Settings::load();
    let (photo, pixels) = match photo::fetch(&settings) {
        Ok(result) => result,
        Err(error) => return Some(ServiceEvent::Message(format!("获取图片失败：{}", error))),
    };

    let mut problems: Vec<String> = Vec::new();
    if settings.update_wallpaper {
        if !system::set_wallpaper(&photo.path) {
            problems.push("桌面壁纸设置失败".into());
        } else {
            // 壁纸真正设置成功后才触发 Unsplash 下载追踪（异步）。
            photo::track_download(&photo.download_location, &settings.access_key);
        }
    }
    if settings.update_lock {
        if let Err(error) = system::set_lock_screen(&photo.path) {
            problems.push(format!("锁屏设置失败：{}", error));
        }
    }

    let mut settings = settings;
    settings.previous_file = settings.current_file.clone();
    settings.current_file = photo.path.to_string_lossy().to_string();
    settings.last_update = settings::now_secs();
    settings.last_title = photo.title.clone();
    settings.last_photographer = photo.photographer.clone();
    settings.last_source = photo.source.clone();
    settings.save();

    // 更新完 current/previous 后清理旧图，二者都会被保护不会被删。
    photo::cleanup_old(&settings);

    if !problems.is_empty() {
        return Some(ServiceEvent::Message(problems.join("；")));
    }

    Some(ServiceEvent::PhotoChanged {
        title: photo.title,
        photographer: photo.photographer,
        source: photo.source,
        fallback: photo.fallback,
        pixels,
    })
}
