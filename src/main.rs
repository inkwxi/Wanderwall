#![windows_subsystem = "windows"]

mod photo;
mod service;
mod settings;
mod system;
mod tray;

use eframe::egui;
use egui::{Area, Color32, ColorImage, TextureHandle, TextureOptions, ViewportCommand};
use photo::Photo;
use service::ServiceEvent;
use settings::{now_secs, Settings, RESOLUTIONS};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};
use tray::Tray;

type FetchResult = Result<(Photo, egui::ColorImage), String>;

#[derive(PartialEq)]
enum Panel {
    None,
    Settings,
    Filter,
}

struct WanderApp {
    settings: Settings,
    texture: Option<TextureHandle>,
    status_title: String,
    status_meta: String,
    /// 当前壁纸的来源链接（左下角「本图片链接」超链接目标）
    source_url: String,
    message: Option<(String, Instant)>,
    panel: Panel,
    busy: bool,
    tx: Sender<FetchResult>,
    rx: Receiver<FetchResult>,
    temp_save_folder: String,
    pending_previous: Option<Vec<u8>>,
    previous_snapshot: Option<String>,
    tray: Option<Tray>,
    service_rx: Receiver<ServiceEvent>,
    window_visible: bool,
    start_in_tray: bool,
    /// 当前打开的自绘下拉菜单（id），配合 Area 使用。
    open_combo: Option<String>,
    /// 下拉菜单的锚点屏幕坐标。
    combo_anchor: egui::Pos2,
    combo_opened_at: Instant,
    background_mode: Option<bool>,
    pending_fit: bool,
    pending_maximize: bool,
}

impl WanderApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        start_in_tray: bool,
        tray: Option<Tray>,
        service_rx: Receiver<ServiceEvent>,
    ) -> Self {
        let settings = Settings::load();
        let (tx, rx) = channel();

        let mut app = Self {
            settings,
            texture: None,
            status_title: String::new(),
            status_meta: String::new(),
            source_url: String::new(),
            message: None,
            panel: Panel::None,
            busy: false,
            tx,
            rx,
            temp_save_folder: String::new(),
            pending_previous: None,
            previous_snapshot: None,
            tray,
            service_rx,
            window_visible: !start_in_tray,
            start_in_tray,
            open_combo: None,
            combo_anchor: egui::Pos2::ZERO,
            combo_opened_at: Instant::now(),
            background_mode: None,
            pending_fit: !start_in_tray,
            pending_maximize: false,
        };
        app.temp_save_folder = app.settings.save_folder.to_string_lossy().to_string();

        if !app.settings.current_file.is_empty() {
            let path = std::path::PathBuf::from(&app.settings.current_file);
            if let Ok(bytes) = std::fs::read(&path) {
                app.set_texture(cc.egui_ctx.clone(), &bytes);
                app.status_title = if app.settings.last_title.is_empty() {
                    "今日壁纸".into()
                } else {
                    app.settings.last_title.clone()
                };
                let photographer = if app.settings.last_photographer.is_empty() {
                    if app.settings.access_key.trim().is_empty() {
                        "Picsum / Unsplash".to_string()
                    } else {
                        "Unsplash".to_string()
                    }
                } else {
                    app.settings.last_photographer.clone()
                };
                app.status_meta = format!("摄影师：{}", photographer);
                app.source_url = if app.settings.last_source.is_empty() {
                    if app.settings.access_key.trim().is_empty() {
                        "https://picsum.photos".to_string()
                    } else {
                        "https://unsplash.com".to_string()
                    }
                } else {
                    app.settings.last_source.clone()
                };
            }
        }

        let stale = app.settings.interval_minutes == 0
            || now_secs().saturating_sub(app.settings.last_update)
                >= app.settings.interval_minutes * 60;
        if stale || app.texture.is_none() {
            app.request_new();
        }
        app
    }

    fn set_texture_pixels(&mut self, ctx: egui::Context, pixels: egui::ColorImage) {
        self.texture = Some(ctx.load_texture("wallpaper", pixels, TextureOptions::LINEAR));
    }

    fn set_texture(&mut self, ctx: egui::Context, bytes: &[u8]) {
        if let Ok(image) = photo::load_image(bytes) {
            let rgba = image.to_rgba8();
            let pixels = ColorImage::from_rgba_unmultiplied(
                [rgba.width() as usize, rgba.height() as usize],
                rgba.as_raw(),
            );
            self.texture = Some(ctx.load_texture("wallpaper", pixels, TextureOptions::LINEAR));
        }
    }

    fn request_new(&mut self) {
        if self.busy {
            return;
        }
        self.busy = true;
        let settings = self.settings.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = match photo::fetch(&settings) {
                Ok(photo) => {
                    // 在后台线程解码，避免高分辨率图在 UI 线程解码造成卡顿。
                    let pixels = std::fs::read(&photo.path)
                        .ok()
                        .and_then(|bytes| photo::load_image(&bytes).ok())
                        .map(|img| {
                            let rgba = img.to_rgba8();
                            egui::ColorImage::from_rgba_unmultiplied(
                                [rgba.width() as usize, rgba.height() as usize],
                                rgba.as_raw(),
                            )
                        })
                        .unwrap_or_else(|| {
                            egui::ColorImage::new([1, 1], egui::Color32::BLACK)
                        });
                    Ok((photo, pixels))
                }
                Err(error) => Err(error),
            };
            let _ = tx.send(result);
        });
    }

    fn show_message(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), Instant::now()));
    }

    /// 切换自绘下拉菜单的开关，并记录打开时刻。
    fn toggle_combo(&mut self, id: &str, anchor: egui::Pos2) {
        if self.open_combo.as_deref() == Some(id) {
            self.open_combo = None;
        } else {
            self.open_combo = Some(id.to_owned());
            self.combo_anchor = anchor;
            self.combo_opened_at = Instant::now();
        }
    }

    fn draw_combo_popup(&mut self, ctx: &egui::Context) {
        let which = match self.open_combo.clone() {
            Some(w) => w,
            None => return,
        };
        let anchor = self.combo_anchor;
        let mut close = false;

        let popup = egui::Area::new(egui::Id::new("combo_popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(anchor)
            .interactable(true);

        let response = popup.show(ctx, |ui| {
            let width: f32 = 300.0;
            ui.set_width(width);
            let mut bg = egui::Frame::new()
                .fill(theme::BASE_200)
                .corner_radius(10.0)
                .stroke(egui::Stroke::new(1.0, theme::SURFACE))
                .shadow(egui::epaint::Shadow {
                    offset: [0, 8],
                    blur: 16,
                    spread: 0,
                    color: Color32::from_rgba_premultiplied(0, 0, 0, 120),
                })
                .inner_margin(egui::Margin::same(6));
            bg.show(ui, |ui| {
                ui.set_width(width - 12.0);
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                ui.set_width(width - 12.0);
                if which == "interval" {
                    for (value, text) in INTERVALS.iter().copied() {
                        let selected = self.settings.interval_minutes == value;
                        let (rect, resp) = ui.allocate_exact_size(
                            egui::vec2(width - 14.0, 26.0),
                            egui::Sense::click(),
                        );
                        if selected {
                            ui.painter().rect_filled(rect, 6.0, theme::SURFACE);
                        } else if resp.hovered() {
                            ui.painter().rect_filled(rect, 6.0, Color32::from_rgb(34, 46, 54));
                        }
                        ui.painter().text(
                            egui::pos2(rect.left() + 8.0, rect.center().y),
                            egui::Align2::LEFT_CENTER,
                            text,
                            egui::FontId::proportional(12.0),
                            if selected { theme::PRIMARY } else { theme::TEXT },
                        );
                        if resp.clicked() {
                            self.settings.interval_minutes = value;
                            close = true;
                        }
                    }
                } else if which == "resolution" {
                    let active = self.settings.active_resolutions();
                    for item in RESOLUTIONS {
                        let checked = active.iter().any(|s| s == item);
                        let (rect, resp) = ui.allocate_exact_size(
                            egui::vec2(width - 14.0, 26.0),
                            egui::Sense::click(),
                        );
                        if resp.hovered() {
                            ui.painter().rect_filled(rect, 6.0, Color32::from_rgb(34, 46, 54));
                        }
                        // 点状节点指示器
                        ui.painter().circle_filled(
                            egui::pos2(rect.left() + 13.0, rect.center().y),
                            5.0,
                            if checked { theme::PRIMARY } else { Color32::from_rgb(78, 88, 98) },
                        );
                        ui.painter().text(
                            egui::pos2(rect.left() + 28.0, rect.center().y),
                            egui::Align2::LEFT_CENTER,
                            *item,
                            egui::FontId::proportional(12.0),
                            if checked { theme::TEXT } else { theme::TEXT_DIM },
                        );
                        if resp.clicked() {
                            let mut list = self.settings.active_resolutions();
                            if checked {
                                list.retain(|s| s != item);
                            } else {
                                list.push((*item).to_string());
                            }
                            self.settings.resolutions = list;
                            self.settings.resolution = self.settings.active_resolutions()
                                .first().cloned().unwrap_or_else(|| "2560x1440".into());
                            self.settings.save();
                        }
                    }
                }
                    });
            });
        });

        let popup_rect = response.response.rect.expand(4.0);
        let click_outside = ctx.input(|i| {
            i.pointer
                .interact_pos()
                .map(|pos| !popup_rect.contains(pos))
                .unwrap_or(false)
        });
        if self.combo_opened_at.elapsed() > Duration::from_millis(250)
            && ctx.input(|i| i.pointer.any_click())
            && click_outside
        {
            close = true;
        }
        if close {
            self.open_combo = None;
        }
    }

    /// 同步托盘菜单文字与设置面板状态（托盘在后台线程改动后）。
    fn sync_tray_menu(&mut self) {
        self.settings = Settings::load();
        if let Some(t) = &self.tray {
            t.set_pause_text(self.settings.interval_minutes == 0);
            t.set_startup_text(self.settings.run_at_startup);
        }
        self.temp_save_folder = self.settings.save_folder.to_string_lossy().to_string();
    }

    /// 处理后台服务发来的事件。
    fn handle_service_events(&mut self, ctx: &egui::Context) {
        let mut events = Vec::new();
        while let Ok(event) = self.service_rx.try_recv() {
            events.push(event);
        }
        for event in events {
            match event {
                ServiceEvent::ToggleWindow { visible } => {
                    self.window_visible = visible;
                    ctx.request_repaint();
                }
                ServiceEvent::WindowToggled { visible } => {
                    self.window_visible = visible;
                }
                ServiceEvent::SettingsChanged => self.sync_tray_menu(),
                ServiceEvent::Message(text) => self.show_message(text),
                ServiceEvent::PhotoChanged {
                    title,
                    photographer,
                    source,
                    fallback,
                    bytes,
                } => {
                    self.set_texture(ctx.clone(), &bytes);
                    // 不整体重载 settings：会丢弃设置面板里尚未点击「保存设置」的修改。
                    // 换图相关字段已由 service 线程写入配置文件，这里只更新展示状态。
                    self.status_title = title;
                    self.status_meta = format!("摄影师：{}", photographer);
                    self.source_url = source;
                    if fallback {
                        self.show_message("当前为随机图库，填入密钥后可用关键词筛选");
                    } else if self.settings.notify {
                        self.show_message("壁纸已更新");
                    }
                }
            }
        }
    }

    fn apply_photo(&mut self, photo: Photo, pixels: egui::ColorImage, ctx: &egui::Context) {
        self.set_texture_pixels(ctx.clone(), pixels);

        let mut problems: Vec<String> = Vec::new();
        if self.settings.update_wallpaper {
            if !system::set_wallpaper(&photo.path) {
                problems.push("桌面壁纸设置失败".to_string());
            } else {
                photo::track_download(&photo.download_location, &self.settings.access_key);
            }
        }
        if self.settings.update_lock {
            system::set_lock_screen_async(&photo.path);
        }

        self.settings.previous_file = self.settings.current_file.clone();
        self.settings.current_file = photo.path.to_string_lossy().to_string();
        self.settings.last_update = now_secs();
        self.settings.last_title = photo.title.clone();
        self.settings.last_photographer = photo.photographer.clone();
        self.settings.last_source = photo.source.clone();
        self.settings.last_width = photo.width;
        self.settings.last_height = photo.height;
        self.settings.save();

        photo::cleanup_old(&self.settings);

        self.status_title = photo.title;
        self.status_meta = format!("摄影师：{}", photo.photographer);
        self.source_url = photo.source;

        if !problems.is_empty() {
            self.show_message(problems.join("；"));
        } else if photo.fallback {
            self.show_message("当前为随机图库，填入密钥后可用关键词筛选");
        } else if self.settings.notify {
            self.show_message("壁纸已更新");
        }
    }

    fn draw_toolbar(&mut self, ctx: &egui::Context) {
        const ICON_COLOR: Color32 = theme::PRIMARY; // #ff865b
        Area::new(egui::Id::new("toolbar"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-14.0, -12.0))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_premultiplied(
                        theme::BASE_200.r(),
                        theme::BASE_200.g(),
                        theme::BASE_200.b(),
                        240,
                    ))
                    .corner_radius(18.0)
                    .inner_margin(egui::Margin::symmetric(7, 6))
                    .stroke(egui::Stroke::new(1.0, theme::SURFACE))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(4.0, 0.0);
                            if icon_button(ui, ToolIcon::Previous, "上一张", ICON_COLOR, false) {
                                self.previous();
                            }
                            let paused = self.settings.interval_minutes == 0;
                            let pause_icon = if paused { ToolIcon::Play } else { ToolIcon::Pause };
                            let pause_tip = if paused { "继续自动更换" } else { "暂停自动更换" };
                            if icon_button(ui, pause_icon, pause_tip, ICON_COLOR, paused) {
                                if paused {
                                    let saved = self.settings.interval_before_pause;
                                    self.settings.interval_minutes =
                                        if saved > 0 { saved } else { 1440 };
                                    self.settings.interval_before_pause = 0;
                                } else {
                                    self.settings.interval_before_pause = self.settings.interval_minutes;
                                    self.settings.interval_minutes = 0;
                                }
                                self.settings.save();
                                if let Some(t) = &self.tray {
                                    t.set_pause_text(self.settings.interval_minutes == 0);
                                }
                                self.show_message(pause_tip);
                            }
                            if icon_button(ui, ToolIcon::Next, "下一张", ICON_COLOR, false) {
                                self.request_new();
                            }
                            if icon_button(ui, ToolIcon::Folder, "打开保存文件夹", ICON_COLOR, false) {
                                system::open_folder(&self.settings.save_folder);
                            }
                            let filter_active = self.panel == Panel::Filter;
                            if icon_button(ui, ToolIcon::Filter, "筛选", ICON_COLOR, filter_active) {
                                self.panel = if filter_active { Panel::None } else { Panel::Filter };
                            }
                            let settings_active = self.panel == Panel::Settings;
                            if icon_button(ui, ToolIcon::Settings, "设置", ICON_COLOR, settings_active) {
                                self.panel = if settings_active { Panel::None } else { Panel::Settings };
                            }
                        });
                    });
            });
    }

    fn draw_status(&mut self, ctx: &egui::Context) {
        if self.status_title.is_empty() {
            return;
        }
        const W: f32 = 340.0;
        Area::new(egui::Id::new("status"))
            .anchor(egui::Align2::LEFT_BOTTOM, egui::vec2(14.0, -12.0))
            .show(ctx, |ui| {
                ui.set_width(W);
                egui::Frame::new()
                    .fill(Color32::from_rgba_premultiplied(20, 20, 20, 150))
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(W - 20.0);
                        ui.vertical(|ui| {
                            if !self.status_meta.is_empty() {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(truncate(&self.status_meta, 44))
                                            .color(Color32::from_gray(210))
                                            .size(11.0),
                                    )
                                    .truncate(),
                                );
                            }
                            if !self.source_url.is_empty() {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(truncate(
                                            &format!("来源：{}", self.source_url),
                                            52,
                                        ))
                                        .color(Color32::from_gray(160))
                                        .size(10.0),
                                    )
                                    .truncate(),
                                );
                            }
                        });
                    });
            });
    }

    fn draw_message(&mut self, ctx: &egui::Context) {
        let should_hide = self
            .message
            .as_ref()
            .map(|(_, at)| at.elapsed() > Duration::from_secs(6))
            .unwrap_or(false);
        if should_hide {
            self.message = None;
        }
        if let Some((text, _)) = &self.message {
            const W: f32 = 360.0;
            Area::new(egui::Id::new("message"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -64.0))
                .show(ctx, |ui| {
                    ui.set_width(W);
                    egui::Frame::new()
                        .fill(Color32::from_rgba_premultiplied(20, 20, 20, 150))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(18, 10))
                        .show(ui, |ui| {
                            ui.set_width(W - 36.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new(text)
                                        .color(Color32::from_gray(210))
                                        .size(12.0),
                                );
                            });
                        });
                });
        }
    }

    fn previous(&mut self) {
        let path = self.settings.previous_file.clone();
        if path.is_empty() || !std::path::Path::new(&path).exists() {
            self.show_message("没有上一张图片");
            return;
        }
        if let Ok(bytes) = std::fs::read(&path) {
            self.previous_snapshot = Some(self.settings.current_file.clone());
            self.pending_previous = Some(bytes);
        }
    }

    fn draw_settings_panel(&mut self, ctx: &egui::Context) {
        egui::SidePanel::right("settings_panel")
            .exact_width(360.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::PANEL_BG)
                    .inner_margin(egui::Margin::same(16)),
            )
            .show(ctx, |ui| {
                // 标题栏
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("设置")
                            .size(20.0)
                            .strong()
                            .color(theme::TEXT),
                    );
                    ui.add_space(ui.available_width() - 30.0);
                    if icon_button(ui, ToolIcon::Close, "关闭", theme::TEXT_DIM, false) {
                        self.panel = Panel::None;
                    }
                });
                ui.add_space(10.0);

                ui.scope(|ui| {
                    ui.style_mut().visuals.widgets.inactive.fg_stroke.color = theme::PRIMARY;
                    ui.style_mut().visuals.widgets.hovered.fg_stroke.color = theme::PRIMARY;
                    ui.style_mut().visuals.widgets.active.fg_stroke.color = theme::PRIMARY;
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, true])
                        .scroll_bar_visibility(egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible)
                        .show(ui, |ui| {
                            ui.scope(|ui| {
                                ui.style_mut().visuals.widgets.inactive.fg_stroke.color = theme::TEXT;
                                ui.style_mut().visuals.widgets.hovered.fg_stroke.color = theme::TEXT;
                                ui.style_mut().visuals.widgets.active.fg_stroke.color = theme::PRIMARY;
                                ui.add_space(2.0);

                egui::Frame::new()
                    .fill(theme::CARD_BG)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        section(ui, "外观与同步");
                        sunset_toggle(ui, &mut self.settings.update_wallpaper, "更新桌面壁纸", None);
                        ui.add_space(6.0);
                        sunset_toggle(ui, &mut self.settings.update_lock, "更新锁屏界面", None);
                        ui.add_space(6.0);
                        sunset_toggle(ui, &mut self.settings.notify, "更换时提示", None);
                    });

                ui.add_space(10.0);
                egui::Frame::new()
                    .fill(theme::CARD_BG)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        section(ui, "更换规则");
                        field_label(ui, "更新间隔");
                        let interval_label = interval_label(self.settings.interval_minutes).to_string();
                        let w = ui.available_width();
                        let interval_open = self.open_combo.as_deref() == Some("interval");
                        let resp = combo_button(ui, "interval", &interval_label, w, interval_open);
                        if resp.clicked() {
                            self.toggle_combo("interval", resp.rect.left_bottom());
                        }
                        ui.add_space(8.0);
                        sunset_toggle(
                            ui,
                            &mut self.settings.auto_resolution,
                            "自动适配屏幕分辨率",
                            Some("按显示器布局自动决定取图尺寸；关闭后可手动挑选分辨率。"),
                        );
                        ui.add_space(8.0);
                        if self.settings.auto_resolution {
                            sunset_toggle(
                                ui,
                                &mut self.settings.cap_4k,
                                "限制最大 4K",
                                Some("超高分辨率屏幕也最多取 3840 宽，避免下载超大文件。"),
                            );
                            ui.add_space(8.0);
                            field_label(ui, "壁纸尺寸倍率");
                            ui.horizontal_wrapped(|ui| {
                                for (value, label) in [
                                    (1.0_f32, "1 倍"),
                                    (1.25, "1.25 倍"),
                                    (1.5, "1.5 倍"),
                                    (2.0, "2 倍"),
                                ] {
                                    let selected = (self.settings.resolution_scale - value).abs() < 0.01;
                                    if sunset_radio(ui, selected, label) {
                                        self.settings.resolution_scale = value;
                                        self.settings.save();
                                    }
                                }
                            });
                            ui.label(
                                egui::RichText::new("按屏幕需求放大取图尺寸，倍率越高图片越锐利。")
                                    .size(10.0)
                                    .color(theme::TEXT_DIM),
                            );
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                cleanup_row(
                                    ui,
                                    &mut self.settings.keep_recent_enabled,
                                    &mut self.settings.keep_recent_count,
                                );
                            });
                            ui.label(
                                egui::RichText::new("只保留最近若干张壁纸；关闭则保留全部。")
                                    .size(10.0)
                                    .color(theme::TEXT_DIM),
                            );
                            ui.add_space(8.0);
                            field_label(ui, "当前壁纸分辨率");
                            let res_text = if self.settings.last_width > 0 {
                                format!("{} × {}", self.settings.last_width, self.settings.last_height)
                            } else {
                                "尚未获取".to_string()
                            };
                            ui.label(
                                egui::RichText::new(res_text).size(12.0).color(theme::PRIMARY),
                            );
                            ui.add_space(6.0);
                            field_label(ui, "适配屏幕比例");
                            let screen_text = system::detect_screens()
                                .map(|s| s.describe())
                                .unwrap_or_else(|| "未检测到显示器".to_string());
                            ui.label(
                                egui::RichText::new(screen_text)
                                    .size(12.0)
                                    .color(theme::PRIMARY),
                            );
                        } else {
                            field_label(ui, "壁纸分辨率（可多选，随机取其一）");
                            let active = self.settings.active_resolutions();
                            let res_label = if active.is_empty() {
                                "未选择".to_string()
                            } else if active.len() == 1 {
                                active[0].clone()
                            } else {
                                format!("{} 等 {} 项", active[0], active.len())
                            };
                            let res_open = self.open_combo.as_deref() == Some("resolution");
                            let resp = combo_button(ui, "resolution", &res_label, w, res_open);
                            if resp.clicked() {
                                self.toggle_combo("resolution", resp.rect.left_bottom());
                            }
                        }
                    });

                ui.add_space(10.0);
                egui::Frame::new()
                    .fill(theme::CARD_BG)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        section(ui, "存储");
                        field_label(ui, "保存位置");
                        ui.horizontal(|ui| {
                            ui.allocate_ui_with_layout(
                                egui::vec2(ui.available_width() - 56.0, 28.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    sunset_text_edit(ui, "save_folder", &mut self.temp_save_folder, true, false);
                                },
                            );
                            if small_button(ui, "浏览") {
                                if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                    self.temp_save_folder = folder.to_string_lossy().to_string();
                                }
                            }
                        });
                        ui.add_space(4.0);
                        if small_button(ui, "打开壁纸文件夹") {
                            system::open_folder(&self.settings.save_folder);
                        }
                    });

                ui.add_space(10.0);
                egui::Frame::new()
                    .fill(theme::CARD_BG)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        section(ui, "图片来源");
                        field_label(ui, "Unsplash Access Key（可选）");
                        sunset_text_edit(ui, "access_key", &mut self.settings.access_key, true, true);
                        ui.hyperlink_to("免费申请密钥", "https://unsplash.com/developers");
                        ui.label(
                            egui::RichText::new("留空则使用随机图库；填入密钥后可启用关键词筛选。")
                                .small()
                                .color(theme::TEXT_DIM),
                        );
                    });

                ui.add_space(10.0);
                egui::Frame::new()
                    .fill(theme::CARD_BG)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        section(ui, "后台运行");
                        sunset_toggle(
                            ui,
                            &mut self.settings.run_at_startup,
                            "开机自动启动（静默）",
                            Some("登录后仅在托盘运行，不打开窗口。"),
                        );
                    });

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(120.0, 30.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            if pill_button(ui, "保存设置", true) {
                                self.settings.save_folder =
                                    std::path::PathBuf::from(&self.temp_save_folder);
                                let saved = self.settings.save();
                                let startup_ok = system::set_startup(self.settings.run_at_startup);
                                if let Some(t) = &self.tray {
                                    t.set_startup_text(self.settings.run_at_startup);
                                    t.set_pause_text(self.settings.interval_minutes == 0);
                                }
                                self.panel = Panel::None;
                                if !saved {
                                    self.show_message("设置保存失败，请检查磁盘权限");
                                } else if self.settings.run_at_startup {
                                    self.show_message(if startup_ok {
                                        "设置已保存；开机自启已设置"
                                    } else {
                                        "设置已保存；但开机自启设置失败"
                                    });
                                } else {
                                    self.show_message("设置已保存，已取消开机自启");
                                }
                            }
                        },
                    );
                    ui.add_space(ui.available_width() - 96.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(96.0, 30.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            if pill_button(ui, "退出程序", false) {
                                if let Some(tray) = &self.tray {
                                    tray.quit();
                                }
                                std::process::exit(0);
                            }
                        },
                    );
                });
                            });
                        });
                });
            });
    }

    fn draw_filter_panel(&mut self, ctx: &egui::Context) {
        egui::SidePanel::right("filter_panel")
            .exact_width(360.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::PANEL_BG)
                    .inner_margin(egui::Margin::same(16)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("筛选")
                            .size(20.0)
                            .strong()
                            .color(theme::TEXT),
                    );
                    ui.add_space(ui.available_width() - 30.0);
                    if icon_button(ui, ToolIcon::Close, "关闭", theme::TEXT_DIM, false) {
                        self.panel = Panel::None;
                    }
                });
                ui.add_space(10.0);

                ui.scope(|ui| {
                    ui.style_mut().visuals.widgets.inactive.fg_stroke.color = theme::PRIMARY;
                    ui.style_mut().visuals.widgets.hovered.fg_stroke.color = theme::PRIMARY;
                    ui.style_mut().visuals.widgets.active.fg_stroke.color = theme::PRIMARY;
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, true])
                        .scroll_bar_visibility(egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible)
                        .show(ui, |ui| {
                            ui.scope(|ui| {
                                ui.style_mut().visuals.widgets.inactive.fg_stroke.color = theme::TEXT;
                                ui.style_mut().visuals.widgets.hovered.fg_stroke.color = theme::TEXT;
                                ui.style_mut().visuals.widgets.active.fg_stroke.color = theme::PRIMARY;
                                ui.add_space(2.0);

                egui::Frame::new()
                    .fill(theme::CARD_BG)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::same(14))
                    .show(ui, |ui| {
                        section(ui, "图片筛选");
                        label_with_switch(
                            ui,
                            "搜索关键词（英文，逗号分隔）",
                            &mut self.settings.search_enabled,
                        );
                        sunset_text_edit(ui, "search_terms", &mut self.settings.search_terms, false, false);
                        ui.label(
                            egui::RichText::new(if self.settings.search_enabled {
                                "开启后按这些词搜索；留空则获取任意图片。"
                            } else {
                                "已关闭：将获取任意图片（填写的词仍会保留）。"
                            })
                            .size(10.0)
                            .color(theme::TEXT_DIM),
                        );
                        ui.add_space(10.0);
                        label_with_switch(
                            ui,
                            "排除关键词（英文，逗号分隔）",
                            &mut self.settings.exclude_enabled,
                        );
                        sunset_text_edit(
                            ui,
                            "exclude_terms",
                            &mut self.settings.exclude_terms,
                            false,
                            false,
                        );
                        ui.label(
                            egui::RichText::new(if self.settings.exclude_enabled {
                                "图片标题或描述含这些词时会被丢弃并重取（最多重试 2 次）。"
                            } else {
                                "已关闭：不做排除（填写的词仍会保留）。"
                            })
                            .size(10.0)
                            .color(theme::TEXT_DIM),
                        );
                        ui.add_space(10.0);
                        sunset_toggle(
                            ui,
                            &mut self.settings.content_filter,
                            "内容过滤（排除敏感内容）",
                            Some("开启后使用 Unsplash 官方安全等级，过滤被标记为敏感的内容。"),
                        );
                    });

                ui.add_space(14.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(140.0, 30.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        if pill_button(ui, "应用设置", true) {
                            self.settings.save();
                            self.panel = Panel::None;
                            self.show_message("筛选设置已保存");
                        }
                    },
                );
                            });
                        });
                });
            });
    }
}

impl eframe::App for WanderApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if ctx.options(|o| o.theme_preference) != egui::ThemePreference::Dark {
            ctx.set_theme(egui::Theme::Dark);
        }

        if self.start_in_tray {
            self.start_in_tray = false;
            self.window_visible = false;
            system::hide_window();
        }

        if self.pending_fit {
            self.pending_fit = false;
            system::fit_window_to_work_area();
            self.pending_maximize = true;
            ctx.request_repaint();
        }
        if self.pending_maximize && system::is_window_visible() {
            self.pending_maximize = false;
            ctx.send_viewport_cmd(ViewportCommand::Maximized(true));
        }

        self.handle_service_events(ctx);

        if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.window_visible = false;
            system::hide_window();
            self.show_message("已最小化到托盘，单击图标可重新打开");
        }

        let bg = !self.window_visible;
        if self.background_mode != Some(bg) {
            system::set_background_priority(bg);
            self.background_mode = Some(bg);
        }

        // 窗口隐藏时保持较短的刷新间隔，让托盘菜单状态（暂停/自启）尽快同步。
        // 每帧只是空渲染，占用极低，与之前 Poll 忙等的满核问题完全不同。
        ctx.request_repaint_after(Duration::from_millis(if self.window_visible { 1000 } else { 300 }));

        while let Ok(result) = self.rx.try_recv() {
            self.busy = false;
            match result {
                Ok((photo, pixels)) => self.apply_photo(photo, pixels, ctx),
                Err(error) => self.show_message(format!("获取图片失败：{}", error)),
            }
        }

        if let Some(bytes) = self.pending_previous.take() {
            let path = self.settings.previous_file.clone();
            self.set_texture(ctx.clone(), &bytes);
            if self.settings.update_wallpaper {
                system::set_wallpaper(std::path::Path::new(&path));
            }
            if self.settings.update_lock {
                system::set_lock_screen_async(std::path::Path::new(&path));
            }
            self.settings.current_file = path.clone();
            self.settings.previous_file = self
                .previous_snapshot
                .take()
                .unwrap_or(self.settings.current_file.clone());
            self.settings.save();
            self.show_message("已切换回上一张");
        }

        if self.panel == Panel::Settings {
            self.draw_settings_panel(ctx);
        } else if self.panel == Panel::Filter {
            self.draw_filter_panel(ctx);
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(Color32::BLACK))
            .show(ctx, |ui| {
                if let Some(texture) = &self.texture {
                    let rect = ui.available_rect_before_wrap();
                    let size = texture.size_vec2();
                    let scale = (rect.width() / size.x).min(rect.height() / size.y);
                    let target = size * scale;
                    let image = egui::Image::new((texture.id(), target)).sense(egui::Sense::click());
                    let image_rect = egui::Rect::from_center_size(rect.center(), target);
                    if ui.put(image_rect, image).clicked() {
                        self.request_new();
                    }
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.vertical(|ui| {
                            let text = if self.busy {
                                "正在获取图片…"
                            } else {
                                "点击画面加载下一张图片"
                            };
                            ui.label(egui::RichText::new(text).color(Color32::WHITE).size(14.0));
                            ui.label("设置中可调整更新频率与同步方式");
                            ui.label("筛选按钮可用关键词和分辨率过滤图片");
                            ui.label("无密钥模式下图片来自 Picsum / Unsplash");
                        });
                    });
                }
            });

        self.draw_toolbar(ctx);
        self.draw_message(ctx);
        self.draw_combo_popup(ctx);
    }
}

/// 更新间隔选项（分钟）：0 = 关闭。
const INTERVALS: &[(u64, &str)] = &[
    (0, "关闭（仅手动更换）"),
    (10, "10 分钟"),
    (15, "15 分钟"),
    (30, "30 分钟"),
    (60, "1 小时"),
    (120, "2 小时"),
    (360, "6 小时"),
    (720, "12 小时"),
    (1440, "1 天"),
    (2880, "2 天"),
    (4320, "3 天"),
    (10080, "1 周"),
];

/// 根据分钟数取显示文字。
fn interval_label(minutes: u64) -> &'static str {
    INTERVALS
        .iter()
        .find(|(v, _)| *v == minutes)
        .map(|(_, s)| *s)
        .unwrap_or("1 天")
}

// —— 日落主题精确配色（OKLCH → sRGB）——
mod theme {
    use eframe::egui::Color32;
    pub const BASE_100: Color32 = Color32::from_rgb(18, 28, 34);
    pub const BASE_200: Color32 = Color32::from_rgb(14, 23, 30);      // base-200
    pub const BASE_300: Color32 = Color32::from_rgb(9, 19, 25);       // base-300
    pub const SURFACE: Color32 = Color32::from_rgb(27, 38, 44);
    pub const TEXT: Color32 = Color32::from_rgb(207, 220, 230);
    pub const TEXT_DIM: Color32 = Color32::from_rgb(148, 160, 169);
    /// 文字选中底色：偏深的蓝紫，与浅色文字形成足够对比，选中后可读。
    pub const SELECTION: Color32 = Color32::from_rgb(58, 74, 138);
    /// 选中文字的描边/强调色。
    pub const SELECTION_TEXT: Color32 = Color32::from_rgb(226, 234, 242);
    pub const PRIMARY: Color32 = Color32::from_rgb(255, 134, 91);
    pub const PRIMARY_TEXT: Color32 = Color32::from_rgb(22, 6, 3);    // primary-content
    pub const SECONDARY: Color32 = Color32::from_rgb(253, 111, 156);  // secondary
    pub const FOCUS: Color32 = Color32::from_rgb(255, 134, 91);
    pub const PANEL_BG: Color32 = BASE_100;
    pub const CARD_BG: Color32 = BASE_200;
    pub const CARD_HOVER: Color32 = SURFACE;
    pub const TEXT_MAIN: Color32 = TEXT;
    pub const ACCENT: Color32 = PRIMARY;
    pub const ACCENT_DIM: Color32 = Color32::from_rgb(96, 52, 36);
    pub const TRACK: Color32 = Color32::from_rgb(60, 72, 82);
}

#[derive(Clone, Copy)]
enum ToolIcon {
    Previous,
    Pause,
    Play,
    Next,
    Folder,
    Filter,
    Settings,
    Close,
}

/// 在给定矩形中心画一个三角形。
fn paint_triangle(painter: &egui::Painter, tip: egui::Pos2, dir: egui::Vec2, size: f32, color: Color32) {
    let perp = egui::vec2(-dir.y, dir.x);
    let base = tip - dir * size;
    let a = base + perp * size * 0.7;
    let b = base - perp * size * 0.7;
    painter.add(egui::Shape::convex_polygon(vec![tip, a, b], color, egui::Stroke::NONE));
}

/// 工具栏图标按钮：圆形热区，sunset 配色，hover/激活时橙色高亮底。
fn icon_button(ui: &mut egui::Ui, icon: ToolIcon, tip: &str, icon_color: Color32, active: bool) -> bool {
    const SIZE: f32 = 32.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(SIZE, SIZE), egui::Sense::click());
    let hovered = response.hovered();
    if active {
        ui.painter().circle_filled(rect.center(), SIZE / 2.0, icon_color);
    } else if hovered {
        ui.painter().circle_filled(
            rect.center(),
            SIZE / 2.0,
            Color32::from_rgba_premultiplied(icon_color.r(), icon_color.g(), icon_color.b(), 55),
        );
    }
    let color = if active { theme::PRIMARY_TEXT } else if hovered { Color32::WHITE } else { icon_color };
    let p = ui.painter();
    let c = rect.center();

    match icon {
        ToolIcon::Previous => {
            // 纯左箭头 "<"（两条折线）
            p.line_segment(
                [c + egui::vec2(2.0, -5.0), c + egui::vec2(-4.0, 0.0)],
                egui::Stroke::new(1.8, color),
            );
            p.line_segment(
                [c + egui::vec2(-4.0, 0.0), c + egui::vec2(2.0, 5.0)],
                egui::Stroke::new(1.8, color),
            );
        }
        ToolIcon::Next => {
            // 纯右箭头 ">"
            p.line_segment(
                [c + egui::vec2(-2.0, -5.0), c + egui::vec2(4.0, 0.0)],
                egui::Stroke::new(1.8, color),
            );
            p.line_segment(
                [c + egui::vec2(4.0, 0.0), c + egui::vec2(-2.0, 5.0)],
                egui::Stroke::new(1.8, color),
            );
        }
        ToolIcon::Pause => {
            // 正常态：两条竖线
            p.line_segment(
                [c + egui::vec2(-3.0, -5.0), c + egui::vec2(-3.0, 5.0)],
                egui::Stroke::new(2.0, color),
            );
            p.line_segment(
                [c + egui::vec2(3.0, -5.0), c + egui::vec2(3.0, 5.0)],
                egui::Stroke::new(2.0, color),
            );
        }
        ToolIcon::Play => {
            // 暂停态：空心三角形
            let tip = c + egui::vec2(4.0, 0.0);
            let a = c + egui::vec2(-4.0, -6.0);
            let b = c + egui::vec2(-4.0, 6.0);
            p.line_segment([tip, a], egui::Stroke::new(1.8, color));
            p.line_segment([a, b], egui::Stroke::new(1.8, color));
            p.line_segment([b, tip], egui::Stroke::new(1.8, color));
        }
        ToolIcon::Folder => {
            // 文件夹：主体矩形 + 上方标签
            let body = egui::Rect::from_center_size(c + egui::vec2(0.0, 1.5), egui::vec2(15.0, 10.0));
            p.rect_filled(body, 2.0, color);
            let tab = egui::Rect::from_center_size(c + egui::vec2(-3.5, -5.0), egui::vec2(7.0, 4.0));
            p.rect_filled(tab, 1.0, color);
        }
        ToolIcon::Filter => {
            // 三条横线（长度递减）
            for (i, half) in [6.0f32, 4.0, 2.0].iter().enumerate() {
                let y = c.y - 4.0 + i as f32 * 4.0;
                p.line_segment(
                    [egui::pos2(c.x - half, y), egui::pos2(c.x + half, y)],
                    egui::Stroke::new(1.8, color),
                );
            }
        }
        ToolIcon::Settings => {
            // 齿轮：圆环 + 8 个齿
            p.circle_stroke(c, 6.0, egui::Stroke::new(2.2, color));
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::PI / 4.0;
                let dir = egui::vec2(a.cos(), a.sin());
                p.line_segment(
                    [c + dir * 7.0, c + dir * 10.0],
                    egui::Stroke::new(2.0, color),
                );
            }
            p.circle_filled(c, 2.5, color);
        }
        ToolIcon::Close => {
            let d = 5.0;
            p.line_segment(
                [c + egui::vec2(-d, -d), c + egui::vec2(d, d)],
                egui::Stroke::new(2.0, color),
            );
            p.line_segment(
                [c + egui::vec2(d, -d), c + egui::vec2(-d, d)],
                egui::Stroke::new(2.0, color),
            );
        }
    }
    response.on_hover_text(tip).clicked()
}

/// sunset 风格开关：右侧圆角轨道 + 滑块。
/// 圆点开关 + 数字输入：用于「保留最近 N 张」设置。
fn cleanup_row(ui: &mut egui::Ui, enabled: &mut bool, count: &mut usize) {
    let radius = 6.0;
    let (dot_rect, dot_resp) =
        ui.allocate_exact_size(egui::vec2(radius * 2.0 + 4.0, 18.0), egui::Sense::click());
    let center = egui::pos2(dot_rect.left() + radius + 2.0, dot_rect.center().y);
    let painter = ui.painter();
    let color = if *enabled { theme::PRIMARY } else { theme::TEXT_DIM };
    painter.circle_stroke(center, radius, egui::Stroke::new(1.5, color));
    if *enabled {
        painter.circle_filled(center, radius - 3.0, color);
    }
    if dot_resp.clicked() {
        *enabled = !*enabled;
    }
    ui.label(egui::RichText::new("保留最近").color(theme::TEXT));
    ui.add(egui::DragValue::new(count).range(1..=1000).speed(1));
    ui.label(egui::RichText::new("张").color(theme::TEXT));
}

/// 日落橙单选圆点：选中时实心圆与文字均为日落橙。
fn sunset_radio(ui: &mut egui::Ui, selected: bool, label: &str) -> bool {
    let height = 18.0;
    let radius = 6.0;
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(radius * 2.0 + 4.0 + 46.0, height), egui::Sense::click());
    let center = egui::pos2(rect.left() + radius + 2.0, rect.center().y);
    let painter = ui.painter();
    let color = if selected { theme::PRIMARY } else { theme::TEXT_DIM };
    // 外圈
    painter.circle_stroke(center, radius, egui::Stroke::new(1.5, color));
    // 选中时的实心点
    if selected {
        painter.circle_filled(center, radius - 2.5, theme::PRIMARY);
    }
    // 文字
    painter.text(
        egui::pos2(rect.left() + radius * 2.0 + 8.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(12.0),
        color,
    );
    response.clicked()
}

/// 独立的日落橙开关（不带文字），返回是否被点击。
fn toggle_switch(ui: &mut egui::Ui, checked: bool) -> bool {
    let width: f32 = 38.0;
    let height: f32 = 21.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    let painter = ui.painter();
    let radius = height / 2.0;
    let bg = if checked { theme::ACCENT } else { theme::TRACK };
    painter.rect_filled(rect, radius, bg);
    let knob_x = if checked { rect.right() - radius } else { rect.left() + radius };
    painter.circle_filled(
        egui::pos2(knob_x, rect.center().y),
        radius - 3.0,
        Color32::from_rgb(245, 245, 248),
    );
    response.clicked()
}

/// 表单行：左侧标签，右侧开关。
fn label_with_switch(ui: &mut egui::Ui, label: &str, checked: &mut bool) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(label).color(theme::TEXT).size(12.0));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if toggle_switch(ui, *checked) {
                *checked = !*checked;
            }
        });
    });
}

fn sunset_toggle(ui: &mut egui::Ui, checked: &mut bool, label: &str, hint: Option<&str>) {
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(label).color(theme::TEXT).size(13.0));
            let width: f32 = 38.0;
            let height: f32 = 21.0;
            let (rect, response) = ui.allocate_exact_size(
                egui::vec2(width, height),
                egui::Sense::click(),
            );
            let painter = ui.painter();
            let radius = height / 2.0;
            let bg = if *checked { theme::ACCENT } else { theme::TRACK };
            painter.rect_filled(rect, radius, bg);
            let knob_x = if *checked {
                rect.right() - radius
            } else {
                rect.left() + radius
            };
            painter.circle_filled(
                egui::pos2(knob_x, rect.center().y),
                radius - 3.0,
                Color32::from_rgb(245, 245, 248),
            );
            if response.clicked() {
                *checked = !*checked;
            }
        });
        if let Some(hint) = hint {
            ui.label(egui::RichText::new(hint).size(10.5).color(theme::TEXT_DIM));
        }
    });
}

/// sunset 风格分组卡片标题。
fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(2.0);
    ui.label(egui::RichText::new(title).size(11.0).color(theme::ACCENT).strong());
    ui.add_space(3.0);
}

/// 统一的表单标签。
fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(12.0).color(theme::TEXT));
}

/// 返回是否被点击。
fn pill_button(ui: &mut egui::Ui, text: &str, filled: bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().min(220.0), 30.0),
        egui::Sense::click(),
    );
    let hovered = response.hovered();
    let bg = if filled {
        if hovered { theme::PRIMARY } else { theme::PRIMARY }
    } else if hovered {
        Color32::from_rgb(40, 54, 62)
    } else {
        theme::SURFACE
    };
    let text_color = if filled { theme::PRIMARY_TEXT } else { theme::TEXT };
    ui.painter()
        .rect_filled(rect, rect.height() / 2.0, bg);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(12.5),
        text_color,
    );
    response.clicked()
}

fn small_button(ui: &mut egui::Ui, text: &str) -> bool {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(text.chars().count() as f32 * 12.0 + 24.0, 28.0),
        egui::Sense::click(),
    );
    let bg = if response.hovered() {
        Color32::from_rgb(40, 54, 62)
    } else {
        theme::SURFACE
    };
    ui.painter().rect_filled(rect, rect.height() / 2.0, bg);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(12.0),
        theme::TEXT,
    );
    response.clicked()
}

/// 为 scope 内的控件统一套用 sunset 深色样式。
/// 关键：ComboBox / TextEdit 用的是 `weak_bg_fill` 与 `extreme_bg_color`，
fn apply_sunset_widget_style(ui: &mut egui::Ui) {
    let v = &mut ui.style_mut().visuals;
    v.extreme_bg_color = theme::BASE_300;
    v.panel_fill = theme::BASE_100;
    v.widgets.inactive.bg_fill = theme::SURFACE;
    v.widgets.inactive.weak_bg_fill = theme::SURFACE;
    v.widgets.hovered.bg_fill = Color32::from_rgb(40, 54, 62);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(40, 54, 62);
    v.widgets.active.bg_fill = theme::BASE_300;
    v.widgets.active.weak_bg_fill = theme::BASE_300;
    v.widgets.inactive.fg_stroke.color = theme::TEXT;
    v.widgets.hovered.fg_stroke.color = theme::TEXT;
    v.widgets.active.fg_stroke.color = theme::PRIMARY;
    v.widgets.inactive.corner_radius = egui::CornerRadius::same(8);
    v.widgets.hovered.corner_radius = egui::CornerRadius::same(8);
    v.widgets.active.corner_radius = egui::CornerRadius::same(8);
}

/// sunset 输入框：深色背景、圆角、聚焦时橙色描边。
fn sunset_text_edit(
    ui: &mut egui::Ui,
    id: &str,
    text: &mut String,
    single_line: bool,
    password: bool,
) {
    let id = egui::Id::new(id);
    ui.scope(|ui| {
        apply_sunset_widget_style(ui);
        let response = if single_line {
            ui.add(
                egui::TextEdit::singleline(text)
                    .id(id)
                    .desired_width(f32::INFINITY)
                    .password(password),
            )
        } else {
            ui.add(
                egui::TextEdit::multiline(text)
                    .id(id)
                    .desired_width(f32::INFINITY)
                    .desired_rows(3),
            )
        };
        if response.has_focus() {
            ui.painter().rect_stroke(
                response.rect.expand(1.0),
                egui::CornerRadius::same(9),
                egui::Stroke::new(1.5, theme::FOCUS),
                egui::StrokeKind::Outside,
            );
        }
    });
}

/// 自绘下拉按钮：深色底、圆角、右侧箭头，展开时橙色描边。
fn combo_button(ui: &mut egui::Ui, id: &str, label: &str, width: f32, open: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 30.0), egui::Sense::click());
    let bg = if response.hovered() {
        Color32::from_rgb(40, 54, 62)
    } else {
        theme::SURFACE
    };
    ui.painter().rect_filled(rect, 8.0, bg);
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same(8),
        egui::Stroke::new(if open { 1.5 } else { 1.0 }, if open { theme::PRIMARY } else { theme::SURFACE }),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        egui::pos2(rect.left() + 10.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(12.5),
        theme::TEXT,
    );
    let tip = egui::pos2(rect.right() - 12.0, rect.center().y);
    let (a, b, c) = if open {
        (tip + egui::vec2(-4.0, 2.0), tip + egui::vec2(4.0, 2.0), tip + egui::vec2(0.0, -3.0))
    } else {
        (tip + egui::vec2(-4.0, -2.0), tip + egui::vec2(4.0, -2.0), tip + egui::vec2(0.0, 3.0))
    };
    ui.painter().add(egui::Shape::convex_polygon(
        vec![a, b, c],
        theme::TEXT_DIM,
        egui::Stroke::NONE,
    ));
    let _ = id;
    response
}

/// 点状节点指示器：选中日落橙，未选中灰。
fn dot(ui: &mut egui::Ui, checked: bool) {
    const S: f32 = 12.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(S, S), egui::Sense::hover());
    let center = rect.center();
    if checked {
        ui.painter().circle_filled(center, S / 2.0 - 1.0, theme::PRIMARY);
    } else {
        ui.painter().circle_filled(center, S / 2.0 - 1.0, Color32::from_rgb(78, 88, 98));
    }
}

/// sunset 下拉框：未选中深灰圆角，展开时橙色描边 + 深色弹出菜单。
fn sunset_combo<T: PartialEq + Clone + std::fmt::Display>(
    ui: &mut egui::Ui,
    id: &str,
    current: &mut T,
    options: &[(T, String)],
) {
    let label = options
        .iter()
        .find(|(value, _)| value == current)
        .map(|(_, text)| text.clone())
        .unwrap_or_default();
    let id_salt = egui::Id::new(id);
    ui.scope(|ui| {
        apply_sunset_widget_style(ui);
        let response = egui::ComboBox::from_id_salt(id_salt)
            .width(ui.available_width())
            .selected_text(
                egui::RichText::new(&label)
                    .color(theme::TEXT)
                    .size(12.5),
            )
            .show_ui(ui, |ui| {
                // 弹出菜单本身也套用同款深色样式。
                apply_sunset_widget_style(ui);
                for (value, text) in options {
                    let selected = value == current;
                    let item = egui::SelectableLabel::new(
                        selected,
                        egui::RichText::new(text)
                            .color(if selected { theme::PRIMARY } else { theme::TEXT })
                            .size(12.0),
                    );
                    if ui.add(item).clicked() {
                        *current = value.clone();
                    }
                }
            })
            .response;
        // 展开或聚焦时橙色描边。
        if response.has_focus() {
            ui.painter().rect_stroke(
                response.rect.expand(1.0),
                egui::CornerRadius::same(9),
                egui::Stroke::new(1.5, theme::FOCUS),
                egui::StrokeKind::Outside,
            );
        }
    });
}

fn truncate(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        text.to_owned()
    } else {
        let mut s: String = chars[..max_chars.saturating_sub(1)].iter().collect();
        s.push('…');
        s
    }
}

fn install_chinese_font(ctx: &egui::Context) {
    let candidates = [
        ("黑体", "C:/Windows/Fonts/simhei.ttf"),
        ("等线", "C:/Windows/Fonts/Deng.ttf"),
        ("宋体", "C:/Windows/Fonts/simsun.ttc"),
    ];
    let mut fonts = egui::FontDefinitions::default();
    for (name, path) in candidates {
        if let Ok(data) = std::fs::read(path) {
            fonts
                .font_data
                .insert(name.to_owned(), egui::FontData::from_owned(data).into());
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, name.to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .insert(0, name.to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);

    // 本程序固定使用唯一的 sunset 深色主题，不使用、也不跟随系统主题。
    ctx.set_theme(egui::Theme::Dark);

    // 日落风格的全局控件配色。
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = theme::BASE_100;
    visuals.window_fill = theme::BASE_100;
    visuals.extreme_bg_color = theme::BASE_300;
    visuals.widgets.inactive.bg_fill = theme::SURFACE;
    visuals.widgets.inactive.weak_bg_fill = theme::SURFACE;
    visuals.widgets.inactive.fg_stroke.color = theme::TEXT;
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(40, 54, 62);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(40, 54, 62);
    visuals.widgets.hovered.fg_stroke.color = theme::TEXT;
    visuals.widgets.active.bg_fill = theme::BASE_300;
    visuals.widgets.active.weak_bg_fill = theme::BASE_300;
    visuals.widgets.active.fg_stroke.color = theme::PRIMARY;
    visuals.widgets.noninteractive.fg_stroke.color = theme::TEXT_DIM;
    visuals.widgets.noninteractive.bg_fill = theme::BASE_200;
    visuals.widgets.noninteractive.weak_bg_fill = theme::BASE_200;
    visuals.selection.bg_fill = theme::SELECTION;
    visuals.selection.stroke = egui::Stroke::new(1.0, theme::SELECTION_TEXT);
    visuals.hyperlink_color = theme::PRIMARY;
    // 只有这一套 sunset 深色配色：两套主题槽位都写入同样的值，
    ctx.set_visuals_of(egui::Theme::Dark, visuals.clone());
    ctx.set_visuals_of(egui::Theme::Light, visuals);

    // 全局圆角与间距。
    let mut style = (*ctx.style()).clone();
    style.visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(8);
    style.visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(8);
    style.visuals.widgets.active.corner_radius = egui::CornerRadius::same(8);
    style.visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(8);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    ctx.set_style(style);
}

fn window_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../assets/icon.png");
    let image = image::load_from_memory(bytes).ok()?.to_rgba8();
    Some(egui::IconData {
        rgba: image.as_raw().to_vec(),
        width: image.width(),
        height: image.height(),
    })
}

fn main() -> eframe::Result<()> {
    let _instance_guard = match system::acquire_single_instance() {
        Some(handle) => handle,
        None => return Ok(()),
    };

    // 开机自启通过 --tray 参数静默运行：只显示托盘图标，不打开窗口。
    let start_in_tray = std::env::args().any(|arg| arg == "--tray");

    // 自检开机启动项：exe 挪到别的文件夹后，启动项路径会自动修正；
    // 设置里关闭但注册表残留时会自动删除。
    let settings = Settings::load();
    let _ = system::sync_startup_registry(settings.run_at_startup);

    // 静默启动时窗口不会显示，update() 可能长期不运行，
    if start_in_tray {
        system::set_background_priority(true);
    }

    // 托盘 + 后台服务在 eframe 启动前创建，独立于 UI 刷新循环。
    let tray = Tray::new(settings.interval_minutes == 0, settings.run_at_startup);
    let (service_tx, service_rx) = channel();
    let window_ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(!start_in_tray));
    let (window_req_tx, window_req_rx) = channel::<()>();

    if let Some((tray, tray_rx)) = tray {
        let tray_control = tray.control_sender();
        service::start(
            tray_rx,
            service_tx,
            window_ready.clone(),
            window_req_tx,
            tray_control,
        );

        if start_in_tray {
            // 静默启动：完全不创建窗口，只在托盘请求时才建窗口。
            // 这样首帧不可能被 eframe 强制显示，也就没有任何启动闪烁。
            //
            if !pump_messages_until(&window_req_rx) {
                return Ok(());
            }
            window_ready.store(true, std::sync::atomic::Ordering::Release);
            // 建窗口后立即显示（托盘点击的语义就是「打开窗口」）。
            return run_app(Some(tray), service_rx, true);
        }
        // 正常启动（双击 exe）：直接显示最大化窗口。
        return run_app(Some(tray), service_rx, true);
    }
    run_app(None, service_rx, !start_in_tray)
}

/// 静默驻留：跑 Win32 消息循环（供托盘图标接收点击/菜单事件），
/// 直到收到「创建窗口」请求。返回 false 表示请求通道断开，应退出。
fn pump_messages_until(request: &Receiver<()>) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };
    loop {
        // 有建窗请求 → 结束驻留，交给 eframe。
        match request.try_recv() {
            Ok(()) => return true,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return false,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        // 把本线程窗口消息队列里的消息全部派发出去（托盘点击就在这里被处理）。
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn run_app(
    tray: Option<Tray>,
    service_rx: Receiver<ServiceEvent>,
    show_on_start: bool,
) -> eframe::Result<()> {
    let mut viewport = egui::ViewportBuilder::default().with_title("随遇壁纸 - Wanderwall");
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    // 两种情况都先以「极小 + 不可见」创建：
    viewport = viewport.with_visible(false).with_inner_size(egui::vec2(1.0, 1.0));
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "随遇壁纸 - Wanderwall",
        options,
        Box::new(move |cc| {
            install_chinese_font(&cc.egui_ctx);
            Ok(Box::new(WanderApp::new(
                cc,
                !show_on_start,
                tray,
                service_rx,
            )))
        }),
    )
}
