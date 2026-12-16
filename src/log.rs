//! 轻量日志：写到 exe 同目录的 `wanderwall.log`。
//! 体积有硬上限：单文件超过 512KB 就轮转为 `wanderwall.log.old`（覆盖旧备份），
//! 所以磁盘占用最多约 1MB（当前 512KB + 备份 512KB），不会无限增长。
//! 不引入额外依赖，任何写入失败都静默忽略（不能因为日志把主流程搞崩）。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());
const MAX_SIZE: u64 = 512 * 1024;

/// 当前文件超过 max 字节时轮转为 `.log.old`（旧备份直接覆盖，不保留第三份）。
fn rotate_if_needed(path: &Path, max: u64) {
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > max {
            let old = path.with_extension("log.old");
            let _ = fs::remove_file(&old);
            let _ = fs::rename(path, &old);
        }
    }
}

fn log_path() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()?
        .parent()
        .map(|dir| dir.join("wanderwall.log"))
}

pub fn info(message: &str) {
    write("INFO", message);
}

pub fn warn(message: &str) {
    write("WARN", message);
}

fn write(level: &str, message: &str) {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(path) = log_path() else {
        return;
    };
    rotate_if_needed(&path, MAX_SIZE);
    let line = format!(
        "{} [{}] {}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        level,
        message
    );
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_keeps_total_bounded() {
        let dir = std::env::temp_dir().join(format!("ww-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wanderwall.log");
        let old = dir.join("wanderwall.log.old");

        fs::write(&path, vec![b'a'; 1500]).unwrap();
        rotate_if_needed(&path, 1024);
        assert!(!path.exists());
        assert!(old.exists());

        // 第二次轮转：覆盖旧备份，不产生第三个文件。
        fs::write(&path, vec![b'b'; 1500]).unwrap();
        rotate_if_needed(&path, 1024);
        assert!(!path.exists());
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0], "wanderwall.log.old");
        assert_eq!(fs::read(&old).unwrap(), vec![b'b'; 1500]);
        let _ = fs::remove_dir_all(&dir);
    }
}
