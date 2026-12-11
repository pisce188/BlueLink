//! 输入同步：事件类型、运行时状态与平台分发。
//!
//! 设计要点：
//! - 事件统一用 JSON 走 `FrameType::InputEvent`，两端共用一套结构。
//! - 键码用「macOS 虚拟键码」当规范码（它本身就是物理位置），Windows 端查表转换。
//! - **双向对等**：开启后本机既能把自己的光标推到对方屏幕，也能接受对方注入的事件，
//!   不存在「主控 / 被控」的角色之分。哪一端的鼠标先撞到边缘，哪一端就把光标交出去。
//! - 鼠标穿越：源端光标贴到配置的屏幕边缘时进入 captured 模式，隐藏并钉住光标，
//!   把相对位移发给对端；对端把相对位移加到自己的光标位置上。
//! - 防回环：注入到本机的事件会被采集层按「注入标记」过滤掉，不会再发回去。

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const KIND_MOVE: &str = "move";
pub const KIND_BUTTON: &str = "button";
pub const KIND_WHEEL: &str = "wheel";
pub const KIND_KEY: &str = "key";
pub const KIND_CLIP: &str = "clip";
/// 剪贴板图片：`b64` 里是 PNG 的 base64
pub const KIND_CLIP_IMG: &str = "clip_img";
/// 图片过大就不搬了：单帧上限 1 MiB，base64 还要再涨三分之一
const MAX_CLIP_IMAGE: usize = 700 * 1024;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InputEvent {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dx: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dy: Option<i32>,
    /// 0 = 左键，1 = 右键，2 = 中键
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub button: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub down: Option<bool>,
    /// 规范键码（macOS 虚拟键码）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// 修饰键位：bit0 shift, bit1 ctrl, bit2 alt, bit3 meta
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<u32>,
    /// 剪贴板图片（PNG 的 base64）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b64: Option<String>,
}

impl InputEvent {
    pub fn mv(dx: i32, dy: i32) -> Self {
        Self { kind: KIND_MOVE.into(), dx: Some(dx), dy: Some(dy), ..Default::default() }
    }
    pub fn button(button: u8, down: bool) -> Self {
        Self { kind: KIND_BUTTON.into(), button: Some(button), down: Some(down), ..Default::default() }
    }
    pub fn wheel(dy: i32) -> Self {
        Self { kind: KIND_WHEEL.into(), dy: Some(dy), ..Default::default() }
    }
    pub fn key(code: u16, down: bool, flags: u32) -> Self {
        Self { kind: KIND_KEY.into(), code: Some(code), down: Some(down), flags: Some(flags), ..Default::default() }
    }
    pub fn clip(text: String) -> Self {
        Self { kind: KIND_CLIP.into(), text: Some(text), ..Default::default() }
    }

    pub fn clip_img(b64: String) -> Self {
        Self { kind: KIND_CLIP_IMG.into(), b64: Some(b64), ..Default::default() }
    }
}

/// 跨线程共享的输入同步状态。
pub struct Hub {
    /// 本机是否开启了输入同步（开启即双向：可外发 + 可接收）
    pub enabled: AtomicBool,
    /// 本机是否处于「我的光标已经交给对方」
    pub outbound: AtomicBool,
    /// 是否接受对方注入的事件
    pub inbound: AtomicBool,
    /// 光标是否已经穿到对方屏幕
    pub captured: AtomicBool,
    /// 最近一次收到对方事件的毫秒时间戳，用于避免两端同时抢光标
    pub peer_ts: AtomicU64,
    /// 对方在本机的哪一侧：left / right / top / bottom
    pub side: Mutex<String>,
    /// 对方屏幕尺寸，用于判断从对方屏幕哪条边穿回来
    pub peer_screen: Mutex<(i32, i32)>,
    /// 本机屏幕尺寸
    pub local_screen: Mutex<(i32, i32)>,
    /// 远程模式下的虚拟光标位置（相对对方屏幕左上角）
    pub remote_pos: Mutex<(i32, i32)>,
    /// 事件出口：由采集线程写入，发送线程取出
    pub sink: Mutex<Option<std::sync::mpsc::Sender<InputEvent>>>,
    /// 最近一次同步过的剪贴板文本，避免来回震荡
    pub last_clip: Mutex<String>,
}

static HUB: OnceLock<Arc<Hub>> = OnceLock::new();

/// 采集层是否装起来了（macOS 缺辅助功能权限、Windows 钩子失败时为 false）
static CAPTURE_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn capture_ok() -> bool {
    CAPTURE_OK.load(std::sync::atomic::Ordering::SeqCst)
}

pub fn capture_ready() {
    CAPTURE_OK.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn capture_failed() {
    CAPTURE_OK.store(false, std::sync::atomic::Ordering::SeqCst);
}

pub fn hub() -> &'static Arc<Hub> {
    HUB.get_or_init(|| {
        Arc::new(Hub {
            enabled: AtomicBool::new(false),
            outbound: AtomicBool::new(false),
            inbound: AtomicBool::new(false),
            captured: AtomicBool::new(false),
            peer_ts: AtomicU64::new(0),
            side: Mutex::new("right".into()),
            peer_screen: Mutex::new((1920, 1080)),
            local_screen: Mutex::new((1920, 1080)),
            remote_pos: Mutex::new((0, 0)),
            sink: Mutex::new(None),
            last_clip: Mutex::new(String::new()),
        })
    })
}

/// 本机屏幕尺寸；采集层还没装起来时返回 None（Hello 里就不带）。
pub fn local_screen_size() -> Option<[i32; 2]> {
    let (w, h) = *hub().local_screen.lock().ok()?;
    if w > 0 && h > 0 {
        Some([w, h])
    } else {
        None
    }
}

pub fn set_local_screen(w: i32, h: i32) {
    if w > 0 && h > 0 {
        *hub().local_screen.lock().unwrap() = (w, h);
    }
}

pub fn set_peer_screen(w: i32, h: i32) {
    if w > 0 && h > 0 {
        *hub().peer_screen.lock().unwrap() = (w, h);
    }
}

pub fn set_side(side: &str) {
    *hub().side.lock().unwrap() = side.to_string();
}

/// 开启/关闭同步。开启后是**双向**的：本机可以把自己的光标交给对方，
/// 同时也接受对方把光标交过来；剪贴板两个方向都同步。
/// `direction` 仅为兼容旧调用保留，不再区分主从。
pub fn set_enabled(enabled: bool, _direction: &str) {
    hub().enabled.store(enabled, Ordering::SeqCst);
    hub().outbound.store(enabled, Ordering::SeqCst);
    hub().inbound.store(enabled, Ordering::SeqCst);
    if !enabled {
        release_capture();
    }
    crate::logln!("[input] sync enabled={enabled} (bidirectional)");
}

/// 本机是否接受对方注入的事件。
pub fn is_inbound() -> bool {
    hub().enabled.load(Ordering::SeqCst) && hub().inbound.load(Ordering::SeqCst)
}

/// 最近 400ms 内对方是否在控制本机。用于避免两端同时抢光标。
pub fn peer_active() -> bool {
    let ts = hub().peer_ts.load(Ordering::SeqCst);
    if ts == 0 {
        return false;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    now.saturating_sub(ts) < 400
}

pub fn note_peer_activity() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    hub().peer_ts.store(now, Ordering::SeqCst);
}

/// 退出远程模式：恢复光标显示与裁剪。
pub fn release_capture() {
    if hub().captured.swap(false, Ordering::SeqCst) {
        LAST_RELEASE_MS.store(crate::session::unix_ms(), Ordering::SeqCst);
        release_cursor();
    }
}

/// 进入远程模式（光标准备穿到对方屏幕）。
pub fn begin_capture() {
    // 对方正在控制本机时不要抢光标，否则两端会把鼠标来回拽。
    if peer_active() {
        return;
    }
    // 刚交还光标的那一小段时间内不要再抢：本机光标可能还停在边缘，
    // 立刻重新捕获会形成“穿过去—弹回来”的抖动。
    let now = crate::session::unix_ms();
    if now.saturating_sub(LAST_RELEASE_MS.load(Ordering::SeqCst)) < 300 {
        return;
    }
    if hub().captured.swap(true, Ordering::SeqCst) {
        return;
    }
    let (pw, ph) = *hub().peer_screen.lock().unwrap();
    // 落点离开对方屏幕边缘一段距离：贴边时轻微手抖就会被判定为“滑回本机”，
    // 导致刚穿过去又弹回来、键盘也跟着失效。
    let (cx, cy) = {
        let side = hub().side.lock().unwrap().clone();
        let inset = (pw.min(ph) / 8).clamp(60, 200);
        match side.as_str() {
            "left" => (pw - inset, ph / 2),
            "top" => (pw / 2, ph - inset),
            "bottom" => (pw / 2, inset),
            _ => (inset, ph / 2),
        }
    };
    *hub().remote_pos.lock().unwrap() = (cx, cy);
    grab_cursor();
}

/// 按相对位移推进远程光标；超出对方屏幕时释放捕获（光标穿回本机）。
pub fn advance_remote(dx: i32, dy: i32) {
    let (pw, ph) = *hub().peer_screen.lock().unwrap();
    let (lw, lh) = *hub().local_screen.lock().unwrap();
    // 两台机器分辨率/缩放不同时，同样的手部位移在对方屏幕上走过的比例不一样，
    // 看起来就"不跟手"。按屏幕宽高的比例换算，让相对位置保持一致。
    let sx = if lw > 0 { pw as f32 / lw as f32 } else { 1.0 };
    let sy = if lh > 0 { ph as f32 / lh as f32 } else { 1.0 };
    let dx = (dx as f32 * sx).round() as i32;
    let dy = (dy as f32 * sy).round() as i32;
    let mut pos = hub().remote_pos.lock().unwrap();
    pos.0 = (pos.0 + dx).clamp(-40, pw + 40);
    pos.1 = (pos.1 + dy).clamp(-40, ph + 40);
    let side = hub().side.lock().unwrap().clone();
    let outside = match side.as_str() {
        // 对方在右：从左边穿回
        "right" => pos.0 <= -30,
        "left" => pos.0 >= pw + 30,
        "top" => pos.1 >= ph + 30,
        "bottom" => pos.1 <= -30,
        _ => pos.0 <= -30,
    };
    if outside {
        drop(pos);
        release_capture();
    }
}

pub fn is_captured() -> bool {
    hub().captured.load(Ordering::SeqCst)
}

pub fn is_outbound() -> bool {
    hub().enabled.load(Ordering::SeqCst) && hub().outbound.load(Ordering::SeqCst)
}

/// 启动采集线程（幂等）。
pub fn start_capture(sink: std::sync::mpsc::Sender<InputEvent>) {
    let mut slot = hub().sink.lock().unwrap();
    if slot.is_some() {
        *slot = Some(sink);
        return;
    }
    *slot = Some(sink);
    drop(slot);
    platform::spawn_capture();
    spawn_clipboard_watch();
}

/// 采集线程出口：鼠标移动补上对方屏幕上的绝对坐标，再交给会话发出去。
/// 上一次发送移动事件的毫秒时间戳（用于节流）
static LAST_MOVE_MS: AtomicU64 = AtomicU64::new(0);
/// 上一次交还光标的时间，用于抑制“刚弹回来就又被捕获”的抖动。
static LAST_RELEASE_MS: AtomicU64 = AtomicU64::new(0);

pub fn send_input(ev: InputEvent) {
    if ev.kind == KIND_MOVE {
        // 高采样率鼠标（125–1000 Hz）没必要原样压给蓝牙，
        // 60 Hz 已经足够跟手，还能给文件/代理留带宽。
        let now = crate::session::unix_ms();
        let prev = LAST_MOVE_MS.load(Ordering::Relaxed);
        if now.saturating_sub(prev) < 8 {
            return;
        }
        LAST_MOVE_MS.store(now, Ordering::Relaxed);
    }
    let ev = if ev.kind == KIND_MOVE {
        let p = hub().remote_pos.lock().map(|v| *v).unwrap_or((0, 0));
        InputEvent { x: Some(p.0), y: Some(p.1), ..ev }
    } else {
        ev
    };
    if let Ok(slot) = hub().sink.lock() {
        if let Some(tx) = slot.as_ref() {
            let _ = tx.send(ev);
        }
    }
}

/// 注入一条事件到本机（供对端事件使用）。
pub fn inject(ev: &InputEvent) {
    if ev.kind == KIND_CLIP_IMG {
        use base64::Engine as _;
        if let Some(b64) = ev.b64.as_ref() {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                crate::clipboard::write_image_png(&bytes);
            }
        }
        return;
    }
    if ev.kind == KIND_CLIP {
        if let Some(text) = ev.text.as_ref() {
            if let Ok(mut last) = hub().last_clip.lock() {
                *last = text.clone();
            }
            crate::clipboard::write_text(text);
            return;
        }
    }
    // 对方正在操作本机：如果本机也以为自己在控制对方，立刻让出，避免两端互拽。
    if hub().captured.load(Ordering::SeqCst) {
        release_capture();
    }
    note_peer_activity();
    platform::inject(ev);
}

/// 轮询本机剪贴板，变化且处于「我控制对方」时同步过去（幂等）。
pub fn spawn_clipboard_watch() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        use base64::Engine as _;
        let mut last_seq = crate::clipboard::seq();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(400));
            let seq = crate::clipboard::seq();
            if seq == last_seq {
                continue;
            }
            last_seq = seq;
            if !is_outbound() {
                continue;
            }

            // 图片优先：浏览器里「复制图片」通常同时在剪贴板里放一个图片 URL，
            // 那种文本没有搬过去的意义，真正想要的是图。
            if let Some(img) = crate::clipboard::read_image_png() {
                if img.len() <= MAX_CLIP_IMAGE {
                    let text = crate::clipboard::read_text().unwrap_or_default();
                    let text_is_url =
                        text.starts_with("http://") || text.starts_with("https://");
                    if text.is_empty() || text_is_url {
                        let fp = format!("img:{}:{}", img.len(), checksum(&img));
                        let changed = match hub().last_clip.lock() {
                            Ok(mut last) => {
                                if *last == fp {
                                    false
                                } else {
                                    *last = fp;
                                    true
                                }
                            }
                            Err(_) => false,
                        };
                        if changed {
                            crate::logln!("[input] clipboard image {}B", img.len());
                            let b64 = base64::engine::general_purpose::STANDARD.encode(&img);
                            send_input(InputEvent::clip_img(b64));
                        }
                        continue;
                    }
                } else {
                    crate::logln!("[input] clipboard image too large: {}B", img.len());
                }
            }

            let Some(text) = crate::clipboard::read_text() else { continue };
            if text.is_empty() || text.len() > 256 * 1024 {
                continue;
            }
            let changed = {
                let mut last = match hub().last_clip.lock() {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if *last == text {
                    false
                } else {
                    *last = text.clone();
                    true
                }
            };
            if changed {
                send_input(InputEvent::clip(text));
            }
        }
    });
}

fn checksum(data: &[u8]) -> u64 {
    let mut h: u64 = 1469598103934665603;
    for b in data.iter().step_by(97) {
        h ^= *b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    h ^ data.len() as u64
}

#[cfg(target_os = "windows")]
#[path = "input_win.rs"]
mod platform;

#[cfg(target_os = "macos")]
#[path = "input_mac.rs"]
mod platform;

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    use super::InputEvent;
    pub fn spawn_capture() {}
    pub fn inject(_ev: &InputEvent) {}
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn grab_cursor() {
    platform::grab_cursor();
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn release_cursor() {
    platform::release_cursor();
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn grab_cursor() {}
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn release_cursor() {}

/// macOS 专用：把键盘注入计数定期写进日志，用来判断按键有没有真的送出去。
pub fn spawn_inject_watch() {
    #[cfg(target_os = "macos")]
    platform::spawn_inject_watch();
}
