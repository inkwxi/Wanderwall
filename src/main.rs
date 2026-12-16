#![windows_subsystem = "windows"]

mod log;
mod photo;
mod service;
mod settings;
mod system;
mod tray;

use eframe::egui;
use egui::{Area, Color32, TextureHandle, TextureOptions, ViewportCommand};
use service::{FetchJob, ManualThrottle, ServiceEvent};
use settings::{now_secs, HistoryEntry, Settings, SettingsStore, RESOLUTIONS};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tray::{Tray, TrayCommand, TrayControl};

/// 后台线程通过它唤醒 UI 重绘。窗口隐藏时 UI 不再每 500ms 空转轮询，
/// 只在真正有事件（托盘操作、换图完成、历史加载完成）时被叫醒。
static UI_CTX: OnceLock<egui::Context> = OnceLock::new();

pub fn wake_ui() {
    if let Some(ctx) = UI_CTX.get() {
        ctx.request_repaint();
    }
}

/// UI 线程是否已创建（静默托盘阶段为 false，此时托盘点击需要请求建窗而不是切换显隐）。
pub fn is_ui_ready() -> bool {
    UI_CTX.get().is_some()
}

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

/// 发给后台线程的「上一张 / 下一张」历史切换请求。
struct NavRequest {
    pos: usize,
    entry: HistoryEntry,
    message: &'static str,
}

/// 后台线程读盘 + 解码完成后回传给 UI 的结果。
struct NavDone {
    pos: usize,
    entry: HistoryEntry,
    message: &'static str,
    result: Result<egui::ColorImage, String>,
}

fn spawn_nav_load(req: NavRequest, tx: Sender<NavDone>) {
    std::thread::spawn(move || {
        let result = std::fs::read(&req.entry.path)
            .map_err(|e| format!("读取图片失败：{}", e))
            .and_then(|bytes| photo::to_color_image(&bytes));
        let _ = tx.send(NavDone {
            pos: req.pos,
            entry: req.entry,
            message: req.message,
            result,
        });
        wake_ui();
    });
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
    /// 共享配置存储：UI 与后台服务都通过它读写，避免并发写 settings.json。
    store: Arc<SettingsStore>,
    /// 发给单一换图工作线程的请求通道。
    fetch_tx: Sender<FetchJob>,
    /// 手动换图节流（与托盘菜单共用）。
    throttle: ManualThrottle,
    temp_save_folder: String,
    /// 历史切换在后台线程读盘/解码，结果经此通道回到 UI 线程。
    nav_tx: Sender<NavDone>,
    nav_rx: Receiver<NavDone>,
    nav_busy: bool,
    /// 缓存的屏幕比例说明，每 2 秒刷新一次（避免每帧 EnumDisplayMonitors）。
    screen_desc: String,
    screen_checked_at: Instant,
    tray: Option<Tray>,
    service_rx: Receiver<ServiceEvent>,
    window_visible: bool,
    /// 与后台服务共享的「窗口是否可见」标志：隐藏时换图不再把整张解码图发给 UI。
    visible_flag: Arc<AtomicBool>,
    /// 当前纹理对应的图片路径。隐藏期间换了图时，重新显示时据此补载纹理。
    texture_path: String,
    /// 重新显示时后台补载纹理的结果。
    tex_tx: Sender<Result<(String, egui::ColorImage), String>>,
    tex_rx: Receiver<Result<(String, egui::ColorImage), String>>,
    tex_busy: bool,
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
        store: Arc<SettingsStore>,
        fetch_tx: Sender<FetchJob>,
        throttle: ManualThrottle,
        visible_flag: Arc<AtomicBool>,
    ) -> Self {
        let settings = store.snapshot();
        let (nav_tx, nav_rx) = channel();
        let (tex_tx, tex_rx) = channel();
        let _ = UI_CTX.set(cc.egui_ctx.clone());
        visible_flag.store(!start_in_tray, Ordering::Release);
        let screen_desc = system::detect_screens()
            .map(|s| s.describe())
            .unwrap_or_else(|| "未检测到显示器".to_string());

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
            store,
            fetch_tx,
            throttle,
            temp_save_folder: String::new(),
            nav_tx,
            nav_rx,
            nav_busy: false,
            screen_desc,
            screen_checked_at: Instant::now(),
            tray,
            service_rx,
            window_visible: !start_in_tray,
            visible_flag,
            texture_path: String::new(),
            tex_tx,
            tex_rx,
            tex_busy: false,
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

        let current = app.settings.current_file.clone();
        let has_current = !current.is_empty() && std::path::Path::new(&current).exists();
        if !current.is_empty() {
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

        if has_current {
            // P2-9：首张壁纸交给后台线程读盘+解码，不阻塞首帧；结果经 tex_rx 回到 update()。
            app.reload_texture_if_stale();
        }

        // 「关闭（仅手动更换）」= interval 0，不应被当成「已过期」而每次启动都换图；
        // 只有确实没有可用壁纸（当前文件缺失）时才取一张。
        let stale = app.settings.interval_minutes > 0
            && now_secs().saturating_sub(app.settings.last_update)
                >= app.settings.interval_minutes * 60;
        if stale || !has_current {
            app.request_new();
        }
        app
    }

    fn set_texture_pixels(&mut self, ctx: egui::Context, pixels: egui::ColorImage) {
        self.texture = Some(ctx.load_texture("wallpaper", pixels, TextureOptions::LINEAR));
    }

    /// 隐藏期间换过图时，纹理仍是旧的：在后台重新读盘解码当前壁纸，显示时再补上。
    fn reload_texture_if_stale(&mut self) {
        let path = self.settings.current_file.clone();
        if path.is_empty() || path == self.texture_path || self.tex_busy {
            return;
        }
        self.tex_busy = true;
        let tx = self.tex_tx.clone();
        std::thread::spawn(move || {
            let result = std::fs::read(&path)
                .map_err(|e| format!("读取图片失败：{}", e))
                .and_then(|bytes| photo::to_color_image(&bytes))
                .map(|pixels| (path, pixels));
            let _ = tx.send(result);
            wake_ui();
        });
    }

    fn request_new(&mut self) {
        if self.busy {
            self.show_message("正在换一张，请稍候…");
            return;
        }
        if !self.throttle.try_acquire() {
            // 3 秒内重复点击（上一次下载可能已经结束）也统一用这句提示。
            self.show_message("正在换一张，请稍候…");
            return;
        }
        self.busy = true;
        // 统一交给后台单一换图线程：与定时/托盘换图串行，不再由 UI 自己开线程下载。
        if self.fetch_tx.send(FetchJob::Manual).is_err() {
            self.busy = false;
            self.show_message("后台换图服务未就绪");
            return;
        }
        if self.texture.is_some() {
            // 首次触发用短提示；只有「正在换 / 3 秒内重复点」才用「请稍候」。
            self.show_message("正在换一张…");
        }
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
                .stroke(egui::Stroke::new(1.0_f32, theme::glass_border()))
                .shadow(theme::float_shadow())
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
                            let minutes = self.settings.interval_minutes;
                            let before = self.settings.interval_before_pause;
                            let (_, saved) = self.store.update(|s| {
                                s.interval_minutes = minutes;
                                s.interval_before_pause = before;
                            });
                            if let Some(t) = &self.tray {
                                t.set_pause_text(value == 0);
                            }
                            if !saved {
                                self.show_message("保存失败，请检查磁盘权限");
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
                            let resolutions = self.settings.resolutions.clone();
                            let resolution = self.settings.resolution.clone();
                            let (_, saved) = self.store.update(|s| {
                                s.resolutions = resolutions;
                                s.resolution = resolution;
                            });
                            if !saved {
                                self.show_message("保存失败，请检查磁盘权限");
                            }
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

    /// 同步托盘菜单文字与后台改动的字段（托盘在后台线程改动后）。
    /// 只合并托盘能改的字段与运行期字段，不整包重载——否则会冲掉设置面板里尚未保存的编辑。
    fn sync_tray_menu(&mut self) {
        let disk = self.store.snapshot();
        self.settings.interval_minutes = disk.interval_minutes;
        self.settings.interval_before_pause = disk.interval_before_pause;
        self.settings.run_at_startup = disk.run_at_startup;
        self.settings.sync_runtime_from(&disk);
        if let Some(t) = &self.tray {
            t.set_pause_text(disk.interval_minutes == 0);
            t.set_startup_text(disk.run_at_startup);
        }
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
                    self.visible_flag.store(visible, Ordering::Release);
                    if visible {
                        // 隐藏期间换过图时，纹理还是旧的：显示前在后台补载当前壁纸。
                        self.reload_texture_if_stale();
                    }
                    ctx.request_repaint();
                }
                ServiceEvent::SettingsChanged => self.sync_tray_menu(),
                ServiceEvent::Message(text) => self.show_message(text),
                ServiceEvent::FetchFailed(text) => {
                    self.busy = false;
                    self.show_message(text);
                }
                ServiceEvent::PhotoChanged {
                    title,
                    photographer,
                    source,
                    fallback,
                    pixels,
                    warning,
                } => {
                    self.busy = false;
                    // 静默托盘阶段窗口未创建时事件不携带像素；窗口启动时会从磁盘加载当前壁纸。
                    let has_pixels = pixels.is_some();
                    if let Some(pixels) = pixels {
                        self.set_texture_pixels(ctx.clone(), pixels);
                    }
                    // 不整包重载 settings：会丢弃设置面板里尚未点击「保存设置」的修改。
                    // 换图相关运行期字段已由后台线程原子写入 store，这里只同步这些字段和展示状态。
                    self.status_title = title;
                    self.status_meta = format!("摄影师：{}", photographer);
                    self.source_url = source;
                    let disk = self.store.snapshot();
                    self.settings.sync_runtime_from(&disk);
                    if has_pixels {
                        self.texture_path = self.settings.current_file.clone();
                    }
                    if let Some(warning) = warning {
                        self.show_message(warning);
                    } else if fallback {
                        self.show_message("当前为随机图库，填入密钥后可用关键词筛选");
                    } else if self.settings.notify {
                        self.show_message("壁纸已更新");
                    }
                }
            }
        }
    }

    /// 主界面左下角的壁纸信息区：标题、摄影师、当前壁纸分辨率、适配比例。
    /// 分辨率和适配比例从设置页挪到这里，看壁纸时一眼能看到。
    fn draw_status(&self, ctx: &egui::Context) {
        if self.status_title.is_empty() && self.settings.last_width == 0 {
            return;
        }
        const W: f32 = 300.0;
        let resolution = if self.settings.last_width > 0 {
            format!("{} × {}", self.settings.last_width, self.settings.last_height)
        } else {
            "尚未获取".to_string()
        };
        let ratio = self.screen_desc.clone();
        Area::new(egui::Id::new("status_info"))
            .anchor(egui::Align2::LEFT_BOTTOM, egui::vec2(14.0, -14.0))
            .fade_in(false)
            .show(ctx, |ui| {
                ui.set_width(W);
                egui::Frame::new()
                    // 所有浮窗统一：同一透明度、边框与阴影，只有圆角按元素区分。
                    .fill(theme::glass(theme::GLASS_ALPHA))
                    .corner_radius(12.0)
                    .stroke(egui::Stroke::new(1.0_f32, theme::glass_border()))
                    .shadow(theme::float_shadow())
                    .inner_margin(egui::Margin::symmetric(14, 11))
                    .show(ui, |ui| {
                        ui.set_width(W - 28.0);
                        ui.spacing_mut().item_spacing.y = 4.0;
                        ui.vertical(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(if self.status_title.is_empty() {
                                        "正在加载壁纸…"
                                    } else {
                                        self.status_title.as_str()
                                    })
                                    .color(theme::TEXT)
                                    .size(13.0),
                                )
                                .truncate(),
                            );
                            if !self.status_meta.is_empty() {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(self.status_meta.as_str())
                                            .color(theme::TEXT_DIM)
                                            .size(11.0),
                                    )
                                    .truncate(),
                                );
                            }
                            // 细分隔线：把「谁拍的」与「尺寸 / 比例」分成两组，层次更清楚。
                            ui.add_space(2.0);
                            let (line_rect, _) = ui.allocate_exact_size(
                                egui::vec2(ui.available_width(), 1.0),
                                egui::Sense::hover(),
                            );
                            ui.painter().hline(
                                line_rect.x_range(),
                                line_rect.center().y,
                                egui::Stroke::new(1.0_f32, theme::line(14)),
                            );
                            ui.add_space(2.0);
                            egui::Grid::new("status_info_grid")
                                .num_columns(2)
                                .spacing(egui::vec2(10.0, 3.0))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new("分辨率")
                                            .size(10.5)
                                            .color(theme::SUBTLE),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(resolution)
                                                .size(11.0)
                                                .color(theme::TEXT_2),
                                        )
                                        .truncate(),
                                    );
                                    ui.end_row();
                                    ui.label(
                                        egui::RichText::new("适配比例")
                                            .size(10.5)
                                            .color(theme::SUBTLE),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(ratio)
                                                .size(11.0)
                                                .color(theme::TEXT_2),
                                        )
                                        .truncate(),
                                    );
                                    ui.end_row();
                                });
                        });
                    });
            });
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
                    .stroke(egui::Stroke::new(1.0_f32, theme::glass_border()))
                    .shadow(theme::float_shadow())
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
                                self.toggle_pause();
                            }
                            if icon_button(ui, ToolIcon::Next, "下一张", ICON, false) {
                                self.next();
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
                        .stroke(egui::Stroke::new(1.0_f32, theme::glass_border()))
                        .shadow(theme::float_shadow())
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

    /// 启动后台读盘+解码的历史切换。
    fn start_nav(&mut self, pos: usize, entry: HistoryEntry, message: &'static str) {
        if self.nav_busy {
            self.show_message("正在切换，请稍候…");
            return;
        }
        self.nav_busy = true;
        spawn_nav_load(
            NavRequest {
                pos,
                entry,
                message,
            },
            self.nav_tx.clone(),
        );
    }

    /// 上一张：在浏览历史里向前移动一格；没有更早的历史才提示。
    fn previous(&mut self) {
        let disk = self.store.snapshot();
        if disk.history.is_empty() || disk.history_pos == 0 {
            self.show_message("没有上一张图片");
            return;
        }
        let mut idx = disk.history_pos - 1;
        loop {
            let Some(entry) = disk.history.get(idx).cloned() else {
                self.show_message("没有上一张图片");
                return;
            };
            if std::path::Path::new(&entry.path).exists() {
                self.start_nav(idx, entry, "已切换回上一张");
                return;
            }
            // 文件已被删：跳过这一条继续往前找。
            if idx == 0 {
                self.show_message("没有上一张图片");
                return;
            }
            idx -= 1;
        }
    }

    /// 下一张：还有前进历史就切到下一格；已经在最新一张才去获取新图。
    fn next(&mut self) {
        let disk = self.store.snapshot();
        if disk.history.is_empty() || disk.history_pos + 1 >= disk.history.len() {
            self.request_new();
            return;
        }
        let mut idx = disk.history_pos + 1;
        while idx < disk.history.len() {
            let entry = disk.history[idx].clone();
            if std::path::Path::new(&entry.path).exists() {
                self.start_nav(idx, entry, "已切换到下一张");
                return;
            }
            idx += 1;
        }
        // 后面的历史文件都被删了，视为已到最新：取一张新图。
        self.request_new();
    }

    /// 切换暂停/继续（工具栏按钮与空格快捷键共用）。
    fn toggle_pause(&mut self) {
        let paused = self.settings.interval_minutes == 0;
        let pause_tip = if paused { "继续自动更换" } else { "暂停自动更换" };
        if paused {
            let saved = self.settings.interval_before_pause;
            self.settings.interval_minutes = if saved > 0 { saved } else { 1440 };
            self.settings.interval_before_pause = 0;
        } else {
            self.settings.interval_before_pause = self.settings.interval_minutes;
            self.settings.interval_minutes = 0;
        }
        let minutes = self.settings.interval_minutes;
        let before = self.settings.interval_before_pause;
        let (_, saved) = self.store.update(|s| {
            s.interval_minutes = minutes;
            s.interval_before_pause = before;
        });
        if let Some(t) = &self.tray {
            t.set_pause_text(self.settings.interval_minutes == 0);
        }
        if saved {
            self.show_message(pause_tip);
        } else {
            self.show_message("保存失败，请检查磁盘权限");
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
                    let interval_text = interval_label(self.settings.interval_minutes);
                    let interval_open = self.open_combo.as_deref() == Some("interval");
                    let resp = combo_button(
                        ui,
                        &interval_text,
                        ui.available_width().min(COMBO_W),
                        interval_open,
                    );
                    if resp.clicked() {
                        self.toggle_combo("interval", resp.rect.left_bottom() + egui::vec2(0.0, 4.0));
                    }
                    ui.add_space(12.0);
                    sunset_toggle(
                        ui,
                        &mut self.settings.use_system_proxy,
                        "使用代理更新",
                        Some("开启后：SOCKS 留空用系统代理，填了用 SOCKS。"),
                    );
                    ui.add_space(8.0);
                    field_label(ui, "自定义 SOCKS 代理（可选）");
                    ui.scope(|ui| {
                        ui.set_max_width(col_w);
                        sunset_text_edit(
                            ui,
                            "socks_proxy",
                            &mut self.settings.socks_proxy,
                            true,
                            false,
                        );
                    });
                    ui.label(
                        egui::RichText::new("如 127.0.0.1:1080；留空使用系统代理。")
                            .size(11.0)
                            .color(theme::SUBTLE),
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
                let (_, saved) = self.store.update(|s| s.resolution_scale = scale);
                if !saved {
                    self.show_message("保存失败，请检查磁盘权限");
                }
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
        let folder = match validate_save_folder(&self.temp_save_folder) {
            Ok(folder) => folder,
            Err(error) => {
                self.show_message(error);
                return;
            }
        };
        let socks = self.settings.socks_proxy.trim().to_string();
        if let Err(error) = photo::validate_socks_proxy(&socks) {
            self.show_message(error);
            return;
        }
        self.settings.socks_proxy = socks;
        self.settings.save_folder = folder;
        // 只合并用户可编辑字段；运行期/换图元数据字段（current_file、last_* 等）
        // 保持 store 里的最新值，避免把后台换图结果覆盖回旧快照。
        let draft = self.settings.clone();
        let (_, saved) = self.store.update(|disk| disk.apply_editable_from(&draft));
        let startup_ok = system::set_startup(self.settings.run_at_startup);
        if !startup_ok {
            // 写入/删除快捷方式失败：回滚设置与面板开关，避免显示与实际不一致。
            self.settings.run_at_startup = !self.settings.run_at_startup;
            let actual = self.settings.run_at_startup;
            let _ = self.store.update(|disk| disk.run_at_startup = actual);
        }
        if let Some(t) = &self.tray {
            t.set_startup_text(self.settings.run_at_startup);
            t.set_pause_text(self.settings.interval_minutes == 0);
        }
        self.panel = Panel::None;
        if !saved {
            self.show_message("设置保存失败，请检查磁盘权限");
        } else if !startup_ok {
            self.show_message(if self.settings.run_at_startup {
                "设置已保存；但关闭开机自启失败"
            } else {
                "设置已保存；但开机自启设置失败"
            });
        } else if self.settings.run_at_startup {
            self.show_message("设置已保存；开机自启已设置");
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
                                let search_terms = self.settings.search_terms.clone();
                                let search_enabled = self.settings.search_enabled;
                                let exclude_terms = self.settings.exclude_terms.clone();
                                let exclude_enabled = self.settings.exclude_enabled;
                                let content_filter = self.settings.content_filter;
                                let (_, saved) = self.store.update(|s| {
                                    s.search_terms = search_terms;
                                    s.search_enabled = search_enabled;
                                    s.exclude_terms = exclude_terms;
                                    s.exclude_enabled = exclude_enabled;
                                    s.content_filter = content_filter;
                                });
                                self.panel = Panel::None;
                                if saved {
                                    self.show_message("筛选设置已保存");
                                } else {
                                    self.show_message("筛选设置保存失败，请检查磁盘权限");
                                }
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
            self.visible_flag.store(false, Ordering::Release);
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
            self.visible_flag.store(false, Ordering::Release);
            system::hide_window();
            self.show_message("已最小化到托盘，单击图标可重新打开");
        }

        let bg = !self.window_visible;
        if self.background_mode != Some(bg) {
            system::set_background_priority(bg);
            self.background_mode = Some(bg);
        }

        // 显示时每秒刷新一次；隐藏时不再定时轮询（后台事件会通过 wake_ui() 叫醒）。
        if self.window_visible {
            ctx.request_repaint_after(Duration::from_millis(1000));
        }

        // 历史切换的后台读盘/解码结果：在 UI 线程只做纹理上传与状态更新。
        while let Ok(done) = self.nav_rx.try_recv() {
            self.nav_busy = false;
            match done.result {
                Ok(pixels) => {
                    let path = std::path::Path::new(&done.entry.path);
                    self.set_texture_pixels(ctx.clone(), pixels);
                    self.texture_path = done.entry.path.clone();
                    if self.settings.update_wallpaper {
                        system::set_wallpaper(path);
                    }
                    if self.settings.update_lock {
                        system::set_lock_screen_async(path);
                    }
                    self.status_title = if done.entry.title.is_empty() {
                        "今日壁纸".to_string()
                    } else {
                        done.entry.title.clone()
                    };
                    let photographer = if done.entry.photographer.is_empty() {
                        "未知摄影师".to_string()
                    } else {
                        done.entry.photographer.clone()
                    };
                    self.status_meta = format!("摄影师：{}", photographer);
                    self.source_url = done.entry.source.clone();
                    let pos = done.pos;
                    let (_, saved) = self.store.update(|s| {
                        s.history_pos = pos;
                        s.sync_nav_fields();
                    });
                    let disk = self.store.snapshot();
                    self.settings.sync_runtime_from(&disk);
                    if saved {
                        self.show_message(done.message);
                    } else {
                        self.show_message("已切换，但设置保存失败");
                    }
                }
                Err(error) => self.show_message(format!("切换失败：{}", error)),
            }
        }

        // 隐藏期间换图后补载的纹理结果 / 启动首张壁纸的后台解码结果。
        while let Ok(done) = self.tex_rx.try_recv() {
            self.tex_busy = false;
            match done {
                Ok((path, pixels)) => {
                    // 只接受仍是当前壁纸的结果，避免慢加载把新换的图覆盖回旧图。
                    if path == self.settings.current_file {
                        self.set_texture_pixels(ctx.clone(), pixels);
                        self.texture_path = path;
                    }
                }
                Err(error) => {
                    self.show_message(format!("壁纸加载失败：{}", error));
                    if self.texture.is_none() {
                        self.request_new();
                    }
                }
            }
        }

        // 窗口隐藏时跳过所有绘制，避免对屏幕外窗口做整屏纹理渲染。
        // 隐藏期间也不再定时轮询：托盘操作 / 换图完成 / 历史加载完成都会通过 wake_ui() 叫醒。
        if !self.window_visible {
            // 叫醒后处理完事件（如隐藏期间换图）再归还一次工作集，托盘驻留内存保持低位。
            system::trim_working_set();
            return;
        }

        if self.screen_checked_at.elapsed() >= Duration::from_secs(2) {
            self.screen_checked_at = Instant::now();
            self.screen_desc = system::detect_screens()
                .map(|s| s.describe())
                .unwrap_or_else(|| "未检测到显示器".to_string());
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

        // 左下角壁纸信息区画在面板之前，保证设置/筛选面板浮在它上面。
        self.draw_status(ctx);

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
                        self.next();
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

/// 根据分钟数取显示文字；列表外的值显示为「自定义（N 分钟）」。
fn interval_label(minutes: u64) -> String {
    INTERVALS
        .iter()
        .find(|(v, _)| *v == minutes)
        .map(|(_, s)| (*s).to_string())
        .unwrap_or_else(|| format!("自定义（{} 分钟）", minutes))
}

/// 校验保存位置：非空、可创建、确实是目录且可写（写一个探针文件再删除）。
fn validate_save_folder(raw: &str) -> Result<std::path::PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("保存位置不能为空".into());
    }
    let path = std::path::PathBuf::from(trimmed);
    std::fs::create_dir_all(&path).map_err(|e| format!("无法创建保存目录：{}", e))?;
    if !path.is_dir() {
        return Err("保存位置不是文件夹".into());
    }
    let probe = path.join(format!(".wanderwall-write-test-{}", std::process::id()));
    match std::fs::write(&probe, b"") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            Ok(path)
        }
        Err(e) => Err(format!("保存位置不可写：{}", e)),
    }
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

    /// 控件（卡片/下拉框/输入框/分段控件）的边框：比浮窗边框亮一档。
    /// 控件底是半透明白叠加（`field()`），若沿用浮窗的 `line(24)`，半透明底下边界就糊了 —— 控件必须自己划出轮廓。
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

    /// 所有浮窗（面板 / 工具栏 / 提示条 / 下拉弹层 / 左下角信息卡）统一的不透明度：55%。
    /// 照左下角信息卡取值；想要更实就调大（如 170），更透就调小（如 120）。
    pub const GLASS_ALPHA: u8 = 140;

    /// 浮窗统一的细边框：白色 α24。
    pub fn glass_border() -> Color32 {
        line(24)
    }

    /// 浮窗统一的阴影。epaint 的阴影是一块**实心矩形**垫在面板填充的下层，模糊只作用在
    /// 边缘半个 blur 宽度上——正下方那一片始终是完整的黑。所以阴影 alpha 必须很浅，
    /// 否则它会透过半透明面板把壁纸整个压掉。
    pub fn float_shadow() -> eframe::egui::epaint::Shadow {
        eframe::egui::epaint::Shadow {
            offset: [0, 6],
            blur: 18,
            spread: 0,
            color: shadow(),
        }
    }

    /// 投影色（浮窗统一 alpha 38）。
    pub fn shadow() -> Color32 {
        Color32::from_rgba_premultiplied(0, 0, 0, 38)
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

/// 浮动面板的统一外壳：半透明玻璃底 + 12px 圆角 + 细边框 + 投影。
/// 透明度、边框、阴影与工具栏/提示条/信息卡统一，只有圆角按元素区分。
fn panel_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::glass(theme::GLASS_ALPHA))
        .corner_radius(12.0)
        .stroke(egui::Stroke::new(1.0_f32, theme::glass_border()))
        .shadow(theme::float_shadow())
        .inner_margin(egui::Margin::same(0))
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
fn combo_button(ui: &mut egui::Ui, label: &str, width: f32, open: bool) -> egui::Response {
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
        system::SingleInstance::Acquired(handle) => Some(handle),
        system::SingleInstance::AlreadyRunning => {
            log::info("已有实例在运行，本次启动退出");
            return Ok(());
        }
        system::SingleInstance::Failed(error) => {
            log::warn(&format!("单实例互斥体创建失败，继续启动：{}", error));
            None
        }
    };

    // 开机自启通过 --tray 参数静默运行：只显示托盘图标，不打开窗口。
    let start_in_tray = std::env::args().any(|arg| arg == "--tray");
    log::info(&format!(
        "启动 v{}（start_in_tray={}）",
        env!("CARGO_PKG_VERSION"),
        start_in_tray
    ));

    // 配置只加载一次，之后 UI 与后台服务共用同一个 SettingsStore。
    let store = SettingsStore::load();
    let settings = store.snapshot();
    // 自检开机启动项：exe 挪到别的文件夹后，启动项路径会自动修正；
    // 设置里关闭但快捷方式残留时会自动删除。
    // 注意：自检失败（如权限受限/沙箱拦截）只记日志，绝不擅自把用户的「开机自启」设置改成关闭；
    // 下次正常启动会再次尝试修复。用户在托盘/设置面板显式开关时若失败才回滚（有提示）。
    let startup_ok = system::sync_startup_registry(settings.run_at_startup);
    if !startup_ok {
        if settings.run_at_startup {
            log::warn("启动自检：开机自启快捷方式写入/修复失败，保留设置并在下次启动重试");
        } else {
            log::warn("启动自检：清理开机自启快捷方式失败");
        }
    }

    // 静默启动时窗口不会显示，update() 可能长期不运行，
    if start_in_tray {
        system::set_background_priority(true);
    }

    // 托盘 + 后台服务在 eframe 启动前创建，独立于 UI 刷新循环。
    let tray = Tray::new(settings.interval_minutes == 0, settings.run_at_startup);
    let (service_tx, service_rx) = channel();
    // 后台换图据此判断窗口是否可见：隐藏/静默托盘期间不把整张解码图发给 UI。
    let window_visible = Arc::new(AtomicBool::new(false));
    let (window_req_tx, window_req_rx) = channel::<()>();
    let throttle = ManualThrottle::default();

    // 即使托盘创建失败也启动服务（用一对空通道占位），保证界面换图仍可用。
    let (tray, tray_rx, tray_control) = match tray {
        Some((tray, tray_rx)) => {
            let control = tray.control_sender();
            (Some(tray), tray_rx, control)
        }
        None => {
            let (_unused_tx, unused_rx) = channel::<TrayCommand>();
            let (control, _unused_control_rx) = channel::<TrayControl>();
            (None, unused_rx, control)
        }
    };
    let fetch_tx = service::start(
        tray_rx,
        service_tx,
        window_visible.clone(),
        window_req_tx,
        tray_control,
        store.clone(),
        throttle.clone(),
    );

    if start_in_tray && tray.is_some() {
        // 静默启动：完全不创建窗口，只在托盘请求时才建窗口。
        // 这样首帧不可能被 eframe 强制显示，也就没有任何启动闪烁。
        if !pump_messages_until(&window_req_rx) {
            return Ok(());
        }
        // 丢弃静默期间积压的轻量事件；界面启动时会从磁盘加载当前壁纸。
        while service_rx.try_recv().is_ok() {}
        // 建窗口后立即显示（托盘点击的语义就是「打开窗口」）。
        return run_app(
            tray,
            service_rx,
            true,
            store,
            fetch_tx,
            throttle,
            window_visible,
        );
    }
    // 正常启动（双击 exe），或托盘创建失败时：直接显示最大化窗口。
    run_app(
        tray,
        service_rx,
        true,
        store,
        fetch_tx,
        throttle,
        window_visible,
    )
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
    store: Arc<SettingsStore>,
    fetch_tx: Sender<FetchJob>,
    throttle: ManualThrottle,
    visible_flag: Arc<AtomicBool>,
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
                store,
                fetch_tx,
                throttle,
                visible_flag,
            )))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_label_handles_unknown() {
        assert_eq!(interval_label(1440), "1 天");
        assert_eq!(interval_label(45), "自定义（45 分钟）");
    }

    #[test]
    fn save_folder_validation() {
        assert!(validate_save_folder("  ").is_err());
        let dir = std::env::temp_dir().join(format!("ww-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(validate_save_folder(&dir.to_string_lossy()).is_ok());
        assert!(dir.is_dir());
        let file = dir.join("a.txt");
        std::fs::write(&file, b"x").unwrap();
        assert!(validate_save_folder(&file.to_string_lossy()).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
