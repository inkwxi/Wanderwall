use crate::settings::Settings;
use eframe::egui::ColorImage;
use serde_json::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// 带读超时的请求构造器。
/// 用 `timeout_read` 而不是 `timeout`：后者是整体 deadline，慢网下几十 MB 的图会被误杀；
/// 前者是单次 socket 读超时，正常下载时每次读到数据都会重置计时。
/// 默认 agent 的 `timeout_read` 是 None（可永久阻塞），服务器连上却不返回数据时会把
/// wanderwall-service 线程钉死，导致换图/暂停/退出全部失灵。
fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(15))
        .timeout_read(std::time::Duration::from_secs(30))
        .build()
}

#[derive(Clone, Debug)]
pub struct Photo {
    pub path: PathBuf,
    pub title: String,
    pub photographer: String,
    pub source: String,
    pub fallback: bool,
    /// Unsplash 下载追踪端点（设为壁纸后需触发）；Picsum 模式为空。
    pub download_location: String,
    /// 实际输出的像素尺寸（供界面展示「当前壁纸分辨率」）。
    pub width: u32,
    pub height: u32,
}

fn pick_query(terms: &str) -> String {
    let list: Vec<&str> = terms
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if list.is_empty() {
        String::new()
    } else {
        list[crate::settings::random_index(list.len())].to_string()
    }
}

fn get_string(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

/// 把逗号分隔的关键词拆成小写列表。
fn parse_terms(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 图片标题/描述是否命中任一排除词。
/// `/photos/random` 只返回 alt_description 与 description，不含 tags。
fn hits_excluded(photo: &Value, exclude: &[String]) -> bool {
    let mut texts: Vec<String> = Vec::new();
    for key in ["alt_description", "description"] {
        if let Some(s) = photo.get(key).and_then(|v| v.as_str()) {
            texts.push(s.to_lowercase());
        }
    }
    if texts.is_empty() {
        return false;
    }
    exclude
        .iter()
        .any(|word| texts.iter().any(|text| text_hits_word(text, word)))
}

fn is_large_enough(photo: &Value, target_w: u32) -> bool {
    let w = photo.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    if w == 0 {
        return true;
    }
    w as f32 >= target_w as f32 * 0.95
}

/// 判断文本是否包含某个词。
/// 含空格的短语（如 `golden hour`）直接按子串比对。
fn text_hits_word(text: &str, word: &str) -> bool {
    if word.contains(' ') {
        text.contains(word)
    } else {
        text.split(|c: char| !c.is_alphanumeric())
            .any(|token| token == word)
    }
}


pub fn fetch(settings: &Settings) -> Result<(Photo, ColorImage), String> {
    std::fs::create_dir_all(&settings.save_folder)
        .map_err(|e| format!("无法创建保存目录：{}", e))?;
    remove_leftovers(&settings.save_folder);

    let (width, height) = if settings.auto_resolution {
        crate::system::target_resolution(settings.cap_4k, settings.resolution_scale)
    } else {
        let picked = settings.pick_resolution();
        let picked_settings = Settings {
            resolution: picked,
            ..settings.clone()
        };
        picked_settings.resolution_parts()
    };
    let (image_url, title, photographer, source, fallback, download_location, out_w, out_h) =
        if !settings.access_key.trim().is_empty() {
            let filter = if settings.content_filter { "high" } else { "low" };
            let mut api = format!(
                "https://api.unsplash.com/photos/random?content_filter={}&orientation=landscape",
                filter
            );
            let query = if settings.search_enabled {
                pick_query(&settings.search_terms)
            } else {
                String::new()
            };
            if !query.is_empty() {
                api.push_str("&query=");
                api.push_str(&urlencode(&query));
            }

            let exclude = if settings.exclude_enabled {
                parse_terms(&settings.exclude_terms)
            } else {
                Vec::new()
            };
            const MAX_TRIES: usize = 3;

            let auth = format!("Client-ID {}", settings.access_key.trim());
            let fetch_json = |api_url: &str| -> Result<Value, String> {
                let response = agent()
                    .get(api_url)
                    .set("Authorization", &auth)
                    .call()
                    .map_err(|e| format!("Unsplash 请求失败：{}", e))?;
                response
                    .into_json()
                    .map_err(|e| format!("解析 Unsplash 响应失败：{}", e))
            };
            let fallback_api = format!(
                "https://api.unsplash.com/photos/random?content_filter={}&orientation=landscape",
                filter
            );

            let mut json = Value::Null;
            for attempt in 0..MAX_TRIES {
                let candidate = match fetch_json(&api) {
                    Ok(v) => v,
                    Err(_) if !query.is_empty() => fetch_json(&fallback_api)?,
                    Err(e) => return Err(e),
                };
                let excluded = !exclude.is_empty() && hits_excluded(&candidate, &exclude);
                let small = !is_large_enough(&candidate, width);
                let last = attempt + 1 == MAX_TRIES;
                if (!excluded && !small) || last {
                    json = candidate;
                    break;
                }
            }

            let raw = json
                .get("urls")
                .and_then(|u| u.get("raw"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Unsplash 响应中没有图片地址".to_string())?
                .to_string();

            let orig_w = json.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let ratio = width as f32 / height.max(1) as f32;
            let (out_w, out_h) = if orig_w > 0 && orig_w < width {
                let h = (orig_w as f32 / ratio).round().max(1.0) as u32;
                (orig_w, h)
            } else {
                (width, height)
            };
            let sep = if raw.contains('?') { '&' } else { '?' };
            let url = format!(
                "{}{}q=85&w={}&h={}&fit=crop&crop=entropy",
                raw, sep, out_w, out_h
            );

            let photographer = json
                .get("user")
                .and_then(|u| get_string(u, "name"))
                .unwrap_or_else(|| "未知摄影师".into());
            let title = get_string(&json, "alt_description")
                .or_else(|| get_string(&json, "description"))
                .unwrap_or_else(|| "Unsplash 照片".into());
            let links = json.get("links");
            let source = links
                .and_then(|l| get_string(l, "html"))
                .unwrap_or_else(|| "https://unsplash.com".into());
            let download_location = links
                .and_then(|l| get_string(l, "download_location"))
                .unwrap_or_default();

            (url, title, photographer, source, false, download_location, out_w, out_h)
        } else {
            let seed = format!("{:x}{:x}", std::process::id(), now_nanos());
            let (pw, ph) = if width > 5000 {
                let h = (height as f64 * 5000.0 / width as f64).round() as u32;
                (5000, h.max(1))
            } else {
                (width, height)
            };
            (
                format!("https://picsum.photos/seed/{}/{}/{}", seed, pw, ph),
                "今日壁纸".to_string(),
                "Picsum / Unsplash".to_string(),
                "https://picsum.photos".to_string(),
                true,
                String::new(),
                pw,
                ph,
            )
        };

    let response = agent()
        .get(&image_url)
        .call()
        .map_err(|e| format!("下载图片失败：{}", e))?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取图片失败：{}", e))?;
    if bytes.is_empty() {
        return Err("下载到的图片为空".into());
    }
    // 先解码再落盘：坏图不会占着磁盘当成壁纸，也避免 UI 线程解码卡顿。
    let pixels = to_color_image(&bytes)?;

    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let path = settings.save_folder.join(format!("wanderwall-{}.jpg", stamp));
    write_atomic(&path, &bytes).map_err(|e| format!("保存图片失败：{}", e))?;

    Ok((
        Photo {
            path,
            title,
            photographer,
            source,
            fallback,
            download_location,
            width: out_w,
            height: out_h,
        },
        pixels,
    ))
}

/// 原子写盘：先写 `.part` 并 fsync，再 rename 覆盖目标。
///
/// 强杀或断电时目录里最多留下一个 `wanderwall-*.jpg.part`，绝不会出现内容被截断的
/// `.jpg`——后者会被当成有效壁纸设上去（灰色/半张图），且 cleanup_old 还会把它算作
/// 一张「旧图」保留，污染很久。rename 在同一分区上是原子操作，Windows 的
/// MoveFileExW + MOVEFILE_REPLACE_EXISTING 支持覆盖已存在文件。
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("jpg.part");
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        // 让数据真正落到介质上，否则断电后 rename 出来的可能是空文件。
        file.sync_all()?;
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

/// 清理上次被强杀/断电留下的半成品（`.part`）与 0 字节的破损图片。
fn remove_leftovers(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("wanderwall-") {
            continue;
        }
        let path = entry.path();
        let is_part = name.ends_with(".part");
        let is_empty_jpg = name.ends_with(".jpg")
            && entry.metadata().map(|m| m.len() == 0).unwrap_or(false);
        if is_part || is_empty_jpg {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 解码成 egui 纹理数据。8K 图会有上百 MB 中间缓冲，只在后台线程调用。
pub fn to_color_image(bytes: &[u8]) -> Result<ColorImage, String> {
    let image = load_image(bytes)?;
    let rgba = image.to_rgba8();
    Ok(ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

/// 触发 Unsplash 下载追踪端点（异步，不阻塞调用方）。
/// 仅在照片真正被设为壁纸后调用；URL 必须原样使用（含 ixid 等 query 参数）。
pub fn track_download(url: &str, access_key: &str) {
    if url.is_empty() || access_key.trim().is_empty() {
        return;
    }
    let url = url.to_string();
    let auth = format!("Client-ID {}", access_key.trim());
    std::thread::spawn(move || {
        let _ = agent().get(&url).set("Authorization", &auth).call();
    });
}

pub fn load_image(bytes: &[u8]) -> Result<image::DynamicImage, String> {
    image::load_from_memory(bytes).map_err(|e| format!("解码图片失败：{}", e))
}

/// 只保留最近 keep 张壁纸，删除更旧的 wanderwall-*.jpg。
/// 当前与上一张永远保留，避免删掉正在使用的图片。
pub fn cleanup_old(settings: &Settings) {
    if !settings.keep_recent_enabled {
        return;
    }
    let keep = settings.keep_recent_count;
    if keep == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&settings.save_folder) else {
        return;
    };
    let mut files: Vec<_> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with("wanderwall-") && name.ends_with(".jpg")
        })
        .filter_map(|e| e.metadata().ok().map(|m| (e.path(), m.modified().ok())))
        .collect();
    if files.len() <= keep {
        return;
    }
    // 保留当前/上一张不参与删除。
    let protected = [&settings.current_file, &settings.previous_file];
    files.sort_by_key(|(_, t)| *t);
    let mut remaining = files.len();
    for (path, _) in files {
        if remaining <= keep {
            break;
        }
        let s = path.to_string_lossy();
        if protected.iter().any(|p| *p == s.as_ref()) {
            continue;
        }
        if std::fs::remove_file(path).is_ok() {
            remaining -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 原子写：目标文件内容完整，且不留 .part。
    #[test]
    fn write_atomic_leaves_no_partial() {
        let dir = std::env::temp_dir().join(format!("ww-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wanderwall-20260101-000000.jpg");
        write_atomic(&path, b"hello").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        assert!(!path.with_extension("jpg.part").exists(), "残留了 .part");
        // 覆盖已有文件也应成功（Windows rename 语义）。
        write_atomic(&path, b"world!").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"world!");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 上次强杀留下的 .part 与 0 字节 jpg 会被清掉，正常图片不动。
    #[test]
    fn leftovers_are_removed() {
        let dir = std::env::temp_dir().join(format!("ww-left-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("wanderwall-1.jpg.part");
        let empty = dir.join("wanderwall-2.jpg");
        let good = dir.join("wanderwall-3.jpg");
        std::fs::write(&part, b"half").unwrap();
        std::fs::write(&empty, b"").unwrap();
        std::fs::write(&good, b"ok").unwrap();
        remove_leftovers(&dir);
        assert!(!part.exists(), ".part 未清理");
        assert!(!empty.exists(), "空图片未清理");
        assert!(good.exists(), "正常图片被误删");
        std::fs::remove_dir_all(&dir).ok();
    }
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn urlencode(input: &str) -> String {
    let mut out = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}
