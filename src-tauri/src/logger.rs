//! 极简文件日志。
//!
//! 真机排查只能靠日志：Windows 便携版没有控制台，macOS 的 stderr 也常被
//! 用户关掉。这里不引入 log/tracing，只做“追加写 + 立即 flush”，够用即可。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static SINK: OnceLock<Mutex<std::fs::File>> = OnceLock::new();

/// 应用根目录：始终在可执行文件同级的 `BlueLink/` 下。
///
/// 便携版（Windows exe、macOS 裸二进制）随包带走；只有目录不可写时才回退到临时目录。
pub fn base_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        // 打包成 .app 时，exe 在 BlueLink.app/Contents/MacOS/ 里。
        // 数据放包里用户找不到、重装就丢，所以退到 .app 的同级目录。
        let exe_dir = exe
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let outside = if exe_dir.file_name().and_then(|s| s.to_str()) == Some("MacOS")
            && exe_dir
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                == Some("Contents")
        {
            exe_dir
                .parent()
                .and_then(|p| p.parent())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("app"))
                .and_then(|p| p.parent())
                .unwrap_or(&exe_dir)
                .to_path_buf()
        } else {
            exe_dir.clone()
        };
        if let Some(dir) = Some(outside.as_path()) {
            // exe 同级的 BlueLink/。macOS 上二进制常叫 bluelink（无扩展名），
            // 大小写不敏感的卷会与目录同名冲突，这时退到 BlueLink.data。
            for name in ["BlueLink", "BlueLink.data"] {
                let target = dir.join(name);
                if target.is_dir() || std::fs::create_dir(&target).is_ok() {
                    return target;
                }
            }
        }
    }
    // .app 放在 /Applications 时同级目录不可写，退到 macOS 的标准位置，
    // 而不是临时目录（临时目录会被系统清理）。
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        let d = PathBuf::from(home).join("Library/Application Support/BlueLink");
        if std::fs::create_dir_all(&d).is_ok() {
            return d;
        }
    }
    let fallback = std::env::temp_dir().join("BlueLink");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

pub fn log_dir() -> PathBuf {
    base_dir().join("logs")
}

pub fn log_file() -> PathBuf {
    log_dir().join("bluelink.log")
}

pub fn init() {
    let _ = std::fs::create_dir_all(log_dir());
    match OpenOptions::new().create(true).append(true).open(log_file()) {
        Ok(f) => {
            let _ = SINK.set(Mutex::new(f));
            write(format!(
                "===== BlueLink {} ({}) 启动 =====",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS
            ));
        }
        Err(e) => eprintln!("日志文件打开失败: {e}"),
    }
}

pub fn write(msg: String) {
    let Some(sink) = SINK.get() else { return };
    if let Ok(mut f) = sink.lock() {
        let _ = writeln!(f, "{} {msg}", timestamp());
        let _ = f.flush();
    }
}

/// UTC 时分秒 + 毫秒。跨机器对比时两端时区可能不同，统一用 UTC。
fn timestamp() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs();
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60,
        d.subsec_millis()
    )
}

/// `logln!("x = {}", 1)` → 追加一行日志。
#[macro_export]
macro_rules! logln {
    ($($arg:tt)*) => {
        $crate::logger::write(format!($($arg)*))
    };
}
