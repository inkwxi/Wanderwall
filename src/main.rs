#![windows_subsystem = "windows"]

mod photo;
mod service;
mod settings;
mod system;
mod tray;

use eframe::egui;
use egui::{Area, Color32, TextureHandle, TextureOptions, ViewportCommand};
use photo::Photo;
use service::ServiceEvent;
use settings::{now_secs, Settings, RESOLUTIONS};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};
use tray::Tray;

type FetchResult = Result<(Photo, egui::ColorImage), String>;

#[derive(Clone, Copy, PartialEq)]
enum Panel {
    None,
    Settings,
    Filter,
}

/// 设置面板的分区。首屏「常规」放最高优先级的开关（开机自启、同步），
/// 画质与存储各自独立一屏，避免一条长列表往下拖。
#[derive(Clone, Copy, PartialEq)]
enum SettingsTab {
    General,
    Quality,
    Storage,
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
    settings_tab: SettingsTab,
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
    /// 面板刚打开的时刻：进出场动效用它算进度（0→1），不用动画状态机。
    panel_opened_at: Instant,
    /// 上一帧显示的是哪个面板，用来判断「刚切换」。
    shown_panel: Panel,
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
            settings_tab: SettingsTab::General,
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
            panel_opened_at: Instant::now(),
            shown_panel: Panel::None,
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
        if let Ok(pixels) = photo::to_color_image(bytes) {
            self.set_texture_pixels(ctx, pixels);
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
            // fetch 已在后台线程解码，UI 线程只上传纹理。
            let _ = tx.send(photo::fetch(&settings));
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
            let bg = egui::Frame::new()
                .fill(theme::glass(theme::GLASS_ALPHA))
                .corner_radius(10.0)
                .stroke(egui::Stroke::new(1.0_f32, theme::line(30)))
                .shadow(egui::epaint::Shadow {
                    offset: [0, 8],
                    blur: 20,
                    spread: 0,
                    color: theme::shadow(),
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
                            egui::vec2(width - 14.0, 28.0),
                            egui::Sense::click(),
                        );
                        if selected {
                            ui.painter().rect_filled(rect, 6.0, theme::accent_fill(31));
                        } else if resp.hovered() {
                            ui.painter().rect_filled(rect, 6.0, theme::hover_fill());
                        }
                        ui.painter().text(
                            egui::pos2(rect.left() + 8.0, rect.center().y),
                            egui::Align2::LEFT_CENTER,
                            text,
                            egui::FontId::proportional(12.0),
                            if selected { theme::PRIMARY } else { theme::TEXT_2 },
                        );
                        if resp.clicked() {
                            if value == 0 {
                                // 选「关闭」等同暂停：记住原间隔，恢复时还原，否则会被静默丢弃。
                                if self.settings.interval_minutes > 0 {
                                    self.settings.interval_before_pause =
                                        self.settings.interval_minutes;
                                }
                            } else {
                                self.settings.interval_before_pause = 0;
                            }
                            self.settings.interval_minutes = value;
                            self.settings.save();
                            if let Some(t) = &self.tray {
                                t.set_pause_text(value == 0);
                            }
                            close = true;
                        }
                    }
                } else if which == "resolution" {
                    let active = self.settings.active_resolutions();
                    for item in RESOLUTIONS {
                        let checked = active.iter().any(|s| s == item);
                        let (rect, resp) = ui.allocate_exact_size(
                            egui::vec2(width - 14.0, 28.0),
                            egui::Sense::click(),
                        );
                        if resp.hovered() {
                            ui.painter().rect_filled(rect, 6.0, theme::hover_fill());
                        }
                        // 选中指示：小方块，选中填橙、未选留细边框
                        let box_rect = egui::Rect::from_center_size(
                            egui::pos2(rect.left() + 13.0, rect.center().y),
                            egui::vec2(13.0, 13.0),
                        );
                        if checked {
                            ui.painter().rect_filled(box_rect, 3.0, theme::PRIMARY);
                        } else {
                            ui.painter().rect_stroke(
                                box_rect,
                                egui::CornerRadius::same(3),
                                egui::Stroke::new(1.0_f32, theme::BORDER_STRONG),
                                egui::StrokeKind::Inside,
                            );
                        }
                        ui.painter().text(
                            egui::pos2(rect.left() + 28.0, rect.center().y),
                            egui::Align2::LEFT_CENTER,
                            *item,
                            egui::FontId::proportional(12.0),
                            if checked { theme::TEXT } else { theme::TEXT_2 },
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
                ServiceEvent::SettingsChanged => self.sync_tray_menu(),
                ServiceEvent::Message(text) => self.show_message(text),
                ServiceEvent::PhotoChanged {
                    title,
                    photographer,
                    source,
                    fallback,
                    pixels,
                } => {
                    self.set_texture_pixels(ctx.clone(), pixels);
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
        Area::new(egui::Id::new("toolbar"))
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -14.0))
            // 关掉淡入：Area 的默认淡入会连续重绘多帧，每帧都要重画整张全屏壁纸，
            // 表现就是面板「从上往下一点点展开」。
            .fade_in(false)
            .show(ctx, |ui| {
                // 工具栏是这个程序唯一的操作入口，壁纸只是背景板，
                // 所以它是整屏唯一允许「跳出来」的元件：
                //   1. 磨砂底——壁纸透出来一点点，能看清它在哪，又不至于糊掉图标；
                //   2. 图标直接用日落橙——橙色本身就等于「这里可点」，
                //      比在面板边缘加一圈橙描边更直接，也不会把橙稀释成装饰色；
                //   3. 加深阴影，保证在任何壁纸上都浮得起来。
                egui::Frame::new()
                    .fill(theme::glass(theme::GLASS_ALPHA))
                    .corner_radius(12.0)
                    .stroke(egui::Stroke::new(1.0_f32, theme::border()))
                    .shadow(egui::epaint::Shadow {
                        offset: [0, 8],
                        blur: 26,
                        spread: 1,
                        color: theme::shadow(),
                    })
                    .inner_margin(egui::Margin::symmetric(5, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(2.0, 0.0);
                            const ICON: Color32 = theme::PRIMARY;
                            if icon_button(ui, ToolIcon::Previous, "上一张", ICON, false) {
                                self.previous();
                            }
                            let paused = self.settings.interval_minutes == 0;
                            let pause_icon = if paused { ToolIcon::Play } else { ToolIcon::Pause };
                            let pause_tip = if paused { "继续自动更换" } else { "暂停自动更换" };
                            if icon_button(ui, pause_icon, pause_tip, ICON, paused) {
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
                            if icon_button(ui, ToolIcon::Next, "下一张", ICON, false) {
                                self.request_new();
                            }
                            ui.add_space(4.0);
                            // 分隔线：把「换图」与「面板」两类动作分开。
                            let (sep, _) = ui.allocate_exact_size(egui::vec2(1.0, 20.0), egui::Sense::hover());
                            ui.painter().vline(
                                sep.center().x,
                                sep.y_range(),
                                egui::Stroke::new(1.0_f32, theme::line(20)),
                            );
                            ui.add_space(4.0);
                            if icon_button(ui, ToolIcon::Folder, "打开保存文件夹", ICON, false) {
                                system::open_folder(&self.settings.save_folder);
                            }
                            let filter_active = self.panel == Panel::Filter;
                            if icon_button(ui, ToolIcon::Filter, "筛选", ICON, filter_active) {
                                self.panel = if filter_active { Panel::None } else { Panel::Filter };
                            }
                            let settings_active = self.panel == Panel::Settings;
                            if icon_button(ui, ToolIcon::Settings, "设置", ICON, settings_active) {
                                self.panel = if settings_active { Panel::None } else { Panel::Settings };
                                // 每次打开都回到首屏：用户回来时先看到开机自启与同步这类最高优先级项。
                                self.settings_tab = SettingsTab::General;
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
        if let Some((text, at)) = &self.message {
            // 淡入 + 轻微上移，和面板同一手感。
            let t = (at.elapsed().as_secs_f32() / theme::MOTION_SLOW).clamp(0.0, 1.0);
            let t = ease(t);
            if t < 1.0 {
                ctx.request_repaint_after(Duration::from_millis(8));
            }
            const W: f32 = 360.0;
            Area::new(egui::Id::new("message"))
                .anchor(
                    egui::Align2::CENTER_BOTTOM,
                    egui::vec2(0.0, -70.0 + 8.0 * (1.0 - t)),
                )
                .fade_in(false)
                .show(ctx, |ui| {
                    ui.multiply_opacity(t);
                    ui.set_width(W);
                    egui::Frame::new()
                        .fill(theme::glass(theme::GLASS_ALPHA))
                        .corner_radius(8.0)
                        .stroke(egui::Stroke::new(1.0_f32, theme::line(30)))
                        .shadow(egui::epaint::Shadow {
                            offset: [0, 6],
                            blur: 16,
                            spread: 0,
                            color: theme::shadow(),
                        })
                        .inner_margin(egui::Margin::symmetric(16, 11))
                        .show(ui, |ui| {
                            ui.set_width(W - 32.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new(text)
                                        .color(theme::TEXT_2)
                                        .size(12.5),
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

    fn draw_settings_panel(&mut self, ctx: &egui::Context, enter: f32) {
        // 宽屏面板：分左右两栏，一屏能放下整组设置，不必靠往下拖。
        const W: f32 = 620.0;
        /// 内容左右内缩：所有文字、控件、分隔线都对齐到这条线，
        /// 横线也不再伸到 12px 圆角外面。
        const PAD: f32 = 20.0;
        // 头/底两块用显式矩形钉住，滚动区夹在中间。
        // 以前靠 add_space 一路累加再读 cursor()，控件字号一动就整体漂移，底栏横线会跑到圆角外。
        // 头部 = 14 + 30 标题行 + 10 + 线 + 10 + 30 分区标签 = 94，取 96 留 2 余量。
        const HEADER_H: f32 = 96.0;
        const FOOTER_H: f32 = 64.0;

        // 居中显示：Anchor CENTER_CENTER，偏移 0。
        // 高度取「屏幕高 - 152」与 620 的较小值：加宽到 620 后不该再撑成一根竖直长条，
        // 620×620 接近方形，分区后每屏内容都放得下，滚动很少发生。
        // 152 = 上下各 76，底边正好落在居中工具栏（约 58px）上方。
        let max_h = (ctx.screen_rect().height() - 152.0).min(620.0).max(240.0);

        Area::new(egui::Id::new("settings_panel"))
            .anchor(
                egui::Align2::CENTER_CENTER,
                // 进场时从下方 14px 滑到终点，配合淡入就是 monk-ui 的「淡入上移」。
                egui::vec2(0.0, 14.0 * (1.0 - enter)),
            )
            // 显式给出首帧尺寸，跳过 sizing pass：首帧尺寸未知时会先用默认
            // 320×160 画一帧再逐帧收敛，看起来就是面板从上往下一点点长出来。
            .default_size(egui::vec2(W, max_h))
            .fade_in(false)
            .show(ctx, |ui| {
                ui.multiply_opacity(enter);
                ui.set_width(W);
                panel_frame().show(ui, |ui| {
                    ui.set_width(W);
                    ui.set_height(max_h);
                    let full = ui.max_rect();
                    let header_rect = egui::Rect::from_min_size(
                        full.min,
                        egui::vec2(full.width(), HEADER_H),
                    );
                    let footer_rect = egui::Rect::from_min_max(
                        egui::pos2(full.left(), full.bottom() - FOOTER_H),
                        full.right_bottom(),
                    );
                    let body_rect = egui::Rect::from_min_max(
                        egui::pos2(full.left(), header_rect.bottom()),
                        egui::pos2(full.right(), footer_rect.top()),
                    );

                    // —— 头部 ——
                    ui.allocate_new_ui(
                        egui::UiBuilder::new()
                            .max_rect(header_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                        |ui| {
                            ui.set_width(header_rect.width());
                            ui.add_space(14.0);
                            ui.horizontal(|ui| {
                                ui.add_space(PAD);
                                ui.label(egui::RichText::new("设置").size(15.0).color(theme::TEXT));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.add_space(PAD - 6.0);
                                        if icon_button(
                                            ui,
                                            ToolIcon::Close,
                                            "关闭",
                                            theme::TEXT_DIM,
                                            false,
                                        ) {
                                            self.panel = Panel::None;
                                        }
                                    },
                                );
                            });
                            ui.add_space(10.0);
                            // 位置写死成 header 内的偏移，不去读 cursor —— 行高随字号变化时
                            // 读出来的值会漂，这条线就跟着跑。
                            ui.painter().hline(
                                header_rect.x_range().shrink(PAD),
                                header_rect.top() + 54.0,
                                egui::Stroke::new(1.0_f32, theme::line(16)),
                            );
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                ui.add_space(PAD);
                                settings_tabs(ui, &mut self.settings_tab);
                            });
                        },
                    );

                    // —— 内容 ——
                    ui.allocate_new_ui(
                        egui::UiBuilder::new()
                            .max_rect(body_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                        |ui| {
                            ui.set_width(W);
                            egui::ScrollArea::vertical()
                                .id_salt("settings_scroll")
                                .max_height(body_rect.height())
                                // 隐藏滚动条：细条贴在中性近黑面板上很扎眼。
                                // 滚轮与按住内容拖动（drag_to_scroll 默认 true）都照旧可用。
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysHidden,
                                )
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.set_width(W);
                                    ui.add_space(14.0);
                                    ui.horizontal(|ui| {
                                        ui.add_space(PAD);
                                        ui.vertical(|ui| {
                                            ui.set_width(W - PAD * 2.0);
                                            match self.settings_tab {
                                                SettingsTab::General => self.settings_general(ui),
                                                SettingsTab::Quality => self.settings_quality(ui),
                                                SettingsTab::Storage => self.settings_storage(ui),
                                            }
                                            ui.add_space(16.0);
                                        });
                                    });
                                });
                        },
                    );

                    // —— 底栏 ——
                    ui.allocate_new_ui(
                        egui::UiBuilder::new()
                            .max_rect(footer_rect)
                            .layout(egui::Layout::top_down(egui::Align::Center)),
                        |ui| {
                            ui.set_width(footer_rect.width());
                            footer_surface(ui, footer_rect);
                            ui.add_space(16.0);
                            // 按钮组在面板里水平居中，不靠左。
                            let (save, quit) = footer_actions(ui, "保存设置", Some("退出程序"));
                            if save {
                                self.save_and_close();
                            }
                            if quit {
                                if let Some(tray) = &self.tray {
                                    tray.quit();
                                }
                                std::process::exit(0);
                            }
                        },
                    );
                });
            });
    }

    /// 首屏「常规」：最高优先级的开关都放这里 —— 开机自启、同步、更新间隔。
    /// 一屏装完，不需要往下拖。
    fn settings_general(&mut self, ui: &mut egui::Ui) {
        self.draw_wallpaper_card(ui);
        ui.add_space(10.0);

        // 两栏：左「启动与同步」，右「更换规则」。宽屏下并排而不是上下串成一条长列表。
        let col_w = (ui.available_width() - 24.0) / 2.0;
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(col_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(col_w);
                    section(ui, "启动与同步");
                    sunset_toggle(
                        ui,
                        &mut self.settings.run_at_startup,
                        "开机自动启动（静默）",
                        Some("登录后仅在托盘运行，不打开窗口。"),
                    );
                    ui.add_space(8.0);
                    sunset_toggle(ui, &mut self.settings.update_wallpaper, "更新桌面壁纸", None);
                    sunset_toggle(ui, &mut self.settings.update_lock, "更新锁屏界面", None);
                    sunset_toggle(ui, &mut self.settings.notify, "更换时提示", None);
                },
            );
            ui.add_space(24.0);
            ui.allocate_ui_with_layout(
                egui::vec2(col_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(col_w);
                    section(ui, "更换规则");
                    field_label(ui, "更新间隔");
                    let interval_text = interval_label(self.settings.interval_minutes).to_string();
                    let interval_open = self.open_combo.as_deref() == Some("interval");
                    let resp = combo_button(
                        ui,
                        "interval",
                        &interval_text,
                        ui.available_width().min(COMBO_W),
                        interval_open,
                    );
                    if resp.clicked() {
                        self.toggle_combo("interval", resp.rect.left_bottom() + egui::vec2(0.0, 4.0));
                    }
                    ui.add_space(12.0);
                    info_row(
                        ui,
                        // 「分辨率」单独出现时容易被读成显示器分辨率，明确成「壁纸」。
                        "当前壁纸分辨率",
                        &if self.settings.last_width > 0 {
                            format!("{} × {}", self.settings.last_width, self.settings.last_height)
                        } else {
                            "尚未获取".to_string()
                        },
                    );
                    info_row(
                        ui,
                        "适配比例",
                        &system::detect_screens()
                            .map(|s| s.describe())
                            .unwrap_or_else(|| "未检测到显示器".to_string()),
                    );
                },
            );
        });
    }

    /// 画质：「自动适配 / 手动挑分辨率」两条互斥路径，加上倍率与保留数量。
    fn settings_quality(&mut self, ui: &mut egui::Ui) {
        section(ui, "分辨率");
        sunset_toggle(
            ui,
            &mut self.settings.auto_resolution,
            "自动适配屏幕分辨率",
            Some("按显示器布局自动决定取图尺寸；关闭后可手动挑选。"),
        );
        ui.add_space(10.0);
        if self.settings.auto_resolution {
            sunset_toggle(
                ui,
                &mut self.settings.cap_4k,
                "限制最大 4K",
                Some("超高分辨率屏幕也最多取 3840 宽。"),
            );
            ui.add_space(10.0);
            field_label(ui, "壁纸尺寸倍率");
            let mut scale = self.settings.resolution_scale;
            segmented(
                ui,
                &mut scale,
                &[(1.0, "1×"), (1.25, "1.25×"), (1.5, "1.5×"), (2.0, "2×")],
            );
            if (scale - self.settings.resolution_scale).abs() > 0.001 {
                self.settings.resolution_scale = scale;
                self.settings.save();
            }
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("倍率越高图片越锐利，文件也越大。")
                    .size(11.0)
                    .color(theme::SUBTLE),
            );
        } else {
            field_label(ui, "壁纸分辨率（可多选，随机取其一）");
            let active = self.settings.active_resolutions();
            let res_text = if active.is_empty() {
                "未选择".to_string()
            } else if active.len() == 1 {
                active[0].clone()
            } else {
                format!("{} 等 {} 项", active[0], active.len())
            };
            let res_open = self.open_combo.as_deref() == Some("resolution");
            let resp = combo_button(
                ui,
                "resolution",
                &res_text,
                ui.available_width().min(FIELD_MAX_W),
                res_open,
            );
            if resp.clicked() {
                self.toggle_combo("resolution", resp.rect.left_bottom() + egui::vec2(0.0, 4.0));
            }
        }

        ui.add_space(18.0);
        section(ui, "保留数量");
        cleanup_row(
            ui,
            &mut self.settings.keep_recent_enabled,
            &mut self.settings.keep_recent_count,
        );
        ui.label(
            egui::RichText::new("开启后只保留最近若干张，关闭则保留全部。")
                .size(11.0)
                .color(theme::SUBTLE),
        );
    }

    /// 存储：保存位置 + 来源密钥。
    fn settings_storage(&mut self, ui: &mut egui::Ui) {
        section(ui, "保存位置");
        ui.horizontal(|ui| {
            // 整行宽度对齐其他表单控件（FIELD_MAX_W），「浏览」贴在这组宽度的右端，
            // 不跟着面板一起拉到 580 那么长。
            let bw = 52.0;
            let row_w = ui.available_width().min(FIELD_MAX_W);
            ui.allocate_ui_with_layout(
                egui::vec2(row_w - bw - 8.0, 28.0),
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
        ui.add_space(8.0);
        if small_button(ui, "打开壁纸文件夹") {
            system::open_folder(&self.settings.save_folder);
        }

        ui.add_space(18.0);
        section(ui, "图片来源");
        field_label(ui, "Unsplash Access Key（可选）");
        // 密钥只有一串字符，不需要占满整行；限宽后与下拉框、路径框同一列宽。
        ui.scope(|ui| {
            ui.set_max_width(FIELD_MAX_W);
            sunset_text_edit(ui, "access_key", &mut self.settings.access_key, true, true);
        });
        ui.add_space(6.0);
        ui.hyperlink_to(
            egui::RichText::new("免费申请密钥").size(12.0),
            "https://unsplash.com/developers",
        );
        ui.label(
            egui::RichText::new("留空则使用随机图库；填入后可启用关键词筛选。")
                .size(11.0)
                .color(theme::SUBTLE),
        );
    }

    /// 壁纸信息卡：缩略图 + 标题 + 摄影师 / 分辨率。整卡可点，打开来源页。
    fn draw_wallpaper_card(&mut self, ui: &mut egui::Ui) {
        const THUMB: f32 = 44.0;
        const H: f32 = 64.0;
        let has_url = !self.source_url.is_empty();
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), H), egui::Sense::click());
        // 悬停时整卡边框提亮，走一次缓动 —— 直接跳变会显得生硬。
        let hover = ui.ctx().animate_bool_with_time(ui.auto_id_with("card_hover"), resp.hovered() && has_url, theme::MOTION);
        let p = ui.painter();
        p.rect_filled(rect, 8.0, theme::field());
        p.rect_stroke(
            rect,
            egui::CornerRadius::same(8),
            egui::Stroke::new(1.0_f32, theme::line((14.0 + 20.0 * hover) as u8)),
            egui::StrokeKind::Inside,
        );

        let thumb = egui::Rect::from_min_size(
            rect.min + egui::vec2(10.0, 10.0),
            egui::vec2(THUMB, THUMB),
        );
        match &self.texture {
            Some(t) => {
                let size = t.size_vec2();
                // 等比裁切铺满缩略图方框
                let scale = (THUMB / size.x).max(THUMB / size.y);
                let full = size * scale;
                let uv = egui::Rect::from_min_size(
                    egui::pos2(
                        (full.x - THUMB) / 2.0 / full.x,
                        (full.y - THUMB) / 2.0 / full.y,
                    ),
                    egui::vec2(THUMB / full.x, THUMB / full.y),
                );
                // 走 Image 而不是 Shape::image：只有它带 corner_radius，
                // 否则缩略图是硬直角，和卡片 8px 圆角相撞。
                egui::Image::new((t.id(), thumb.size()))
                    .uv(uv)
                    .corner_radius(8.0)
                    .paint_at(ui, thumb);
            }
            None => {
                ui.painter().rect_filled(thumb, 8.0, theme::field());
            }
        }

        // 文字区：面板已是 620 宽，没必要再按字符数硬截 —— 只有真放不下才省略号。
        // 用 galley 实测宽度，中文/西文混排都准。
        let text_x = thumb.right() + 12.0;
        let text_w = (rect.right() - 12.0 - text_x).max(40.0);
        let title = if self.status_title.is_empty() {
            "正在加载壁纸…"
        } else {
            self.status_title.as_str()
        };
        let mut meta = if self.status_meta.is_empty() {
            "本地壁纸".to_string()
        } else {
            self.status_meta.clone()
        };
        if self.settings.last_width > 0 {
            meta.push_str(&format!(" · {} × {}", self.settings.last_width, self.settings.last_height));
        }
        // 两行都强制单行 + 省略号。标题是英文描述，长度不可控，允许换行会占两行，
        // 把固定 dy 定位的第二行（摄影师/分辨率）直接压住 —— 卡片高度只有 64。
        let row = |text: String, size: f32, color: Color32| {
            let mut job = egui::text::LayoutJob::simple(
                text,
                egui::FontId::proportional(size),
                color,
                text_w,
            );
            job.wrap.max_rows = 1;
            job.wrap.break_anywhere = true;
            ui.painter().layout_job(job)
        };
        let t_galley = row(title.to_string(), 13.0, theme::TEXT);
        let m_galley = row(meta, 11.0, theme::SUBTLE);
        let gap = 3.0;
        let block_h = t_galley.size().y + gap + m_galley.size().y;
        let top = rect.center().y - block_h / 2.0;
        p.galley(egui::pos2(text_x, top), t_galley.clone(), theme::TEXT);
        p.galley(
            egui::pos2(text_x, top + t_galley.size().y + gap),
            m_galley,
            theme::SUBTLE,
        );

        if resp.clicked() && has_url {
            ui.ctx().open_url(egui::OpenUrl::new_tab(self.source_url.clone()));
        }
    }

    /// 保存全部设置并关闭面板（底部主按钮）。
    fn save_and_close(&mut self) {
        self.settings.save_folder = std::path::PathBuf::from(&self.temp_save_folder);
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

    fn draw_filter_panel(&mut self, ctx: &egui::Context, enter: f32) {
        const W: f32 = 620.0;
        const PAD: f32 = 20.0;
        // 同一套显式矩形布局，理由见 draw_settings_panel。
        // 头部 = 14 + 30 标题行 + 10 + 线 = 54，再留 16 给线下方 → 70。
        const HEADER_H: f32 = 70.0;
        const FOOTER_H: f32 = 64.0;
        let max_h = (ctx.screen_rect().height() - 152.0).min(620.0).max(240.0);

        Area::new(egui::Id::new("filter_panel"))
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 14.0 * (1.0 - enter)))
            .default_size(egui::vec2(W, max_h))
            .fade_in(false)
            .show(ctx, |ui| {
                ui.multiply_opacity(enter);
                ui.set_width(W);
                panel_frame().show(ui, |ui| {
                    ui.set_width(W);
                    ui.set_height(max_h);
                    let full = ui.max_rect();
                    let header_rect = egui::Rect::from_min_size(
                        full.min,
                        egui::vec2(full.width(), HEADER_H),
                    );
                    let footer_rect = egui::Rect::from_min_max(
                        egui::pos2(full.left(), full.bottom() - FOOTER_H),
                        full.right_bottom(),
                    );
                    let body_rect = egui::Rect::from_min_max(
                        egui::pos2(full.left(), header_rect.bottom()),
                        egui::pos2(full.right(), footer_rect.top()),
                    );

                    // —— 头部 ——
                    ui.allocate_new_ui(
                        egui::UiBuilder::new()
                            .max_rect(header_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                        |ui| {
                            ui.set_width(header_rect.width());
                            ui.add_space(14.0);
                            ui.horizontal(|ui| {
                                ui.add_space(PAD);
                                ui.label(egui::RichText::new("筛选").size(15.0).color(theme::TEXT));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.add_space(PAD - 6.0);
                                        if icon_button(
                                            ui,
                                            ToolIcon::Close,
                                            "关闭",
                                            theme::TEXT_DIM,
                                            false,
                                        ) {
                                            self.panel = Panel::None;
                                        }
                                    },
                                );
                            });
                            ui.add_space(10.0);
                            ui.painter().hline(
                                header_rect.x_range().shrink(PAD),
                                header_rect.top() + 54.0,
                                egui::Stroke::new(1.0_f32, theme::line(16)),
                            );
                        },
                    );

                    // —— 内容 ——
                    ui.allocate_new_ui(
                        egui::UiBuilder::new()
                            .max_rect(body_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                        |ui| {
                            ui.set_width(W);
                            egui::ScrollArea::vertical()
                                .id_salt("filter_scroll")
                                .max_height(body_rect.height())
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysHidden,
                                )
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.set_width(W);
                                    ui.add_space(16.0);
                                    ui.horizontal(|ui| {
                                        ui.add_space(PAD);
                                        ui.vertical(|ui| {
                                            ui.set_width(W - PAD * 2.0);

                                            // 两个关键词框并排：加宽到 620 后单栏会把输入框拉成一条，
                                            // 并排既填满宽度又能一眼对比「要什么」和「不要什么」。
                                            let col_w = (ui.available_width() - 24.0) / 2.0;
                                            ui.horizontal_top(|ui| {
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(col_w, 0.0),
                                                    egui::Layout::top_down(egui::Align::Min),
                                                    |ui| {
                                                        ui.set_width(col_w);
                                                        label_with_switch(
                                                            ui,
                                                            "搜索关键词",
                                                            &mut self.settings.search_enabled,
                                                        );
                                                        sunset_text_edit(
                                                            ui,
                                                            "search_terms",
                                                            &mut self.settings.search_terms,
                                                            false,
                                                            false,
                                                        );
                                                        ui.label(
                                                            egui::RichText::new(
                                                                if self.settings.search_enabled {
                                                                    "英文、逗号分隔。留空则获取任意图片。"
                                                                } else {
                                                                    "已关闭：将获取任意图片，填写的词仍会保留。"
                                                                },
                                                            )
                                                            .size(11.0)
                                                            .color(theme::SUBTLE),
                                                        );
                                                    },
                                                );
                                                ui.add_space(24.0);
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(col_w, 0.0),
                                                    egui::Layout::top_down(egui::Align::Min),
                                                    |ui| {
                                                        ui.set_width(col_w);
                                                        label_with_switch(
                                                            ui,
                                                            "排除关键词",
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
                                                            egui::RichText::new(
                                                                if self.settings.exclude_enabled {
                                                                    "标题或描述含这些词时丢弃并重取，最多重试 2 次。"
                                                                } else {
                                                                    "已关闭：不做排除，填写的词仍会保留。"
                                                                },
                                                            )
                                                            .size(11.0)
                                                            .color(theme::SUBTLE),
                                                        );
                                                    },
                                                );
                                            });

                                            ui.add_space(18.0);
                                            section(ui, "内容");
                                            sunset_toggle(
                                                ui,
                                                &mut self.settings.content_filter,
                                                "内容过滤（排除敏感内容）",
                                                Some("使用 Unsplash 官方安全等级，过滤被标记为敏感的内容。"),
                                            );
                                            ui.add_space(16.0);
                                        });
                                    });
                                });
                        },
                    );

                    // —— 底栏 ——
                    ui.allocate_new_ui(
                        egui::UiBuilder::new()
                            .max_rect(footer_rect)
                            .layout(egui::Layout::top_down(egui::Align::Center)),
                        |ui| {
                            ui.set_width(footer_rect.width());
                            footer_surface(ui, footer_rect);
                            ui.add_space(16.0);
                            if footer_actions(ui, "应用设置", None).0 {
                                self.settings.save();
                                self.panel = Panel::None;
                                self.show_message("筛选设置已保存");
                            }
                        },
                    );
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

        if self.panel != self.shown_panel {
            self.shown_panel = self.panel;
            self.panel_opened_at = Instant::now();
        }
        // 面板进出场：按打开后经过的时间算进度，淡入 + 轻微上移。
        // 用时间戳而不是动画状态机，面板关掉再打开时进度自然回到 0，不会残留。
        let enter = (self.panel_opened_at.elapsed().as_secs_f32() / theme::MOTION_SLOW).clamp(0.0, 1.0);
        let enter = ease(enter);
        if enter < 1.0 {
            ctx.request_repaint_after(Duration::from_millis(8));
        }

        if self.panel == Panel::Settings {
            self.draw_settings_panel(ctx, enter);
        } else if self.panel == Panel::Filter {
            self.draw_filter_panel(ctx, enter);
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
                            ui.add_space(-40.0);
                            let text = if self.busy {
                                "正在获取图片…"
                            } else {
                                "点击画面加载下一张图片"
                            };
                            ui.label(egui::RichText::new(text).color(theme::TEXT).size(14.0));
                            ui.add_space(6.0);
                            for line in [
                                "设置中可调整更新频率与同步方式",
                                "筛选按钮可用关键词和分辨率过滤图片",
                                "无密钥模式下图片来自 Picsum / Unsplash",
                            ] {
                                ui.label(
                                    egui::RichText::new(line).color(theme::SUBTLE).size(12.0),
                                );
                            }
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

// —— monk-ui 工具风：中性近黑色阶 + 日落橙强调 ——
// 层次靠亮度差而非色相，底色中性、卡片逐级提亮，橙色只留给主行动与焦点。
mod theme {
    use eframe::egui::Color32;

    // 表面三级：窗口底 → 卡片 → 卡片内次级块
    pub const BASE_100: Color32 = Color32::from_rgb(8, 9, 12); // #08090C 窗口/面板底
    pub const BASE_200: Color32 = Color32::from_rgb(14, 16, 21); // #0E1015 卡片
    pub const SURFACE: Color32 = Color32::from_rgb(27, 31, 40); // #1B1F28 悬停 / 轨道

    // 边框：叠在表面上的白色半透明，不写死灰色（换底色时自动跟随）
    pub const BORDER_STRONG: Color32 = Color32::from_rgb(38, 43, 54);

    /// 卡片 / 输入框的 1px 细边框。
    pub fn border() -> Color32 {
        line(22)
    }

    /// 控件（卡片/下拉框/输入框/分段控件）的边框：比面板边框亮一档。
    /// 控件底现在是半透明白叠加（`field()`），若还沿用面板的 `line(22)`，
    /// 边框只比填充亮 4 级，半透明底下边界就糊了 —— 控件必须自己划出轮廓。
    pub fn field_line() -> Color32 {
        line(34)
    }

    /// 悬停时的浅色叠加底（白色 4%）。
    pub fn hover_fill() -> Color32 {
        line(10)
    }

    // 文字四级
    pub const TEXT: Color32 = Color32::from_rgb(241, 245, 249); // #F1F5F9
    pub const TEXT_2: Color32 = Color32::from_rgb(203, 213, 225); // #CBD5E1
    pub const TEXT_DIM: Color32 = Color32::from_rgb(148, 163, 184); // #94A3B8
    pub const SUBTLE: Color32 = Color32::from_rgb(100, 116, 139); // #64748B

    /// 文字选中底色：偏深的蓝紫，与浅色文字形成足够对比，选中后可读。
    pub const SELECTION: Color32 = Color32::from_rgb(58, 74, 138);
    /// 选中文字的描边/强调色。
    pub const SELECTION_TEXT: Color32 = Color32::from_rgb(226, 234, 242);

    // 日落橙：主色保持原样，渐变第二色取同色系偏琥珀
    pub const PRIMARY: Color32 = Color32::from_rgb(255, 134, 91); // #FF865B
    pub const PRIMARY_2: Color32 = Color32::from_rgb(245, 162, 93); // #F5A25D 渐变末端
    pub const PRIMARY_TEXT: Color32 = Color32::from_rgb(26, 11, 2); // #1A0B02 橙底上的字
    pub const FOCUS: Color32 = Color32::from_rgb(255, 134, 91);

    /// 半透明橙底（选中/激活态的底色），预乘后直接给 painter 用。
    pub fn accent_fill(a: u8) -> Color32 {
        let k = a as u16;
        Color32::from_rgba_premultiplied(
            (PRIMARY.r() as u16 * k / 255) as u8,
            (PRIMARY.g() as u16 * k / 255) as u8,
            (PRIMARY.b() as u16 * k / 255) as u8,
            a,
        )
    }

    /// 白色半透明（规范里 `rgba(var(--wa), α)` 的等价物），用于边框和分隔线。
    pub fn line(a: u8) -> Color32 {
        Color32::from_rgba_premultiplied(a, a, a, a)
    }

    /// 磨砂面板的不透明度：67%，即壁纸透出 1/3。
    /// 之前一度写到 218（85%），壁纸只剩 15%，看上去就是一块实心黑 —— 磨砂感全没了。
    /// 可调范围：150（透出 41%，亮壁纸下文字开始吃力）～200（透出 22%，偏实）。
    pub const GLASS_ALPHA: u8 = 170;

    /// 投影色。epaint 的阴影是一块**实心矩形**垫在面板填充的下层，模糊只作用在
    /// 边缘半个 blur 宽度上——正下方那一片始终是完整的黑。所以阴影 alpha 必须很浅，
    /// 否则它会透过半透明面板把壁纸整个压掉：面板 170 + 阴影 130 时，
    /// 亮壁纸合成亮度只剩 42，跟不透明没区别；阴影取 45 才有 64。
    pub fn shadow() -> Color32 {
        Color32::from_rgba_premultiplied(0, 0, 0, 45)
    }

    /// 卡片 / 下拉框 / 输入框的底色：**半透明白色叠加**，不是写死的近黑。
    /// 面板是半透明玻璃，壁纸能透出来；控件里再垫一块不透明的 #05060A，
    /// 就成了面板里的黑洞 —— 壁纸在那里断掉，一眼看得出是两个图层。
    /// 白色 alpha 叠在玻璃上，明暗跟着面板一起变，控件始终「比面板亮一层」，
    /// 边界靠 1px 边框交代，不靠黑。
    pub fn field() -> Color32 {
        line(16)
    }

    /// 磨砂面板底：深色半透明。egui 没有真正的背景模糊，
    /// 半透明深色叠在壁纸上读起来就是磨砂玻璃 —— 壁纸被压暗、去细节，但仍可见。
    pub fn glass(alpha: u8) -> Color32 {
        let k = alpha as u16;
        Color32::from_rgba_premultiplied(
            (BASE_200.r() as u16 * k / 255) as u8,
            (BASE_200.g() as u16 * k / 255) as u8,
            (BASE_200.b() as u16 * k / 255) as u8,
            alpha,
        )
    }

    // —— 动效 ——
    // monk-ui 全站用 cubic-bezier(.16, 1, .3, 1)，时长 .3–.6s。
    // egui 只给固定的缓动函数，cubic_out 起手最快、收尾最缓，最接近那条曲线。
    // 面板进出这类大块动作走 SLOW，控件级反馈走 MOTION，再快就看不出来了。
    pub const MOTION: f32 = 0.16;
    pub const MOTION_SLOW: f32 = 0.26;

    /// 线性混合两个颜色。在预乘空间里插值，透明度过渡才不会发脏。
    pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
        let t = t.clamp(0.0, 1.0);
        let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
        Color32::from_rgba_premultiplied(
            f(a.r(), b.r()),
            f(a.g(), b.g()),
            f(a.b(), b.b()),
            f(a.a(), b.a()),
        )
    }
}

/// 缓动：统一入口，改一处就能全体换手感。
fn ease(t: f32) -> f32 {
    egui::emath::easing::cubic_out(t)
}

/// 浮动面板的统一外壳：不透明卡片 + 12px 圆角 + 细边框 + 投影。
/// 壁纸内容完全不可预测，面板必须实心，绝不能让壁纸透上来影响可读性。
fn panel_frame() -> egui::Frame {
    egui::Frame::new()
        // 磨砂：半透明深色，壁纸轮廓透出来一点，文字对比度仍足够。
        .fill(theme::glass(theme::GLASS_ALPHA))
        .corner_radius(12.0)
        .stroke(egui::Stroke::new(1.0_f32, theme::line(30)))
        .shadow(egui::epaint::Shadow {
            offset: [0, 10],
            blur: 30,
            spread: 0,
            color: theme::shadow(),
        })
        .inner_margin(egui::Margin::same(0))
}

/// 键值信息行：「当前壁纸分辨率 / 适配比例」这类只读行，标签灰、值浅色。
/// 面板宽了之后值不必再按字符数硬截，交给 galley 按可用宽度省略。
fn info_row(ui: &mut egui::Ui, key: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(key).size(11.5).color(theme::TEXT_DIM));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(
                egui::Label::new(egui::RichText::new(value).size(11.5).color(theme::TEXT_2))
                    .truncate(),
            );
        });
    });
}

/// 按字符数截断，超长补省略号（中文宽度差异大，用字符数而非像素，够用）。
#[allow(dead_code)]
fn elide(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut s: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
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

/// 工具栏图标按钮：30px 方形热区（视觉为圆），默认橙图标、激活时橙底 + 深色图标。
/// 橙色只在这一处和主按钮出现，避免工具栏整排发亮。
fn icon_button(ui: &mut egui::Ui, icon: ToolIcon, tip: &str, icon_color: Color32, active: bool) -> bool {
    const SIZE: f32 = 30.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(SIZE, SIZE), egui::Sense::click());
    // 三级反馈，从轻到重：橙图标（默认）→ 橙晕（悬停）→ 橙块（当前生效）。
    // 工具栏默认就是橙色，靠「加底」而不是「变色」来表达悬停，
    // 否则默认态已经很亮，悬停反而无处可去。底色淡入淡出，不硬切。
    let hov = ui
        .ctx()
        .animate_bool_with_time_and_easing(ui.auto_id_with("icon_hov"), response.hovered(), theme::MOTION, ease);
    let act = ui
        .ctx()
        .animate_bool_with_time_and_easing(ui.auto_id_with("icon_act"), active, theme::MOTION, ease);
    let p = ui.painter();
    // 按下瞬间加深一档：不缓动。按压反馈要跟手，缓动反而像延迟。
    let down = response.is_pointer_button_down_on();
    if act > 0.01 {
        p.rect_filled(rect, 8.0, theme::mix(theme::accent_fill(48), theme::PRIMARY, act));
    } else if down {
        p.rect_filled(rect, 8.0, theme::accent_fill(66));
    } else if hov > 0.01 {
        p.rect_filled(rect, 8.0, theme::accent_fill((48.0 * hov) as u8));
    }
    let color = theme::mix(
        theme::mix(icon_color, theme::PRIMARY, hov),
        theme::PRIMARY_TEXT,
        act,
    );
    let p = ui.painter();
    let c = rect.center();
    // 激活态齿轮轻微转一下（30°），作为「这个面板开着」的持续暗示。
    let spin = act * std::f32::consts::FRAC_PI_6;

    match icon {
        ToolIcon::Previous => {
            // 纯左箭头 "<"（两条折线）
            p.line_segment(
                [c + egui::vec2(2.0, -5.0), c + egui::vec2(-4.0, 0.0)],
                egui::Stroke::new(1.8_f32, color),
            );
            p.line_segment(
                [c + egui::vec2(-4.0, 0.0), c + egui::vec2(2.0, 5.0)],
                egui::Stroke::new(1.8_f32, color),
            );
        }
        ToolIcon::Next => {
            // 纯右箭头 ">"
            p.line_segment(
                [c + egui::vec2(-2.0, -5.0), c + egui::vec2(4.0, 0.0)],
                egui::Stroke::new(1.8_f32, color),
            );
            p.line_segment(
                [c + egui::vec2(4.0, 0.0), c + egui::vec2(-2.0, 5.0)],
                egui::Stroke::new(1.8_f32, color),
            );
        }
        ToolIcon::Pause => {
            // 正常态：两条竖线
            p.line_segment(
                [c + egui::vec2(-3.0, -5.0), c + egui::vec2(-3.0, 5.0)],
                egui::Stroke::new(2.0_f32, color),
            );
            p.line_segment(
                [c + egui::vec2(3.0, -5.0), c + egui::vec2(3.0, 5.0)],
                egui::Stroke::new(2.0_f32, color),
            );
        }
        ToolIcon::Play => {
            // 暂停态：空心三角形
            let tip = c + egui::vec2(4.0, 0.0);
            let a = c + egui::vec2(-4.0, -6.0);
            let b = c + egui::vec2(-4.0, 6.0);
            p.line_segment([tip, a], egui::Stroke::new(1.8_f32, color));
            p.line_segment([a, b], egui::Stroke::new(1.8_f32, color));
            p.line_segment([b, tip], egui::Stroke::new(1.8_f32, color));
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
                    egui::Stroke::new(1.8_f32, color),
                );
            }
        }
        ToolIcon::Settings => {
            // 齿轮：圆环 + 8 个齿。打开设置面板时整体转 30°，
            // 是「这一块正开着」的动效暗示，关闭时缓动转回去。
            p.circle_stroke(c, 6.0, egui::Stroke::new(2.2_f32, color));
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::PI / 4.0 + spin;
                let dir = egui::vec2(a.cos(), a.sin());
                p.line_segment(
                    [c + dir * 7.0, c + dir * 10.0],
                    egui::Stroke::new(2.0_f32, color),
                );
            }
            p.circle_filled(c, 2.5, color);
        }
        ToolIcon::Close => {
            let d = 5.0;
            p.line_segment(
                [c + egui::vec2(-d, -d), c + egui::vec2(d, d)],
                egui::Stroke::new(2.0_f32, color),
            );
            p.line_segment(
                [c + egui::vec2(d, -d), c + egui::vec2(-d, d)],
                egui::Stroke::new(2.0_f32, color),
            );
        }
    }
    response.on_hover_text(tip).clicked()
}

/// 圆点开关 + 数字输入：用于「保留最近 N 张」设置。
/// 整行钉死 28 高、各项共用一条中轴 —— DragValue 的高度来自 `interact_size`，
/// 不给它设成和行一样高，输入框就会比左右文字和开关都矮一截，看着像整体往下掉。
fn cleanup_row(ui: &mut egui::Ui, enabled: &mut bool, count: &mut usize) {
    const H: f32 = 28.0;
    ui.scope(|ui| {
        apply_sunset_widget_style(ui);
        ui.spacing_mut().interact_size = egui::vec2(80.0, H);
        ui.horizontal(|ui| {
            if toggle_switch(ui, *enabled) {
                *enabled = !*enabled;
            }
            ui.add_space(10.0);
            ui.label(egui::RichText::new("保留最近").color(theme::TEXT_2).size(12.5));
            number_field(ui, count);
            ui.label(egui::RichText::new("张").color(theme::TEXT_2).size(12.5));
        });
    });
}

/// 表单里单列控件的最大宽度。面板 620 宽时控件拉满会有 580px，
/// 一个下拉/输入框横跨整行显得松散，也不像 monk 那种收着的排版。
const FIELD_MAX_W: f32 = 420.0;
/// 下拉框再窄一档：内容只有「15 分钟」这类短标签，按文本长度给宽就够了。
const COMBO_W: f32 = 180.0;

/// 数字输入框：与 combo_button 同一套外观（近黑底 + 6px 圆角 + 细边框），
/// 里面套一个透明的 DragValue —— 它默认会自己画一块灰底 Button，
/// 那样会和旁边的下拉框、输入框完全不是一种东西。左右拖动改数值，单击可键盘输入。
fn number_field(ui: &mut egui::Ui, count: &mut usize) -> egui::Response {
    const W: f32 = 76.0;
    const H: f32 = 28.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(W, H), egui::Sense::hover());
    let hov = ui.ctx().animate_bool_with_time_and_easing(
        ui.auto_id_with("num_hov"),
        ui.rect_contains_pointer(rect),
        theme::MOTION,
        ease,
    );
    let p = ui.painter();
    p.rect_filled(rect, 6.0, theme::field());
    p.rect_stroke(
        rect,
        egui::CornerRadius::same(6),
        egui::Stroke::new(1.0_f32, theme::mix(theme::field_line(), theme::line(80), hov)),
        egui::StrokeKind::Inside,
    );
    // 用 new_child 而不是 allocate_new_ui：后者会把父游标**覆写**成子 ui 的 min_rect
    // （比这块框窄、靠左），游标往回跳，紧跟其后的「张」就压在右边框上了（实测只剩 1px）。
    // 外框已经在上面用 allocate_exact_size 占好格子，游标无需再动。
    let mut cell = ui.new_child(
        egui::UiBuilder::new()
            // 纵向不内缩：置格子区域只要比分给 DragValue 的高度矮哪怕一点，
            // egui 的横向布局就会为了「别压住上一行」把整块往下平移（next_frame_ignore_wrap
            // 里的 frame_rect.top() < cursor.top() 分支），数字就比框中心低 3px。
            // 给足整格高度、再把 DragValue 的纵向内边距清零，它一定比格子矮，平移不会触发。
            .max_rect(rect.shrink2(egui::vec2(10.0, 0.0)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    // 把 Button 自身的底和边全抹掉，只留文字 —— 外框已经画好了。
    let ws = &mut cell.style_mut().visuals.widgets;
    for w in [
        &mut ws.inactive,
        &mut ws.hovered,
        &mut ws.active,
        &mut ws.open,
        &mut ws.noninteractive,
    ] {
        w.bg_fill = Color32::TRANSPARENT;
        w.weak_bg_fill = Color32::TRANSPARENT;
        w.bg_stroke = egui::Stroke::NONE;
        w.expansion = 0.0;
    }
    // 高度取 H-2，故意比格子矮一点：正好等高时，任何亚像素误差都会把它
    // 判成「溢出」并整体下移，那个 3px 偏移就会偶尔复现。
    cell.spacing_mut().interact_size = egui::vec2(W - 20.0, H - 2.0);
    // DragValue 用 button_padding 算按钮内边距（上下各一份），并上字高就超过 28 了。
    // 只清纵向，横向保留 —— 横向也清零文字会贴到框的左边。
    let pad_x = cell.spacing().button_padding.x;
    cell.spacing_mut().button_padding = egui::vec2(pad_x, 0.0);
    cell.add(
        egui::DragValue::new(count)
            .range(1..=1000)
            .speed(1)
            .max_decimals(0),
    );
    response
}

/// 分段控件：一条细边框容器里切成 n 格，选中块滑动过去（monk-ui 的 seg-thumb）。
/// 宽度按格数固定（每格 CELL_W），不铺满整行 —— 选项文字都很短，
/// 拉满 580 宽会让四个词各占一大块空白，看着松垮。
fn segmented(ui: &mut egui::Ui, selected: &mut f32, items: &[(f32, &str)]) {
    const H: f32 = 30.0;
    const CELL_W: f32 = 74.0;
    const R: f32 = 8.0;
    let n = items.len().max(1);
    let w = CELL_W * n as f32;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, H), egui::Sense::hover());
    let cell_w = w / n as f32;

    let on_index = items
        .iter()
        .position(|(v, _)| (*selected - v).abs() < 0.01)
        .unwrap_or(0) as f32;
    let slide = ui.ctx().animate_value_with_time(
        ui.auto_id_with("seg_thumb"),
        on_index,
        theme::MOTION,
    );

    let p = ui.painter();
    p.rect_filled(rect, R, theme::field());
    p.rect_stroke(
        rect,
        egui::CornerRadius::same(R as u8),
        egui::Stroke::new(1.0_f32, theme::field_line()),
        egui::StrokeKind::Inside,
    );
    // 选中块画在文字下面，整格宽减去 3px 内缩，四角与容器同心。
    let thumb = egui::Rect::from_min_size(
        egui::pos2(rect.left() + cell_w * slide + 3.0, rect.top() + 3.0),
        egui::vec2(cell_w - 6.0, H - 6.0),
    );
    p.rect_filled(thumb, R - 3.0, theme::accent_fill(46));

    for (i, (value, label)) in items.iter().enumerate() {
        let cell = egui::Rect::from_min_size(
            egui::pos2(rect.left() + cell_w * i as f32, rect.top()),
            egui::vec2(cell_w, H),
        );
        let resp = ui.interact(cell, ui.id().with(("seg", i, label)), egui::Sense::click());
        let on = (*selected - value).abs() < 0.01;
        let hov = ui
            .ctx()
            .animate_bool_with_time(ui.auto_id_with(("seg_hov", i)), resp.hovered(), theme::MOTION);
        if !on && hov > 0.0 {
            p.rect_filled(cell.shrink(2.0), 4.0, theme::hover_fill().gamma_multiply(hov));
        }
        p.text(
            cell.center(),
            egui::Align2::CENTER_CENTER,
            *label,
            egui::FontId::proportional(12.0),
            theme::mix(theme::TEXT_2, theme::PRIMARY, if on { 1.0 } else { hov * 0.5 }),
        );
        if resp.clicked() {
            *selected = *value;
        }
    }
}

/// 36×20 开关：关闭时中性轨道，开启时日落橙 —— 橙色只作为「开启」的语义色。
/// 轨道颜色与滑块位置都走缓动，点下去是「滑过去」而不是「跳过去」。
fn toggle_switch(ui: &mut egui::Ui, checked: bool) -> bool {
    const W: f32 = 36.0;
    const H: f32 = 20.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(W, H), egui::Sense::click());
    let t = ui
        .ctx()
        .animate_bool_with_time_and_easing(ui.auto_id_with("toggle"), checked, theme::MOTION, ease);
    let hov = ui
        .ctx()
        .animate_bool_with_time_and_easing(ui.auto_id_with("toggle_hov"), response.hovered(), theme::MOTION, ease);
    let radius = H / 2.0;
    let off = theme::mix(theme::SURFACE, theme::BORDER_STRONG, hov);
    let painter = ui.painter();
    painter.rect_filled(rect, radius, theme::mix(off, theme::PRIMARY, t));
    // 开启时轨道外发光一圈，作为「已生效」的轻提示。
    if t > 0.01 {
        painter.rect_stroke(
            rect.expand(2.0),
            radius + 2.0,
            egui::Stroke::new(1.0_f32, theme::accent_fill((60.0 * t) as u8)),
            egui::StrokeKind::Inside,
        );
    }
    let knob_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), t);
    painter.circle_filled(egui::pos2(knob_x, rect.center().y), radius - 2.5, theme::TEXT);
    response.clicked()
}

/// 表单行：左侧标签，右侧开关。
fn label_with_switch(ui: &mut egui::Ui, label: &str, checked: &mut bool) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(label).color(theme::TEXT_2).size(12.5));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if toggle_switch(ui, *checked) {
                *checked = !*checked;
            }
        });
    });
}

/// 设置行：标签 + 右对齐开关，说明文字缩进到标签基线下方（次级灰，11px）。
fn sunset_toggle(ui: &mut egui::Ui, checked: &mut bool, label: &str, hint: Option<&str>) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(label).color(theme::TEXT).size(13.0));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if toggle_switch(ui, *checked) {
                *checked = !*checked;
            }
        });
    });
    if let Some(hint) = hint {
        ui.label(egui::RichText::new(hint).size(11.0).color(theme::SUBTLE));
    }
}

/// 分组标题：小号字 + 一条延伸到右边的细线。
/// 右边这条线是「这一组到此为止」的边界，不是分隔符 —— 比纯文字标题更能切分版块，
/// 也不会像实心色块那样抢主按钮的橙。
fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.label(
            egui::RichText::new(title)
                .size(11.0)
                .color(theme::TEXT_2),
        );
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 1.0),
            egui::Sense::hover(),
        );
        ui.painter()
            .hline(rect.x_range(), rect.center().y, egui::Stroke::new(1.0_f32, theme::line(14)));
    });
    ui.add_space(8.0);
}

/// 分区标签：横向一排，选中项浅色文字 + 底部橙线，其余中性灰。
/// 下划线用一条滑动的橙条（monk-ui 的 tab 指示器），切页时滑过去而不是跳过去。
fn settings_tabs(ui: &mut egui::Ui, tab: &mut SettingsTab) {
    const TABS: &[(SettingsTab, &str)] = &[
        (SettingsTab::General, "常规"),
        (SettingsTab::Quality, "画质"),
        (SettingsTab::Storage, "存储"),
    ];
    const H: f32 = 30.0;
    const GAP: f32 = 6.0;
    // 中文按 13px 等宽估算即可，够放下两字标签。
    let width_of = |s: &str| s.chars().count() as f32 * 14.0 + 18.0;
    let on_idx = TABS.iter().position(|(v, _)| *tab == *v).unwrap_or(0) as f32;
    let slide = ui.ctx().animate_value_with_time(
        ui.auto_id_with("tab_indicator"),
        on_idx,
        theme::MOTION,
    );

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(GAP, 0.0);
        let mut cells: Vec<egui::Rect> = Vec::with_capacity(TABS.len());
        for (value, label) in TABS {
            let on = *tab == *value;
            let (rect, resp) =
                ui.allocate_exact_size(egui::vec2(width_of(label), H), egui::Sense::click());
            cells.push(rect);
            let hov = ui.ctx().animate_bool_with_time_and_easing(
                ui.auto_id_with(("tab_hov", label)),
                resp.hovered(),
                theme::MOTION,
                ease,
            );
            ui.painter().text(
                egui::pos2(rect.center().x, rect.center().y - 1.0),
                egui::Align2::CENTER_CENTER,
                *label,
                egui::FontId::proportional(13.0),
                theme::mix(
                    theme::mix(theme::TEXT_DIM, theme::TEXT, hov),
                    theme::PRIMARY,
                    if on { 1.0 } else { 0.0 },
                ),
            );
            if resp.clicked() {
                *tab = *value;
            }
        }

        // 指示器：按 slide 在相邻两格之间插值出位置与宽度，一条橙条滑过去。
        // 2.5px 厚、圆角端头，贴在格子底边上。
        if let (Some(&first), Some(_)) = (cells.first(), cells.last()) {
            let i = (slide.floor().max(0.0) as usize).min(cells.len() - 1);
            let frac = slide - i as f32;
            let a = cells[i];
            let b = cells[(i + 1).min(cells.len() - 1)];
            let left = a.left() + (b.left() - a.left()) * frac;
            let w = a.width() + (b.width() - a.width()) * frac;
            ui.painter().rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(left + 4.0, first.top() + H - 3.0),
                    egui::vec2((w - 8.0).max(8.0), 2.5),
                ),
                2.0,
                theme::PRIMARY,
            );
        }
    });
}

/// 分组之间的细分隔线。
/// 现在 `section()` 自带右侧延伸线，这里不再用 —— 保留是因为提醒改版时
/// 「一组结束」这件事应该由 section 表达，而不是再插一条横线。
#[allow(dead_code)]
fn divider(ui: &mut egui::Ui) {
    ui.add_space(14.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, egui::Stroke::new(1.0_f32, theme::line(18)));
    ui.add_space(14.0);
}

/// 统一的表单标签。
fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.add_space(2.0);
    ui.label(egui::RichText::new(text).size(11.5).color(theme::TEXT_DIM));
    ui.add_space(4.0);
}

/// 主按钮 / 次按钮。filled = 日落橙底 + 深色字；否则是细边框 ghost。
/// 主按钮悬停时叠加一道横掠高光（monk-ui `.mk-btn--primary` 的扫光），
/// 光带整段始终落在按钮矩形内，两端圆角与按钮同心。
fn pill_button(ui: &mut egui::Ui, text: &str, filled: bool) -> bool {
    let width = ui.available_width().min(220.0);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 32.0), egui::Sense::click());
    let hov = ui
        .ctx()
        .animate_bool_with_time_and_easing(ui.auto_id_with("pill_hov"), response.hovered(), theme::MOTION, ease);
    let p = ui.painter();
    if filled {
        // 动效只做整块色调渐亮（PRIMARY → PRIMARY_2）。之前那条横掠光带
        // 无论怎么改都只在「过渡中」才合理，一旦 hov 稳定在 1 就变成一块固定的
        // 浅黄色块钉在按钮右端 —— 整个按钮被切成两种颜色。干脆去掉。
        p.rect_filled(rect, 8.0, theme::mix(theme::PRIMARY, theme::PRIMARY_2, hov));
        p.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            text,
            egui::FontId::proportional(13.0),
            theme::PRIMARY_TEXT,
        );
    } else {
        if hov > 0.01 {
            p.rect_filled(rect, 8.0, theme::hover_fill().gamma_multiply(hov));
        }
        p.rect_stroke(
            rect,
            egui::CornerRadius::same(8),
            egui::Stroke::new(1.0_f32, theme::mix(theme::field_line(), theme::line(80), hov)),
            egui::StrokeKind::Inside,
        );
        p.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            text,
            egui::FontId::proportional(13.0),
            theme::mix(theme::TEXT_2, theme::TEXT, hov),
        );
    }
    response.clicked()
}

/// 底栏底板：比面板主体稍亮一点的一层，下边跟面板 12px 圆角对齐、上边直角。
/// 以前这里画一条横线，两端会从面板圆角外伸出来，看着像凭空多出的两截短线；
/// 换成色块后，「按钮属于这一块」这件事一眼就懂，也不再有线头。
fn footer_surface(ui: &egui::Ui, footer: egui::Rect) {
    const R: u8 = 12;
    ui.painter().rect_filled(
        footer,
        egui::CornerRadius {
            nw: 0,
            ne: 0,
            sw: R,
            se: R,
        },
        theme::line(9),
    );
    // 上边界用一条极淡的线，颜色比之前的 16 更浅，只做层次不做分隔。
    ui.painter().hline(
        footer.x_range().shrink(1.0),
        footer.top(),
        egui::Stroke::new(1.0_f32, theme::line(18)),
    );
}

/// 面板底栏：一行按钮，水平居中。主按钮固定 132 宽，次要按钮按文字自适应。
/// 返回 (主按钮被点, 次要按钮被点)。次要按钮传 None 就只有主按钮。
fn footer_actions(ui: &mut egui::Ui, primary: &str, secondary: Option<&str>) -> (bool, bool) {
    const H: f32 = 32.0;
    const GAP: f32 = 10.0;
    const PRIMARY_W: f32 = 132.0;
    let sec_w = secondary.map(|s| (s.chars().count() as f32 * 13.0 + 28.0).max(96.0));
    let total = PRIMARY_W + sec_w.map(|w| w + GAP).unwrap_or(0.0);

    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), H),
        egui::Sense::hover(),
    );
    let left = rect.center().x - total / 2.0;
    let mut first = false;
    let mut second = false;

    ui.allocate_new_ui(
        egui::UiBuilder::new()
            .max_rect(egui::Rect::from_min_size(
                egui::pos2(left, rect.top()),
                egui::vec2(PRIMARY_W, H),
            ))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            ui.set_width(PRIMARY_W);
            first = pill_button(ui, primary, true);
        },
    );
    if let (Some(text), Some(w)) = (secondary, sec_w) {
        ui.allocate_new_ui(
            egui::UiBuilder::new()
                .max_rect(egui::Rect::from_min_size(
                    egui::pos2(left + PRIMARY_W + GAP, rect.top()),
                    egui::vec2(w, H),
                ))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.set_width(w);
                second = pill_button(ui, text, false);
            },
        );
    }
    (first, second)
}

/// 小尺寸按钮（浏览 / 打开文件夹）：28px 高、细边框、无填充。
fn small_button(ui: &mut egui::Ui, text: &str) -> bool {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(text.chars().count() as f32 * 12.0 + 22.0, 28.0),
        egui::Sense::click(),
    );
    // 悬停走缓动，和主按钮同一套手感：硬切会让细边框按钮看起来比旁边的橙色按钮「便宜」。
    let hov = ui.ctx().animate_bool_with_time_and_easing(
        ui.auto_id_with("small_hov"),
        response.hovered(),
        theme::MOTION,
        ease,
    );
    let painter = ui.painter();
    if hov > 0.01 {
        painter.rect_filled(rect, 6.0, theme::hover_fill().gamma_multiply(hov));
    }
    painter.rect_stroke(
        rect,
        egui::CornerRadius::same(6),
        egui::Stroke::new(1.0_f32, theme::mix(theme::field_line(), theme::line(80), hov)),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(12.0),
        theme::mix(theme::TEXT_2, theme::TEXT, hov),
    );
    response.clicked()
}

/// 为 scope 内的控件统一套用工具风样式（供 TextEdit / DragValue 等内置控件用）。
fn apply_sunset_widget_style(ui: &mut egui::Ui) {
    let v = &mut ui.style_mut().visuals;
    v.extreme_bg_color = theme::field();
    v.panel_fill = theme::BASE_100;
    v.widgets.inactive.bg_fill = theme::field();
    v.widgets.inactive.weak_bg_fill = theme::field();
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, theme::field_line());
    v.widgets.hovered.bg_fill = theme::line(30);
    v.widgets.hovered.weak_bg_fill = theme::line(30);
    v.widgets.active.bg_fill = theme::line(38);
    v.widgets.active.weak_bg_fill = theme::line(38);
    v.widgets.inactive.fg_stroke.color = theme::TEXT_2;
    v.widgets.hovered.fg_stroke.color = theme::TEXT;
    v.widgets.active.fg_stroke.color = theme::PRIMARY;
    v.widgets.inactive.corner_radius = egui::CornerRadius::same(6);
    v.widgets.hovered.corner_radius = egui::CornerRadius::same(6);
    v.widgets.active.corner_radius = egui::CornerRadius::same(6);
}

/// 输入框：近黑底 + 细边框，聚焦时橙色 1.5px 描边（焦点是橙色允许出现的位置之一）。
/// 单行高度钉成 28px，与 `combo_button` / `small_button` 同高 —— 以前用默认内边距，
/// 只有 20px，和旁边的下拉框并排时一高一矮，看起来像没对齐。
fn sunset_text_edit(
    ui: &mut egui::Ui,
    id: &str,
    text: &mut String,
    single_line: bool,
    password: bool,
) {
    const H: f32 = 28.0;
    let id = egui::Id::new(id);
    ui.scope(|ui| {
        apply_sunset_widget_style(ui);
        // 上下内边距 5 + 单行字高约 17.5 ≈ 27.5，再被 min_size 顶到 28 —— 与同列的下拉框、小按钮同为 28px。
        let margin = egui::Margin::symmetric(10, 5);
        let response = if single_line {
            ui.add(
                egui::TextEdit::singleline(text)
                    .id(id)
                    .desired_width(f32::INFINITY)
                    .password(password)
                    .margin(margin)
                    .min_size(egui::vec2(0.0, H)),
            )
        } else {
            ui.add(
                egui::TextEdit::multiline(text)
                    .id(id)
                    .desired_width(f32::INFINITY)
                    .desired_rows(3)
                    .margin(margin),
            )
        };
        if response.has_focus() {
            // response.rect 是去掉内边距的内框，描边要画在控件外框上，按 margin 加回去。
            ui.painter().rect_stroke(
                response.rect.expand2(egui::vec2(10.0, 5.0)),
                egui::CornerRadius::same(6),
                egui::Stroke::new(1.5_f32, theme::FOCUS),
                egui::StrokeKind::Inside,
            );
        }
    });
}

/// 自绘下拉按钮：28px 高、近黑底、细边框，展开时橙色描边。
fn combo_button(ui: &mut egui::Ui, id: &str, label: &str, width: f32, open: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 28.0), egui::Sense::click());
    // 悬停底色与边框都走缓动，和输入框、小按钮保持同一种反应速度。
    let hov = ui.ctx().animate_bool_with_time_and_easing(
        ui.auto_id_with("combo_hov"),
        response.hovered() && !open,
        theme::MOTION,
        ease,
    );
    let painter = ui.painter();
    painter.rect_filled(rect, 6.0, theme::field());
    if hov > 0.01 {
        painter.rect_filled(rect, 6.0, theme::hover_fill().gamma_multiply(hov));
    }
    painter.rect_stroke(
        rect,
        egui::CornerRadius::same(6),
        egui::Stroke::new(
            1.0_f32,
            if open {
                theme::PRIMARY
            } else {
                theme::mix(theme::field_line(), theme::line(70), hov)
            },
        ),
        egui::StrokeKind::Inside,
    );
    painter.text(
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
    painter.add(egui::Shape::convex_polygon(
        vec![a, b, c],
        if open { theme::PRIMARY } else { theme::TEXT_DIM },
        egui::Stroke::NONE,
    ));
    let _ = id;
    response
}

fn install_chinese_font(ctx: &egui::Context) {
    // 字体是设计的一部分：优先微软雅黑（字形最中性、字重过渡最平顺），
    // 其次等线（更细更现代），最后才退化到黑体/宋体。
    let candidates = [
        ("微软雅黑", "C:/Windows/Fonts/msyh.ttc"),
        ("等线", "C:/Windows/Fonts/Deng.ttf"),
        ("黑体", "C:/Windows/Fonts/simhei.ttf"),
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

    // 本程序固定使用唯一的深色主题，不使用、也不跟随系统主题。
    ctx.set_theme(egui::Theme::Dark);

    // monk-ui 工具风全局配色：中性近黑分层 + 日落橙强调。
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = theme::BASE_100;
    visuals.window_fill = theme::BASE_200;
    visuals.extreme_bg_color = theme::field();
    visuals.faint_bg_color = theme::line(10);
    // 内置控件（复选框、滚动条、Tab…）的底同样不能写死近黑：
    // 面板是半透明玻璃，写死黑会在上面挖出一块遮住壁纸的洞。
    visuals.widgets.inactive.bg_fill = theme::field();
    visuals.widgets.inactive.weak_bg_fill = theme::field();
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, theme::field_line());
    visuals.widgets.inactive.fg_stroke.color = theme::TEXT_2;
    visuals.widgets.hovered.bg_fill = theme::line(30);
    visuals.widgets.hovered.weak_bg_fill = theme::line(30);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, theme::line(52));
    visuals.widgets.hovered.fg_stroke.color = theme::TEXT;
    visuals.widgets.active.bg_fill = theme::line(38);
    visuals.widgets.active.weak_bg_fill = theme::line(38);
    visuals.widgets.active.fg_stroke.color = theme::PRIMARY;
    visuals.widgets.noninteractive.fg_stroke.color = theme::TEXT_DIM;
    visuals.widgets.noninteractive.bg_fill = theme::BASE_200;
    visuals.widgets.noninteractive.weak_bg_fill = theme::BASE_200;
    visuals.selection.bg_fill = theme::SELECTION;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, theme::SELECTION_TEXT);
    visuals.hyperlink_color = theme::PRIMARY;
    // 只有这一套深色配色：两套主题槽位都写入同样的值，
    ctx.set_visuals_of(egui::Theme::Dark, visuals.clone());
    ctx.set_visuals_of(egui::Theme::Light, visuals);

    // 全局圆角与间距：控件 6px、卡片 12px，行距 8px。
    let mut style = (*ctx.style()).clone();
    for w in [
        &mut style.visuals.widgets.inactive,
        &mut style.visuals.widgets.hovered,
        &mut style.visuals.widgets.active,
        &mut style.visuals.widgets.noninteractive,
    ] {
        w.corner_radius = egui::CornerRadius::same(6);
    }
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.scroll.bar_width = 6.0;
    style.spacing.scroll.floating = false;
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
