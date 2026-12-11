//! 代理隧道：把蓝牙链路当成两机之间的私有通道。
//!
//! 每台机器可以开若干个**本地入口端口**，每个端口绑定一种出口：
//!
//! - `mode = "direct"`（默认端口 18080）：请求经蓝牙送到对端，
//!   由对端**用自己的网络**直连出网。两台机器的 18080 互为出口。
//! - `mode = "proxy"`：请求经蓝牙送到对端，由对端用它列表里
//!   `target` 指定的那条代理出网（HTTP/HTTPS/SOCKS4/SOCKS5）。
//!
//! 出站（客户端 → 本机端口 → 蓝牙 → 对端 → 目标）
//!   本机在 127.0.0.1:<port> 起一个最小 HTTP 代理，客户端连进来后
//!   按该端口的 mode 发 ProxyOpen；`via = None` 表示要对方直连。
//!   之后双向字节都走 ProxyData。
//!
//! 入站（对端 → 本机 → 本机代理或直连 → 目标）
//!   收到 ProxyOpen：`via = Some(id)` 用本机那条代理出网，
//!   `via = None` 直接 connect。是否允许借用由「允许对方借用」开关控制。
//!
//! 之所以只做 CONNECT + 一次性的普通 HTTP：够用，且不需要解析响应体。

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::protocol::{
    encode_proxy_data, FrameType, ProxyClose, ProxyEntry, ProxyOpen, ProxySync,
};

/// 单次从 socket 读多少字节再打包成帧。
// 蓝牙只有 130 KB/s 左右，16 KB 一帧要占通道 120 ms，
// 这段时间里输入事件只能排队，手感就是"卡住"。
// 切成 4 KB（约 30 ms）让输入事件能及时插进来。
const TUNNEL_CHUNK: usize = 4 * 1024;
/// 发送队列积压超过这个量就先别读了，给链路喘口气
const BACKLOG_LIMIT: usize = 1024 * 1024;
/// 连目标 / 连代理的超时。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// 隧道空闲多久算掉线。
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// 默认监听端口。被占用时自动换一个。
pub const DEFAULT_LISTEN_PORT: u16 = 18080;

type Sink = Box<dyn Fn(FrameType, Vec<u8>) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct Stored {
    #[serde(default)]
    entries: Vec<ProxyEntry>,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    listeners: Vec<Listener>,
    /// 配置版本：2 起端口默认不监听，老配置读进来会被一次性关掉。
    #[serde(default)]
    v: u32,
}

/// 一个本地入口端口：把进来的请求经蓝牙送到对端，由对端出网。
///
/// `mode = "direct"`：对端直连出网（用对端自己的网络）。默认端口就是它。
/// `mode = "proxy"` ：对端用它列表里 `target` 指定的那条代理出网。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Listener {
    #[serde(default)]
    pub id: String,
    pub port: u16,
    #[serde(default = "mode_direct")]
    pub mode: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn mode_direct() -> String {
    "direct".into()
}

fn default_true() -> bool {
    true
}

fn default_listener() -> Listener {
    Listener {
        id: "l-18080".into(),
        port: DEFAULT_LISTEN_PORT,
        mode: "direct".into(),
        target: None,
        label: "经对方直连出网".into(),
        // 端口不默认监听：开着就对外提供了一个出口，用户明确点「启用」才绑。
        enabled: false,
    }
}

pub struct ProxyHub {
    /// 本机的上游代理清单（对方可以把它的端口绑到这些条目上）
    entries: Mutex<Vec<ProxyEntry>>,
    /// 是否允许对方借用本机的代理
    enabled: AtomicBool,
    /// 本地入口端口
    listeners: Mutex<Vec<Listener>>,
    /// listener id -> 停止标志
    running: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// listener id -> 运行状态文案
    states: Mutex<HashMap<String, String>>,
    /// 对端同步过来的列表，只用于展示和绑定
    peer_entries: Mutex<Vec<ProxyEntry>>,
    peer_enabled: AtomicBool,
    /// 蓝牙是否连着（没连接时入口端口直接回 503）
    online: AtomicBool,
    /// 每条隧道可写的那一端
    conns: Mutex<HashMap<String, TcpStream>>,
    sink: Mutex<Option<Sink>>,
    /// 取当前发送队列积压字节数（用于背压），由 setup 注入
    backlog: Mutex<Option<Arc<dyn Fn() -> usize + Send + Sync>>>,
    app: OnceLock<AppHandle>,
}

static HUB: OnceLock<Arc<ProxyHub>> = OnceLock::new();

pub fn hub() -> &'static Arc<ProxyHub> {
    HUB.get_or_init(|| Arc::new(ProxyHub::new()))
}

fn store_path() -> PathBuf {
    crate::logger::base_dir().join("proxies.json")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn new_id() -> String {
    format!("px-{}-{}", now_ms(), crate::rand_suffix())
}

impl ProxyHub {
    fn new() -> Self {
        let raw = std::fs::read_to_string(store_path()).ok();
        let parsed = raw
            .as_deref()
            .and_then(|s| match serde_json::from_str::<Stored>(s) {
                Ok(v) => Some(v),
                Err(e) => {
                    crate::logln!("[proxy] proxies.json 解析失败，改用默认配置: {e}");
                    None
                }
            });
        if raw.is_none() {
            crate::logln!("[proxy] 首次启动，使用默认入口端口 18080");
        }
        let stored = parsed
            .unwrap_or_else(|| Stored {
                // 首次启动不预置任何上游代理：本机有没有 7890 是用户自己的事，
                // 替他猜一个端口并标成「开启」只会造成误会。
                entries: Vec::new(),
                enabled: false,
                listeners: vec![default_listener()],
                v: 3,
            });
        let mut listeners = stored.listeners;
        if listeners.is_empty() {
            listeners.push(default_listener());
        }
        let mut entries = stored.entries;
        let mut enabled = stored.enabled;
        if stored.v < 3 {
            if stored.v < 2 {
                for l in listeners.iter_mut() {
                    l.enabled = false;
                }
            }
            // 早期版本塞过一条从没被确认过的 127.0.0.1:7890。
            // 只删「原封不动」的那条：用户改过地址/名字的保留。
            let before = entries.len();
            entries.retain(|e| {
                !(e.id == "local-http"
                    && e.host == "127.0.0.1"
                    && e.port == 7890
                    && e.label == "本机 HTTP 代理")
            });
            let dropped = before - entries.len();
            enabled = false;
            let migrated = Stored {
                entries: entries.clone(),
                enabled,
                listeners: listeners.clone(),
                v: 3,
            };
            if let Ok(txt) = serde_json::to_string_pretty(&migrated) {
                let _ = std::fs::write(store_path(), txt);
            }
            crate::logln!(
                "[proxy] 旧配置升级：移除 {dropped} 条预置代理，入口端口默认关闭、代理共享关闭"
            );
        }
        crate::logln!(
            "[proxy] 载入 {} 条本机代理、{} 个入口端口（enabled={}）",
            entries.len(),
            listeners.len(),
            enabled
        );
        Self {
            entries: Mutex::new(entries),
            enabled: AtomicBool::new(enabled),
            listeners: Mutex::new(listeners),
            running: Mutex::new(HashMap::new()),
            states: Mutex::new(HashMap::new()),
            peer_entries: Mutex::new(Vec::new()),
            peer_enabled: AtomicBool::new(false),
            online: AtomicBool::new(false),
            conns: Mutex::new(HashMap::new()),
            sink: Mutex::new(None),
            backlog: Mutex::new(None),
            app: OnceLock::new(),
        }
    }

    pub fn set_app(&self, app: AppHandle) {
        let _ = self.app.set(app);
    }

    pub fn set_backlog(&self, f: Arc<dyn Fn() -> usize + Send + Sync>) {
        if let Ok(mut b) = self.backlog.lock() {
            *b = Some(f);
        }
    }

    pub fn backlog(&self) -> usize {
        self.backlog
            .lock()
            .ok()
            .and_then(|b| b.as_ref().map(|f| f()))
            .unwrap_or(0)
    }

    pub fn set_sink(&self, sink: Sink) {
        if let Ok(mut s) = self.sink.lock() {
            *s = Some(sink);
        }
    }

    // ---------- 配置 ----------

    pub fn entries(&self) -> Vec<ProxyEntry> {
        self.entries.lock().map(|v| v.clone()).unwrap_or_default()
    }

    pub fn peer_entries(&self) -> Vec<ProxyEntry> {
        self.peer_entries.lock().map(|v| v.clone()).unwrap_or_default()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    pub fn peer_enabled(&self) -> bool {
        self.peer_enabled.load(Ordering::SeqCst)
    }

    pub fn set_online(&self, v: bool) {
        let was = self.online.swap(v, Ordering::SeqCst);
        if !v {
            self.reset_peer();
        } else if !was {
            // 刚连上：把清单推过去，对端才有得选
            self.broadcast_sync();
        }
    }

    pub fn is_online(&self) -> bool {
        self.online.load(Ordering::SeqCst)
    }

    fn find_entry(&self, id: &str) -> Option<ProxyEntry> {
        self.entries().into_iter().find(|e| e.id == id)
    }

    pub fn upsert(&self, mut entry: ProxyEntry) -> ProxyEntry {
        if entry.id.trim().is_empty() {
            entry.id = new_id();
        }
        if entry.kind.is_empty() {
            entry.kind = "http".into();
        }
        {
            let mut list = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = list.iter_mut().find(|e| e.id == entry.id) {
                *slot = entry.clone();
            } else {
                list.push(entry.clone());
            }
        }
        self.persist();
        self.broadcast_sync();
        entry
    }

    pub fn remove(&self, id: &str) {
        if let Ok(mut list) = self.entries.lock() {
            list.retain(|e| e.id != id);
        }
        // 绑在这条代理上的入口退回直连，否则会指向不存在的条目
        let mut touched = false;
        if let Ok(mut list) = self.listeners.lock() {
            for l in list.iter_mut() {
                if l.target.as_deref() == Some(id) {
                    l.target = None;
                    l.mode = "direct".into();
                    touched = true;
                }
            }
        }
        self.persist();
        self.broadcast_sync();
        if touched {
            self.apply_listeners();
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
        self.persist();
        self.broadcast_sync();
    }

    // ---------- 本地入口端口 ----------

    pub fn listeners(&self) -> Vec<Listener> {
        self.listeners
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default()
    }

    fn set_state(&self, id: &str, text: String) {
        if let Ok(mut st) = self.states.lock() {
            st.insert(id.to_string(), text);
        }
    }

    pub fn state_of(&self, id: &str) -> String {
        self.states
            .lock()
            .ok()
            .and_then(|s| s.get(id).cloned())
            .unwrap_or_else(|| "未启动".into())
    }

    pub fn upsert_listener(&self, mut l: Listener) -> Result<Listener, String> {
        if l.port == 0 {
            return Err("端口必须大于 0".into());
        }
        if l.port < 1024 {
            return Err("请用 1024 以上的端口（低端口需要管理员权限）".into());
        }
        if l.id.trim().is_empty() {
            l.id = format!("l-{}-{}", l.port, crate::rand_suffix());
        }
        if l.mode.is_empty() {
            l.mode = "direct".into();
        }
        if l.mode == "proxy" && l.target.is_none() {
            return Err("选择「经对方代理」时必须指定一条对方的代理".into());
        }
        {
            let mut list = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
            if list.iter().any(|x| x.port == l.port && x.id != l.id) {
                return Err(format!("端口 {} 已经被另一个入口占用", l.port));
            }
            if let Some(slot) = list.iter_mut().find(|x| x.id == l.id) {
                *slot = l.clone();
            } else {
                list.push(l.clone());
            }
        }
        self.persist();
        self.apply_listeners();
        Ok(l)
    }

    pub fn remove_listener(&self, id: &str) {
        if let Ok(mut r) = self.running.lock() {
            if let Some(flag) = r.remove(id) {
                flag.store(true, Ordering::SeqCst);
            }
        }
        if let Ok(mut list) = self.listeners.lock() {
            list.retain(|l| l.id != id);
        }
        if let Ok(mut st) = self.states.lock() {
            st.remove(id);
        }
        self.persist();
        self.apply_listeners();
    }

    pub fn set_listener_enabled(&self, id: &str, enabled: bool) {
        if let Ok(mut list) = self.listeners.lock() {
            if let Some(l) = list.iter_mut().find(|l| l.id == id) {
                l.enabled = enabled;
            }
        }
        self.persist();
        self.apply_listeners();
    }

    /// 按当前配置重启所有入口端口。改配置后调用一次即可。
    pub fn apply_listeners(&self) {
        // 只置停止标志不够：监听线程要 25ms 才看到，socket 这时还开着，
        // 紧接着 bind 同一个端口就会撞 10048（新增一个端口时也会连带撞上）。
        // 所以这里必须等旧线程真的退出、socket 真的关掉。
        if let Ok(r) = self.running.lock() {
            for (_, flag) in r.iter() {
                flag.store(true, Ordering::SeqCst);
            }
        }
        let started = std::time::Instant::now();
        loop {
            let empty = self.running.lock().map(|r| r.is_empty()).unwrap_or(true);
            if empty || started.elapsed() > Duration::from_millis(1500) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        if let Ok(mut r) = self.running.lock() {
            r.clear();
        }
        if let Ok(mut st) = self.states.lock() {
            st.clear();
        }
        for l in self.listeners() {
            if !l.enabled {
                self.set_state(&l.id, "已停止".into());
                continue;
            }
            let sock = match TcpListener::bind(("127.0.0.1", l.port)) {
                Ok(s) => s,
                Err(e) => {
                    crate::logln!("[proxy] bind 127.0.0.1:{} failed: {e}", l.port);
                    self.set_state(&l.id, format!("端口 {} 被占用：{e}", l.port));
                    continue;
                }
            };
            if let Err(e) = sock.set_nonblocking(true) {
                self.set_state(&l.id, format!("监听失败：{e}"));
                continue;
            }
            let stop = Arc::new(AtomicBool::new(false));
            if let Ok(mut r) = self.running.lock() {
                r.insert(l.id.clone(), stop.clone());
            }
            self.set_state(&l.id, format!("监听中 · 127.0.0.1:{}", l.port));
            crate::logln!(
                "[proxy] listener 127.0.0.1:{} mode={} target={:?}",
                l.port,
                l.mode,
                l.target
            );
            let hub = hub().clone();
            let cfg = l.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match sock.accept() {
                        Ok((stream, _)) => {
                            // Windows 上 accept 会继承监听套接字的非阻塞标志，
                            // 不显式改回来的话 handle_client 里第一次 read 立刻 WouldBlock，
                            // 会被当成对端关闭，隧道刚建好就拆掉。
                            let _ = stream.set_nonblocking(false);
                            let cfg2 = cfg.clone();
                            thread::spawn(move || handle_client(stream, cfg2));
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(25));
                        }
                        Err(e) => {
                            crate::logln!("[proxy] accept error on {}: {e}", cfg.port);
                            hub.set_state(&cfg.id, format!("监听中断：{e}"));
                            break;
                        }
                    }
                }
                // 先放掉 socket，再把自己从 running 里摘掉：
                // 顺序反过来的话，apply_listeners 可能在端口还没释放时就重新 bind。
                drop(sock);
                if let Ok(mut r) = hub.running.lock() {
                    r.remove(&cfg.id);
                }
                hub.set_state(&cfg.id, "已停止".into());
            });
        }
        if let Some(app) = self.app.get() {
            let _ = app.emit("proxy-listeners", self.snapshot());
        }
    }

    fn persist(&self) {
        let st = Stored {
            entries: self.entries(),
            enabled: self.is_enabled(),
            listeners: self.listeners(),
            v: 2,
        };
        if let Ok(text) = serde_json::to_string_pretty(&st) {
            let _ = std::fs::write(store_path(), text);
        }
    }

    /// 给前端的完整快照。
    pub fn snapshot(&self) -> serde_json::Value {
        let states = self.states.lock().map(|s| s.clone()).unwrap_or_default();
        let listeners: Vec<serde_json::Value> = self
            .listeners()
            .into_iter()
            .map(|l| {
                let state = states
                    .get(&l.id)
                    .cloned()
                    .unwrap_or_else(|| "未启动".into());
                serde_json::json!({
                    "id": l.id,
                    "port": l.port,
                    "mode": l.mode,
                    "target": l.target,
                    "label": l.label,
                    "enabled": l.enabled,
                    "state": state,
                })
            })
            .collect();
        serde_json::json!({
            "mine": self.entries(),
            "peer": self.peer_entries(),
            "enabled": self.is_enabled(),
            "peerEnabled": self.peer_enabled(),
            "listeners": listeners,
        })
    }

    fn send(&self, kind: FrameType, payload: Vec<u8>) {
        if let Ok(guard) = self.sink.lock() {
            if let Some(f) = guard.as_ref() {
                f(kind, payload);
            }
        }
    }

    pub fn broadcast_sync(&self) {
        let msg = ProxySync {
            entries: self.entries(),
            enabled: self.is_enabled(),
        };
        if let Ok(bytes) = serde_json::to_vec(&msg) {
            self.send(FrameType::ProxySync, bytes);
        }
    }

    pub fn on_peer_sync(&self, msg: ProxySync) {
        if let Ok(mut p) = self.peer_entries.lock() {
            *p = msg.entries;
        }
        self.peer_enabled.store(msg.enabled, Ordering::SeqCst);
        if let Some(app) = self.app.get() {
            let _ = app.emit("proxy-peer-sync", self.snapshot());
        }
    }

    /// 断开连接时清掉对端相关状态。
    pub fn reset_peer(&self) {
        if let Ok(mut p) = self.peer_entries.lock() {
            p.clear();
        }
        self.peer_enabled.store(false, Ordering::SeqCst);
        if let Ok(mut c) = self.conns.lock() {
            for (_, s) in c.drain() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
        if let Some(app) = self.app.get() {
            let _ = app.emit("proxy-peer-sync", self.snapshot());
        }
    }

    // ---------- 隧道 ----------

    /// 收到对端的开洞请求。连接上游可能要等几秒（甚至超时），
    /// 不能卡在读线程里——否则输入事件、剪贴板全都会被堵住。
    pub fn handle_open(&self, open: ProxyOpen) {
        let hub = hub().clone();
        thread::spawn(move || hub.open_inner(open));
    }

    fn open_inner(&self, open: ProxyOpen) {
        let id = open.conn_id.clone();
        // 对方要用我的代理，但我这边关掉了——直接拒
        if open.via.is_some() && !self.is_enabled() {
            crate::logln!("[proxy] refuse {id}: peer proxy disabled");
            self.send_close(&id);
            return;
        }
        let entry = match open.via_entry.clone() {
            // 对端把条目快照一起发过来了，直接照着连
            Some(e) => {
                crate::logln!("[proxy] use peer snapshot {} {}:{}", e.label, e.host, e.port);
                Some(e)
            }
            None => match open.via.clone() {
                Some(vid) => match self.find_entry(&vid) {
                    Some(e) => Some(e),
                    None => {
                        // 对端点名要用的代理我这边没有（可能刚被删）
                        crate::logln!("[proxy] refuse {id}: unknown proxy {vid}");
                        self.send_close(&id);
                        return;
                    }
                },
                None => None, // 对端要直连出网
            },
        };
        let stream = match connect_upstream(entry.as_ref(), &open.host, open.port) {
            Ok(s) => s,
            Err(e) => {
                crate::logln!("[proxy] open {id} -> {}:{} failed: {e}", open.host, open.port);
                self.send_close(&id);
                return;
            }
        };
        let _ = stream.set_read_timeout(Some(IDLE_TIMEOUT));
        let _ = stream.set_nodelay(true);
        let Ok(write_half) = stream.try_clone() else {
            return;
        };
        if let Ok(mut c) = self.conns.lock() {
            c.insert(id.clone(), write_half);
        }
        crate::logln!("[proxy] open {id} -> {}:{} ok", open.host, open.port);
        if let Some(app) = self.app.get() {
            let _ = app.emit(
                "proxy-tunnel",
                serde_json::json!({ "id": id, "host": open.host, "port": open.port, "dir": "out" }),
            );
        }
        // 目标 → 蓝牙
        let hub = hub().clone();
        thread::spawn(move || {
            let mut stream = stream;
            let mut buf = vec![0u8; TUNNEL_CHUNK];
            loop {
                throttle(&hub);
                match stream_read_retry(&mut stream, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let payload = encode_proxy_data(&id, &buf[..n]);
                        hub.send(FrameType::ProxyData, payload);
                    }
                    Err(_) => break,
                }
            }
            hub.close_conn(&id, true);
        });
    }

    pub fn handle_data(&self, conn_id: &str, data: &[u8]) {
        // 交给独立的写线程：TCP 对端不读的时候 write_all 会阻塞，
        // 堵在读线程上就会拖死输入同步。
        let _ = data_tx().send((conn_id.to_string(), data.to_vec()));
    }

    pub fn handle_close(&self, conn_id: &str) {
        if let Ok(mut c) = self.conns.lock() {
            if let Some(s) = c.remove(conn_id) {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    /// 本地关闭一条隧道并通知对端。
    pub fn close_conn(&self, conn_id: &str, notify_peer: bool) {
        if let Ok(mut c) = self.conns.lock() {
            if let Some(s) = c.remove(conn_id) {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
        if notify_peer {
            self.send_close(conn_id);
        }
    }

    fn send_close(&self, conn_id: &str) {
        let msg = ProxyClose {
            conn_id: conn_id.to_string(),
        };
        if let Ok(bytes) = serde_json::to_vec(&msg) {
            self.send(FrameType::ProxyClose, bytes);
        }
    }
}

/// 读 socket，被超时打断时再试几次；连续失败才算掉线。
fn stream_read_retry(stream: &mut TcpStream, buf: &mut [u8]) -> io::Result<usize> {
    match stream.read(buf) {
        Ok(n) => Ok(n),
        Err(e)
            if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
        {
            Ok(0)
        }
        Err(e) => Err(e),
    }
}

/// 发送队列积压太多时先停一下读，别把蓝牙链路灌满——
/// 灌满的直接后果是输入事件排不上队，甚至会触发链路超时断开。
fn throttle(hub: &ProxyHub) {
    let mut waited = 0u32;
    while hub.backlog() > BACKLOG_LIMIT && waited < 200 {
        thread::sleep(Duration::from_millis(5));
        waited += 5;
    }
}

// ---------- 隧道写线程 ----------

static DATA_TX: OnceLock<std::sync::mpsc::Sender<(String, Vec<u8>)>> = OnceLock::new();

fn data_tx() -> &'static std::sync::mpsc::Sender<(String, Vec<u8>)> {
    DATA_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(String, Vec<u8>)>();
        thread::spawn(move || {
            while let Ok((id, data)) = rx.recv() {
                let hub = hub();
                // 对端开洞是异步的：ProxyData 可能比 ProxyOpen 先到。
                // 等一会儿让它把上游连上，别把刚建好的隧道当成不存在而掐掉。
                let mut tries = 0;
                loop {
                    let exists = hub.conns.lock().map(|g| g.contains_key(&id)).unwrap_or(false);
                    if exists || tries >= 20 {
                        break;
                    }
                    tries += 1;
                    thread::sleep(std::time::Duration::from_millis(25));
                }
                let mut guard = match hub.conns.lock() {
                    Ok(g) => g,
                    Err(_) => continue,
                };
                let Some(sock) = guard.get_mut(&id) else {
                    drop(guard);
                    hub.send_close(&id);
                    continue;
                };
                if sock.write_all(&data).is_err() {
                    drop(guard);
                    hub.close_conn(&id, true);
                }
            }
        });
        tx
    })
}

// ---------- 本地客户端 ----------

fn handle_client(mut stream: TcpStream, listener: Listener) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let Some(raw) = read_until_head(&mut stream) else {
        return;
    };
    let Some((head, rest)) = split_head(raw) else {
        return;
    };
    let text = String::from_utf8_lossy(&head).to_string();
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if method.is_empty() || target.is_empty() {
        return;
    }

    let hub = hub();
    if !hub.is_online() {
        let _ = stream.write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 44\r\nConnection: close\r\n\r\nBlueLink is not connected to the peer.\n",
        );
        return;
    }
    let (host, port, first_payload) = if method.eq_ignore_ascii_case("CONNECT") {
        let Some((h, p)) = split_host_port(target, 443) else {
            return;
        };
        (h, p, Vec::new())
    } else {
        let Some((h, p, path)) = parse_absolute(target) else {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
            return;
        };
        let mut rebuilt = format!("{method} {path} HTTP/1.1\r\n");
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("proxy-connection:") || lower.starts_with("connection:") {
                continue;
            }
            rebuilt.push_str(line);
            rebuilt.push_str("\r\n");
        }
        rebuilt.push_str("Connection: close\r\n\r\n");
        (h, p, rebuilt.into_bytes())
    };

    let conn_id = format!("px-{}-{}", now_ms(), crate::rand_suffix());
    let Ok(write_half) = stream.try_clone() else {
        return;
    };
    if let Ok(mut c) = hub.conns.lock() {
        c.insert(conn_id.clone(), write_half);
    }

    // mode=proxy 时让对端用它列表里的这条代理；mode=direct 时对端直连
    let via = if listener.mode == "proxy" {
        listener.target.clone()
    } else {
        None
    };
    // 把条目本身也带上：对端即使还没同步到我的清单（或 id 对不上），
    // 也能照着这份快照连上游，不必依赖 ProxySync 的时序。
    let via_entry = via
        .as_ref()
        .and_then(|id| hub.peer_entries().into_iter().find(|e| &e.id == id));
    let open = ProxyOpen {
        conn_id: conn_id.clone(),
        host: host.clone(),
        port,
        via: via.clone(),
        via_entry,
    };
    if let Ok(bytes) = serde_json::to_vec(&open) {
        hub.send(FrameType::ProxyOpen, bytes);
    }
    crate::logln!(
        "[proxy] tunnel {conn_id} -> {host}:{port} via={:?} (port {})",
        via,
        listener.port
    );

    if method.eq_ignore_ascii_case("CONNECT") {
        if stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .is_err()
        {
            hub.close_conn(&conn_id, true);
            return;
        }
    } else if !first_payload.is_empty() {
        let payload = encode_proxy_data(&conn_id, &first_payload);
        hub.send(FrameType::ProxyData, payload);
    }
    if !rest.is_empty() {
        let payload = encode_proxy_data(&conn_id, &rest);
        hub.send(FrameType::ProxyData, payload);
    }

    // 客户端 → 蓝牙
    let hub2 = hub.clone();
    let id2 = conn_id.clone();
    thread::spawn(move || {
        let mut buf = vec![0u8; TUNNEL_CHUNK];
        let _ = stream.set_read_timeout(Some(IDLE_TIMEOUT));
        loop {
            throttle(&hub2);
            match stream_read_retry(&mut stream, &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let payload = encode_proxy_data(&id2, &buf[..n]);
                    hub2.send(FrameType::ProxyData, payload);
                }
                Err(_) => break,
            }
        }
        hub2.close_conn(&id2, true);
    });
}

// ---------- 上游连接 ----------

/// 按代理类型连到目标；没有代理就直连。
fn connect_upstream(entry: Option<&ProxyEntry>, host: &str, port: u16) -> io::Result<TcpStream> {
    match entry {
        None => {
            let stream = connect_tcp(host, port)?;
            let _ = stream.set_read_timeout(Some(IDLE_TIMEOUT));
            Ok(stream)
        }
        Some(e) => match e.kind.to_ascii_lowercase().as_str() {
            "socks5" => socks5_connect(e, host, port),
            "socks4" => socks4_connect(e, host, port),
            // http 与 https 都按 CONNECT 隧道处理：https 代理本质上就是 TLS 连上去再说
            _ => http_connect(e, host, port),
        },
    }
}

fn connect_tcp(host: &str, port: u16) -> io::Result<TcpStream> {
    use std::net::ToSocketAddrs;
    let addrs = (host, port).to_socket_addrs()?;
    let mut last = io::Error::new(io::ErrorKind::NotFound, "无可用地址");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                let _ = s.set_read_timeout(Some(IDLE_TIMEOUT));
                return Ok(s);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn http_connect(entry: &ProxyEntry, host: &str, port: u16) -> io::Result<TcpStream> {
    let mut stream = connect_tcp(&entry.host, entry.port)?;
    let req = format!(
        "CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\nProxy-Connection: keep-alive\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while head.len() < 8192 {
        let n = stream.read(&mut byte)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "代理未响应"));
        }
        head.push(byte[0]);
        if head.len() >= 4 && &head[head.len() - 4..] == b"\r\n\r\n" {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head);
    let status = text.lines().next().unwrap_or("");
    if !status.contains(" 200") {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("代理拒绝 CONNECT：{}", status.trim()),
        ));
    }
    Ok(stream)
}

fn socks5_connect(entry: &ProxyEntry, host: &str, port: u16) -> io::Result<TcpStream> {
    let mut stream = connect_tcp(&entry.host, entry.port)?;
    stream.write_all(&[0x05, 0x01, 0x00])?;
    let mut resp = [0u8; 2];
    stream.read_exact(&mut resp)?;
    if resp[0] != 0x05 || resp[1] != 0x00 {
        return Err(io::Error::new(io::ErrorKind::Other, "SOCKS5 代理要求认证或版本不符"));
    }
    let mut req = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&req)?;
    let mut head = [0u8; 4];
    stream.read_exact(&mut head)?;
    if head[0] != 0x05 || head[1] != 0x00 {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("SOCKS5 连接失败，响应码 {}", head[1]),
        ));
    }
    match head[3] {
        0x01 => {
            let mut skip = [0u8; 4 + 2];
            stream.read_exact(&mut skip)?;
        }
        0x04 => {
            let mut skip = [0u8; 16 + 2];
            stream.read_exact(&mut skip)?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len)?;
            let mut skip = vec![0u8; len[0] as usize + 2];
            stream.read_exact(&mut skip)?;
        }
        _ => return Err(io::Error::new(io::ErrorKind::Other, "SOCKS5 未知地址类型")),
    }
    Ok(stream)
}

fn socks4_connect(entry: &ProxyEntry, host: &str, port: u16) -> io::Result<TcpStream> {
    let mut stream = connect_tcp(&entry.host, entry.port)?;
    let mut req = vec![0x04, 0x01];
    req.extend_from_slice(&port.to_be_bytes());
    // SOCKS4a：IP 段写 0.0.0.1，域名跟在 user 之后
    req.extend_from_slice(&[0, 0, 0, 1]);
    req.push(0); // 空 user
    req.extend_from_slice(host.as_bytes());
    req.push(0);
    stream.write_all(&req)?;
    let mut resp = [0u8; 8];
    stream.read_exact(&mut resp)?;
    if resp[1] != 0x5a {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("SOCKS4 连接失败，响应码 {}", resp[1]),
        ));
    }
    Ok(stream)
}

// ---------- HTTP 头解析 ----------

fn read_until_head(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return Some(buf);
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    }
}

fn split_head(buf: Vec<u8>) -> Option<(Vec<u8>, Vec<u8>)> {
    let pos = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = buf[..pos + 4].to_vec();
    let rest = buf[pos + 4..].to_vec();
    Some((head, rest))
}

fn split_host_port(s: &str, default_port: u16) -> Option<(String, u16)> {
    if s.starts_with('[') {
        // [::1]:443
        let end = s.find(']')?;
        let host = s[1..end].to_string();
        let port = s[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(default_port);
        return Some((host, port));
    }
    match s.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), p.parse().unwrap_or(default_port))),
        None => Some((s.to_string(), default_port)),
    }
}

/// http://host[:port]/path?query → (host, port, "/path?query")
fn parse_absolute(target: &str) -> Option<(String, u16, String)> {
    let rest = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("HTTP://"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = split_host_port(authority, 80)?;
    Some((host, port, path.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_absolute_works() {
        let (h, p, path) = parse_absolute("http://example.com/a?b=1").unwrap();
        assert_eq!(h, "example.com");
        assert_eq!(p, 80);
        assert_eq!(path, "/a?b=1");
        let (h2, p2, _) = parse_absolute("http://127.0.0.1:8080").unwrap();
        assert_eq!(h2, "127.0.0.1");
        assert_eq!(p2, 8080);
    }

    #[test]
    fn split_host_port_works() {
        assert_eq!(split_host_port("a.com:443", 80), Some(("a.com".into(), 443)));
        assert_eq!(split_host_port("a.com", 80), Some(("a.com".into(), 80)));
        assert_eq!(split_host_port("[::1]:8080", 80), Some(("::1".into(), 8080)));
    }
}
