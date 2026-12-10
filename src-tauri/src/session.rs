//! 会话层：2 人对等连接上的收发、文件接收、输入同步转发。
//!
//! 线程模型：
//! - 连接建立后，`spawn_reader` 起一个读线程，循环从 Link 读字节、解帧、处理。
//! - 主线程（Tauri command）通过 `SharedLink` 直接写入，两者用 Mutex 串行化。
//! - 读线程设置了 300ms 读超时，所以发送最多排队 300ms，不会互相饿死。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Condvar;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::protocol::{
    decode_chunk, encode, FileAck, FileOffer, Frame, FrameDecoder, FrameType, Hello, TextMsg,
};
use crate::transport::{Link, RemoteDevice};

pub type SharedLink = Arc<Mutex<Box<dyn Link>>>;

/// 待发队列：命令线程只把编码好的帧塞进来就返回，
/// 真正的 socket 写在独立线程里做。
///
/// 这一层是为了不让「写蓝牙」阻塞「处理收到的帧」：
/// 以前 `send` 在持有 Session 锁的情况下直接写 socket，
/// 一旦链路拥塞（大文件或代理隧道），读线程就拿不到锁，
/// 输入同步、心跳、对端消息会一起停摆。
pub struct Outbox {
    q: Mutex<VecDeque<Vec<u8>>>,
    /// 高优先级：输入/控制帧。代理与文件的大流量不能把它们压在后面。
    hi: Mutex<VecDeque<Vec<u8>>>,
    cv: Condvar,
    closed: AtomicBool,
    bytes: AtomicUsize,
    /// 写线程已退出（用于断开时等积压写完）
    done: Mutex<bool>,
    done_cv: Condvar,
}

/// 队列软上限：超过之后仍然接收，但打日志提醒（丢帧会让协议错位，不能丢）
const OUTBOX_SOFT_LIMIT: usize = 16 * 1024 * 1024;

impl Outbox {
    fn new() -> Self {
        Self {
            q: Mutex::new(VecDeque::new()),
            hi: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            closed: AtomicBool::new(false),
            bytes: AtomicUsize::new(0),
            done: Mutex::new(false),
            done_cv: Condvar::new(),
        }
    }

    fn push(&self, bytes: Vec<u8>) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let n = bytes.len();
        let total = self.bytes.fetch_add(n, Ordering::SeqCst) + n;
        if total > OUTBOX_SOFT_LIMIT {
            crate::logln!("[outbox] 积压 {} KB，链路跟不上", total / 1024);
        }
        if let Ok(mut q) = self.q.lock() {
            q.push_back(bytes);
        }
        self.cv.notify_one();
    }

    fn push_hi(&self, bytes: Vec<u8>) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(mut h) = self.hi.lock() {
            // 输入事件可以丢：留着旧的鼠标位置没有意义，只会越积越慢
            if h.len() >= 256 {
                h.pop_front();
            }
            h.push_back(bytes);
        }
        self.cv.notify_one();
    }

    fn pop(&self) -> Option<Vec<u8>> {
        if let Ok(mut h) = self.hi.lock() {
            if let Some(b) = h.pop_front() {
                return Some(b);
            }
        }
        let mut q = self.q.lock().ok()?;
        loop {
            if let Ok(mut h) = self.hi.lock() {
                if let Some(b) = h.pop_front() {
                    return Some(b);
                }
            }
            if let Some(b) = q.pop_front() {
                self.bytes.fetch_sub(b.len(), Ordering::SeqCst);
                return Some(b);
            }
            // 关闭后要把剩下的发完再退出，否则对端会收到半帧，
            // 之后的字节流全部错位（表现为 BadCrc 连发）。
            if self.closed.load(Ordering::SeqCst) {
                return None;
            }
            q = self.cv.wait(q).ok()?;
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.cv.notify_all();
    }

    fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    fn mark_done(&self) {
        if let Ok(mut d) = self.done.lock() {
            *d = true;
        }
        self.done_cv.notify_all();
    }

    /// 等写线程把积压发完（最多 `ms` 毫秒）
    fn wait_done(&self, ms: u64) {
        let Ok(mut d) = self.done.lock() else { return };
        let deadline = std::time::Instant::now() + Duration::from_millis(ms);
        while !*d {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return;
            }
            match self.done_cv.wait_timeout(d, left) {
                Ok((g, _)) => d = g,
                Err(_) => return,
            }
        }
    }
}

fn spawn_writer(link: SharedLink, outbox: Arc<Outbox>) {
    std::thread::spawn(move || {
        while let Some(bytes) = outbox.pop() {
            // 蓝牙发送缓冲满时 writeSync 会返回临时错误（例如 0xe00002e7），
            // 这时不能直接判死连接，重试即可。连续失败约 1 秒才认定链路断了。
            let mut fails = 0u32;
            loop {
                let mut guard = match link.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        outbox.mark_done();
                        return;
                    }
                };
                match guard.write_all(&bytes) {
                    Ok(()) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        fails += 1;
                        if fails >= 100 {
                            crate::logln!("[outbox] write failed {fails} times: {e}");
                            let _ = guard.close();
                            outbox.mark_done();
                            return;
                        }
                        drop(guard);
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => {
                        crate::logln!("[outbox] write failed: {e}");
                        let _ = guard.close();
                        outbox.mark_done();
                        return;
                    }
                }
            }
        }
        outbox.mark_done();
        crate::logln!("[outbox] writer exit");
    });
}

/// 读线程的读超时
pub const READ_TIMEOUT_MS: u64 = 300;

#[derive(Debug, Clone, Serialize)]
pub struct MessageEvent {
    pub who: String,
    pub body: String,
    pub ts: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferProgress {
    #[serde(rename = "xferId")]
    pub xfer_id: String,
    pub name: String,
    pub size: u64,
    pub done: u64,
    pub speed: f64,
    pub eta: f64,
    pub dir: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferDone {
    #[serde(rename = "xferId")]
    pub xfer_id: String,
    pub name: String,
    pub size: u64,
    pub mime: String,
    pub path: String,
    pub url: String,
}

struct Incoming {
    name: String,
    size: u64,
    mime: String,
    sha256: String,
    /// 接收期间写的是临时文件（`.part`），完成校验后才改名成这个最终路径
    final_path: PathBuf,
    /// 临时文件（未完成的数据只落在这里，取消时直接删掉）
    path: PathBuf,
    file: File,
    done: u64,
    started: Instant,
    last_emit: Instant,
}

pub struct Session {
    pub link: Option<SharedLink>,
    pub peer: Option<RemoteDevice>,
    pub nickname: String,
    pub platform: &'static str,
    pub download_dir: PathBuf,
    pub sync_enabled: bool,
    pub sync_dir: String,
    pub sync_side: String,
    incoming: HashMap<String, Incoming>,
    outbox: Arc<Outbox>,
    /// 接收方重传请求时记录期望偏移（预留）
    pub expect_offset: HashMap<String, u64>,
}

impl Session {
    pub fn new(platform: &'static str) -> Self {
        let download_dir = default_download_dir();
        let _ = fs::create_dir_all(&download_dir);
        Self {
            link: None,
            peer: None,
            nickname: String::from("BlueLink 用户"),
            platform,
            download_dir,
            sync_enabled: false,
            sync_dir: String::from("out"),
            sync_side: String::from("right"),
            incoming: HashMap::new(),
            outbox: Arc::new(Outbox::new()),
            expect_offset: HashMap::new(),
        }
    }

    pub fn peer_name(&self) -> String {
        self.peer
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_else(|| String::from("对端设备"))
    }

    pub fn is_connected(&self) -> bool {
        self.link.is_some()
    }

    /// 发送一帧：只入队，立刻返回（未连接时报错）
    pub fn send(&self, kind: FrameType, payload: Vec<u8>) -> std::io::Result<()> {
        if self.link.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "尚未连接对端",
            ));
        }
        let frame = Frame { kind, flags: 0, payload };
        let bytes = encode(&frame);
        crate::logln!(
            "queue {:?} frame={}B payload={}B",
            kind,
            bytes.len(),
            frame.payload.len()
        );
        // 控制帧要能插队：取消/暂停如果排在几十兆数据后面，
        // 对端要等数据发完才收到，等于点了没反应。
        if matches!(
            kind,
            FrameType::InputEvent
                | FrameType::InputCtrl
                | FrameType::FileCancel
                | FrameType::FilePause
                | FrameType::FileResume
                | FrameType::FileDone
        ) {
            self.outbox.push_hi(bytes);
        } else {
            self.outbox.push(bytes);
        }
        Ok(())
    }

    /// 接上一条链路：换新队列并起写线程
    /// 当前发送队列积压字节数
    pub fn backlog(&self) -> usize {
        self.outbox.bytes()
    }

    pub fn attach_link(&mut self, link: SharedLink) {
        self.outbox.close();
        let ob = Arc::new(Outbox::new());
        self.outbox = ob.clone();
        self.link = Some(link.clone());
        spawn_writer(link, ob);
    }

    /// 拆掉链路：先让写线程退出，再关 socket
    pub fn detach_link(&mut self) -> Option<SharedLink> {
        // 先停收新帧，等写线程把剩下的发完（最多 1 秒），再交还 link。
        self.outbox.close();
        self.outbox.wait_done(1000);
        self.link.take()
    }

    pub fn send_json<T: Serialize>(&self, kind: FrameType, msg: &T) -> std::io::Result<()> {
        let payload = serde_json::to_vec(msg)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        self.send(kind, payload)
    }

    pub fn send_hello(&self) -> std::io::Result<()> {
        let hello = Hello {
            peer_id: local_peer_id(),
            nickname: self.nickname.clone(),
            platform: self.platform.to_string(),
            version: 1,
            screen: crate::input::local_screen_size(),
        };
        self.send_json(FrameType::Hello, &hello)
    }

    pub fn send_text(&self, body: &str) -> std::io::Result<()> {
        let msg = TextMsg {
            id: format!("m-{}", unix_ms()),
            body: body.to_string(),
            ts: unix_ms(),
        };
        self.send_json(FrameType::Text, &msg)
    }

    /// 取消一条接收中的传输：丢掉临时文件句柄并移除记录。
    /// 取消一条接收中的传输：连同未完成的临时文件一起清掉。
    ///
    /// 取消意味着不会续传，留着半个文件只会污染下载目录；暂停则保留
    /// （`incoming` 里还握着句柄，续传时接着写）。
    pub fn cancel_incoming(&mut self, xfer_id: &str) -> bool {
        if let Some(inc) = self.incoming.remove(xfer_id) {
            drop(inc.file);
            let _ = std::fs::remove_file(&inc.path);
            crate::logln!("cancelled incoming {}, removed {:?}", xfer_id, inc.path);
            true
        } else {
            false
        }
    }

    pub fn send_ack(&self, xfer_id: &str, next_offset: u64) -> std::io::Result<()> {
        self.send_json(
            FrameType::FileAck,
            &FileAck { xfer_id: xfer_id.to_string(), next_offset },
        )
    }

    pub fn handle_frame(&mut self, app: &AppHandle, frame: Frame) {
        match frame.kind {
            FrameType::Hello => {
                if let Ok(h) = serde_json::from_slice::<Hello>(&frame.payload) {
                    if let Some([w, hh]) = h.screen {
                        crate::input::set_peer_screen(w, hh);
                        crate::logln!("peer screen {}x{}", w, hh);
                    }
                    if let Some(peer) = self.peer.as_mut() {
                        if !h.nickname.is_empty() {
                            peer.name = h.nickname.clone();
                        }
                    }
                    let _ = app.emit(
                        "peer-connected",
                        serde_json::json!({
                            "name": h.nickname,
                            "platform": h.platform,
                        }),
                    );
                }
            }
            FrameType::Text => {
                if let Ok(t) = serde_json::from_slice::<TextMsg>(&frame.payload) {
                    let who = self.peer_name();
                    let _ = app.emit("message", MessageEvent { who, body: t.body, ts: t.ts });
                }
            }
            FrameType::FileAccept => {
                // 接收方确认接收；发送方按自身节奏推块，这里无需额外动作
            }
            FrameType::FileOffer => {
                if let Ok(offer) = serde_json::from_slice::<FileOffer>(&frame.payload) {
                    self.begin_incoming(app, offer);
                }
            }
            FrameType::FileChunk => {
                self.on_chunk(app, &frame.payload);
            }
            FrameType::FileAck => {
                if let Ok(ack) = serde_json::from_slice::<FileAck>(&frame.payload) {
                    self.expect_offset.insert(ack.xfer_id, ack.next_offset);
                }
            }
            FrameType::FileDone => {
                self.finish_incoming(app, &frame.payload);
            }
            FrameType::FileCancel => {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&frame.payload) {
                    if let Some(id) = v.get("xfer_id").and_then(|x| x.as_str()) {
                        // 只有真的删掉了一个进行中的任务才算“对方取消”。
                        // 任务已经完成/不存在时，迟到的取消帧不该把界面上的
                        //「完成」翻成「已取消」。
                        let removed = self.cancel_incoming(id);
                        if removed {
                            let _ = app.emit(
                                "transfer-cancelled",
                                serde_json::json!({ "xferId": id, "byPeer": true }),
                            );
                            crate::logln!("peer cancelled transfer {}", id);
                        } else {
                            crate::logln!("ignore stale cancel {}", id);
                        }
                    }
                }
            }
            FrameType::FilePause | FrameType::FileResume => {
                let paused = frame.kind == FrameType::FilePause;
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&frame.payload) {
                    if let Some(id) = v.get("xfer_id").and_then(|x| x.as_str()) {
                        let _ = app.emit(
                            "transfer-paused",
                            serde_json::json!({ "xferId": id, "paused": paused, "byPeer": true }),
                        );
                        crate::logln!("peer {} transfer {}", if paused { "paused" } else { "resumed" }, id);
                    }
                }
            }
            FrameType::InputEvent | FrameType::InputCtrl => {
                if frame.kind == FrameType::InputCtrl {
                    // 对端开关同步：同步是双向的，对方开启后本机同样进入「既能外发、
                    // 也能接收」的状态，没有主控/被控之分。
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&frame.payload) {
                        let enabled = v.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
                        let direction = v
                            .get("direction")
                            .and_then(|x| x.as_str())
                            .unwrap_or("both")
                            .to_string();
                        let side = v
                            .get("side")
                            .and_then(|x| x.as_str())
                            .unwrap_or("right")
                            .to_string();
                        self.sync_enabled = enabled;
                        self.sync_side = side.clone();
                        crate::input::set_side(&side);
                        crate::input::set_enabled(enabled, "both");
                        crate::logln!("peer InputCtrl enabled={enabled} dir={direction} side={side}");
                        let _ = app.emit(
                            "input-sync-changed",
                            serde_json::json!({
                                "enabled": enabled,
                                "direction": "both",
                                "side": side,
                            }),
                        );
                    }
                } else if let Ok(ev) = serde_json::from_slice::<crate::input::InputEvent>(&frame.payload) {
                    if crate::input::is_inbound() {
                        crate::input::inject(&ev);
                    }
                }
            }
            FrameType::ProxyOpen => {
                if let Ok(open) = serde_json::from_slice::<crate::protocol::ProxyOpen>(&frame.payload) {
                    crate::logln!("peer proxy open {} -> {}:{}", open.conn_id, open.host, open.port);
                    crate::proxy::hub().handle_open(open);
                }
            }
            FrameType::ProxyData => {
                if let Some((conn_id, data)) = crate::protocol::decode_proxy_data(&frame.payload) {
                    crate::proxy::hub().handle_data(&conn_id, data);
                }
            }
            FrameType::ProxyClose => {
                if let Ok(c) = serde_json::from_slice::<crate::protocol::ProxyClose>(&frame.payload) {
                    crate::proxy::hub().handle_close(&c.conn_id);
                }
            }
            FrameType::ProxySync => {
                if let Ok(m) = serde_json::from_slice::<crate::protocol::ProxySync>(&frame.payload) {
                    crate::proxy::hub().on_peer_sync(m);
                    let _ = app.emit("proxy-peer-sync", crate::proxy::hub().snapshot());
                }
            }
            FrameType::Ping => {
                let _ = self.send(FrameType::Pong, Vec::new());
            }
            FrameType::Pong => {}
        }
    }

    fn begin_incoming(&mut self, app: &AppHandle, offer: FileOffer) {
        // 首次运行、或者用户把 .app 挪到别处时，下载目录可能还不存在。
        // create(true) 不会建父目录，不先建好就会连任务都登记不上。
        if let Err(e) = std::fs::create_dir_all(&self.download_dir) {
            let _ = app.emit(
                "error",
                serde_json::json!({ "message": format!("创建下载目录失败：{e}") }),
            );
            return;
        }
        let final_path = unique_path(&self.download_dir, &offer.name);
        // 先写到 <名字>.<随机>.part：没传完的文件不该以正式文件名出现在下载目录里，
        // 取消时也能干净地删掉，不会留下半截文件误导用户。
        // 带随机段是为了两次同名传输同时进行时不会抢同一个临时文件。
        let mut path = final_path.clone();
        let base = final_path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let part_name = format!("{base}.{}.part", crate::rand_suffix());
        path.set_file_name(part_name);
        let file = match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) => {
                let _ = app.emit(
                    "error",
                    serde_json::json!({ "message": format!("无法创建接收文件：{e}") }),
                );
                return;
            }
        };

        crate::logln!(
            "accept offer {} ({}B, mime {}) -> {:?}",
            offer.name,
            offer.size,
            offer.mime,
            path
        );
        let now = Instant::now();
        self.incoming.insert(
            offer.xfer_id.clone(),
            Incoming {
                name: offer.name.clone(),
                size: offer.size,
                mime: offer.mime.clone(),
                sha256: offer.sha256.clone(),
                final_path,
                path: path.clone(),
                file,
                done: 0,
                started: now,
                last_emit: now,
            },
        );

        let _ = self.send_ack(&offer.xfer_id, 0);
        let _ = app.emit(
            "transfer-progress",
            TransferProgress {
                xfer_id: offer.xfer_id,
                name: offer.name,
                size: offer.size,
                done: 0,
                speed: 0.0,
                eta: 0.0,
                dir: String::from("in"),
                // 先挂成「等待中」：真正开始收数据时再翻成「传输中」，
                // 否则对端一次发好几个文件时，排在后面的也会显示成正在传。
                status: String::from("等待中"),
            },
        );
    }

    fn on_chunk(&mut self, app: &AppHandle, payload: &[u8]) {
        let Some((meta, data)) = decode_chunk(payload) else {
            return;
        };

        let Some(inc) = self.incoming.get_mut(&meta.xfer_id) else {
            // 这条传输已经取消（或根本没建起来）：回一个「取消」让发送端立刻停手，
            // 否则它会把剩下的块全发完，而我们只能一块块丢掉。
            let _ = self.send_json(
                FrameType::FileCancel,
                &serde_json::json!({ "xfer_id": meta.xfer_id }),
            );
            return;
        };

        // 乱序或重复：请求从当前偏移重传
        if meta.offset != inc.done {
            let next = inc.done;
            let id = meta.xfer_id.clone();
            let _ = self.send_ack(&id, next);
            return;
        }

        if let Err(e) = inc.file.write_all(data) {
            let _ = app.emit(
                "error",
                serde_json::json!({ "message": format!("写入接收文件失败：{e}") }),
            );
            return;
        }
        inc.done += data.len() as u64;

        let now = Instant::now();
        let elapsed = now.duration_since(inc.started).as_secs_f64().max(0.001);
        let speed = inc.done as f64 / elapsed;
        let remain = (inc.size.saturating_sub(inc.done)) as f64;
        let eta = if speed > 0.0 { remain / speed } else { 0.0 };

        if now.duration_since(inc.last_emit).as_millis() >= 120 || inc.done >= inc.size {
            inc.last_emit = now;
            let _ = app.emit(
                "transfer-progress",
                TransferProgress {
                    xfer_id: meta.xfer_id.clone(),
                    name: inc.name.clone(),
                    size: inc.size,
                    done: inc.done,
                    speed,
                    eta,
                    dir: String::from("in"),
                    status: String::from("传输中"),
                },
            );
        }
    }

    fn finish_incoming(&mut self, app: &AppHandle, payload: &[u8]) {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(payload) else {
            return;
        };
        let Some(id) = v.get("xfer_id").and_then(|x| x.as_str()).map(String::from) else {
            return;
        };
        let Some(mut inc) = self.incoming.remove(&id) else {
            return;
        };

        let _ = inc.file.flush();
        drop(inc.file);

        let actual = sha256_file(&inc.path).unwrap_or_default();
        let ok = inc.sha256.is_empty() || actual.eq_ignore_ascii_case(&inc.sha256);

        if !ok {
            let _ = app.emit(
                "error",
                serde_json::json!({ "message": format!("{} 校验失败，请重传", inc.name) }),
            );
            let _ = std::fs::remove_file(&inc.path);
            let _ = app.emit(
                "transfer-progress",
                TransferProgress {
                    xfer_id: id.clone(),
                    name: inc.name.clone(),
                    size: inc.size,
                    done: inc.done,
                    speed: 0.0,
                    eta: 0.0,
                    dir: String::from("in"),
                    status: String::from("失败"),
                },
            );
            return;
        }

        // 校验通过才从 .part 改成正式文件名；失败已经删掉，不会留半截文件。
        if let Err(e) = std::fs::rename(&inc.path, &inc.final_path) {
            let _ = app.emit(
                "error",
                serde_json::json!({ "message": format!("{} 保存失败：{e}", inc.name) }),
            );
            let _ = std::fs::remove_file(&inc.path);
            return;
        }
        crate::logln!("saved {:?} ({} bytes)", inc.final_path, inc.done);

        let _ = app.emit(
            "transfer-done",
            TransferDone {
                xfer_id: id,
                name: inc.name.clone(),
                size: inc.size,
                mime: inc.mime.clone(),
                path: inc.final_path.to_string_lossy().to_string(),
                url: String::new(),
            },
        );
    }
}

/// 读线程：持续读取、解帧、派发给 Session。
pub fn spawn_reader(app: AppHandle, link: SharedLink, session: Arc<Mutex<Session>>) {
    std::thread::spawn(move || {
        let mut decoder = FrameDecoder::default();
        let mut buf = vec![0u8; 16 * 1024];

        // 设置读超时，让发送不必排队等满一个读周期
        if let Ok(mut guard) = link.lock() {
            let _ = guard.set_read_timeout(Some(Duration::from_millis(READ_TIMEOUT_MS)));
        }

        // 蓝牙链路拥塞时会偶发一次读错误，但链路本身没断。
        // 连续出错到一定次数再判定断开，否则代理一跑满就掉线。
        let mut read_errors = 0u32;

        loop {
            // 非阻塞读 + try_lock：持锁时间只有一次 recv 的微秒级，
            // 发送端（UI 命令）不会被读线程长期堵住。
            let mut chunk: Option<Vec<u8>> = None;
            let mut stop = false;

            match link.try_lock() {
                Ok(mut guard) => match guard.read_now(&mut buf) {
                    Ok(0) => stop = true, // 对端关闭
                    Ok(n) => chunk = Some(buf[..n].to_vec()),
                    Err(e)
                        if e.kind() == std::io::ErrorKind::TimedOut
                            || e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => {
                        read_errors += 1;
                        crate::logln!("read error ({read_errors}): {e}");
                        if read_errors >= 8 {
                            stop = true;
                        } else {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                },
                Err(std::sync::TryLockError::WouldBlock) => {}
                Err(std::sync::TryLockError::Poisoned(_)) => stop = true,
            }

            if stop {
                break;
            }
            if chunk.is_some() {
                read_errors = 0;
            }

            let mut progressed = false;
            if let Some(data) = chunk {
                progressed = true;
                crate::logln!("recv {}B", data.len());
                let mut first_err: Option<String> = None;
                for res in decoder.push(&data) {
                    match res {
                        Ok(frame) => {
                            crate::logln!(
                                "frame {:?} payload={}B",
                                frame.kind,
                                frame.payload.len()
                            );
                            if let Ok(mut s) = session.lock() {
                                s.handle_frame(&app, frame);
                            }
                        }
                        Err(e) => {
                            if first_err.is_none() {
                                crate::logln!("decode error: {e:?}");
                                first_err = Some(format!("{e:?}"));
                            }
                        }
                    }
                }
                // 字节流错位时会连续报错，提示按 3 秒限流，避免把界面刷满。
                if let Some(e) = first_err {
                    static LAST_ERR_MS: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let now = unix_ms();
                    if now.saturating_sub(LAST_ERR_MS.load(std::sync::atomic::Ordering::SeqCst))
                        > 3000
                    {
                        LAST_ERR_MS.store(now, std::sync::atomic::Ordering::SeqCst);
                        let _ = app.emit(
                            "error",
                            serde_json::json!({
                                "message": format!("协议错误：{e}，正在重新对齐数据流")
                            }),
                        );
                    }
                }
            }

            if !progressed {
                // 没读到数据：让出 CPU，同时确认会话仍是自己的
                std::thread::sleep(Duration::from_millis(2));
                let still_current = session
                    .lock()
                    .map(|s| s.link.as_ref().is_some_and(|l| Arc::ptr_eq(l, &link)))
                    .unwrap_or(false);
                if !still_current {
                    return;
                }
            }
        }

        crate::logln!("reader exit, close link");
        // 关键：对端断开（或本端读到 EOF）时必须真正把链路关掉。
        // Windows 的 conn 是裸 socket，不 close 就一直占着 RFCOMM 通道 12，
        // 本机之后 bind 会一直报「地址已被占用」，只能重启应用才能恢复。
        let still_current = session
            .lock()
            .map(|s| s.link.as_ref().is_some_and(|l| Arc::ptr_eq(l, &link)))
            .unwrap_or(false);
        if still_current {
            if let Ok(mut s) = session.lock() {
                // detach 会先让写线程退出，再交还 link 去 close，
                // 否则写线程可能正持着锁往一个已经关闭的 socket 里写。
                s.detach_link();
                s.peer = None;
                s.sync_enabled = false;
            }
            if let Ok(mut guard) = link.lock() {
                guard.close();
            }
            crate::proxy::hub().set_online(false);
            let _ = app.emit("peer-disconnected", serde_json::json!({}));
        }
    });
}

// ---------- 工具 ----------

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn local_peer_id() -> String {
    format!("{}-{}", std::process::id(), unix_ms())
}

/// 收到的文件默认落在 exe 同级的 `BlueLink/downloads/`，不碰用户其它目录。
pub fn default_download_dir() -> PathBuf {
    crate::logger::base_dir().join("downloads")
}

fn unique_path(dir: &PathBuf, name: &str) -> PathBuf {
    let safe = sanitize_name(name);
    let mut path = dir.join(&safe);
    if !path.exists() {
        return path;
    }
    let (stem, ext) = match safe.rfind('.') {
        Some(i) => (safe[..i].to_string(), safe[i..].to_string()),
        None => (safe.clone(), String::new()),
    };
    for i in 1..1000 {
        path = dir.join(format!("{stem} ({i}){ext}"));
        if !path.exists() {
            return path;
        }
    }
    path
}

/// 去掉路径分隔符与相对路径片段，防止对端用文件名做目录穿越
fn sanitize_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("file");
    let cleaned: String = base
        .chars()
        .map(|c| if c == '\0' || c == ':' { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        String::from("file")
    } else {
        trimmed.to_string()
    }
}

fn sha256_file(path: &std::path::Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_blocks_traversal() {
        assert_eq!(sanitize_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_name("C:\\Users\\a.txt"), "a.txt");
        assert_eq!(sanitize_name("..."), "file");
    }

    #[test]
    fn unique_path_adds_suffix() {
        let dir = std::env::temp_dir().join("bl-test");
        let _ = fs::create_dir_all(&dir);
        let p1 = dir.join("dup.txt");
        let _ = fs::write(&p1, b"x");
        let p2 = unique_path(&dir, "dup.txt");
        assert_ne!(p1, p2);
        assert!(p2.to_string_lossy().contains("(1)"));
        let _ = fs::remove_file(&p1);
    }
}
