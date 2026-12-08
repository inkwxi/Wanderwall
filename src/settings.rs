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

#[derive(Serialize, Deserialize, Clone, Debug)]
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
            run_at_startup: false,
            last_update: 0,
            current_file: String::new(),
            previous_file: String::new(),
            last_title: String::new(),
            last_photographer: String::new(),
            last_source: String::new(),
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
        let tmp = path.with_extension("json.tmp");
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
}
