use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Settings {
    pub access_key: String,
    pub save_folder: PathBuf,
    pub update_lock: bool,
    pub update_wallpaper: bool,
    pub notify: bool,
    pub interval_minutes: u64,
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
            run_at_startup: false,
            last_update: 0,
            current_file: String::new(),
            previous_file: String::new(),
            last_title: String::new(),
            last_photographer: String::new(),
            last_source: String::new(),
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
        if !path.exists() {
            return Self::default();
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) {
        let path = config_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, text);
        }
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
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn is_recent(file: &str) -> bool {
    !file.is_empty() && Path::new(file).exists()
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
}
