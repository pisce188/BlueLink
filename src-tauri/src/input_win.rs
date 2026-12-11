//! Windows 输入采集（低级钩子）与注入（SendInput）。

use std::mem::zeroed;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId, SetForegroundWindow,
    WindowFromPoint,
};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEINPUT, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, SetWindowsHookExW,
    ShowCursor, TranslateMessage, KBDLLHOOKSTRUCT, MSLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use super::{advance_remote, begin_capture, is_captured, is_outbound, InputEvent, KIND_BUTTON, KIND_KEY, KIND_MOVE, KIND_WHEEL};

static LAST_X: AtomicI32 = AtomicI32::new(0);
static LAST_Y: AtomicI32 = AtomicI32::new(0);
static CENTER_X: AtomicI32 = AtomicI32::new(0);
static CENTER_Y: AtomicI32 = AtomicI32::new(0);
static HOOKS_READY: AtomicBool = AtomicBool::new(false);
static KEYS_FORWARDED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);
/// 光标回中节的节流：高采样率鼠标每秒上千次移动，每次都 SendInput 会把
/// 钩子线程压满，低层钩子一旦回调超时就会被系统悄悄摘掉（键盘跟着失灵）。
static LAST_WARP_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static KEY_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static KEY_INJECTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static KEY_NOT_OUTBOUND: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static KEY_NOT_CAPTURED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static INJECT_KEYS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAST_FOCUS_LOG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 注入键盘前调用：如果前台是本端窗口，把焦点交给「光标下面那个窗口」。
///
/// 注入的按键只会进前台窗口。被控制时本端的 BlueLink 可能正占着前台，
/// 这时按键就全打进自己的聊天室了。这里只在「真的要打字」时把焦点
/// 让给光标下的应用，鼠标移动不做任何切换 —— 否则窗口会被反复抢焦点。
unsafe fn focus_window_under_cursor() -> bool {
    let mut pt = POINT { x: 0, y: 0 };
    if GetCursorPos(&mut pt) == 0 {
        return false;
    }
    let target = WindowFromPoint(pt);
    if target.is_null() {
        return false;
    }
    let fg = GetForegroundWindow();
    if target == fg {
        return false;
    }
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(target, &mut pid);
    if pid == 0 || pid == GetCurrentProcessId() {
        return false;
    }
    if SetForegroundWindow(target) == 0 {
        return false;
    }
    // 前台切换要一点时间才生效，等一拍再注入，否则第一下还会打进旧窗口。
    std::thread::sleep(std::time::Duration::from_millis(35));
    let now = crate::session::unix_ms();
    if now.saturating_sub(LAST_FOCUS_LOG_MS.load(Ordering::Relaxed)) > 2000 {
        LAST_FOCUS_LOG_MS.store(now, Ordering::Relaxed);
        crate::logln!("[input] 按键注入前把前台交给光标下的窗口");
    }
    true
}

/// 注入事件的 `dwExtraInfo` 标记：采集层看到它就放行，避免把对端事件再发回去。
const MARK_INJECT: usize = 0xB1_1E_0001;
/// 把自己光标搬回屏幕中心的指令标记。
const MARK_WARP: usize = 0xB1_1E_0002;
/// `MSLLHOOKSTRUCT.flags`：注入事件（含低完整性级别注入）
const LLMHF_INJECTED: u32 = 0x0000_0001;
const LLMHF_LOWER_IL_INJECTED: u32 = 0x0000_0002;
/// `KBDLLHOOKSTRUCT.flags`
const LLKHF_INJECTED: u32 = 0x0000_0010;
const LLKHF_LOWER_IL_INJECTED: u32 = 0x0000_0020;

fn local_screen() -> (i32, i32) {
    unsafe { (GetSystemMetrics(0), GetSystemMetrics(1)) }
}

fn at_edge(x: i32, y: i32) -> bool {
    let (w, h) = local_screen();
    // 只有“还在继续往边缘外推”才算穿越：仅仅把鼠标停/放在边缘（比如点最大化按钮）
    // 不应该突然把光标交给对面。
    let px = LAST_X.load(Ordering::Relaxed);
    let py = LAST_Y.load(Ordering::Relaxed);
    LAST_X.store(x, Ordering::Relaxed);
    LAST_Y.store(y, Ordering::Relaxed);
    let side = super::hub().side.lock().map(|s| s.clone()).unwrap_or_default();
    match side.as_str() {
        "left" => x <= 1 && x <= px,
        "top" => y <= 1 && y <= py,
        "bottom" => y >= h - 2 && y >= py,
        _ => x >= w - 2 && x >= px,
    }
}

/// 当前前台窗口的标题。注入的键盘只会进前台窗口，
/// 这个值能直接说明「按键最后进了哪个应用」。
unsafe fn foreground_title() -> String {
    let h = GetForegroundWindow();
    if h.is_null() {
        return String::new();
    }
    let mut buf = [0u16; 256];
    let n = GetWindowTextW(h, buf.as_mut_ptr(), 256);
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

fn emit(ev: InputEvent) {
    super::send_input(ev);
}

/// 用 SendInput 把光标搬到本机屏幕中心，并打上 `MARK_WARP`。
///
/// 采集期间光标被“钉”在中心：硬件每次位移都会产生一个 mousemove，
/// 我们吃掉它并算出位移，再让光标回到中心，所以它永远不会撞到屏幕边界而抖动。
unsafe fn warp_to_center() {
    let (w, h) = local_screen();
    let (cx, cy) = (CENTER_X.load(Ordering::Relaxed), CENTER_Y.load(Ordering::Relaxed));
    if w <= 1 || h <= 1 {
        return;
    }
    let mut inp: INPUT = zeroed();
    inp.r#type = INPUT_MOUSE;
    inp.Anonymous = INPUT_0 {
        mi: MOUSEINPUT {
            dx: (cx as i64 * 65535 / (w as i64 - 1)) as i32,
            dy: (cy as i64 * 65535 / (h as i64 - 1)) as i32,
            mouseData: 0,
            dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
            time: 0,
            dwExtraInfo: MARK_WARP,
        },
    };
    SendInput(1, &inp, std::mem::size_of::<INPUT>() as i32);
}

fn injected_mouse(info: &MSLLHOOKSTRUCT) -> bool {
    info.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) != 0
}

fn extra_button(w: u32) -> Option<(u8, bool)> {
    match w {
        WM_LBUTTONDOWN => Some((0, true)),
        WM_LBUTTONUP => Some((0, false)),
        WM_RBUTTONDOWN => Some((1, true)),
        WM_RBUTTONUP => Some((1, false)),
        WM_MBUTTONDOWN => Some((2, true)),
        WM_MBUTTONUP => Some((2, false)),
        _ => None,
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let info = &*(lparam as *const MSLLHOOKSTRUCT);

    // 自己搬光标的事件：放行，别当成本地输入。
    if injected_mouse(info) && info.dwExtraInfo == MARK_WARP {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    // 对端注入进来的事件：直接放行给系统，绝不再采集，否则会两端来回反弹。
    if injected_mouse(info) {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    if !is_outbound() {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }

    let w = wparam as u32;
    let captured = is_captured();

    if w == WM_MOUSEMOVE {
        if captured {
            let (cx, cy) = (CENTER_X.load(Ordering::Relaxed), CENTER_Y.load(Ordering::Relaxed));
            let dx = info.pt.x - cx;
            let dy = info.pt.y - cy;
            // 先把光标搬回中心，再算这一帧的位移：光标永远在中心附近，不会顶到边界。
            // 但不用每次移动都搬——8ms 内的多次移动累积成一次，位移仍然准确，
            // 钩子线程的压力却降到原来的八分之一。
            let now = crate::session::unix_ms();
            if now.saturating_sub(LAST_WARP_MS.load(Ordering::Relaxed)) >= 8 {
                LAST_WARP_MS.store(now, Ordering::Relaxed);
                warp_to_center();
            }
            LAST_X.store(cx, Ordering::Relaxed);
            LAST_Y.store(cy, Ordering::Relaxed);
            if dx != 0 || dy != 0 {
                advance_remote(dx, dy);
                emit(InputEvent { kind: KIND_MOVE.into(), dx: Some(dx), dy: Some(dy), ..Default::default() });
            }
            return 1;
        }
        // 未捕获：只在贴边时进入远程模式
        if at_edge(info.pt.x, info.pt.y) {
            begin_capture();
            return 1;
        }
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }

    if let Some((btn, down)) = extra_button(w) {
        if captured {
            emit(InputEvent { kind: KIND_BUTTON.into(), button: Some(btn), down: Some(down), ..Default::default() });
            return 1;
        }
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }

    if w == WM_MOUSEWHEEL && captured {
        let delta = ((info.mouseData >> 16) as i16) as i32 / 120;
        emit(InputEvent { kind: KIND_WHEEL.into(), dy: Some(delta), ..Default::default() });
        return 1;
    }

    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

fn modifier_flags() -> u32 {
    // 用暂存键状态判断修饰键：0x8000 表示按下
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    let mut f = 0u32;
    unsafe {
        if GetAsyncKeyState(0x10) as u16 & 0x8000 != 0 { f |= 1; } // Shift
        if GetAsyncKeyState(0x11) as u16 & 0x8000 != 0 { f |= 2; } // Ctrl
        if GetAsyncKeyState(0x12) as u16 & 0x8000 != 0 { f |= 4; } // Alt
        if GetAsyncKeyState(0x5B) as u16 & 0x8000 != 0 { f |= 8; } // Win
    }
    f
}

unsafe extern "system" fn key_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    KEY_CALLS.fetch_add(1, Ordering::Relaxed);
    let info = &*(lparam as *const KBDLLHOOKSTRUCT);
    // 注入进来的按键（对端控制本机时）放行给系统，不采集，避免回环。
    if info.flags & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED) != 0 {
        KEY_INJECTED.fetch_add(1, Ordering::Relaxed);
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    if !is_outbound() {
        KEY_NOT_OUTBOUND.fetch_add(1, Ordering::Relaxed);
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let w = wparam as u32;
    let down = w == WM_KEYDOWN || w == WM_SYSKEYDOWN;
    if !down && w != WM_KEYUP && w != WM_SYSKEYUP {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    if !is_captured() {
        KEY_NOT_CAPTURED.fetch_add(1, Ordering::Relaxed);
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let vk = info.vkCode as u16;
    // Win 键要转发：光标在对面时按 Win 应该弹出对面的开始菜单/搜索，
    // 而不是在本机弹一下。吞掉（返回 1）后本机就不会有反应。
    // Alt+Tab 仍然留给系统：那是本机窗口切换，转发过去只会互相干扰，
    // 而且吞掉它有把用户锁在对面机器上的风险。
    if vk == 0x09 && modifier_flags() & 4 != 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let mac = win_vk_to_mac(vk);
    emit(InputEvent { kind: KIND_KEY.into(), code: Some(mac), down: Some(down), flags: Some(modifier_flags()), ..Default::default() });
    // 钩子回调里不要写文件：低层钩子有 300ms 超时，超时会被系统静默摘掉。
    KEYS_FORWARDED.fetch_add(1, Ordering::Relaxed);
    1
}

/// 规范键码 = macOS 虚拟键码；这里把 Windows VK 映射过去。
fn win_vk_to_mac(vk: u16) -> u16 {
    match vk {
        0x41 => 0,   // A
        0x53 => 1,   // S
        0x44 => 2,   // D
        0x46 => 3,   // F
        0x48 => 4,   // H
        0x47 => 5,   // G
        0x5A => 6,   // Z
        0x58 => 7,   // X
        0x43 => 8,   // C
        0x56 => 9,   // V
        0x42 => 11,  // B
        0x51 => 12,  // Q
        0x57 => 13,  // W
        0x45 => 14,  // E
        0x52 => 15,  // R
        0x59 => 16,  // Y
        0x54 => 17,  // T
        0x31 => 18,  // 1
        0x32 => 19,  // 2
        0x33 => 20,  // 3
        0x34 => 21,  // 4
        0x36 => 22,  // 6
        0x35 => 23,  // 5
        0xBB => 24,  // =
        0x39 => 25,  // 9
        0x37 => 26,  // 7
        0xBD => 27,  // -
        0x38 => 28,  // 8
        0x30 => 29,  // 0
        0xDD => 30,  // ]
        0x4F => 31,  // O
        0x55 => 32,  // U
        0xDB => 33,  // [
        0x49 => 34,  // I
        0x50 => 35,  // P
        0x0D => 36,  // Return
        0x4C => 37,  // L
        0x4A => 38,  // J
        0xDE => 39,  // '
        0x4B => 40,  // K
        0xBA => 41,  // ;
        0xDC => 42,  // backslash
        0xBC => 43,  // ,
        0xBF => 44,  // /
        0x4E => 45,  // N
        0x4D => 46,  // M
        0xBE => 47,  // .
        0x09 => 48,  // Tab
        0x20 => 49,  // Space
        0xC0 => 50,  // `
        0x08 => 51,  // Backspace
        0x1B => 53,  // Escape
        0x5D => 54,  // Right Command (Win 键右侧)
        0x5B => 55,  // Command (Win 键)
        0x10 => 56,  // Shift
        0x14 => 57,  // CapsLock
        0x12 => 58,  // Option (Alt)
        0xA2 => 59,  // Left Control
        0xA0 => 60,  // Right Shift
        0xA3 => 61,  // Right Alt
        0xA1 => 62,  // Right Control
        0x25 => 123, // Left
        0x27 => 124, // Right
        0x28 => 125, // Down
        0x26 => 126, // Up
        0x24 => 115, // Home
        0x23 => 119, // End
        0x21 => 116, // PageUp
        0x22 => 121, // PageDown
        0x2E => 117, // Delete (forward)
        0x70 => 122, // F1
        0x71 => 120, // F2
        0x72 => 99,  // F3
        0x73 => 118, // F4
        0x74 => 96,  // F5
        0x75 => 97,  // F6
        0x76 => 98,  // F7
        0x77 => 100, // F8
        0x78 => 101, // F9
        0x79 => 109, // F10
        0x7A => 103, // F11
        0x7B => 111, // F12
        other => other,
    }
}

pub fn spawn_capture() {
    if HOOKS_READY.swap(true, Ordering::SeqCst) {
        return;
    }
    let (w, h) = local_screen();
    super::set_local_screen(w, h);
    crate::logln!("[input] display {w}x{h}");

    // 鼠标和键盘各用一个线程、各跑一个消息循环。
    // 放在同一个线程里的话，高采样率鼠标的每一次移动都会挤占键盘钩子的
    // 回调时机；低级钩子回调一旦超过系统超时（默认 300ms）就会被静默摘掉。
    std::thread::spawn(|| unsafe {
        let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), std::ptr::null_mut(), 0);
        crate::logln!("[input] mouse hook={hook:?}");
        if hook.is_null() {
            super::capture_failed();
            return;
        }
        super::capture_ready();
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });

    std::thread::spawn(|| unsafe {
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_proc), std::ptr::null_mut(), 0);
        crate::logln!("[input] key hook={hook:?}");
        if hook.is_null() {
            return;
        }
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });

    // 诊断计数：只在数值变化时写一行，避免在钩子里做文件 IO。
    std::thread::spawn(|| {
        let mut last = (u64::MAX, 0, 0, 0, 0);
        loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            let cur = (
                KEY_CALLS.load(Ordering::Relaxed),
                KEY_INJECTED.load(Ordering::Relaxed),
                KEY_NOT_OUTBOUND.load(Ordering::Relaxed),
                KEY_NOT_CAPTURED.load(Ordering::Relaxed),
                KEYS_FORWARDED.load(Ordering::Relaxed),
            );
            if cur != last {
                last = cur;
                let title = unsafe { foreground_title() };
                crate::logln!(
                    "[input] keys calls={} injected={} not-outbound={} not-captured={} forwarded={}",
                    cur.0, cur.1, cur.2, cur.3, cur.4
                );
                crate::logln!(
                    "[input] injected keys={} foreground={:?}",
                    INJECT_KEYS.load(Ordering::Relaxed),
                    title
                );
            }
        }
    });
}

pub fn grab_cursor() {
    unsafe {
        let (w, h) = local_screen();
        CENTER_X.store(w / 2, Ordering::Relaxed);
        CENTER_Y.store(h / 2, Ordering::Relaxed);
        LAST_X.store(w / 2, Ordering::Relaxed);
        LAST_Y.store(h / 2, Ordering::Relaxed);
        // 不 ClipCursor：那把光标钉在边缘，反而让位移恒为 0、看起来在抖。
        // 改成把光标藏起来并钉在屏幕中心，靠“搬回中心”持续拿到干净位移。
        warp_to_center();
        // ShowCursor 是引用计数，多藏一次就得多放一次；用标志保证成对。
        if !CURSOR_HIDDEN.swap(true, Ordering::SeqCst) {
            ShowCursor(0);
        }
        crate::logln!("[input] captured, cursor hidden at center ({},{})", w / 2, h / 2);
    }
}

pub fn release_cursor() {
    unsafe {
        if CURSOR_HIDDEN.swap(false, Ordering::SeqCst) {
            ShowCursor(1);
        }
        crate::logln!("[input] released capture");
    }
}

pub fn inject(ev: &InputEvent) {
    unsafe {
        let mut inp: INPUT = zeroed();
        match ev.kind.as_str() {
            KIND_MOVE => {
                // 用绝对坐标落点，避免相对位移在不同 DPI/分辨率下累积漂移。
                let (w, h) = local_screen();
                if w <= 1 || h <= 1 {
                    return;
                }
                let x = ev.x.unwrap_or(0).clamp(0, w - 1);
                let y = ev.y.unwrap_or(0).clamp(0, h - 1);
                inp.r#type = INPUT_MOUSE;
                inp.Anonymous = INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: (x as i64 * 65535 / (w as i64 - 1)) as i32,
                        dy: (y as i64 * 65535 / (h as i64 - 1)) as i32,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                        time: 0,
                        dwExtraInfo: MARK_INJECT,
                    },
                };
                SendInput(1, &inp, std::mem::size_of::<INPUT>() as i32);
            }
            KIND_BUTTON => {
                let (down, btn) = (ev.down.unwrap_or(false), ev.button.unwrap_or(0));
                let flag = match (btn, down) {
                    (0, true) => MOUSEEVENTF_LEFTDOWN,
                    (0, false) => MOUSEEVENTF_LEFTUP,
                    (1, true) => MOUSEEVENTF_RIGHTDOWN,
                    (1, false) => MOUSEEVENTF_RIGHTUP,
                    (_, true) => MOUSEEVENTF_MIDDLEDOWN,
                    (_, false) => MOUSEEVENTF_MIDDLEUP,
                };
                inp.r#type = INPUT_MOUSE;
                inp.Anonymous = INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: 0,
                        dwFlags: flag,
                        time: 0,
                        dwExtraInfo: MARK_INJECT,
                    },
                };
                SendInput(1, &inp, std::mem::size_of::<INPUT>() as i32);
            }
            KIND_WHEEL => {
                inp.r#type = INPUT_MOUSE;
                inp.Anonymous = INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (ev.dy.unwrap_or(0) * 120) as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: MARK_INJECT,
                    },
                };
                SendInput(1, &inp, std::mem::size_of::<INPUT>() as i32);
            }
            KIND_KEY => {
                let mac = ev.code.unwrap_or(0);
                let down = ev.down.unwrap_or(false);
                if down {
                    focus_window_under_cursor();
                }
                let vk = mac_to_win_vk(mac);
                if vk == 0 {
                    return;
                }
                inp.r#type = INPUT_KEYBOARD;
                inp.Anonymous = INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: if down { 0 } else { KEYEVENTF_KEYUP },
                        time: 0,
                        dwExtraInfo: MARK_INJECT,
                    },
                };
                SendInput(1, &inp, std::mem::size_of::<INPUT>() as i32);
                INJECT_KEYS.fetch_add(1, Ordering::Relaxed);
                let _ = KEYEVENTF_UNICODE;
                let _ = KEYEVENTF_EXTENDEDKEY;
            }
            _ => {}
        }
    }
}

fn mac_to_win_vk(mac: u16) -> u16 {
    match mac {
        0 => 0x41,
        1 => 0x53,
        2 => 0x44,
        3 => 0x46,
        4 => 0x48,
        5 => 0x47,
        6 => 0x5A,
        7 => 0x58,
        8 => 0x43,
        9 => 0x56,
        11 => 0x42,
        12 => 0x51,
        13 => 0x57,
        14 => 0x45,
        15 => 0x52,
        16 => 0x59,
        17 => 0x54,
        18 => 0x31,
        19 => 0x32,
        20 => 0x33,
        21 => 0x34,
        22 => 0x36,
        23 => 0x35,
        24 => 0xBB,
        25 => 0x39,
        26 => 0x37,
        27 => 0xBD,
        28 => 0x38,
        29 => 0x30,
        30 => 0xDD,
        31 => 0x4F,
        32 => 0x55,
        33 => 0xDB,
        34 => 0x49,
        35 => 0x50,
        36 => 0x0D,
        37 => 0x4C,
        38 => 0x4A,
        39 => 0xDE,
        40 => 0x4B,
        41 => 0xBA,
        42 => 0xDC,
        43 => 0xBC,
        44 => 0xBF,
        45 => 0x4E,
        46 => 0x4D,
        47 => 0xBE,
        48 => 0x09,
        49 => 0x20,
        50 => 0xC0,
        51 => 0x08,
        53 => 0x1B,
        55 => 0x5B,
        56 => 0x10,
        57 => 0x14,
        58 => 0x12,
        59 => 0xA2,
        60 => 0xA0,
        61 => 0xA3,
        62 => 0xA1,
        115 => 0x24,
        116 => 0x21,
        117 => 0x2E,
        119 => 0x23,
        121 => 0x22,
        122 => 0x70,
        120 => 0x71,
        99 => 0x72,
        118 => 0x73,
        96 => 0x74,
        97 => 0x75,
        98 => 0x76,
        100 => 0x77,
        101 => 0x78,
        109 => 0x79,
        103 => 0x7A,
        111 => 0x7B,
        123 => 0x25,
        124 => 0x27,
        125 => 0x28,
        126 => 0x26,
        _ => 0,
    }
}


