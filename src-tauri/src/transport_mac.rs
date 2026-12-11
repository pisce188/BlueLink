//! macOS RFCOMM 实现（IOBluetooth + objc2）。
//!
//! IOBluetooth 在 dyld 共享缓存里没有可静态链接的符号，因此全部走 Objective-C
//! 运行时消息发送（objc2 的 `msg_send!`）。方法名已用 `class_copyMethodList`
//! 在 macOS 上枚举核对过，见 docs/MAC_POC.md。
//!
//! 调用链：
//!   - 发现：`+[IOBluetoothDevice pairedDevices]`
//!   - 主动连接：`-[IOBluetoothDevice openRFCOMMChannelSync:withChannelID:delegate:]`
//!   - 被动接受：`+[IOBluetoothRFCOMMChannel registerForChannelOpenNotifications:
//!     selector:withChannelID:direction:]`，回调里拿到 channel
//!   - 收数据：delegate 的 `rfcommChannelData:data:length:`
//!   - 发数据：`-[IOBluetoothRFCOMMChannel writeSync:length:]`
//!
//! 重要：未在「系统设置 → 隐私与安全性 → 蓝牙」授权过的进程，第一次调用
//! IOBluetooth 会同步阻塞等待用户点授权（实测挂起 45 秒以上）。所以本模块的
//! 所有调用都应放在后台线程，前端要给出「请去系统设置授权蓝牙」的提示。

use crate::transport::{Link, RemoteDevice, Transport, RFCOMM_CHANNEL};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, NSObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use std::ffi::{c_void, CStr, CString};
use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

#[link(name = "IOBluetooth", kind = "framework")]
extern "C" {}

/// `kIOBluetoothUserNotificationChannelDirectionIncoming`
const DIRECTION_INCOMING: u32 = 1;

fn objc_class(name: &str) -> io::Result<&'static AnyClass> {
    let cname = CString::new(name).map_err(|_| bad("class name contains NUL"))?;
    AnyClass::get(&cname).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("Objective-C class {name} not found (IOBluetooth 不可用？)"),
        )
    })
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_string())
}

/// 把 Rust &str 转成 autoreleased NSString 指针（仅在 autoreleasepool 内使用）。
fn nsstring(s: &str) -> io::Result<*mut AnyObject> {
    let cls = objc_class("NSString")?;
    let c = CString::new(s).map_err(|_| bad("string contains NUL"))?;
    let ptr: *mut AnyObject = unsafe { msg_send![cls, stringWithUTF8String: c.as_ptr()] };
    if ptr.is_null() {
        Err(bad("NSString 创建失败"))
    } else {
        Ok(ptr)
    }
}

/// 读 NSString / C 字符串，失败返回空串。
unsafe fn nsstr_to_string(ptr: *mut AnyObject) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let c: *const std::os::raw::c_char = msg_send![ptr, UTF8String];
    if c.is_null() {
        return String::new();
    }
    CStr::from_ptr(c).to_string_lossy().into_owned()
}

fn make_remote(dev: *mut AnyObject) -> RemoteDevice {
    unsafe {
        let addr = nsstr_to_string(msg_send![dev, addressString]);
        let name = nsstr_to_string(msg_send![dev, name]);
        let name = if name.trim().is_empty() { addr.clone() } else { name };
        let paired: bool = msg_send![dev, isPaired];
        RemoteDevice { address: addr, name, paired }
    }
}

// ───────────────────────── 收数据用的 delegate ─────────────────────────

/// delegate 与读线程之间的消息：数据 or 通道关闭。
enum ChanMsg {
    /// 异步打开完成：通道指针（以 usize 传递，跨线程）。
    Opened(usize),
    /// 异步打开失败：IOReturn。
    OpenFailed(i32),
    Data(Vec<u8>),
    Closed,
}

#[derive(Debug)]
struct DelegateIvars {
    tx: Mutex<Option<Sender<ChanMsg>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "BlueLinkRFCOMMDelegate"]
    #[ivars = DelegateIvars]
    struct RFCOMMDelegate;

    impl RFCOMMDelegate {
        // 通道收到数据。data 只在回调期间有效，必须立刻拷贝。
        #[unsafe(method(rfcommChannelData:data:length:))]
        fn channel_data(&self, _channel: *mut AnyObject, data: *const c_void, length: usize) {
            if data.is_null() || length == 0 {
                return;
            }
            crate::logln!("[mac] delegate rfcommChannelData {length}B");
            let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, length) }.to_vec();
            if let Ok(guard) = self.ivars().tx.lock() {
                if let Some(tx) = guard.as_ref() {
                    let _ = tx.send(ChanMsg::Data(bytes));
                }
            }
        }

        // 异步打开通道的结果。channel 可能为 null，此时以 openRFCOMMChannelAsync
        // 写回的指针为准。
        #[unsafe(method(rfcommChannelOpenComplete:status:))]
        fn channel_open(&self, channel: *mut AnyObject, status: i32) {
            crate::logln!("[mac] delegate rfcommChannelOpenComplete status={status:#x}");
            let msg = if status == 0 {
                ChanMsg::Opened(channel as usize)
            } else {
                ChanMsg::OpenFailed(status)
            };
            if let Ok(guard) = self.ivars().tx.lock() {
                if let Some(tx) = guard.as_ref() {
                    let _ = tx.send(msg);
                }
            }
        }

        // 通道关闭（对端断开或本端关闭）。
        #[unsafe(method(rfcommChannelClosed:))]
        fn channel_closed(&self, _channel: *mut AnyObject) {
            crate::logln!("[mac] delegate rfcommChannelClosed");
            if let Ok(guard) = self.ivars().tx.lock() {
                if let Some(tx) = guard.as_ref() {
                    let _ = tx.send(ChanMsg::Closed);
                }
            }
        }
    }
);

impl RFCOMMDelegate {
    fn new(tx: Sender<ChanMsg>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars {
            tx: Mutex::new(Some(tx)),
        });
        unsafe { msg_send![super(this), init] }
    }
}

// ───────────────────────────── Link ─────────────────────────────

impl Drop for MacLink {
    fn drop(&mut self) {
        // 通道是裸指针，不显式关掉 IOBluetooth 会一直认为它开着，
        // 对端再连时表现为连不上。
        if !self.channel.is_null() {
            unsafe {
                let _: () = msg_send![self.channel, closeChannel];
            }
            self.channel = std::ptr::null_mut();
        }
    }
}

struct MacLink {
    channel: *mut AnyObject,
    /// 通道对象必须自己持有：框架只保证回调期间有效。
    _channel: Retained<AnyObject>,
    /// delegate 必须活到连接结束（IOBluetooth 只 assign 不 retain）。
    _delegate: Retained<RFCOMMDelegate>,
    rx: Receiver<ChanMsg>,
    peer: RemoteDevice,
    timeout: Option<Duration>,
    /// read() 的 buf 放不下的剩余字节
    pending: Vec<u8>,
}

// 通道指针只在 Arc<Mutex<..>> 串行保护下使用，且 IOBluetooth 的写调用本身是线程安全的。
unsafe impl Send for MacLink {}

impl MacLink {
    fn from_channel(channel: *mut AnyObject, peer: RemoteDevice) -> io::Result<Self> {
        let owned = unsafe { Retained::retain(channel) }
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "通道 retain 失败"))?;
        let ptr = Retained::as_ptr(&owned) as *mut AnyObject;
        let (tx, rx) = mpsc::channel();
        let delegate = RFCOMMDelegate::new(tx);
        let del_ptr: *mut AnyObject = Retained::as_ptr(&delegate) as *mut AnyObject;
        unsafe {
            let _: () = msg_send![ptr, setDelegate: del_ptr];
        }
        Ok(Self {
            channel: ptr,
            _channel: owned,
            _delegate: delegate,
            rx,
            peer,
            timeout: None,
            pending: Vec::new(),
        })
    }
}

impl Link for MacLink {
    fn peer(&self) -> &RemoteDevice {
        &self.peer
    }

    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        // 按 MTU 以内的段写：一次 writeSync 超过蓝牙 MTU 时，缓冲满会返回
        // 0xe00002e7，而且可能只写进去一部分。整帧重试会把已写部分再发一遍，
        // 对端字节流就此错位（表现为持续的 UnknownType/TooLarge）。
        const SEG: usize = 960;
        let mut off = 0usize;
        while off < data.len() {
            let end = (off + SEG).min(data.len());
            let seg = &data[off..end];
            let mut fails = 0u32;
            loop {
                let ret: i32 = unsafe {
                    msg_send![self.channel, writeSync: seg.as_ptr() as *const c_void, length: seg.len()]
                };
                if ret == 0 {
                    break;
                }
                fails += 1;
                if fails >= 200 {
                    crate::logln!("[mac] writeSync 段失败 {fails} 次 -> {ret:#x}");
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        format!("IOBluetooth writeSync 失败: IOReturn {ret:#x}"),
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            off = end;
        }
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // 先把上次没塞完的残余吐出去
        if !self.pending.is_empty() {
            let n = self.pending.len().min(buf.len());
            buf[..n].copy_from_slice(&self.pending[..n]);
            self.pending.drain(..n);
            return Ok(n);
        }
        let wait = self.timeout.unwrap_or(Duration::from_secs(5));
        match self.rx.recv_timeout(wait) {
            Ok(ChanMsg::Data(d)) => {
                let n = d.len().min(buf.len());
                buf[..n].copy_from_slice(&d[..n]);
                if n < d.len() {
                    self.pending.extend_from_slice(&d[n..]);
                }
                Ok(n)
            }
            Ok(ChanMsg::Closed) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "RFCOMM 通道已关闭",
            )),
            Ok(_) => Err(io::Error::new(io::ErrorKind::WouldBlock, "读超时")),
            Err(RecvTimeoutError::Timeout) => {
                Err(io::Error::new(io::ErrorKind::WouldBlock, "读超时"))
            }
            Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "RFCOMM delegate 已脱开",
            )),
        }
    }

    fn read_now(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.pending.is_empty() {
            let n = self.pending.len().min(buf.len());
            buf[..n].copy_from_slice(&self.pending[..n]);
            self.pending.drain(..n);
            return Ok(n);
        }
        match self.rx.try_recv() {
            Ok(ChanMsg::Data(d)) => {
                let n = d.len().min(buf.len());
                buf[..n].copy_from_slice(&d[..n]);
                if n < d.len() {
                    self.pending.extend_from_slice(&d[n..]);
                }
                Ok(n)
            }
            Ok(ChanMsg::Closed) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "RFCOMM 通道已关闭",
            )),
            Ok(_) => Err(io::Error::new(io::ErrorKind::WouldBlock, "暂无数据")),
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                Err(io::Error::new(io::ErrorKind::WouldBlock, "暂无数据"))
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "RFCOMM delegate 已脱开",
            )),
        }
    }

    fn set_read_timeout(&mut self, dur: Option<Duration>) -> io::Result<()> {
        self.timeout = dur;
        Ok(())
    }

    fn close(&mut self) {
        if !self.channel.is_null() {
            unsafe {
                let _: () = msg_send![self.channel, closeChannel];
            }
            self.channel = std::ptr::null_mut();
        }
    }
}

// ───────────────────────── 被动监听 ─────────────────────────

/// 全局只允许一个 accept 在等；channel 到手后通过它送出。
static INCOMING_TX: OnceLock<Mutex<Option<Sender<MacLink>>>> = OnceLock::new();

fn incoming_slot() -> &'static Mutex<Option<Sender<MacLink>>> {
    INCOMING_TX.get_or_init(|| Mutex::new(None))
}

/// 通道监听通知只需向系统注册一次：重复注册会让多个回调抢同一个 channel。
static LISTEN_REGISTERED: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
struct NoIvars;

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "BlueLinkIncomingListener"]
    #[ivars = NoIvars]
    struct IncomingListener;

    impl IncomingListener {
        // registerForChannelOpenNotifications:selector:... 命中时，框架以
        // (notification, channel) 调用本方法。
        #[unsafe(method(rfcommChannelOpened:channel:))]
        fn opened(&self, _notification: *mut AnyObject, channel: *mut AnyObject) {
            if channel.is_null() {
                return;
            }
            // 从 channel 反查对端设备
            let dev: *mut AnyObject = unsafe { msg_send![channel, device] };
            let peer = if dev.is_null() {
                RemoteDevice {
                    address: String::new(),
                    name: "未知设备".into(),
                    paired: true,
                }
            } else {
                make_remote(dev)
            };
            match MacLink::from_channel(channel, peer) {
                Ok(link) => {
                    crate::logln!(
                        "[mac] 入站通道已建立，来自 {} ({})",
                        link.peer.name,
                        link.peer.address
                    );
                    if let Ok(guard) = incoming_slot().lock() {
                        if let Some(tx) = guard.as_ref() {
                            let _ = tx.send(link);
                        }
                    }
                }
                Err(_) => { /* setDelegate 失败，放弃该通道 */ }
            }
        }
    }
);

impl IncomingListener {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(NoIvars);
        let obj: Option<Retained<Self>> = unsafe { msg_send![super(this), init] };
        obj.expect("IncomingListener init 返回 nil")
    }
}

// ───────────────────────── Transport ─────────────────────────

pub struct MacTransport;

impl MacTransport {
    pub fn new() -> Self {
        Self
    }
}

impl Transport for MacTransport {
    fn discover(&self) -> io::Result<Vec<RemoteDevice>> {
        let cls = objc_class("IOBluetoothDevice")?;
        let mut out = Vec::new();
        unsafe {
            let arr: *mut AnyObject = msg_send![cls, pairedDevices];
            if arr.is_null() {
                return Ok(out);
            }
            let count: usize = msg_send![arr, count];
            for i in 0..count {
                let dev: *mut AnyObject = msg_send![arr, objectAtIndex: i];
                if dev.is_null() {
                    continue;
                }
                let paired: bool = msg_send![dev, isPaired];
                if !paired {
                    continue;
                }
                out.push(make_remote(dev));
            }
        }
        Ok(out)
    }

    fn connect(&self, target: &RemoteDevice) -> io::Result<Box<dyn Link>> {
        let cls = objc_class("IOBluetoothDevice")?;
        let addr = nsstring(&target.address)?;
        unsafe {
            let dev: *mut AnyObject = msg_send![cls, deviceWithAddressString: addr];
            if dev.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("找不到蓝牙设备 {}", target.address),
                ));
            }
            let paired: bool = msg_send![dev, isPaired];
            if !paired {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{} 尚未配对，请先在系统设置里配对", target.name),
                ));
            }

            let (tx, rx) = mpsc::channel();
            let delegate = RFCOMMDelegate::new(tx);
            let del_ptr: *mut AnyObject = Retained::as_ptr(&delegate) as *mut AnyObject;

            // 用异步版：openRFCOMMChannelSync 在 macOS 上常直接返回
            // kIOReturnError(0xe00002bc)，而异步版能拿到真实状态码。
            let mut channel: *mut AnyObject = std::ptr::null_mut();
            let ret: i32 = msg_send![
                dev,
                openRFCOMMChannelAsync: &mut channel as *mut *mut AnyObject,
                withChannelID: RFCOMM_CHANNEL as i32,
                delegate: del_ptr
            ];
            if ret != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!(
                        "发起 RFCOMM 通道 {RFCOMM_CHANNEL} 连接失败（IOReturn {ret:#x}）。\
                         确认对端已开始监听，且两端完成配对。"
                    ),
                ));
            }

            // 等 delegate 的 openComplete。超时 30 秒。
            let mut opened = false;
            let mut open_status = 0i32;
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(ChanMsg::Opened(ptr)) => {
                    if ptr != 0 {
                        channel = ptr as *mut AnyObject;
                    }
                    opened = true;
                }
                Ok(ChanMsg::OpenFailed(st)) => open_status = st,
                Ok(_) => {}
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "打开 RFCOMM 通道超时（30 秒），对端可能未响应".to_string(),
                    ))
                }
            }
            if !opened || channel.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!(
                        "打开 RFCOMM 通道 {RFCOMM_CHANNEL} 失败（IOReturn {open_status:#x}）。\
                         确认对端已开始监听，且两端完成配对。"
                    ),
                ));
            }

            let owned = Retained::retain(channel)
                .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "通道 retain 失败"))?;
            let ptr = Retained::as_ptr(&owned) as *mut AnyObject;
            crate::logln!("[mac] 出站通道已建立 -> {} ({ret:#x})", target.name);
            Ok(Box::new(MacLink {
                channel: ptr,
                _channel: owned,
                _delegate: delegate,
                rx,
                peer: target.clone(),
                timeout: None,
                pending: Vec::new(),
            }))
        }
    }

    fn accept(&self) -> io::Result<Box<dyn Link>> {
        let ch_cls = objc_class("IOBluetoothRFCOMMChannel")?;
        let (tx, rx) = mpsc::channel::<MacLink>();
        {
            let mut slot = incoming_slot()
                .lock()
                .map_err(|_| io::Error::new(io::ErrorKind::Other, "incoming slot poisoned"))?;
            *slot = Some(tx);
        }

        // 只在第一次监听时注册：之后每次 accept 只换 slot 里的 Sender，
        // 回调仍然有效。重复注册会导致多个回调抢同一条通道。
        if !LISTEN_REGISTERED.swap(true, Ordering::SeqCst) {
            // 监听对象必须活到通知注销；进程不退就一直留。
            let listener = IncomingListener::new();
            // observer 必须是真实的回调目标：传 null 时框架照样接受连接，
            // 但 rfcommChannelOpened:channel: 永远不会被调用（表现为对端连上了、
            // 本端界面却一直停在等待页）。
            let observer: *mut AnyObject = Retained::as_ptr(&listener) as *mut AnyObject;
            std::mem::forget(listener);
            crate::logln!("[mac] 注册入站通道 {}", RFCOMM_CHANNEL);

            let sel = objc2::sel!(rfcommChannelOpened:channel:);
            let note: *mut AnyObject = unsafe {
                msg_send![
                    ch_cls,
                    registerForChannelOpenNotifications: observer,
                    selector: sel,
                    withChannelID: RFCOMM_CHANNEL as i32,
                    direction: DIRECTION_INCOMING
                ]
            };
            if note.is_null() {
                LISTEN_REGISTERED.store(false, Ordering::SeqCst);
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("注册 RFCOMM 通道 {RFCOMM_CHANNEL} 监听失败"),
                ));
            }
            // 通知对象常驻：退出时进程结束自然释放。
            if let Some(retained) = unsafe { Retained::retain(note) } {
                std::mem::forget(retained);
            }
        }

        // 阻塞等待对端连入。超时 120s，避免前端一直转圈。
        match rx.recv_timeout(Duration::from_secs(120)) {
            Ok(link) => {
                if let Ok(mut slot) = incoming_slot().lock() {
                    *slot = None;
                }
                Ok(Box::new(link))
            }
            Err(_) => {
                crate::logln!("[mac] 等待入站连接超时（120s）");
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "等待对端连接超时（120 秒）",
                ))
            }
        }
    }

    fn platform(&self) -> &'static str {
        "macos"
    }
}

/// 当前连着的、不是对端的蓝牙设备数量（键鼠、耳机等）。
pub fn connected_others(exclude: &str) -> usize {
    unsafe {
        let Ok(cls) = objc_class("IOBluetoothDevice") else {
            return 0;
        };
        let arr: *mut AnyObject = msg_send![cls, connectedDevices];
        if arr.is_null() {
            return 0;
        }
        let count: usize = msg_send![arr, count];
        let mut n = 0usize;
        for i in 0..count {
            let dev: *mut AnyObject = msg_send![arr, objectAtIndex: i];
            if dev.is_null() {
                continue;
            }
            let addr: *mut AnyObject = msg_send![dev, addressString];
            let addr = nsstr_to_string(addr);
            if !addr.is_empty() && !addr.eq_ignore_ascii_case(exclude) {
                n += 1;
            }
        }
        n
    }
}
