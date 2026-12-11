//! Windows RFCOMM 实现（Winsock AF_BTH）。
//!
//! 关键 API（windows-sys 的 Win32_Networking_WinSock）：
//!   socket(AF_BTH, SOCK_STREAM, BTHPROTO_RFCOMM)
//!   主动连接：connect(SOCKADDR_BTH{ btAddr, port = RFCOMM_CHANNEL })
//!   被动接受：bind(port = RFCOMM_CHANNEL) + listen + accept
//!   收发：send / recv（RFCOMM 是面向连接的字节流）
//!   发现：BluetoothFindFirstDevice 枚举系统已知设备（含是否已配对）
//!
//! 两端都用固定 channel（RFCOMM_CHANNEL = 12），不依赖 SDP 服务发现：
//! Windows 侧 bind 到该 channel 后直接 listen；macOS 侧
//! openRFCOMMChannelSync:withChannelID:12 直连即可。
//!
//! 注意：Windows 上第一次用蓝牙会走系统配对/授权；未配对设备 connect 会失败，
//! 错误信息里会带上 WSA 错误码，便于排查。

use crate::transport::{Link, RemoteDevice, Transport, RFCOMM_CHANNEL};
use std::io;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use windows_sys::Win32::Devices::Bluetooth::{
    BluetoothFindDeviceClose, BluetoothFindFirstDevice, BluetoothFindNextDevice, AF_BTH,
    BLUETOOTH_DEVICE_INFO, BLUETOOTH_DEVICE_SEARCH_PARAMS, BTHPROTO_RFCOMM, SOCKADDR_BTH,
};
use windows_sys::Win32::Networking::WinSock::*;

/// Windows 的 timeval（long 为 32 位）；windows-sys 0.59 未导出，自己按 C 布局声明。
// windows-sys 0.59 已导出 TIMEVAL，直接复用。

// ───────────────────────── WSA 初始化 ─────────────────────────

static WSA: OnceLock<Result<(), String>> = OnceLock::new();

/// 正在监听的那个套接字（-1 表示没有）。断开/重连时靠它把阻塞中的 accept 打断，
/// 否则通道 12 会一直被占着，表现为「地址已被占用」。
static LISTEN_SOCK: AtomicI64 = AtomicI64::new(-1);

/// 关掉可能还挂在通道上的监听套接字。
fn close_listener() {
    let s = LISTEN_SOCK.swap(-1, Ordering::SeqCst);
    if s >= 0 {
        unsafe {
            closesocket(s as usize);
        }
    }
}

fn ensure_wsa() -> io::Result<()> {
    let res = WSA.get_or_init(|| unsafe {
        let mut data: WSADATA = std::mem::zeroed();
        // 0x0202 = Winsock 2.2
        let rc = WSAStartup(0x0202, &mut data);
        if rc != 0 {
            Err(format!("WSAStartup 失败: {rc}"))
        } else {
            Ok(())
        }
    });
    match res {
        Ok(()) => Ok(()),
        Err(e) => Err(io::Error::new(io::ErrorKind::Other, e.clone())),
    }
}

fn wsa_err(op: &str) -> io::Error {
    let code = unsafe { WSAGetLastError() };
    io::Error::new(
        io::ErrorKind::Other,
        format!("{op} 失败: WSA 错误 {code}（{}）", wsa_reason(code)),
    )
}

fn wsa_reason(code: i32) -> &'static str {
    match code {
        10013 => "权限被拒绝：检查 Windows 蓝牙设置与配对状态",
        10048 => "地址已被占用：RFCOMM 通道可能被其它程序监听",
        10049 => "地址不可用：本机蓝牙适配器未就绪",
        10050 => "网络子系统失败：蓝牙无线电可能已关闭",
        10051 => "网络不可达",
        10060 => "连接超时：对端未监听或不在范围内",
        10061 => "连接被拒绝：对端未开始监听",
        10065 => "主机不可达",
        _ => "见 MSDN WSA 错误码表",
    }
}

// ───────────────────────── 地址转换 ─────────────────────────

/// 把 "AA:BB:CC:DD:EE:FF" 解析成 SOCKADDR_BTH 并写入 RFCOMM 通道号。
fn bth_sockaddr(address: &str, channel: u8) -> io::Result<SOCKADDR_BTH> {
    let mut wide: Vec<u16> = address.encode_utf16().collect();
    wide.push(0);
    let mut sa: SOCKADDR_BTH = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<SOCKADDR_BTH>() as i32;
    let rc = unsafe {
        WSAStringToAddressW(
            wide.as_mut_ptr(),
            AF_BTH as i32,
            std::ptr::null(),
            &mut sa as *mut SOCKADDR_BTH as *mut SOCKADDR,
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("蓝牙地址格式不正确: {address}（应形如 AA:BB:CC:DD:EE:FF）"),
        ));
    }
    sa.port = channel as u32;
    Ok(sa)
}

fn bth_addr_string(addr: u64) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        (addr >> 40) & 0xff,
        (addr >> 32) & 0xff,
        (addr >> 24) & 0xff,
        (addr >> 16) & 0xff,
        (addr >> 8) & 0xff,
        addr & 0xff
    )
}

// ───────────────────────── Link ─────────────────────────

struct WinLink {
    sock: SOCKET,
    peer: RemoteDevice,
    timeout: Option<Duration>,
}

unsafe impl Send for WinLink {}

/// socket 是裸句柄，漏了 close 会一直占着 RFCOMM 通道——对端断开后本机
/// 就再也 bind 不到通道 12（表现为「地址已被占用」），所以兜一层 Drop。
impl Drop for WinLink {
    fn drop(&mut self) {
        if self.sock != INVALID_SOCKET {
            unsafe {
                let _ = closesocket(self.sock);
            }
            self.sock = INVALID_SOCKET;
        }
    }
}

impl WinLink {
    fn new(sock: SOCKET, peer: RemoteDevice) -> Self {
        Self {
            sock,
            peer,
            timeout: None,
        }
    }

    fn set_recv_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        // timeval 在 Windows 上是 long（32 位）
        let tv = match dur {
            Some(d) => TIMEVAL {
                tv_sec: d.as_secs() as i32,
                tv_usec: (d.subsec_micros()) as i32,
            },
            None => TIMEVAL {
                tv_sec: 0,
                tv_usec: 0, // 0 表示无限等待
            },
        };
        let rc = unsafe {
            setsockopt(
                self.sock,
                SOL_SOCKET as i32,
                SO_RCVTIMEO as i32,
                &tv as *const TIMEVAL as *const u8,
                std::mem::size_of::<TIMEVAL>() as i32,
            )
        };
        if rc != 0 {
            return Err(wsa_err("setsockopt(SO_RCVTIMEO)"));
        }
        Ok(())
    }
}

impl Link for WinLink {
    fn peer(&self) -> &RemoteDevice {
        &self.peer
    }

    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        let mut off = 0usize;
        while off < data.len() {
            let n = unsafe {
                send(
                    self.sock,
                    data[off..].as_ptr(),
                    (data.len() - off) as i32,
                    0,
                )
            };
            if n == SOCKET_ERROR {
                return Err(wsa_err("send"));
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "对端已关闭连接"));
            }
            off += n as usize;
        }
        crate::logln!("[win] send {}B ok", data.len());
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe { recv(self.sock, buf.as_mut_ptr(), buf.len() as i32, 0) };
        if n == SOCKET_ERROR {
            let code = unsafe { WSAGetLastError() };
            if code == WSAETIMEDOUT {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "读超时"));
            }
            if code == WSAECONNRESET || code == WSAECONNABORTED {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "连接被重置"));
            }
            crate::logln!("[win] recv error code={code}");
            return Err(wsa_err("recv"));
        }
        if n > 0 {
            crate::logln!("[win] recv {n}B");
        }
        Ok(n as usize)
    }

    fn read_now(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // 用 select 做零超时探测：有数据才 recv，避免持有调用方的锁阻塞。
        let mut set: FD_SET = unsafe { std::mem::zeroed() };
        set.fd_count = 1;
        set.fd_array[0] = self.sock;
        let tv = TIMEVAL { tv_sec: 0, tv_usec: 0 };
        let rc = unsafe {
            select(
                0,
                &mut set,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &tv,
            )
        };
        if rc == SOCKET_ERROR {
            return Err(wsa_err("select"));
        }
        if rc == 0 {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "暂无数据"));
        }
        self.read(buf)
    }

    fn set_read_timeout(&mut self, dur: Option<Duration>) -> io::Result<()> {
        self.timeout = dur;
        self.set_recv_timeout(dur)
    }

    fn close(&mut self) {
        if self.sock != INVALID_SOCKET {
            unsafe { closesocket(self.sock) };
            self.sock = INVALID_SOCKET;
        }
    }
}

// ───────────────────────── 设备发现 ─────────────────────────

/// 用 BluetoothFindFirstDevice 枚举本机已知设备。
///
/// 相比 WSALookupServiceBeginW(NS_BTH) 的两点好处：
///   1. 能直接拿到 `fAuthenticated`（是否已配对），前端据此决定按钮是否可点；
///   2. 不需要不透明的查询缓冲区，也不会把未配对设备混进来。
/// `fIssueInquiry = 0`：只列系统已知/记住的设备，不做主动搜索，调用即返回。
/// 当前连着的、不是对端的蓝牙设备数量（键鼠、耳机等）。
/// 它们和我们的 RFCOMM 共享同一个控制器与 2.4GHz 时隙，连着就会抢带宽。
pub fn connected_others(exclude: &str) -> usize {
    unsafe {
        let mut params: BLUETOOTH_DEVICE_SEARCH_PARAMS = std::mem::zeroed();
        params.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32;
        params.fReturnAuthenticated = 1;
        params.fReturnRemembered = 1;
        params.fReturnConnected = 1;
        params.fReturnUnknown = 0;
        params.fIssueInquiry = 0;
        params.cTimeoutMultiplier = 0;
        params.hRadio = std::ptr::null_mut();

        let mut info: BLUETOOTH_DEVICE_INFO = std::mem::zeroed();
        info.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32;

        let find = BluetoothFindFirstDevice(&params, &mut info);
        if find.is_null() {
            return 0;
        }
        let mut n = 0usize;
        loop {
            if info.fConnected != 0 {
                let address = bth_addr_string(info.Address.Anonymous.ullLong);
                if !address.is_empty() && !address.eq_ignore_ascii_case(exclude) {
                    n += 1;
                }
            }
            let mut next: BLUETOOTH_DEVICE_INFO = std::mem::zeroed();
            next.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32;
            if BluetoothFindNextDevice(find, &mut next) == 0 {
                break;
            }
            info = next;
        }
        BluetoothFindDeviceClose(find);
        n
    }
}

fn lookup_devices() -> io::Result<Vec<RemoteDevice>> {
    unsafe {
        let mut params: BLUETOOTH_DEVICE_SEARCH_PARAMS = std::mem::zeroed();
        params.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32;
        params.fReturnAuthenticated = 1;
        params.fReturnRemembered = 1;
        params.fReturnConnected = 1;
        params.fReturnUnknown = 0;
        params.fIssueInquiry = 0;
        params.cTimeoutMultiplier = 0;
        params.hRadio = std::ptr::null_mut();

        let mut info: BLUETOOTH_DEVICE_INFO = std::mem::zeroed();
        info.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32;

        let mut out: Vec<RemoteDevice> = Vec::new();
        let find = BluetoothFindFirstDevice(&params, &mut info);
        if find.is_null() {
            // 没有任何已知设备，或蓝牙无线电关闭：交给前端提示，不当作错误
            return Ok(Vec::new());
        }

        loop {
            let address = bth_addr_string(info.Address.Anonymous.ullLong);
            let name = wide_buf_to_string(&info.szName);
            if !address.is_empty() {
                let name = if name.trim().is_empty() { address.clone() } else { name };
                if !out.iter().any(|d: &RemoteDevice| d.address == address) {
                    out.push(RemoteDevice {
                        address,
                        name,
                        paired: info.fAuthenticated != 0,
                    });
                }
            }

            let mut next: BLUETOOTH_DEVICE_INFO = std::mem::zeroed();
            next.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32;
            if BluetoothFindNextDevice(find, &mut next) == 0 {
                break;
            }
            info = next;
        }
        BluetoothFindDeviceClose(find);
        Ok(out)
    }
}

/// BLUETOOTH_DEVICE_INFO::szName 是定长 UTF-16 缓冲，取到 NUL 为止。
fn wide_buf_to_string(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

// ───────────────────────── Transport ─────────────────────────

pub struct WinTransport;

impl WinTransport {
    pub fn new() -> Self {
        Self
    }
}

impl Transport for WinTransport {
    fn discover(&self) -> io::Result<Vec<RemoteDevice>> {
        ensure_wsa()?;
        lookup_devices()
    }

    fn connect(&self, target: &RemoteDevice) -> io::Result<Box<dyn Link>> {
        ensure_wsa()?;
        let sa = bth_sockaddr(&target.address, RFCOMM_CHANNEL)?;
        unsafe {
            let sock = socket(AF_BTH as i32, SOCK_STREAM as i32, BTHPROTO_RFCOMM as i32);
            if sock == INVALID_SOCKET {
                return Err(wsa_err("socket(AF_BTH)"));
            }
            let rc = connect(
                sock,
                &sa as *const SOCKADDR_BTH as *const SOCKADDR,
                std::mem::size_of::<SOCKADDR_BTH>() as i32,
            );
            if rc != 0 {
                let err = wsa_err("connect");
                closesocket(sock);
                return Err(io::Error::new(
                    err.kind(),
                    format!(
                        "连接 {} 失败（{}）。确认对端已点击「等待对方连接」且已配对。",
                        target.name, err
                    ),
                ));
            }
            Ok(Box::new(WinLink::new(sock, target.clone())))
        }
    }

    fn accept(&self) -> io::Result<Box<dyn Link>> {
        ensure_wsa()?;
        // 上一次监听可能还没退出（比如用户连续点了两次「等待对方连接」）
        close_listener();
        unsafe {
            let sock = socket(AF_BTH as i32, SOCK_STREAM as i32, BTHPROTO_RFCOMM as i32);
            if sock == INVALID_SOCKET {
                return Err(wsa_err("socket(AF_BTH)"));
            }

            // 绑定到固定 RFCOMM 通道；btAddr = 0 表示任意本地适配器
            let mut sa: SOCKADDR_BTH = std::mem::zeroed();
            sa.addressFamily = AF_BTH as u16;
            sa.btAddr = 0;
            sa.port = RFCOMM_CHANNEL as u32;

            let mut rc = bind(
                sock,
                &sa as *const SOCKADDR_BTH as *const SOCKADDR,
                std::mem::size_of::<SOCKADDR_BTH>() as i32,
            );
            // 刚断开时 Windows 蓝牙栈释放通道有几十毫秒到一两秒的延迟，
            // 立刻 bind 会撞 10048。退避重试，不要一上来就判死刑。
            let mut attempt = 0;
            while rc != 0 && attempt < 6 {
                let code = WSAGetLastError();
                if code != WSAEADDRINUSE {
                    break;
                }
                attempt += 1;
                crate::logln!("[win] bind 10048, retry {attempt}/6");
                std::thread::sleep(std::time::Duration::from_millis(250 * attempt as u64));
                rc = bind(
                    sock,
                    &sa as *const SOCKADDR_BTH as *const SOCKADDR,
                    std::mem::size_of::<SOCKADDR_BTH>() as i32,
                );
            }
            if rc != 0 {
                let err = wsa_err("bind(RFCOMM)");
                closesocket(sock);
                return Err(io::Error::new(
                    err.kind(),
                    format!(
                        "监听 RFCOMM 通道 {RFCOMM_CHANNEL} 失败：{err}。                         如果对端还显示着连接，请先在对端点「断开连接」；                         本机通道可能仍被上一次的连接占着，等几秒再试。"
                    ),
                ));
            }
            if listen(sock, 1) != 0 {
                let err = wsa_err("listen");
                closesocket(sock);
                return Err(err);
            }
            // 记下来，断开连接时好把它关掉
            LISTEN_SOCK.store(sock as i64, Ordering::SeqCst);

            let mut client: SOCKADDR_STORAGE = std::mem::zeroed();
            let mut client_len = std::mem::size_of::<SOCKADDR_STORAGE>() as i32;
            let conn = accept(
                sock,
                &mut client as *mut SOCKADDR_STORAGE as *mut SOCKADDR,
                &mut client_len,
            );
            // 监听套接字用完即关，只留连接
            let _ = LISTEN_SOCK.compare_exchange(sock as i64, -1, Ordering::SeqCst, Ordering::SeqCst);
            closesocket(sock);
            if conn == INVALID_SOCKET {
                return Err(wsa_err("accept"));
            }

            // 从连接对端地址反查蓝牙地址
            let mut peer_sa: SOCKADDR_BTH = std::mem::zeroed();
            let mut peer_len = std::mem::size_of::<SOCKADDR_BTH>() as i32;
            let address = if getpeername(
                conn,
                &mut peer_sa as *mut SOCKADDR_BTH as *mut SOCKADDR,
                &mut peer_len,
            ) == 0
            {
                bth_addr_string(peer_sa.btAddr)
            } else {
                String::new()
            };
            let peer = RemoteDevice {
                name: if address.is_empty() { "对端设备".into() } else { address.clone() },
                address,
                paired: true,
            };
            Ok(Box::new(WinLink::new(conn, peer)))
        }
    }

    fn cancel_accept(&self) {
        close_listener();
        crate::logln!("[win] cancel_accept: listener closed");
    }

    fn platform(&self) -> &'static str {
        "windows"
    }
}
