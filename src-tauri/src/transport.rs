//! 蓝牙传输抽象层。
//!
//! 上层（聊天/文件/输入同步）只依赖 `Transport` trait，平台差异全部封在实现里：
//! - macOS：IOBluetooth（IOBluetoothRFCOMMChannel），PoC 阶段实现于 `mac.rs`
//! - Windows：Winsock AF_BTH（SOCK_STREAM + BTHPROTO_RFCOMM），实现于 `win.rs`
//!
//! 两端使用同一个 SPP 风格服务 UUID，对等连接（双向对称），2 人场景下各自既可主动连接也可被动监听。

use std::io;

/// 服务 UUID（SPP 标准 UUID 的 RFCOMM 通道发现依赖它；实际通道号可回落到固定通道 `RFCOMM_CHANNEL`）
pub const SERVICE_UUID: &str = "00001101-0000-1000-8000-00805F9B34FB";
/// 固定 RFCOMM 通道号（SDP 查询失败时的回退；两端需一致）
pub const RFCOMM_CHANNEL: u8 = 12;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteDevice {
    /// 蓝牙地址，形如 "AA:BB:CC:DD:EE:FF"
    pub address: String,
    pub name: String,
    /// 是否已与系统完成配对；未配对时 UI 禁用「连接」（RFCOMM 会直接失败）
    pub paired: bool,
}

/// 一条已建立的 RFCOMM 连接（字节流，帧边界由 protocol::FrameDecoder 负责）
pub trait Link: Send {
    fn peer(&self) -> &RemoteDevice;
    fn write_all(&mut self, data: &[u8]) -> io::Result<()>;
    /// 阻塞读取，返回读到的字节数；0 表示对端已断开
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    /// 非阻塞读：没有数据时立刻返回 `WouldBlock`。
    ///
    /// 读线程用它轮询，才能把「持有 link 锁」的时间压到微秒级；否则发送端
    /// 要等读线程整个超时周期（几百毫秒）才能拿到锁。
    fn read_now(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    /// 设置读超时；超时后 read 返回 ErrorKind::TimedOut，便于上层轮询发送队列
    fn set_read_timeout(&mut self, dur: Option<std::time::Duration>) -> io::Result<()>;
    fn close(&mut self);
}

pub trait Transport: Send + Sync {
    /// 扫描附近已配对/可见的设备（经典蓝牙 inquiry；已配对设备优先）
    fn discover(&self) -> io::Result<Vec<RemoteDevice>>;
    /// 主动连接对端（对端需处于监听状态）
    fn connect(&self, target: &RemoteDevice) -> io::Result<Box<dyn Link>>;
    /// 在 RFCOMM_CHANNEL 上监听，阻塞直到收到一条连接
    fn accept(&self) -> io::Result<Box<dyn Link>>;
    /// 取消正在进行的 `accept`（关闭监听套接字 / 注销通知）。
    ///
    /// 断开连接后必须调用：Windows 的监听套接字在 `accept` 阻塞期间一直占着
    /// 通道 12，不关掉的话下次「等待对方连接」会直接报「地址已被占用」。
    fn cancel_accept(&self) {}
    /// 平台标识，写入 Hello
    fn platform(&self) -> &'static str;
}

/// 按当前编译目标返回对应实现。
pub fn platform_transport() -> Box<dyn Transport> {
    #[cfg(target_os = "macos")]
    {
        Box::new(crate::transport_mac::MacTransport::new())
    }
    #[cfg(target_os = "windows")]
    {
        Box::new(crate::transport_win::WinTransport::new())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Box::new(NullTransport)
    }
}

/// 非目标平台占位实现（便于在 Linux 上编译与跑单元测试）。
#[allow(dead_code)]
pub struct NullTransport;

impl Transport for NullTransport {
    fn discover(&self) -> io::Result<Vec<RemoteDevice>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "bluetooth not supported on this platform"))
    }
    fn connect(&self, _: &RemoteDevice) -> io::Result<Box<dyn Link>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "bluetooth not supported on this platform"))
    }
    fn accept(&self) -> io::Result<Box<dyn Link>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "bluetooth not supported on this platform"))
    }
    fn platform(&self) -> &'static str {
        "unknown"
    }
}

/// 系统当前连接着的其它蓝牙设备数量（不含对端）。
/// 键鼠、耳机与我们的 RFCOMM 共享同一个蓝牙控制器，连着就得分走带宽。
pub fn connected_others(exclude: &str) -> usize {
    #[cfg(target_os = "windows")]
    {
        return crate::transport_win::connected_others(exclude);
    }
    #[cfg(target_os = "macos")]
    {
        return crate::transport_mac::connected_others(exclude);
    }
    #[allow(unreachable_code)]
    0
}
