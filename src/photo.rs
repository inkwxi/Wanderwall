use crate::settings::Settings;
use eframe::egui::{Color32, ColorImage};
use serde_json::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// 带读超时的请求构造器。
/// 用 `timeout_read` 而不是 `timeout`：后者是整体 deadline，慢网下几十 MB 的图会被误杀；
/// 前者是单次 socket 读超时，正常下载时每次读到数据都会重置计时。
/// 默认 agent 的 `timeout_read` 是 None（可永久阻塞），服务器连上却不返回数据时会把
/// 换图线程钉死，导致换图/暂停/退出全部失灵。
///
/// 另外必须显式套用系统代理：ureq 2 默认 `proxy: None`（也不读环境变量，除非开
/// `proxy-from-env` 特性）。本机开着系统代理时，直连 images.unsplash.com 会被拖到
/// 一分钟以上甚至超时，表现就是「点下一张很久不换图」；走系统代理只需几秒。
fn agent(settings: &Settings) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(15))
        .timeout_read(std::time::Duration::from_secs(30));
    if let Some(raw) = proxy_for(settings) {
        match ureq::Proxy::new(&raw) {
            Ok(proxy) => builder = builder.proxy(proxy),
            Err(error) => crate::log::warn(&format!("代理地址无效，本次直连：{}（{}）", raw, error)),
        }
    }
    builder.build()
}

/// 校验界面填写的自定义 SOCKS 代理；空字符串表示未填写。
pub fn validate_socks_proxy(raw: &str) -> Result<(), String> {
    let value = raw.trim();
    if value.is_empty() {
        return Ok(());
    }
    let lower = value.to_ascii_lowercase();
    if value.contains("://")
        && !["socks5://", "socks://", "socks4://", "socks4a://"]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
    {
        return Err("自定义 SOCKS 代理只支持 socks5:// 或 socks4:// 地址".into());
    }
    let normalized = if value.contains("://") {
        value.to_string()
    } else {
        format!("socks5://{}", value)
    };
    let address = normalized
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(normalized.as_str());
    let address = address.rsplit_once('@').map(|(_, rest)| rest).unwrap_or(address);
    if address.is_empty()
        || address.chars().any(|c| c.is_whitespace() || c == '/')
    {
        return Err("自定义 SOCKS 代理格式不正确，请填 主机:端口（如 127.0.0.1:1080）".into());
    }
    if let Some((host, port)) = address.rsplit_once(':') {
        if host.is_empty()
            || port.is_empty()
            || port.parse::<u16>().map(|p| p == 0).unwrap_or(true)
        {
            return Err("自定义 SOCKS 代理格式不正确，请填 主机:端口（如 127.0.0.1:1080）".into());
        }
    }
    ureq::Proxy::new(&normalized)
        .map(|_| ())
        .map_err(|error| format!("自定义 SOCKS 代理格式不正确：{}", error))
}

/// 代理选择规则：
/// 1. 「使用代理更新」关闭 → 直连，不读系统代理也不走 SOCKS；
/// 2. 开启时：自定义 SOCKS 填了就优先用它（可写 `127.0.0.1:1080` 或 `socks5://127.0.0.1:1080`）；
/// 3. 自定义 SOCKS 留空 → 默认读取 Windows 系统代理。
fn proxy_for(settings: &Settings) -> Option<String> {
    if !settings.use_system_proxy {
        return None;
    }
    let custom = settings.socks_proxy.trim();
    if !custom.is_empty() {
        return Some(if custom.contains("://") {
            custom.to_string()
        } else {
            format!("socks5://{}", custom)
        });
    }
    system_proxy()
}

/// 取系统代理地址：Windows 读注册表 Internet Settings；其他平台读环境变量。
fn system_proxy() -> Option<String> {
    #[cfg(windows)]
    {
        windows_system_proxy()
    }
    #[cfg(not(windows))]
    {
        env_proxy()
    }
}

#[cfg(not(windows))]
fn env_proxy() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(normalize_proxy(value));
            }
        }
    }
    None
}

fn normalize_proxy(value: &str) -> String {
    if value.contains("://") {
        value.to_string()
    } else {
        format!("http://{}", value)
    }
}

/// 解析注册表 `ProxyServer` 字段：可能是 `127.0.0.1:7890`，也可能是
/// `http=127.0.0.1:7890;https=127.0.0.1:7890;socks=...` 这种按协议分列的形式。
/// 优先取 https/http 的条目，返回带 `http://` 前缀的地址。
fn pick_proxy_server(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let chosen = if raw.contains('=') {
        let find = |want: &str| -> Option<String> {
            raw.split(';').find_map(|part| {
                let (proto, addr) = part.split_once('=')?;
                let addr = addr.trim();
                if proto.trim().eq_ignore_ascii_case(want) && !addr.is_empty() {
                    Some(addr.to_string())
                } else {
                    None
                }
            })
        };
        // HTTPS 请求优先用 https 条目，没有再退回 http 条目。
        find("https").or_else(|| find("http"))?
    } else {
        raw.to_string()
    };
    Some(normalize_proxy(chosen.trim()))
}

#[cfg(windows)]
fn windows_system_proxy() -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
        REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe {
        let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut key,
        ) != ERROR_SUCCESS
        {
            return None;
        }

        // ProxyEnable (REG_DWORD)：0 表示系统代理关闭。
        let mut enabled: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let mut ty = REG_VALUE_TYPE::default();
        let name = wide("ProxyEnable");
        let enabled_ok = RegQueryValueExW(
            key,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut ty),
            Some((&mut enabled as *mut u32).cast::<u8>()),
            Some(&mut size),
        ) == ERROR_SUCCESS
            && enabled != 0;
        if !enabled_ok {
            // 系统代理未启用时，检查是否存在 PAC（AutoConfigURL）：当前不支持解析 PAC，记录一次提示。
            let name = wide("AutoConfigURL");
            let mut buf = vec![0u8; 1024];
            let mut size = buf.len() as u32;
            let mut ty = REG_VALUE_TYPE::default();
            let res = RegQueryValueExW(
                key,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut ty),
                Some(buf.as_mut_ptr()),
                Some(&mut size),
            );
            let _ = RegCloseKey(key);
            if res == ERROR_SUCCESS && size > 2 {
                static PAC_WARNED: std::sync::Once = std::sync::Once::new();
                PAC_WARNED.call_once(|| {
                    crate::log::warn(
                        "系统代理使用 PAC（AutoConfigURL），当前仅支持固定代理地址，本次将直连",
                    );
                });
            }
            return None;
        }

        // ProxyServer (REG_SZ)
        let name = wide("ProxyServer");
        let mut buf = vec![0u8; 2048];
        let mut size = buf.len() as u32;
        let mut ty = REG_VALUE_TYPE::default();
        let res = RegQueryValueExW(
            key,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        );
        let _ = RegCloseKey(key);
        if res != ERROR_SUCCESS || (ty != REG_SZ && ty != REG_EXPAND_SZ) {
            return None;
        }
        let bytes = &buf[..(size as usize).min(buf.len())];
        let mut words: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        while words.last() == Some(&0) {
            words.pop();
        }
        pick_proxy_server(&String::from_utf16_lossy(&words))
    }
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
                let response = agent(settings)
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

    let response = agent(settings)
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
    // 时间戳只精确到秒：若同一秒内已有同名文件（并发/连点），追加序号避免覆盖。
    let mut path = settings.save_folder.join(format!("wanderwall-{}.jpg", stamp));
    let mut suffix = 1;
    while path.exists() {
        path = settings
            .save_folder
            .join(format!("wanderwall-{}-{}.jpg", stamp, suffix));
        suffix += 1;
    }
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
///
/// 内存优化（P2-10）：
/// - 用 `ImageReader` 显式设尺寸与分配上限，避免异常大图/解压炸弹把内存打爆；
/// - `into_rgba8()` 在已是 RGBA 时直接移动，不再额外克隆一份；
/// - 全不透明的 RGBA（壁纸都是 JPEG）把 `Vec<u8>` 原地转成 `Vec<Color32>`，省掉第三份像素拷贝。
pub fn to_color_image(bytes: &[u8]) -> Result<ColorImage, String> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("识别图片格式失败：{}", e))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(512 * 1024 * 1024);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|e| format!("解码图片失败：{}", e))?;
    let rgba = image.into_rgba8();
    let (w, h) = rgba.dimensions();
    let mut raw = rgba.into_raw();
    raw.shrink_to_fit();
    let pixels = match rgba_bytes_to_pixels(raw) {
        Ok(pixels) => pixels,
        Err(raw) => raw
            .chunks_exact(4)
            .map(|c| Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]))
            .collect(),
    };
    Ok(ColorImage {
        size: [w as usize, h as usize],
        pixels,
    })
}

/// 全不透明 RGBA 字节原地转 `Vec<Color32>`；不满足条件（含透明像素/容量不匹配/布局不符）时原样退回。
fn rgba_bytes_to_pixels(raw: Vec<u8>) -> Result<Vec<Color32>, Vec<u8>> {
    if raw.len() % 4 != 0
        || raw.capacity() != raw.len()
        || std::mem::size_of::<Color32>() != 4
        || std::mem::align_of::<Color32>() != 1
    {
        return Err(raw);
    }
    // Color32 是预乘 alpha；有透明像素时必须走 from_rgba_unmultiplied 做预乘。
    if raw.chunks_exact(4).any(|c| c[3] != 255) {
        return Err(raw);
    }
    let len = raw.len() / 4;
    let mut raw = std::mem::ManuallyDrop::new(raw);
    let ptr = raw.as_mut_ptr() as *mut Color32;
    // 容量与长度相等且对齐为 1，`Vec<u8>` 与 `Vec<Color32>` 的分配布局一致，可安全接管。
    Ok(unsafe { Vec::from_raw_parts(ptr, len, len) })
}

/// 触发 Unsplash 下载追踪端点（异步，不阻塞调用方）。
/// 仅在照片真正被设为壁纸后调用；URL 必须原样使用（含 ixid 等 query 参数）。
pub fn track_download(url: &str, settings: &Settings) {
    if url.is_empty() || settings.access_key.trim().is_empty() {
        return;
    }
    let url = url.to_string();
    let auth = format!("Client-ID {}", settings.access_key.trim());
    let agent = agent(settings);
    std::thread::spawn(move || {
        let _ = agent.get(&url).set("Authorization", &auth).call();
    });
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
    // 当前/上一张与浏览历史里的图片都不参与删除，保证「上一张 / 下一张」能切回去。
    let mut protected: std::collections::HashSet<String> = std::collections::HashSet::new();
    for p in [&settings.current_file, &settings.previous_file] {
        if !p.is_empty() {
            protected.insert(p.clone());
        }
    }
    for entry in &settings.history {
        if !entry.path.is_empty() {
            protected.insert(entry.path.clone());
        }
    }
    files.sort_by_key(|(_, t)| *t);
    let mut remaining = files.len();
    for (path, _) in files {
        if remaining <= keep {
            break;
        }
        let s = path.to_string_lossy();
        if protected.contains(s.as_ref()) {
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
    use crate::settings::HistoryEntry;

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

    #[test]
    fn proxy_server_parsing() {
        assert_eq!(
            pick_proxy_server("127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            pick_proxy_server("http=127.0.0.1:8080;https=127.0.0.1:8443").as_deref(),
            Some("http://127.0.0.1:8443")
        );
        assert_eq!(pick_proxy_server("  "), None);
        assert_eq!(pick_proxy_server("socks=127.0.0.1:1080"), None);
    }

    #[test]
    fn proxy_prefers_custom_socks() {
        let mut settings = Settings::default();
        settings.use_system_proxy = false;
        settings.socks_proxy = "127.0.0.1:1080".into();
        // 关闭「使用代理更新」后，即使填了 SOCKS 也直连。
        assert_eq!(proxy_for(&settings), None);

        settings.use_system_proxy = true;
        assert_eq!(
            proxy_for(&settings).as_deref(),
            Some("socks5://127.0.0.1:1080")
        );

        settings.socks_proxy = "socks5://127.0.0.1:1080".into();
        assert_eq!(
            proxy_for(&settings).as_deref(),
            Some("socks5://127.0.0.1:1080")
        );
    }

    #[test]
    fn socks_proxy_validation() {
        assert!(validate_socks_proxy("").is_ok());
        assert!(validate_socks_proxy("127.0.0.1:1080").is_ok());
        assert!(validate_socks_proxy("socks5://127.0.0.1:1080").is_ok());
        assert!(validate_socks_proxy("socks4://127.0.0.1:1080").is_ok());
        assert!(validate_socks_proxy("http://127.0.0.1:7890").is_err());
        assert!(validate_socks_proxy("socks5://").is_err());
    }

    #[test]
    fn exclude_word_boundaries() {
        assert!(text_hits_word("a man walking", "man"));
        assert!(!text_hits_word("a woman walking", "man"));
        assert!(!text_hits_word("many people", "man"));
        assert!(!text_hits_word("human being", "man"));
        assert!(text_hits_word("golden hour light", "golden hour"));
    }

    #[test]
    fn cleanup_old_keeps_protected_and_recent() {
        let dir = std::env::temp_dir().join(format!("ww-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        for i in 1..=6 {
            let p = dir.join(format!("wanderwall-20260101-00000{}.jpg", i));
            std::fs::write(&p, b"x").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
            paths.push(p);
        }
        let mut settings = Settings::default();
        settings.save_folder = dir.clone();
        settings.keep_recent_enabled = true;
        settings.keep_recent_count = 3;
        settings.current_file = paths[5].to_string_lossy().to_string();
        settings.previous_file = paths[1].to_string_lossy().to_string();
        settings.history = vec![
            HistoryEntry {
                path: paths[0].to_string_lossy().to_string(),
                ..Default::default()
            },
            HistoryEntry {
                path: paths[1].to_string_lossy().to_string(),
                ..Default::default()
            },
            HistoryEntry {
                path: paths[5].to_string_lossy().to_string(),
                ..Default::default()
            },
        ];
        cleanup_old(&settings);
        // 受保护的 0/1/5 保留，未保护的 2/3/4 被删（剩余刚好等于 keep=3）。
        assert!(paths[0].exists());
        assert!(paths[1].exists());
        assert!(paths[5].exists());
        assert!(!paths[2].exists());
        assert!(!paths[3].exists());
        assert!(!paths[4].exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn decode_color_image_rgba_and_premultiply() {
        let mut img = image::RgbaImage::new(2, 1);
        img.put_pixel(0, 0, image::Rgba([10, 20, 30, 255]));
        img.put_pixel(1, 0, image::Rgba([200, 100, 50, 128]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let pixels = to_color_image(buf.get_ref()).unwrap();
        assert_eq!(pixels.size, [2, 1]);
        // 全不透明走原地转换；含透明像素走预乘回退。
        assert_eq!(pixels.pixels[0], Color32::from_rgba_unmultiplied(10, 20, 30, 255));
        assert_eq!(
            pixels.pixels[1],
            Color32::from_rgba_unmultiplied(200, 100, 50, 128)
        );
        // 坏数据应报错而不是 panic。
        assert!(to_color_image(b"not an image").is_err());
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
