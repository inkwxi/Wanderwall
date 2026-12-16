//! 后台服务：托盘命令循环 + 单一换图工作线程。
//!
//! 所有换图请求（界面手动、托盘菜单、定时到期）都进同一条队列，由唯一的
//! `wanderwall-fetch` 线程串行执行——避免 UI 与后台同时下载、同时写配置。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::settings::{HistoryEntry, SettingsStore};
use crate::tray::{self, TrayControl};
use crate::{log, photo, settings, system, tray::TrayCommand};

/// 手动换图节流：界面按钮、点击画面、托盘菜单共用同一把 3 秒锁。
#[derive(Clone, Default)]
pub struct ManualThrottle {
    last: Arc<Mutex<Option<Instant>>>,
}

impl ManualThrottle {
    /// 距离上次手动换图不足 3 秒返回 false；否则记录本次时间并返回 true。
    pub fn try_acquire(&self) -> bool {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = *last {
            if at.elapsed() < Duration::from_secs(3) {
                return false;
            }
        }
        *last = Some(Instant::now());
        true
    }
}

/// 换图请求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchJob {
    /// 用户主动触发（工具栏、点击画面、托盘菜单）。
    Manual,
    /// 定时检查发现到期。
    Timer,
}

/// 通知 UI 层：壁纸已在后台更换，需要刷新画面与状态文字。
pub enum ServiceEvent {
    PhotoChanged {
        title: String,
        photographer: String,
        source: String,
        fallback: bool,
        /// 已解码好的像素。窗口尚未创建时不携带（静默托盘期间避免在 channel 里堆积整张图）；
        /// 界面启动时会从磁盘加载当前壁纸，不会缺图。
        pixels: Option<eframe::egui::ColorImage>,
        /// 部分失败（如锁屏设置失败）时的提示；界面仍应刷新预览。
        warning: Option<String>,
    },
    /// 换图失败（下载/解码/保存任一环节）。
    FetchFailed(String),
    Message(String),
    ToggleWindow { visible: bool },
    SettingsChanged,
}

/// 统一发事件：发完顺便叫醒 UI（隐藏时 UI 不再定时轮询，全靠这里唤醒）。
fn emit(tx: &Sender<ServiceEvent>, event: ServiceEvent) {
    let _ = tx.send(event);
    crate::wake_ui();
}

pub fn start(
    tray_rx: Receiver<TrayCommand>,
    event_tx: Sender<ServiceEvent>,
    window_visible: Arc<AtomicBool>,
    window_request: Sender<()>,
    tray_control: Sender<TrayControl>,
    store: Arc<SettingsStore>,
    throttle: ManualThrottle,
) -> Sender<FetchJob> {
    let (fetch_tx, fetch_rx) = channel::<FetchJob>();

    // 单一换图工作线程：串行化所有换图请求。
    {
        let event_tx = event_tx.clone();
        let store = store.clone();
        let window_visible = window_visible.clone();
        let _ = std::thread::Builder::new()
            .name("wanderwall-fetch".into())
            .spawn(move || fetch_worker(fetch_rx, event_tx, store, window_visible));
    }

    {
        let fetch_tx = fetch_tx.clone();
        std::thread::spawn(move || {
            let mut last_check = std::time::Instant::now();
            // 托盘驻留时每隔 10 秒归还一次工作集：后台线程的 50/100ms 轮询会把代码/数据页
            // 重新换入，周期性 trim 让任务管理器里的「内存」长期保持在 3–5MB 的低位。
            let mut last_trim = std::time::Instant::now();

            loop {
                // 处理托盘命令：P2-12 每轮排空队列，避免连续命令积压时每条都要等一轮 sleep。
                while let Ok(command) = tray_rx.try_recv() {
                    match command {
                        TrayCommand::Quit => {
                            log::info("托盘菜单退出");
                            // 先让托盘线程把图标真正移除（等回执），再退出进程。
                            tray::quit_and_wait(&tray_control, Duration::from_millis(800));
                            std::process::exit(0);
                        }
                        TrayCommand::ToggleWindow => {
                            if !window_visible.load(Ordering::Acquire) && !crate::is_ui_ready() {
                                let _ = window_request.send(());
                            } else {
                                let tx = event_tx.clone();
                                std::thread::spawn(move || {
                                    let visible = system::toggle_window();
                                    emit(&tx, ServiceEvent::ToggleWindow { visible });
                                });
                            }
                        }
                        TrayCommand::OpenFolder => {
                            let settings = store.snapshot();
                            system::open_folder(&settings.save_folder);
                        }
                        TrayCommand::Next => {
                            if throttle.try_acquire() {
                                emit(&event_tx, ServiceEvent::Message("正在换一张…".into()));
                                let _ = fetch_tx.send(FetchJob::Manual);
                            } else {
                                // 3 秒内重复触发用「请稍候」版本（用户偏好的说法）。
                                emit(
                                    &event_tx,
                                    ServiceEvent::Message("正在换一张，请稍候…".into()),
                                );
                            }
                        }
                        TrayCommand::TogglePause => {
                            let (paused, saved) = store.update(|settings| {
                                if settings.interval_minutes == 0 {
                                    let saved = settings.interval_before_pause;
                                    settings.interval_minutes = if saved > 0 { saved } else { 1440 };
                                    settings.interval_before_pause = 0;
                                } else {
                                    settings.interval_before_pause = settings.interval_minutes;
                                    settings.interval_minutes = 0;
                                }
                                settings.interval_minutes == 0
                            });
                            // 直接通知托盘线程更新菜单文字，不依赖 UI 的 update 循环。
                            let _ = tray_control.send(TrayControl::SetPaused(paused));
                            let text = if !saved {
                                "保存失败，请检查磁盘权限"
                            } else if paused {
                                "已暂停自动更换"
                            } else {
                                "已继续自动更换"
                            };
                            emit(&event_tx, ServiceEvent::SettingsChanged);
                            emit(&event_tx, ServiceEvent::Message(text.into()));
                        }
                        TrayCommand::ToggleStartup => {
                            let (enabled, saved) = store.update(|settings| {
                                settings.run_at_startup = !settings.run_at_startup;
                                settings.run_at_startup
                            });
                            let ok = system::set_startup(enabled);
                            // 写入/删除失败时回滚设置并让托盘按实际状态显示，避免「显示已开启但实际没有」。
                            let final_enabled = if ok {
                                enabled
                            } else {
                                let _ = store.update(|s| s.run_at_startup = !enabled);
                                !enabled
                            };
                            let _ = tray_control.send(TrayControl::SetStartup(final_enabled));
                            let text = if !saved {
                                "保存失败，请检查磁盘权限"
                            } else if enabled {
                                if ok { "已开启开机自动启动（静默）" } else { "开机自启写入失败" }
                            } else if ok {
                                "已关闭开机自动启动"
                            } else {
                                "开机自启删除失败"
                            };
                            emit(&event_tx, ServiceEvent::SettingsChanged);
                            emit(&event_tx, ServiceEvent::Message(text.into()));
                        }
                    }
                }

                if last_check.elapsed() >= Duration::from_secs(20) {
                    last_check = std::time::Instant::now();
                    let settings = store.snapshot();
                    if settings.interval_minutes > 0
                        && settings::now_secs().saturating_sub(settings.last_update)
                            >= settings.interval_minutes * 60
                    {
                        let _ = fetch_tx.send(FetchJob::Timer);
                    }
                }

                if !window_visible.load(Ordering::Acquire)
                    && last_trim.elapsed() >= Duration::from_secs(10)
                {
                    last_trim = std::time::Instant::now();
                    system::trim_working_set();
                }

                std::thread::sleep(Duration::from_millis(100));
            }
        });
    }

    fetch_tx
}

/// 换图工作线程：一次只处理一个请求；排队期间积压的请求合并成最新一条。
fn fetch_worker(
    rx: Receiver<FetchJob>,
    event_tx: Sender<ServiceEvent>,
    store: Arc<SettingsStore>,
    window_visible: Arc<AtomicBool>,
) {
    while let Ok(first) = rx.recv() {
        let mut job = first;
        // 排空积压：定时与手动重叠时优先手动；其余重复请求直接丢弃。
        while let Ok(next) = rx.try_recv() {
            if next == FetchJob::Manual {
                job = FetchJob::Manual;
            }
        }
        // 定时任务真正开始前再核对一次：若前一次换图已更新 last_update，这次就不必再取。
        if job == FetchJob::Timer && !timer_due(&store) {
            continue;
        }
        run_fetch(&event_tx, &store, &window_visible);
    }
}

fn timer_due(store: &SettingsStore) -> bool {
    let settings = store.snapshot();
    settings.interval_minutes > 0
        && settings::now_secs().saturating_sub(settings.last_update)
            >= settings.interval_minutes * 60
}

/// 取一张新壁纸并应用（壁纸/锁屏），原子更新运行期字段，再通知界面。
fn run_fetch(event_tx: &Sender<ServiceEvent>, store: &SettingsStore, window_visible: &AtomicBool) {
    let started = Instant::now();
    let settings = store.snapshot();
    let (photo, pixels) = match photo::fetch(&settings) {
        Ok(result) => result,
        Err(error) => {
            log::warn(&format!("换图失败：{}", error));
            emit(event_tx, ServiceEvent::FetchFailed(format!("获取图片失败：{}", error)));
            return;
        }
    };

    let mut problems: Vec<String> = Vec::new();
    if settings.update_wallpaper {
        if !system::set_wallpaper(&photo.path) {
            problems.push("桌面壁纸设置失败".into());
        } else {
            // 壁纸真正设置成功后才触发 Unsplash 下载追踪（异步）。
            photo::track_download(&photo.download_location, &settings);
        }
    }
    if settings.update_lock {
        if let Err(error) = system::set_lock_screen(&photo.path) {
            problems.push(format!("锁屏设置失败：{}", error));
        }
    }

    // 原子更新运行期字段并写盘：追加浏览历史并同步 current/previous/last_*。
    let entry = HistoryEntry {
        path: photo.path.to_string_lossy().to_string(),
        title: photo.title.clone(),
        photographer: photo.photographer.clone(),
        source: photo.source.clone(),
        width: photo.width,
        height: photo.height,
    };
    let (_, saved) = store.update(|s| {
        s.last_update = settings::now_secs();
        s.push_history(entry);
    });
    if !saved {
        problems.push("设置保存失败".into());
    }

    let snapshot = store.snapshot();
    // 更新完 current/previous 后清理旧图，二者都会被保护不会被删。
    photo::cleanup_old(&snapshot);

    let warning = if problems.is_empty() {
        None
    } else {
        Some(problems.join("；"))
    };
    log::info(&format!(
        "换图完成：{}（{}×{}，{:.1}s，{}）{}",
        photo.path.display(),
        photo.width,
        photo.height,
        started.elapsed().as_secs_f32(),
        if photo.fallback { "Picsum" } else { "Unsplash" },
        warning
            .as_deref()
            .map(|w| format!("；警告：{}", w))
            .unwrap_or_default()
    ));
    // 窗口隐藏（或静默托盘尚未建窗）时不把整张解码图发给 UI，避免托盘驻留时内存暴涨；
    // 解码产生的临时内存立即归还系统，界面重新显示时再从磁盘补载纹理。
    let pixels = if window_visible.load(Ordering::Acquire) {
        Some(pixels)
    } else {
        drop(pixels);
        system::trim_working_set();
        None
    };
    emit(
        event_tx,
        ServiceEvent::PhotoChanged {
            title: photo.title,
            photographer: photo.photographer,
            source: photo.source,
            fallback: photo.fallback,
            pixels,
            warning,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_throttle_blocks_second_call() {
        let throttle = ManualThrottle::default();
        assert!(throttle.try_acquire());
        assert!(!throttle.try_acquire());
    }
}
