use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const RESOLUTIONS: &[&str] = &[
    "1920x1080", // 16:9  FHD
    "1920x1200", // 16:10 WUXGA
    "2560x1440", // 16:9  QHD
    "2560x1600", // 16:10 WQXGA
    "2880x1620", // 16:9
    "2880x1800", // 16:10
    "3200x1800", // 16:9  QHD+
    "3840x2160", // 16:9  4K UHD
    "3840x2400", // 16:10 4K WQUXGA
    "5120x2880", // 16:9  5K
    "5120x3200", // 16:10 5K
    "7680x4320", // 16:9  8K UHD
];

fn default_true() -> bool {
    true
}

fn default_scale() -> f32 {
    1.0
}

fn default_50() -> usize {
    50
}

/// 取 [0, len) 内的伪随机下标。
///
pub fn random_index(len: usize) -> usize {
    use std::sync::atomic::{AtomicU64, Ordering};
    if len <= 1 {
        return 0;
    }
    static SEED: AtomicU64 = AtomicU64::new(0);
    let mut s = SEED.load(Ordering::Relaxed);
    if s == 0 {
        s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            ^ ((std::process::id() as u64) << 32)
            | 1;
    }
    s ^= s >> 12;
    s ^= s << 25;
    s ^= s >> 27;
    SEED.store(s, Ordering::Relaxed);
    let v = s.wrapping_mul(0x2545_F491_4F6C_DD1D);
    (v % len as u64) as usize
}

/// 浏览历史中的一张壁纸：路径 + 展示所需的元信息。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct HistoryEntry {
    pub path: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub photographer: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
}

/// 浏览历史上限：只保留最近 10 张（当前 + 往前最多 9 张），更老的从历史里丢弃。
/// 历史里的图片会被 cleanup_old 保护，限制数量避免占用过多磁盘。
const MAX_HISTORY: usize = 10;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    pub access_key: String,
    pub save_folder: PathBuf,
    pub update_lock: bool,
    pub update_wallpaper: bool,
    pub notify: bool,
    pub interval_minutes: u64,
    /// 暂停前使用的间隔，恢复时还原；0 表示没有记录。
    #[serde(default)]
    pub interval_before_pause: u64,
    pub search_terms: String,
    /// 搜索关键词是否生效；关闭或关键词为空时获取任意图片。
    #[serde(default = "default_true")]
    pub search_enabled: bool,
    /// 排除关键词（英文，逗号分隔）：图片标题/描述含这些词时丢弃并重取。
    #[serde(default)]
    pub exclude_terms: String,
    /// 排除关键词是否生效。
    #[serde(default = "default_true")]
    pub exclude_enabled: bool,
    pub resolution: String,
    #[serde(default)]
    pub resolutions: Vec<String>,
    #[serde(default = "default_true")]
    pub auto_resolution: bool,
    #[serde(default = "default_true")]
    pub cap_4k: bool,
    #[serde(default = "default_scale")]
    pub resolution_scale: f32,
    #[serde(default)]
    pub last_width: u32,
    #[serde(default)]
    pub last_height: u32,
    #[serde(default)]
    pub content_filter: bool,
    /// 是否使用代理更新：开启时自定义 SOCKS 留空则走系统代理、填了则走 SOCKS；关闭则直连。
    /// （字段名沿用 use_system_proxy，兼容已保存的配置。）
    #[serde(default = "default_true")]
    pub use_system_proxy: bool,
    /// 自定义 SOCKS 代理（`host:port` 或 `socks5://host:port`），留空表示不使用。
    #[serde(default)]
    pub socks_proxy: String,
    pub run_at_startup: bool,
    pub last_update: u64,
    pub current_file: String,
    pub previous_file: String,
    #[serde(default)]
    pub last_title: String,
    #[serde(default)]
    pub last_photographer: String,
    #[serde(default)]
    pub last_source: String,
    /// 浏览历史（旧 → 新）。上一张 / 下一张在历史里前后移动；在最新一张再点下一张才取新图。
    #[serde(default)]
    pub history: Vec<HistoryEntry>,
    /// 当前查看的是 history 中的哪一项。
    #[serde(default)]
    pub history_pos: usize,
    /// 是否只保留最近 N 张壁纸。
    #[serde(default = "default_true")]
    pub keep_recent_enabled: bool,
    /// 保留的壁纸张数。
    #[serde(default = "default_50")]
    pub keep_recent_count: usize,
}

impl Default for Settings {
    fn default() -> Self {
        let pictures = dirs::picture_dir().unwrap_or_else(|| PathBuf::from("Pictures"));
        Self {
            access_key: String::new(),
            save_folder: pictures.join("Wanderwall"),
            update_lock: false,
            update_wallpaper: true,
            notify: true,
            interval_minutes: 1440,
            interval_before_pause: 0,
            search_terms: "nature,water,urban,sky,light,sea,star".into(),
            search_enabled: true,
            exclude_terms: String::new(),
            exclude_enabled: true,
            resolution: "2560x1440".into(),
            resolutions: vec!["2560x1440".into(), "1920x1080".into()],
            auto_resolution: true,
            cap_4k: true,
            resolution_scale: 1.0,
            last_width: 0,
            last_height: 0,
            content_filter: false,
            use_system_proxy: true,
            socks_proxy: String::new(),
            run_at_startup: false,
            last_update: 0,
            current_file: String::new(),
            previous_file: String::new(),
            last_title: String::new(),
            last_photographer: String::new(),
            last_source: String::new(),
            history: Vec::new(),
            history_pos: 0,
            keep_recent_enabled: true,
            keep_recent_count: 50,
        }
    }
}

fn config_path() -> PathBuf {
    let base = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("settings.json")
}

impl Settings {
    pub fn load() -> Self {
        let path = config_path();
        // 清理上次异常退出（断电/崩溃）留下的临时配置与旧版 settings.json.tmp。
        if let Some(dir) = path.parent() {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.filter_map(|e| e.ok()) {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    let is_tmp = (name.starts_with("settings.") && name.ends_with(".tmp"))
                        || name == "settings.json.tmp";
                    if is_tmp {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
        if !path.exists() {
            return Self::default();
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Self>(&text) {
                Ok(settings) => settings,
                Err(_) => {
                    // 解析失败时先把原文件留一份备份，避免后续 save() 直接覆盖掉密钥等配置。
                    let backup = path.with_extension("json.bad");
                    let _ = std::fs::copy(&path, &backup);
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// 原子写入：先写临时文件再 rename，避免崩溃时留下被截断的配置。
    /// 返回是否成功，调用方可据此提示用户。
    pub fn save(&self) -> bool {
        let path = config_path();
        if let Some(parent) = path.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                return false;
            }
        }
        let Ok(text) = serde_json::to_string_pretty(self) else {
            return false;
        };
        // 临时文件名带 pid + 递增序号：即便未来有人绕过 SettingsStore 直接调用，
        // 也不会两个写者共用同一个 .tmp 互相截断/交错写。
        static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(
            "settings.{}.{}.tmp",
            std::process::id(),
            seq
        ));
        // 写 + fsync：不 sync 就 rename，断电后可能 rename 出一个空配置。
        {
            use std::io::Write;
            let Ok(mut file) = std::fs::File::create(&tmp) else {
                return false;
            };
            if file.write_all(text.as_bytes()).is_err() || file.sync_all().is_err() {
                let _ = std::fs::remove_file(&tmp);
                return false;
            }
        }
        // rename 在 Windows 上走 MoveFileExW + MOVEFILE_REPLACE_EXISTING，可直接覆盖。
        // 先 remove_file 反而会开一个「配置已删、新文件还没就位」的空窗，此时断电就丢配置。
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        true
    }

    pub fn active_resolutions(&self) -> Vec<String> {
        let mut list = self.resolutions.clone();
        list.retain(|s| RESOLUTIONS.contains(&s.as_str()));
        if list.is_empty() && !self.resolution.is_empty() {
            list.push(self.resolution.clone());
        }
        if list.is_empty() {
            list.push("2560x1440".into());
        }
        list
    }

    pub fn pick_resolution(&self) -> String {
        let list = self.active_resolutions();
        list[random_index(list.len())].clone()
    }

    pub fn resolution_parts(&self) -> (u32, u32) {
        let parts: Vec<&str> = self.resolution.split('x').collect();
        if parts.len() == 2 {
            if let (Ok(w), Ok(h)) = (parts[0].parse(), parts[1].parse()) {
                return (w, h);
            }
        }
        (2560, 1440)
    }

    /// 把 UI 草稿里「用户可编辑」的字段合并进当前配置。
    /// 运行期/换图元数据字段（current_file、previous_file、last_update、last_*、last_width/height）
    /// 保持磁盘上的最新值，避免 UI 的旧快照把后台换图结果覆盖回去。
    pub fn apply_editable_from(&mut self, draft: &Settings) {
        self.access_key = draft.access_key.clone();
        self.save_folder = draft.save_folder.clone();
        self.update_lock = draft.update_lock;
        self.update_wallpaper = draft.update_wallpaper;
        self.notify = draft.notify;
        // interval_minutes / interval_before_pause 由下拉框与暂停按钮即时保存，
        // 这里不覆盖——避免与托盘菜单切换暂停的并发操作互相回退。
        self.search_terms = draft.search_terms.clone();
        self.search_enabled = draft.search_enabled;
        self.exclude_terms = draft.exclude_terms.clone();
        self.exclude_enabled = draft.exclude_enabled;
        self.resolution = draft.resolution.clone();
        self.resolutions = draft.resolutions.clone();
        self.auto_resolution = draft.auto_resolution;
        self.cap_4k = draft.cap_4k;
        self.resolution_scale = draft.resolution_scale;
        self.content_filter = draft.content_filter;
        self.use_system_proxy = draft.use_system_proxy;
        self.socks_proxy = draft.socks_proxy.clone();
        self.run_at_startup = draft.run_at_startup;
        self.keep_recent_enabled = draft.keep_recent_enabled;
        self.keep_recent_count = draft.keep_recent_count;
    }

    /// 旧配置升级：没有 history 但已有 current_file 时，把它补成第一条历史。
    pub fn ensure_history(&mut self) {
        if self.history.is_empty() && !self.current_file.is_empty() {
            self.history.push(HistoryEntry {
                path: self.current_file.clone(),
                title: self.last_title.clone(),
                photographer: self.last_photographer.clone(),
                source: self.last_source.clone(),
                width: self.last_width,
                height: self.last_height,
            });
            self.history_pos = 0;
        }
        // 旧版本可能存了超过 10 条的 history：加载时顺手裁到上限。
        while self.history.len() > MAX_HISTORY {
            self.history.remove(0);
            self.history_pos = self.history_pos.saturating_sub(1);
        }
        if self.history_pos >= self.history.len() {
            self.history_pos = self.history.len().saturating_sub(1);
        }
    }

    /// 把 history[history_pos] 的路径与元信息同步到 current_file / previous_file / last_*。
    pub fn sync_nav_fields(&mut self) {
        let Some(entry) = self.history.get(self.history_pos).cloned() else {
            return;
        };
        self.current_file = entry.path;
        self.previous_file = if self.history_pos > 0 {
            self.history[self.history_pos - 1].path.clone()
        } else {
            String::new()
        };
        self.last_title = entry.title;
        self.last_photographer = entry.photographer;
        self.last_source = entry.source;
        self.last_width = entry.width;
        self.last_height = entry.height;
    }

    /// 新取到一张壁纸：丢弃当前位置之后的前进历史，把新图追加到末尾并设为当前。
    pub fn push_history(&mut self, entry: HistoryEntry) {
        if self.history.is_empty() {
            self.history_pos = 0;
        } else {
            let keep = self.history_pos.min(self.history.len() - 1) + 1;
            self.history.truncate(keep);
        }
        self.history.push(entry);
        self.history_pos = self.history.len() - 1;
        while self.history.len() > MAX_HISTORY {
            self.history.remove(0);
            self.history_pos = self.history_pos.saturating_sub(1);
        }
        self.sync_nav_fields();
    }

    /// 只同步后台换图会改动的运行期字段，不动用户正在编辑的设置项。
    pub fn sync_runtime_from(&mut self, disk: &Settings) {
        self.last_update = disk.last_update;
        self.current_file = disk.current_file.clone();
        self.previous_file = disk.previous_file.clone();
        self.last_title = disk.last_title.clone();
        self.last_photographer = disk.last_photographer.clone();
        self.last_source = disk.last_source.clone();
        self.last_width = disk.last_width;
        self.last_height = disk.last_height;
        self.history = disk.history.clone();
        self.history_pos = disk.history_pos;
    }
}

/// 进程内唯一的配置存储：UI 线程与后台服务线程都通过它读写，
/// 所有「改字段 + 写盘」在同一把锁内完成，避免并发写 settings.json 互相覆盖。
pub struct SettingsStore {
    inner: Mutex<Settings>,
}

impl SettingsStore {
    pub fn load() -> Arc<Self> {
        let mut settings = Settings::load();
        settings.ensure_history();
        Arc::new(Self {
            inner: Mutex::new(settings),
        })
    }

    pub fn snapshot(&self) -> Settings {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 在锁内修改配置并原子写盘。返回 (闭包返回值, 是否保存成功)。
    pub fn update<R>(&self, f: impl FnOnce(&mut Settings) -> R) -> (R, bool) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let result = f(&mut guard);
        let saved = guard.save();
        if !saved {
            crate::log::warn("settings.json 保存失败（请检查 exe 目录权限/磁盘空间）");
        }
        (result, saved)
    }
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_resolution_actually_varies() {
        let mut s = Settings::default();
        s.resolutions = vec![
            "7680x4320".into(),
            "3840x2160".into(),
            "2560x1600".into(),
            "2560x1440".into(),
        ];
        let mut seen = std::collections::HashSet::new();
        for _ in 0..60 {
            seen.insert(s.pick_resolution());
        }
        assert!(seen.len() > 1, "pick_resolution 恒返回同一项：{:?}", seen);
    }

    #[test]
    fn random_index_stays_in_range() {
        for len in 1..=6 {
            for _ in 0..50 {
                assert!(random_index(len) < len);
            }
        }
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert!(s.use_system_proxy);
        assert_eq!(s.interval_minutes, 1440);
        assert!(s.history.is_empty());
    }

    #[test]
    fn history_push_truncates_forward() {
        let mut s = Settings::default();
        let entry = |name: &str| HistoryEntry {
            path: name.into(),
            ..Default::default()
        };
        s.push_history(entry("a"));
        s.push_history(entry("b"));
        s.push_history(entry("c"));
        assert_eq!(s.history_pos, 2);
        assert_eq!(s.current_file, "c");
        assert_eq!(s.previous_file, "b");

        // 回到 b 后再取到新图 d：c 被截断，历史变成 a, b, d。
        s.history_pos = 1;
        s.sync_nav_fields();
        assert_eq!(s.current_file, "b");
        s.push_history(entry("d"));
        assert_eq!(s.history.len(), 3);
        assert_eq!(s.history_pos, 2);
        assert_eq!(s.current_file, "d");
        assert_eq!(s.previous_file, "b");

        // 超过上限时丢最旧的：只保留最近 10 张。
        for i in 0..12 {
            s.push_history(entry(&format!("h{}", i)));
        }
        assert_eq!(s.history.len(), MAX_HISTORY);
        assert_eq!(s.history_pos, MAX_HISTORY - 1);
        assert_eq!(s.current_file, "h11");
        assert_eq!(s.previous_file, "h10");
        assert_eq!(s.history.first().unwrap().path, "h2");

        // 旧配置迁移：没有 history 时用 current_file 补第一条。
        let mut old = Settings::default();
        old.current_file = "x".into();
        old.last_width = 3200;
        old.ensure_history();
        assert_eq!(old.history.len(), 1);
        assert_eq!(old.history[0].path, "x");
        assert_eq!(old.history[0].width, 3200);
    }
}
