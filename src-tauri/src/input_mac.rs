//! macOS 输入采集（CGEventTap）与注入（CGEventPost）。
//!
//! 采集用 active tap，捕获期间返回 NULL 把事件吞掉；注入走 HID tap。
//! 需要「辅助功能」与「输入监控」两项系统权限，缺任一项 CGEventTapCreate 返回 NULL。

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject};


use super::{advance_remote, begin_capture, is_captured, is_outbound, set_local_screen, InputEvent, KIND_BUTTON, KIND_KEY, KIND_MOVE, KIND_WHEEL};

type CGEventRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

const HID_TAP: u32 = 0; // kCGHIDEventTap
const HEAD_INSERT: u32 = 0; // kCGHeadInsertEventTap
const OPTION_DEFAULT: u32 = 0; // 可吞事件

const EV_LEFT_DOWN: u32 = 1;
const EV_LEFT_UP: u32 = 2;
const EV_RIGHT_DOWN: u32 = 3;
const EV_RIGHT_UP: u32 = 4;
const EV_MOUSE_MOVED: u32 = 5;
const EV_LEFT_DRAGGED: u32 = 6;
const EV_RIGHT_DRAGGED: u32 = 7;
const EV_KEY_DOWN: u32 = 10;
const EV_KEY_UP: u32 = 11;
const EV_SCROLL: u32 = 22;
const EV_OTHER_DOWN: u32 = 25;
const EV_OTHER_UP: u32 = 26;
const EV_OTHER_DRAGGED: u32 = 27;

const FIELD_MOUSE_DELTA_X: u32 = 4;
const FIELD_MOUSE_DELTA_Y: u32 = 5;
const FIELD_KEYCODE: u32 = 9;
const FIELD_SCROLL_Y: u32 = 11;
/// kCGEventSourceUserData：我们给注入事件打的标记，采集层见到就放行。
const FIELD_USER_DATA: u32 = 42;
const MARK_INJECT: i64 = 0xB1_1E;

const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CTRL: u64 = 0x0004_0000;
const FLAG_ALT: u64 = 0x0008_0000;
const FLAG_META: u64 = 0x0010_0000;

type TapCallback = unsafe extern "C" fn(*mut c_void, u32, CGEventRef, *mut c_void) -> CGEventRef;

extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: TapCallback,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CFMachPortCreateRunLoopSource(alloc: *mut c_void, port: *mut c_void, order: isize) -> *mut c_void;
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRun();
    fn CFRelease(cf: *mut c_void);

    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGWarpMouseCursorPosition(newCursorPosition: CGPoint) -> i32;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGEventCreate(alloc: *mut c_void) -> CGEventRef;
    fn CGEventCreateMouseEvent(source: *mut c_void, type_: u32, point: CGPoint, button: u32) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(source: *mut c_void, key: u16, key_down: bool) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent(source: *mut c_void, units: u32, wheel_count: u32, ...) -> CGEventRef;
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventPost(tap: u32, event: CGEventRef);

    fn CGAssociateMouseAndMouseCursorPosition(connected: bool);
    fn CGMainDisplayID() -> u32;
    fn CGDisplayHideCursor(display: u32);
    fn CGDisplayShowCursor(display: u32);
    fn CGDisplayPixelsWide(display: u32) -> usize;
    fn CGDisplayPixelsHigh(display: u32) -> usize;

    static kCFRunLoopCommonModes: *const c_void;
}

static LAST_X: AtomicI32 = AtomicI32::new(0);
static LAST_Y: AtomicI32 = AtomicI32::new(0);
static TAP_READY: AtomicBool = AtomicBool::new(false);

fn at_edge(x: i32, y: i32) -> bool {
    let (w, h) = {
        let g = super::hub();
        let l = g.local_screen.lock().map(|v| *v).unwrap_or((0, 0));
        l
    };
    if w <= 0 || h <= 0 {
        return false;
    }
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

fn send(ev: InputEvent) {
    super::send_input(ev);
}

fn flags_from_event(event: CGEventRef) -> u32 {
    let f = unsafe { CGEventGetFlags(event) };
    let mut out = 0u32;
    if f & FLAG_SHIFT != 0 {
        out |= 1;
    }
    if f & FLAG_CTRL != 0 {
        out |= 2;
    }
    if f & FLAG_ALT != 0 {
        out |= 4;
    }
    if f & FLAG_META != 0 {
        out |= 8;
    }
    out
}

unsafe extern "C" fn tap_cb(_proxy: *mut c_void, kind: u32, event: CGEventRef, _user: *mut c_void) -> CGEventRef {
    // 我们自己注入的事件：放行给系统，绝不再采集，否则两端会来回反弹。
    if CGEventGetIntegerValueField(event, FIELD_USER_DATA) == MARK_INJECT {
        return event;
    }
    if !is_outbound() {
        return event;
    }
    let captured = is_captured();

    match kind {
        EV_MOUSE_MOVED | EV_LEFT_DRAGGED | EV_RIGHT_DRAGGED | EV_OTHER_DRAGGED => {
            if captured {
                let dx = CGEventGetIntegerValueField(event, FIELD_MOUSE_DELTA_X) as i32;
                let dy = CGEventGetIntegerValueField(event, FIELD_MOUSE_DELTA_Y) as i32;
                if dx != 0 || dy != 0 {
                    advance_remote(dx, dy);
                    send(InputEvent { kind: KIND_MOVE.into(), dx: Some(dx), dy: Some(dy), ..Default::default() });
                }
                return std::ptr::null_mut();
            }
            let p = CGEventGetLocation(event);
            if at_edge(p.x as i32, p.y as i32) {
                LAST_X.store(p.x as i32, Ordering::Relaxed);
                LAST_Y.store(p.y as i32, Ordering::Relaxed);
                begin_capture();
                return std::ptr::null_mut();
            }
        }
        EV_LEFT_DOWN | EV_LEFT_UP | EV_RIGHT_DOWN | EV_RIGHT_UP | EV_OTHER_DOWN | EV_OTHER_UP => {
            if captured {
                let (btn, down) = match kind {
                    EV_LEFT_DOWN => (0u8, true),
                    EV_LEFT_UP => (0u8, false),
                    EV_RIGHT_DOWN => (1u8, true),
                    EV_RIGHT_UP => (1u8, false),
                    EV_OTHER_DOWN => (2u8, true),
                    _ => (2u8, false),
                };
                send(InputEvent { kind: KIND_BUTTON.into(), button: Some(btn), down: Some(down), ..Default::default() });
                return std::ptr::null_mut();
            }
        }
        EV_SCROLL => {
            if captured {
                let dy = CGEventGetIntegerValueField(event, FIELD_SCROLL_Y) as i32;
                send(InputEvent { kind: KIND_WHEEL.into(), dy: Some(dy), ..Default::default() });
                return std::ptr::null_mut();
            }
        }
        EV_KEY_DOWN | EV_KEY_UP => {
            if captured {
                let code = CGEventGetIntegerValueField(event, FIELD_KEYCODE) as u16;
                let down = kind == EV_KEY_DOWN;
                send(InputEvent {
                    kind: KIND_KEY.into(),
                    code: Some(code),
                    down: Some(down),
                    flags: Some(flags_from_event(event)),
                    ..Default::default()
                });
                return std::ptr::null_mut();
            }
        }
        _ => {}
    }
    event
}

pub fn spawn_capture() {
    if TAP_READY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| unsafe {
        let d = CGMainDisplayID();
        let w = CGDisplayPixelsWide(d) as i32;
        let h = CGDisplayPixelsHigh(d) as i32;
        set_local_screen(w, h);
        crate::logln!("[input] display {w}x{h}");

        let types = [
            EV_LEFT_DOWN,
            EV_LEFT_UP,
            EV_RIGHT_DOWN,
            EV_RIGHT_UP,
            EV_MOUSE_MOVED,
            EV_LEFT_DRAGGED,
            EV_RIGHT_DRAGGED,
            EV_KEY_DOWN,
            EV_KEY_UP,
            EV_SCROLL,
            EV_OTHER_DOWN,
            EV_OTHER_UP,
            EV_OTHER_DRAGGED,
        ];
        let mut mask: u64 = 0;
        for t in types {
            mask |= 1u64 << t;
        }

        let tap = CGEventTapCreate(HID_TAP, HEAD_INSERT, OPTION_DEFAULT, mask, tap_cb, std::ptr::null_mut());
        if tap.is_null() {
            TAP_READY.store(false, Ordering::SeqCst);
            super::capture_failed();
            crate::logln!("[input] CGEventTapCreate 失败：需要在「系统设置 → 隐私与安全性 → 辅助功能/输入监控」里勾选 BlueLink");
            return;
        }
        let source = CFMachPortCreateRunLoopSource(std::ptr::null_mut(), tap, 0);
        CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
        CGEventTapEnable(tap, true);
        super::capture_ready();
        crate::logln!("[input] tap 已安装");
        CFRunLoopRun();
    });
}

pub fn grab_cursor() {
    unsafe {
        // 先把光标搬到屏幕中央：关联关掉之后光标不再跟随硬件，
        // 它会停在被关掉那一刻的位置。如果那一刻恰好在屏幕边缘，
        // 用户回来时就"被卡在边界上"，往那个方向再也推不动。
        let (w, h) = super::local_screen_size()
            .map(|s| (s[0] as f64, s[1] as f64))
            .unwrap_or((1920.0, 1080.0));
        CGWarpMouseCursorPosition(CGPoint { x: w / 2.0, y: h / 2.0 });
        CGAssociateMouseAndMouseCursorPosition(false);
        CGDisplayHideCursor(CGMainDisplayID());
        crate::logln!("[input] captured, cursor parked at center ({w}x{h})");
    }
}

pub fn release_cursor() {
    unsafe {
        // 交还时把光标送回屏幕中央：不然它还停在边缘，下一次轻微移动
        // 就会再次触发边缘检测，形成“穿过去—弹回来”的抖动。
        let (w, h) = super::local_screen_size()
            .map(|s| (s[0] as f64, s[1] as f64))
            .unwrap_or((1920.0, 1080.0));
        // 必须先把光标与鼠标重新关联，warp 才会真正生效；
        // 关联关闭状态下 warp 会被后续的硬件位移覆盖。
        CGAssociateMouseAndMouseCursorPosition(true);
        let center = CGPoint { x: w / 2.0, y: h / 2.0 };
        CGWarpMouseCursorPosition(center);
        // warp 只改了显示位置，还得补一个 moved 事件让系统游标状态跟上，
        // 否则下一次真实移动可能从旧位置算起，把光标又推回边缘。
        let ev = CGEventCreateMouseEvent(std::ptr::null_mut(), 5, center, 0);
        if !ev.is_null() {
            mark(ev);
            CGEventPost(0, ev);
        }
        CGDisplayShowCursor(CGMainDisplayID());
        crate::logln!("[input] released capture, cursor back to center");
    }
}

fn mac_flags(f: u32) -> u64 {
    let mut out = 0u64;
    if f & 1 != 0 {
        out |= FLAG_SHIFT;
    }
    if f & 2 != 0 {
        out |= FLAG_CTRL;
    }
    if f & 4 != 0 {
        out |= FLAG_ALT;
    }
    if f & 8 != 0 {
        out |= FLAG_META;
    }
    out
}

unsafe fn screen_point() -> CGPoint {
    let ev = CGEventCreate(std::ptr::null_mut());
    if ev.is_null() {
        return CGPoint::default();
    }
    let p = CGEventGetLocation(ev);
    CFRelease(ev);
    p
}

/// 给注入事件打标记，让本机 tap 放行它。
unsafe fn mark(e: CGEventRef) {
    if !e.is_null() {
        CGEventSetIntegerValueField(e, FIELD_USER_DATA, MARK_INJECT);
    }
}

pub fn inject(ev: &InputEvent) {
    unsafe {
        match ev.kind.as_str() {
            KIND_MOVE => {
                let p = CGPoint { x: ev.x.unwrap_or(0) as f64, y: ev.y.unwrap_or(0) as f64 };
                // 只 post，不用 CGWarpMouseCursorPosition：warp 会产生一个不带标记的
                // moved 事件，被本机 tap 当成用户输入再发回去，形成回环。
                let e = CGEventCreateMouseEvent(std::ptr::null_mut(), EV_MOUSE_MOVED, p, 0);
                if !e.is_null() {
                    mark(e);
                    CGEventPost(HID_TAP, e);
                    CFRelease(e);
                }
            }
            KIND_BUTTON => {
                let (btn, down) = (ev.button.unwrap_or(0), ev.down.unwrap_or(false));
                let kind = match (btn, down) {
                    (0, true) => EV_LEFT_DOWN,
                    (0, false) => EV_LEFT_UP,
                    (1, true) => EV_RIGHT_DOWN,
                    (1, false) => EV_RIGHT_UP,
                    (_, true) => EV_OTHER_DOWN,
                    (_, false) => EV_OTHER_UP,
                };
                let e = CGEventCreateMouseEvent(std::ptr::null_mut(), kind, screen_point(), btn as u32);
                if !e.is_null() {
                    mark(e);
                    CGEventPost(HID_TAP, e);
                    CFRelease(e);
                }
            }
            KIND_WHEEL => {
                let dy = ev.dy.unwrap_or(0) as i32;
                let e = CGEventCreateScrollWheelEvent(std::ptr::null_mut(), 1, 1, dy);
                if !e.is_null() {
                    mark(e);
                    CGEventPost(HID_TAP, e);
                    CFRelease(e);
                }
            }
            KIND_KEY => {
                let code = ev.code.unwrap_or(0);
                let down = ev.down.unwrap_or(false);
                let e = CGEventCreateKeyboardEvent(std::ptr::null_mut(), code, down);
                if !e.is_null() {
                    let f = mac_flags(ev.flags.unwrap_or(0));
                    if f != 0 {
                        CGEventSetFlags(e, f);
                    }
                    mark(e);
                    CGEventPost(HID_TAP, e);
                    CFRelease(e);
                    KEY_INJECTED.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut slot) = LAST_FRONTMOST.lock() {
                        *slot = frontmost_app();
                    }
                }
            }
            _ => {}
        }
    }
}

/// 统计注入过的按键数，方便在日志里确认键盘链路是否真的通了。
static KEY_INJECTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 最近一次注入键盘时，系统最前面的应用名。
static LAST_FRONTMOST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn ns_string(s: *mut AnyObject) -> String {
    unsafe {
        if s.is_null() {
            return String::new();
        }
        let c: *const std::ffi::c_char = msg_send![s, UTF8String];
        if c.is_null() {
            return String::new();
        }
        std::ffi::CStr::from_ptr(c).to_string_lossy().into_owned()
    }
}

/// 当前最前面的应用名（注入的键盘只会进它）。
unsafe fn frontmost_app() -> String {
    let Some(ws_cls) = AnyClass::get(c"NSWorkspace") else {
        return String::new();
    };
    let ws: *mut AnyObject = msg_send![ws_cls, sharedWorkspace];
    if ws.is_null() {
        return String::new();
    }
    let app: *mut AnyObject = msg_send![ws, frontmostApplication];
    if app.is_null() {
        return String::new();
    }
    let name: *mut AnyObject = msg_send![app, localizedName];
    ns_string(name)
}

/// 每 5 秒把注入计数打印一次（只在变化时），用来判断键盘到底有没有送出去。
pub fn spawn_inject_watch() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        let mut last = u64::MAX;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            let n = KEY_INJECTED.load(std::sync::atomic::Ordering::Relaxed);
            if n != last {
                last = n;
                let f = LAST_FRONTMOST
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                crate::logln!("[input] injected keys={n} frontmost={f:?}");
            }
        }
    });
}

#[allow(dead_code)]
pub fn key_injected() -> u64 {
    KEY_INJECTED.load(Ordering::Relaxed)
}
