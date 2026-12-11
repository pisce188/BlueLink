//! BlueLink 核心库。
//!
//! 模块划分：
//! - protocol：线协议帧编解码（平台无关，有单元测试）
//! - transport：蓝牙抽象 trait
//! - transport_mac / transport_win：平台 RFCOMM 实现
//! - session：连接上的收发、文件接收、输入同步转发

pub mod clipboard;
pub mod input;
pub mod protocol;
pub mod proxy;
pub mod logger;
pub mod session;
pub mod transport;

#[cfg(target_os = "macos")]
pub mod transport_mac;
#[cfg(target_os = "windows")]
pub mod transport_win;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;

use crate::protocol::{encode_chunk, FileChunk, FileOffer, FrameType};
use crate::session::{spawn_reader, unix_ms, Session, SharedLink};
use crate::transport::{Link, RemoteDevice, Transport};

#[derive(Serialize)]
pub struct AppInfo {
    pub name: &'static str,
    pub version: &'static str,
    pub platform: &'static str,
    pub protocol_version: u32,
    /// 当前实际使用的文件保存目录
    pub download_dir: String,
    /// 运行日志的绝对路径
    pub log_path: String,
}

pub struct AppState {
    pub transport: Arc<dyn Transport>,
    pub session: Arc<Mutex<Session>>,
}

fn lock_err() -> String {
    String::from("内部状态已损坏")
}

// ---------- 基础信息 ----------

#[tauri::command]
fn app_info(state: State<'_, AppState>) -> AppInfo {
    let download_dir = state
        .session
        .lock()
        .map(|s| s.download_dir.to_string_lossy().into_owned())
        .unwrap_or_else(|_| {
            crate::session::default_download_dir()
                .to_string_lossy()
                .into_owned()
        });
    AppInfo {
        name: "BlueLink",
        version: env!("CARGO_PKG_VERSION"),
        platform: state.transport.platform(),
        protocol_version: 1,
        download_dir,
        log_path: logger::log_file().to_string_lossy().into_owned(),
    }
}

#[tauri::command]
async fn discover_devices(state: State<'_, AppState>) -> Result<Vec<RemoteDevice>, String> {
    state.transport.discover().map_err(|e| e.to_string())
}

// ---------- 连接 ----------

#[tauri::command]
async fn connect_peer(
    state: State<'_, AppState>,
    app: AppHandle,
    address: String,
    nickname: String,
) -> Result<serde_json::Value, String> {
    let target = RemoteDevice {
        address: address.clone(),
        name: address.clone(),
        // 用户主动点了「连接」：以已配对处理，真未配对时下面 connect 会给出明确错误
        paired: true,
    };

    let link: Box<dyn Link> = state
        .transport
        .connect(&target)
        .map_err(|e| format!("连接失败：{e}"))?;

    let shared: SharedLink = Arc::new(Mutex::new(link));

    {
        let mut s = state.session.lock().map_err(|_| lock_err())?;
        s.attach_link(shared.clone());
        s.peer = Some(target.clone());
        s.nickname = nickname;
        s.send_hello().map_err(|e| format!("握手失败：{e}"))?;
    }

    proxy::hub().set_online(true);
    spawn_reader(app, shared, state.session.clone());

    Ok(serde_json::json!({
        "ok": true,
        "peer": { "name": target.name, "address": target.address }
    }))
}

#[tauri::command]
async fn listen_peer(
    state: State<'_, AppState>,
    app: AppHandle,
    nickname: Option<String>,
) -> Result<(), String> {
    let transport = state.transport.clone();
    let session = state.session.clone();

    if let Some(n) = nickname {
        if let Ok(mut s) = state.session.lock() {
            if !n.trim().is_empty() {
                s.nickname = n;
            }
        }
    }

    // 重新等待前先关掉旧连接与旧监听：对端被强杀时通道可能还没释放，
    // 不清理会让新连接永远等不到（表现为「无法再次等待连接」或「地址已被占用」）。
    transport.cancel_accept();
    {
        if let Ok(mut s) = session.lock() {
            if let Some(old) = s.link.take() {
                if let Ok(mut guard) = old.lock() {
                    guard.close();
                }
            }
            s.peer = None;
            s.sync_enabled = false;
        }
    }

    std::thread::spawn(move || match transport.accept() {
        Ok(link) => {
            let peer = link.peer().clone();
            let shared: SharedLink = Arc::new(Mutex::new(link));
            {
                if let Ok(mut s) = session.lock() {
                    s.attach_link(shared.clone());
                    s.peer = Some(peer.clone());
                    let _ = s.send_hello();
                }
            }
            let _ = app.emit(
                "peer-connected",
                serde_json::json!({ "name": peer.name, "platform": "" }),
            );
            proxy::hub().set_online(true);
            spawn_reader(app, shared, session);
        }
        Err(e) => {
            let msg = e.to_string();
            // 主动取消监听（用户点了断开 / 重新等待）会让阻塞中的 accept 报错，
            // 这不是故障，不该弹给用户。
            let cancelled = msg.contains("10038")
                || msg.contains("NOTSOCK")
                || msg.contains("not a socket")
                || msg.contains("已取消")
                || msg.contains("Operation aborted");
            if cancelled {
                logln!("accept cancelled: {msg}");
            } else {
                let _ = app.emit(
                    "error",
                    serde_json::json!({ "message": format!("等待连接失败：{msg}") }),
                );
            }
        }
    });

    Ok(())
}

#[tauri::command]
async fn disconnect(state: State<'_, AppState>) -> Result<(), String> {
    input::set_enabled(false, "out");
    proxy::hub().set_online(false);
    // 断开时把还在等待的监听一起停掉：Windows 的监听套接字会一直占着
    // 通道 12，不关的话对端再连会报「地址已被占用」。
    state.transport.cancel_accept();
    {
        let mut s = state.session.lock().map_err(|_| lock_err())?;
        if let Some(link) = s.detach_link() {
            if let Ok(mut guard) = link.lock() {
                guard.close();
            }
        }
        s.peer = None;
        s.sync_enabled = false;
    }
    Ok(())
}

// ---------- 文本 ----------

#[tauri::command]
async fn send_text(state: State<'_, AppState>, body: String) -> Result<(), String> {
    let s = state.session.lock().map_err(|_| lock_err())?;
    s.send_text(&body).map_err(|e| e.to_string())
}

// ---------- 文件 ----------

#[tauri::command]
async fn file_offer(
    state: State<'_, AppState>,
    name: String,
    size: u64,
    mime: String,
    sha256: String,
) -> Result<serde_json::Value, String> {
    let xfer_id = format!("x-{}-{}", unix_ms(), rand_suffix());
    let log_name = name.clone();
    let offer = FileOffer {
        xfer_id: xfer_id.clone(),
        name,
        size,
        sha256,
        mime,
    };
    let s = state.session.lock().map_err(|_| lock_err())?;
    logln!(
        "file_offer {} {}B link={} backlog={}B",
        &log_name,
        size,
        s.is_connected(),
        s.backlog()
    );
    s.send_json(FrameType::FileOffer, &offer)
        .map_err(|e| format!("发送文件提议失败：{e}"))?;
    Ok(serde_json::json!({ "xferId": xfer_id }))
}

#[tauri::command]
async fn file_chunk(
    state: State<'_, AppState>,
    app: AppHandle,
    xfer_id: String,
    index: u64,
    offset: u64,
    data: Vec<u8>,
) -> Result<(), String> {
    // 背压：发送队列如果只是把数据排进去，前端会以为"发完了"，
    // 进度条跑得比链路快得多，实际还有一大堆积压在内存里。
    // 这里等到队列消化到阈值以下再收下一块，前端的循环就被真实速率限住了。
    let mut waited = 0u32;
    loop {
        let backlog = state.session.lock().map(|s| s.backlog()).unwrap_or(0);
        if backlog < 2 * 1024 * 1024 {
            break;
        }
        // 最多等 2 秒：背压是为了别把内存撑爆，不是为了死等。
        // 等太久的话，对端点暂停/取消后这边还在原地干等，看起来像命令没生效。
        if waited >= 200 {
            crate::logln!("file_chunk 等队列超时，积压 {backlog}B");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        waited += 1;
    }

    let meta = FileChunk {
        xfer_id: xfer_id.clone(),
        index,
        offset,
    };
    let payload = encode_chunk(&meta, &data);
    let s = state.session.lock().map_err(|_| lock_err())?;
    s.send(FrameType::FileChunk, payload)
        .map_err(|e| format!("发送数据块失败：{e}"))?;
    drop(s);

    let _ = app.emit(
        "transfer-progress",
        serde_json::json!({
            "xferId": xfer_id,
            "done": offset + data.len() as u64,
            "dir": "out",
            "status": "传输中",
        }),
    );
    Ok(())
}

#[tauri::command]
async fn file_finish(state: State<'_, AppState>, xfer_id: String) -> Result<(), String> {
    // 等积压真正发完再发 FileDone：否则前端已经显示"完成"，
    // 对端还在慢慢收——用户看到的进度和实际传输完全是两回事。
    let mut waited = 0u32;
    loop {
        let backlog = state.session.lock().map(|s| s.backlog()).unwrap_or(0);
        if backlog < 128 * 1024 {
            break;
        }
        if waited >= 600 {
            crate::logln!("file_finish 等队列超时，积压 {backlog}B");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        waited += 1;
    }
    let s = state.session.lock().map_err(|_| lock_err())?;
    s.send_json(
        FrameType::FileDone,
        &serde_json::json!({ "xfer_id": xfer_id }),
    )
    .map_err(|e| format!("结束传输失败：{e}"))
}

/// 手动设定大流量上限。0 = 交给自动检测，1 = 不限速，>1 = 字节/秒。
/// 会把选择广播给对端，两端取较小者，保证节奏一致。
#[tauri::command]
async fn set_link_rate(
    state: State<'_, AppState>,
    rate: u64,
) -> Result<serde_json::Value, String> {
    let mut s = state.session.lock().map_err(|e| e.to_string())?;
    s.own_rate = rate;
    let (others, effective) = s.apply_rate();
    let _ = s.send_json(
        crate::protocol::FrameType::LinkInfo,
        &crate::protocol::LinkInfo {
            others: s.own_others,
            rate,
        },
    );
    logln!("[link] manual rate={rate} effective={effective}B/s");
    Ok(serde_json::json!({
        "others": others,
        "rate": effective,
        "own": rate,
    }))
}

#[tauri::command]
async fn cancel_transfer(state: State<'_, AppState>, xfer_id: String) -> Result<(), String> {
    let mut s = state.session.lock().map_err(|_| lock_err())?;
    if s.is_connected() {
        let _ = s.send_json(
            FrameType::FileCancel,
            &serde_json::json!({ "xfer_id": xfer_id }),
        );
    }
    let _ = s.cancel_incoming(&xfer_id);
    logln!("cancel_transfer {xfer_id}");
    Ok(())
}

/// 暂停/继续一个传输，并把状态同步给对端。两端都能发起，也都会收到。
/// 浏览器里按下粘贴时，剪贴板里的内容不一定是 `image/*` 的 file item：
/// 复制图片文件得到的是文件列表，复制位图得到的是 bitmap 格式，
/// WebView 都可能拿不到。前端兜底走这里，由系统剪贴板直接读。
#[tauri::command]
fn read_clipboard_image() -> Option<String> {
    use base64::Engine as _;
    let img = crate::clipboard::read_image_png()?;
    if img.len() > 8 * 1024 * 1024 {
        return None;
    }
    Some(base64::engine::general_purpose::STANDARD.encode(&img))
}

#[tauri::command]
async fn pause_transfer(
    state: State<'_, AppState>,
    xfer_id: String,
    paused: bool,
) -> Result<(), String> {
    let s = state.session.lock().map_err(|_| lock_err())?;
    if s.is_connected() {
        let kind = if paused {
            FrameType::FilePause
        } else {
            FrameType::FileResume
        };
        s.send_json(kind, &serde_json::json!({ "xfer_id": xfer_id }))
            .map_err(|e| e.to_string())?;
    }
    logln!("pause_transfer {xfer_id} paused={paused}");
    Ok(())
}

// ---------- 输入同步 ----------

fn capture_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "采集权限未授予：系统设置 → 隐私与安全性 → 辅助功能 / 输入监控，勾选 BlueLink 后重启应用"
    } else {
        "输入钩子安装失败：确认应用未被安全软件拦截，然后重启应用"
    }
}

#[tauri::command]
async fn set_input_sync(
    state: State<'_, AppState>,
    enabled: bool,
    direction: Option<String>,
    side: Option<String>,
) -> Result<(), String> {
    let side = side.unwrap_or_else(|| "right".to_string());
    let direction = direction.unwrap_or_else(|| "both".to_string());
    // 双向同步：只要开启就需要本地采集层可用（本机要能采集，也要能注入）
    if enabled && !input::capture_ok() {
        return Err(capture_hint().to_string());
    }
    {
        input::set_side(&side);
        input::set_enabled(enabled, "both");
    }
    {
        let mut s = state.session.lock().map_err(|_| lock_err())?;
        s.sync_enabled = enabled;
        s.sync_dir = direction.clone();
        s.sync_side = side.clone();
        if s.is_connected() {
            // 对端的“本机方位”与本地相反：本机右侧 = 对方左侧
            let peer_side = match side.as_str() {
                "left" => "right",
                "right" => "left",
                "top" => "bottom",
                "bottom" => "top",
                _ => "left",
            };
            let _ = s.send_json(
                FrameType::InputCtrl,
                &serde_json::json!({
                    "enabled": enabled,
                    "direction": "both",
                    "side": peer_side,
                }),
            );
        }
    }
    Ok(())
}

// ---------- 设置 ----------

// ---------- 代理 ----------

#[tauri::command]
fn proxy_list() -> serde_json::Value {
    proxy::hub().snapshot()
}

#[tauri::command]
async fn proxy_save(state: State<'_, AppState>, entry: protocol::ProxyEntry) -> Result<serde_json::Value, String> {
    let saved = proxy::hub().upsert(entry);
    logln!("proxy_save {} -> {}:{} ({})", saved.label, saved.host, saved.port, saved.kind);
    // 列表变了立刻同步给对端展示
    let _ = &state;
    Ok(proxy::hub().snapshot())
}

#[tauri::command]
async fn proxy_delete(id: String) -> Result<serde_json::Value, String> {
    proxy::hub().remove(&id);
    logln!("proxy_delete {id}");
    Ok(proxy::hub().snapshot())
}

#[tauri::command]
async fn proxy_set_enabled(enabled: bool) -> Result<serde_json::Value, String> {
    proxy::hub().set_enabled(enabled);
    logln!("proxy_set_enabled {enabled}");
    Ok(proxy::hub().snapshot())
}

#[tauri::command]
async fn proxy_save_listener(
    listener: proxy::Listener,
) -> Result<serde_json::Value, String> {
    let saved = proxy::hub().upsert_listener(listener)?;
    logln!(
        "proxy_save_listener 127.0.0.1:{} mode={} target={:?}",
        saved.port,
        saved.mode,
        saved.target
    );
    Ok(proxy::hub().snapshot())
}

#[tauri::command]
async fn proxy_delete_listener(id: String) -> Result<serde_json::Value, String> {
    proxy::hub().remove_listener(&id);
    logln!("proxy_delete_listener {id}");
    Ok(proxy::hub().snapshot())
}

#[tauri::command]
async fn proxy_set_listener_enabled(
    id: String,
    enabled: bool,
) -> Result<serde_json::Value, String> {
    proxy::hub().set_listener_enabled(&id, enabled);
    logln!("proxy_set_listener_enabled {id} = {enabled}");
    Ok(proxy::hub().snapshot())
}

#[tauri::command]
fn proxy_status() -> serde_json::Value {
    proxy::hub().snapshot()
}

#[tauri::command]
async fn save_settings(
    state: State<'_, AppState>,
    nickname: Option<String>,
    download_dir: Option<String>,
) -> Result<(), String> {
    let mut s = state.session.lock().map_err(|_| lock_err())?;
    if let Some(n) = nickname {
        if !n.trim().is_empty() {
            s.nickname = n;
        }
    }
    if let Some(d) = download_dir {
        if !d.trim().is_empty() {
            let p = PathBuf::from(d);
            let _ = std::fs::create_dir_all(&p);
            s.download_dir = p;
        }
    }
    Ok(())
}

#[tauri::command]
async fn pick_download_dir(app: AppHandle) -> Result<Option<String>, String> {
    // 原生目录选择框：dialog 插件在 macOS 上会阻塞主线程，所以放到命令线程里等回调。
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    app.dialog().file().pick_folder(move |picked| {
        let s = picked.map(|p| p.to_string());
        let _ = tx.send(s);
    });
    let picked = rx
        .recv_timeout(std::time::Duration::from_secs(300))
        .map_err(|_| String::from("目录选择超时"))?;
    logln!("pick_download_dir -> {:?}", picked);
    Ok(picked)
}

#[tauri::command]
fn log_path() -> String {
    logger::log_file().to_string_lossy().into_owned()
}

#[tauri::command]
fn open_path(path: String) -> Result<(), String> {
    let p = PathBuf::from(&path);
    if !p.exists() {
        return Err(String::from("文件不存在"));
    }

    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(&p).spawn();

    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("explorer").arg(&p).spawn();

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let result: std::io::Result<std::process::Child> = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "unsupported platform",
    ));

    result.map(|_| ()).map_err(|e| e.to_string())
}

fn rand_suffix() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{n:x}")
}

pub fn run() {
    logger::init();
    logln!("run(): 平台 {}", std::env::consts::OS);
    let transport: Arc<dyn Transport> = Arc::from(transport::platform_transport());
    let platform = transport.platform();

    let state = AppState {
        transport,
        session: Arc::new(Mutex::new(Session::new(platform))),
    };

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            app_info,
            discover_devices,
            connect_peer,
            listen_peer,
            disconnect,
            send_text,
            file_offer,
            file_chunk,
            file_finish,
            cancel_transfer,
            set_link_rate,
            read_clipboard_image,
            pause_transfer,
            set_input_sync,
            proxy_list,
            proxy_save,
            proxy_delete,
            proxy_set_enabled,
            proxy_save_listener,
            proxy_delete_listener,
            proxy_set_listener_enabled,
            proxy_status,
            save_settings,
            pick_download_dir,
            log_path,
            open_path,
        ])
        .setup(|app| {
            // 输入同步：采集线程把事件交给这里，再经当前会话发往对端
            {
                let (tx, rx) = std::sync::mpsc::channel::<input::InputEvent>();
                input::start_capture(tx);
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    let session = {
                        let st = handle.state::<AppState>();
                        st.session.clone()
                    };
                    for ev in rx {
                        if let Ok(s) = session.lock() {
                            if s.is_connected() {
                                let _ = s.send_json(FrameType::InputEvent, &ev);
                            }
                        }
                    }
                });
            }
            // 代理隧道：代理模块要发帧时，经当前会话写出去
            {
                let handle = app.handle().clone();
                proxy::hub().set_app(handle.clone());
                let session = {
                    let st = handle.state::<AppState>();
                    st.session.clone()
                };
                // 让代理的读线程能看到发送队列积压，积压太多就先停一停
                {
                    let s2 = session.clone();
                    proxy::hub().set_backlog(std::sync::Arc::new(move || {
                        s2.lock().map(|s| s.backlog()).unwrap_or(0)
                    }));
                }
                proxy::hub().set_sink(Box::new(move |kind, payload| {
                    if let Ok(s) = session.lock() {
                        if s.is_connected() {
                            let _ = s.send(kind, payload);
                        }
                    }
                }));
                // 按配置把本地入口端口全部拉起来（默认就有一条 18080）
                // Windows：Tauri 的拖放处理会关掉 WebView2 的外部拖放，
        // 即使把 dragDropEnabled 设成 false，也要显式打开一次才可靠。
        #[cfg(target_os = "windows")]
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.with_webview(|wv| unsafe {
                use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Controller4;
                use windows_core::Interface;
                match wv.controller().cast::<ICoreWebView2Controller4>() {
                    Ok(c) => {
                        let _ = c.SetAllowExternalDrop(true);
                        crate::logln!("[win] AllowExternalDrop(true)");
                    }
                    Err(e) => crate::logln!("[win] AllowExternalDrop 设置失败: {e}"),
                }
            });
        }

        // 带宽预算：同一个蓝牙控制器上，键鼠/耳机和我们的 RFCOMM 抢时隙。
        // 每 5 秒看一眼还连着几个其它设备，据此给大流量设上限。
        {
            let sess = {
                let st = handle.state::<AppState>();
                st.session.clone()
            };
            let app2 = handle.clone();
            std::thread::spawn(move || {
                let mut last: usize = usize::MAX;
                loop {
                    let peer_addr = sess
                        .lock()
                        .ok()
                        .and_then(|s| s.peer.as_ref().map(|p| p.address.clone()));
                    let others = match peer_addr.as_deref() {
                        Some(a) => crate::transport::connected_others(a),
                        None => 0,
                    };
                    // 每轮都广播，而不是「变了才发」：连接建立的那一刻
                    // 检测结果往往还没出来（甚至是连接前算的 0），变了才发
                    // 会让对端永远停在旧值上，限速就落不下去。
                    if let Ok(mut s) = sess.lock() {
                        s.own_others = others as u32;
                        let (effective, rate) = s.apply_rate();
                        if s.link.is_some() {
                            let _ = s.send_json(
                                crate::protocol::FrameType::LinkInfo,
                                &crate::protocol::LinkInfo {
                                    others: others as u32,
                                    rate: s.own_rate,
                                },
                            );
                        }
                        let _ = app2.emit(
                            "link-budget",
                            serde_json::json!({ "others": effective, "rate": rate }),
                        );
                        if others != last {
                            last = others;
                            logln!(
                                "[link] own={} peer={} -> limit {}B/s",
                                others,
                                s.peer_others,
                                rate
                            );
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_secs(5));
                }
            });
        }

        #[cfg(target_os = "macos")]
        crate::input::spawn_inject_watch();

        proxy::hub().apply_listeners();
            }
            // 托盘常驻：关窗只是隐藏，真正退出走托盘菜单
            let show = tauri::menu::MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
            let quit = tauri::menu::MenuItem::with_id(app, "quit", "退出 BlueLink", true, None::<&str>)?;
            let menu = tauri::menu::Menu::with_items(app, &[&show, &quit])?;

            let mut tray = tauri::tray::TrayIconBuilder::with_id("main")
                .tooltip("BlueLink")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => reveal_main(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        reveal_main(tray.app_handle());
                    }
                });

            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                // 点关闭 = 隐藏到托盘，进程继续跑（保持蓝牙连接与文件传输）
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building BlueLink");

    app.run(|app, event| {
        // macOS 上点 Dock 图标 / 重新激活时把窗口找回来（Reopen 仅 macOS 有）
        #[cfg(target_os = "macos")]
        {
            if let tauri::RunEvent::Reopen { .. } = event {
                reveal_main(app);
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (app, event);
        }
    });
}

/// 从托盘或 Dock 唤回主窗口。
fn reveal_main(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
    }
}
