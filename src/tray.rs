//! 系统托盘：图标、菜单与事件。
//!
//! 托盘事件在独立后台线程轮询并通过 channel 发送命令，

use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub enum TrayCommand {
    /// 左键单击托盘图标：显示 / 隐藏窗口
    ToggleWindow,
    Next,
    TogglePause,
    ToggleStartup,
    OpenFolder,
    Quit,
}

pub struct Tray {
    _icon: TrayIcon,
    pause: MenuItem,
    startup: MenuItem,
}

fn icon_from_png() -> Option<Icon> {
    let bytes = include_bytes!("../assets/icon.png");
    let image = image::load_from_memory(bytes).ok()?.to_rgba8();
    Icon::from_rgba(image.as_raw().to_vec(), image.width(), image.height()).ok()
}

impl Tray {
    /// 创建托盘图标，返回 (托盘句柄, 命令接收端)。
    pub fn new(paused: bool, startup: bool) -> Option<(Self, Receiver<TrayCommand>)> {
        let icon = icon_from_png()?;

        let show = MenuItem::new("显示 / 隐藏窗口", true, None);
        let next = MenuItem::new("换一张壁纸", true, None);
        let pause = MenuItem::new(if paused { "继续自动更换" } else { "暂停自动更换" }, true, None);
        let startup = MenuItem::new(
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
        let _ = menu.append(&startup);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&open_folder);
        let _ = menu.append(&quit);

        // 关键：禁止左键弹出菜单，左键只切换窗口显示。
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("随遇 Wanderwall")
            .with_icon(icon)
            .build()
            .ok()?;

        let ids = (
            show.id().clone(),
            next.id().clone(),
            pause.id().clone(),
            startup.id().clone(),
            open_folder.id().clone(),
            quit.id().clone(),
        );
        let (tx, rx) = channel();
        spawn_poller(tx, ids);

        Some((Self { _icon: icon, pause, startup }, rx))
    }

    pub fn set_pause_text(&self, paused: bool) {
        let _ = self
            .pause
            .set_text(if paused { "继续自动更换" } else { "暂停自动更换" });
    }

    pub fn set_startup_text(&self, checked: bool) {
        let _ = self.startup.set_text(if checked {
            "开机自动启动 ✓"
        } else {
            "开机自动启动"
        });
    }
}

fn spawn_poller(
    tx: Sender<TrayCommand>,
    ids: (MenuId, MenuId, MenuId, MenuId, MenuId, MenuId),
) {
    let (show, next, pause, startup, open_folder, quit) = ids;
    std::thread::spawn(move || loop {
        let mut command: Option<TrayCommand> = None;

        if let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                command = Some(TrayCommand::ToggleWindow);
            }
        }

        if command.is_none() {
            if let Ok(event) = MenuEvent::receiver().try_recv() {
                command = if event.id == show {
                    Some(TrayCommand::ToggleWindow)
                } else if event.id == next {
                    Some(TrayCommand::Next)
                } else if event.id == pause {
                    Some(TrayCommand::TogglePause)
                } else if event.id == startup {
                    Some(TrayCommand::ToggleStartup)
                } else if event.id == open_folder {
                    Some(TrayCommand::OpenFolder)
                } else if event.id == quit {
                    Some(TrayCommand::Quit)
                } else {
                    None
                };
            }
        }

        if let Some(command) = command {
            if tx.send(command).is_err() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    });
}
