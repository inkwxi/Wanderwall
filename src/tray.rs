//! 系统托盘：图标、菜单与事件。
//!
//! 托盘图标、菜单与消息循环都在一个专用线程里创建和运行。
//! 这样菜单文字更新（set_text）可以在收到命令的同一线程立即执行，
//! 不再依赖 UI 线程的 eframe update —— 窗口隐藏或处于后台时也能即时反映状态。

use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

pub enum TrayCommand {
    /// 左键单击托盘图标：显示 / 隐藏窗口
    ToggleWindow,
    Next,
    TogglePause,
    ToggleStartup,
    OpenFolder,
    Quit,
}

/// 发给托盘专用线程的内部命令（可跨线程）。
pub enum TrayControl {
    SetPaused(bool),
    SetStartup(bool),
    /// 请求移除托盘图标；托盘线程 drop 完图标后通过 ack 回执。
    Quit { ack: Sender<()> },
}

/// 请求托盘线程移除图标并等待回执（最多等 timeout）。
/// 退出进程前必须调用：否则 std::process::exit 会直接杀掉托盘线程，
/// 图标来不及从托盘移除，残留到鼠标划过/资源管理器刷新。
pub fn quit_and_wait(control: &Sender<TrayControl>, timeout: Duration) {
    let (ack_tx, ack_rx) = channel();
    if control.send(TrayControl::Quit { ack: ack_tx }).is_ok() {
        let _ = ack_rx.recv_timeout(timeout);
    }
}

/// 托盘句柄。所有方法都是向专用线程发命令，可安全跨线程调用。
pub struct Tray {
    control: Sender<TrayControl>,
}

fn icon_from_png() -> Option<Icon> {
    let bytes = include_bytes!("../assets/icon.png");
    let image = image::load_from_memory(bytes).ok()?.to_rgba8();
    Icon::from_rgba(image.as_raw().to_vec(), image.width(), image.height()).ok()
}

impl Tray {
    /// 创建托盘图标，返回 (句柄, 托盘命令接收端)。
    /// 托盘图标、菜单与消息循环全部运行在专用线程上。
    pub fn new(paused: bool, startup: bool) -> Option<(Self, Receiver<TrayCommand>)> {
        let (command_tx, command_rx) = channel::<TrayCommand>();
        let (control_tx, control_rx) = channel::<TrayControl>();

        std::thread::Builder::new()
            .name("wanderwall-tray".into())
            .spawn(move || {
                run_tray_thread(paused, startup, command_tx, control_rx);
            })
            .ok()?;

        Some((Self { control: control_tx }, command_rx))
    }

    /// 返回可跨线程使用的控制发送端（供后台服务线程直接更新菜单，无需等 UI）。
    pub fn control_sender(&self) -> Sender<TrayControl> {
        self.control.clone()
    }

    pub fn set_pause_text(&self, paused: bool) {
        let _ = self.control.send(TrayControl::SetPaused(paused));
    }

    pub fn set_startup_text(&self, checked: bool) {
        let _ = self.control.send(TrayControl::SetStartup(checked));
    }

    /// 退出前移除托盘图标（在托盘线程 Drop），并等待回执，避免图标残留。
    pub fn quit(&self) {
        quit_and_wait(&self.control, Duration::from_millis(800));
    }
}

/// 托盘专用线程主体：创建图标与菜单，跑消息泵，处理菜单事件与控制命令。
fn run_tray_thread(
    paused: bool,
    startup: bool,
    command_tx: Sender<TrayCommand>,
    control_rx: Receiver<TrayControl>,
) {
    let Some(icon) = icon_from_png() else { return };

    let show = MenuItem::new("显示 / 隐藏窗口", true, None);
    let next = MenuItem::new("换一张壁纸", true, None);
    let pause = MenuItem::new(if paused { "继续自动更换" } else { "暂停自动更换" }, true, None);
    let startup_item = MenuItem::new(
        if startup { "开机自动启动 ✓" } else { "开机自动启动" },
        true,
        None,
    );
    let open_folder = MenuItem::new("打开壁纸文件夹", true, None);
    let quit = MenuItem::new("退出", true, None);

    let menu = Menu::new();
    let _ = menu.append(&show);
    let _ = menu.append(&next);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&pause);
    let _ = menu.append(&startup_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&open_folder);
    let _ = menu.append(&quit);

    // 禁止左键弹出菜单，左键只切换窗口显示。
    let Ok(tray_icon) = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("随遇 Wanderwall")
        .with_icon(icon)
        .build()
    else {
        return;
    };

    let ids = (
        show.id().clone(),
        next.id().clone(),
        pause.id().clone(),
        startup_item.id().clone(),
        open_folder.id().clone(),
        quit.id().clone(),
    );
    let (show_id, next_id, pause_id, startup_id, folder_id, quit_id) = ids;

    loop {
        let mut disconnected = false;

        // P2-11：每轮排空所有事件，而不是每条队列只取一条（连续操作时不再排队延迟）。
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                if command_tx.send(TrayCommand::ToggleWindow).is_err() {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            break;
        }

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            let command = if event.id == show_id {
                Some(TrayCommand::ToggleWindow)
            } else if event.id == next_id {
                Some(TrayCommand::Next)
            } else if event.id == pause_id {
                Some(TrayCommand::TogglePause)
            } else if event.id == startup_id {
                Some(TrayCommand::ToggleStartup)
            } else if event.id == folder_id {
                Some(TrayCommand::OpenFolder)
            } else if event.id == quit_id {
                Some(TrayCommand::Quit)
            } else {
                None
            };
            if let Some(command) = command {
                if command_tx.send(command).is_err() {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            break;
        }

        // 处理 UI 线程发来的控制命令：菜单文字更新与退出都在本线程执行。
        while let Ok(control) = control_rx.try_recv() {
            match control {
                TrayControl::SetPaused(p) => {
                    let _ = pause.set_text(if p { "继续自动更换" } else { "暂停自动更换" });
                }
                TrayControl::SetStartup(on) => {
                    let _ = startup_item.set_text(if on {
                        "开机自动启动 ✓"
                    } else {
                        "开机自动启动"
                    });
                }
                TrayControl::Quit { ack } => {
                    // 本线程创建的图标在本线程 Drop，确保立即从托盘移除。
                    drop(tray_icon);
                    let _ = ack.send(());
                    return;
                }
            }
        }

        // tray-icon 的事件由本线程的消息泵投递（build 时创建的隐藏窗口）。
        // 必须排空队列：每次只取一条的话，鼠标移动/定时器消息会把点击事件挤后，
        // 表现为「点了没反应」。
        while pump_message() {}
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 派发当前线程消息队列中的一条消息；队列已空时返回 false。
/// （tray-icon 的隐藏窗口需要它来投递点击/菜单事件。）
fn pump_message() -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };
    unsafe {
        let mut msg = MSG::default();
        if PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
            true
        } else {
            false
        }
    }
}
