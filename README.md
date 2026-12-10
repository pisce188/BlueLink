# BlueLink

基于蓝牙的双人局域聊天室，Windows 与 macOS 对等互通：文本聊天、图片/视频/任意文件传输（不限大小，分块 + 断点续传 + SHA-256 校验），并可选开启鼠标键盘同步。

| 文档 | 内容 |
|---|---|
| [docs/PLAN.md](docs/PLAN.md) | 规划方案：范围、选型、协议、里程碑、已确认决策 |
| [docs/MAC_POC.md](docs/MAC_POC.md) | Mac 晚间 RFCOMM 实测清单（含授权与排错） |
| [docs/WINDOWS_BUILD.md](docs/WINDOWS_BUILD.md) | 在 macOS 上交叉编译 Windows 便携版 |
| [docs/MACOS_BUILD.md](docs/MACOS_BUILD.md) | 手工组装 `.app`、签名与权限 |
| [docs/screenshots/](docs/screenshots/) | 界面截图（连接页 / 聊天页 / 设置 / 同步开启） |
| [design/index.html](design/index.html) | 早期静态原型 |

## 当前状态

| 部分 | 状态 |
|---|---|
| 前端 UI（连接页 + 五页签：聊天室 / 传输队列 / 输入同步 / 代理配置 / 设置） | ✅ 完成，浏览器验证通过 |
| 协议层（帧编解码 + 分块） | ✅ 完成，3 个单测通过 |
| 会话层（收发、文件接收、校验） | ✅ 完成，2 个单测通过 |
| Tauri 命令（13 个）与事件 | ✅ 完成 |
| 编译与启动 | ✅ `cargo build` 通过，应用可启动 |
| 托盘常驻 | ✅ 关闭窗口只隐藏到托盘，托盘右键「退出 BlueLink」才真正结束进程 |
| 命令异步化 | ✅ 10 个阻塞命令（连接/发送/文件/同步）改为 async，不再卡住窗口 |
| macOS 蓝牙（IOBluetooth RFCOMM） | ✅ 已实现并编译通过；待真机连通性验证（需先授权蓝牙） |
| Windows 蓝牙（Winsock AF_BTH） | ✅ 已实现，交叉编译通过；待真机验证 |
| 传输队列操作（暂停 / 取消 / 删除 / 清理已完成） | ✅ 完成 |
| 输入同步（双向采集 + 注入 + 鼠标穿越 + 剪贴板） | ✅ 双端实现，待真机联调（需系统辅助权限） |
| 网络代理隧道（入口端口 → 蓝牙 → 对端出网） | ✅ 双端实现，8 个单测通过；未连接时返回 503 |
| Windows 便携 exe（交叉编译） | ✅ `cargo xwin build` 产出，见 [docs/WINDOWS_BUILD.md](docs/WINDOWS_BUILD.md) |
| macOS `.app`（arm64） | ✅ 手工组装 + ad-hoc 签名，见 [docs/MACOS_BUILD.md](docs/MACOS_BUILD.md) |
| 打包安装器（msi/dmg） | ⏳ 待 M4 |

## 架构

Tauri 2：Rust 后端 + 原生 TypeScript 前端（无框架、无构建步骤）。

```
ui/                    前端，直接加载 index.html
  index.html           结构
  styles.css           主题与布局
  app.js               状态机、mock、Tauri 调用
src-tauri/src/
  protocol.rs          帧协议（编解码 + FrameDecoder + 3 个单测）
  transport.rs         Transport / Link trait
  transport_mac.rs     macOS IOBluetooth RFCOMM（objc2 + msg_send）
  transport_win.rs     Windows Winsock AF_BTH（windows-sys）
  session.rs           连接上的收发、文件接收、哈希校验、读线程
  input.rs             输入同步：状态中枢 + 平台分发
  input_mac.rs         CGEventTap 采集 / CGEventPost 注入
  input_win.rs         低级钩子采集 / SendInput 注入
  logger.rs            文件日志
  lib.rs               AppState + Tauri 命令与托盘
docs/
design/
```

蓝牙层通过 `Transport` trait 隔离，两个平台实现同一组方法：

```rust
trait Transport: Send + Sync {
    fn discover(&self) -> io::Result<Vec<RemoteDevice>>;
    fn connect(&self, target: &RemoteDevice) -> io::Result<Box<dyn Link>>;
    fn accept(&self) -> io::Result<Box<dyn Link>>;
    fn platform(&self) -> &'static str;
}
```

## 数据放在哪

所有运行时文件都收在**可执行文件同级**的目录里，不往用户主目录写：

| 平台 | 目录 | 内容 |
|---|---|---|
| Windows | `BlueLink\` | `downloads\` 收到的文件、`logs\bluelink.log`、`proxies.json` 代理配置 |
| macOS | `BlueLink.data/` | 同上（二进制常叫 `bluelink`，大小写不敏感的卷会与 `BlueLink/` 同名，故加后缀） |

设置页显示的是**实际生效的绝对路径**；目录不可写时（例如 macOS 把 `.app` 装进 `/Applications`）才会回退到临时目录，界面上会如实反映。

## 输入同步

两端都装了采集与注入层：

- 位移按两台机器的屏幕比例换算（分辨率/缩放不同时也跟手），移动事件节流到约 125 Hz。

- **Windows**：`SetWindowsHookEx(WH_MOUSE_LL / WH_KEYBOARD_LL)` 采集，`SendInput` 注入。
- **macOS**：`CGEventTap` 采集，`CGEventPost` 注入；需要「系统设置 → 隐私与安全性 → 辅助功能」与「输入监控」两项授权。

同步是**双向对等**的：没有「主控 / 被控」之分。开启后两端都能把鼠标推向对方所在的一侧（输入同步页的九宫格）接管对方，滑回本机屏幕边缘就收回；键盘与剪贴板两个方向同时生效。

实现要点：

- 采集期间本机光标被隐藏并**钉在屏幕中心**，靠「位移 → 立刻搬回中心」持续拿到干净的相对位移，所以不会在屏幕边缘抖动。
- 注入到本机的事件带标记，采集层按标记放行，不会两端来回反弹。
- 最近 400ms 内收到对方事件时，本机不抢光标，避免两端互拽。
- `Esc` 连按三次紧急停止并释放光标。
- 光标交给对方期间，`Win` 键也会转发过去（在 mac 上对应 `Command`），不会在本机弹开始菜单；`Alt+Tab` 仍留给本机，避免把自己锁在对面。

### 传输控制

暂停 / 继续 / 取消两端都能发起，并会同步到对端（`FilePause` / `FileResume` / `FileCancel`）。对端暂停时本机发送循环会自动停下，界面显示「对方已暂停」；对端取消时立刻停手并标记。

接收中的文件先写成 `<名字>.part`，校验通过才改成正式文件名：

- **暂停**保留 `.part`，续传接着写；
- **取消**直接删掉 `.part`，不会在下载目录留下半截文件（取消本来也不支持续传）；
- 校验失败同样删除，不保留坏文件。

## 链路稳定性

蓝牙是半双工、带宽只有 100–250 KB/s，所以发送侧做了三件事：

- **单写线程 + 队列**：所有帧进 `Outbox` 排队，由唯一的写线程写 socket，避免多线程写同一通道把帧切碎。
- **输入优先**：鼠标/键盘/控制帧走独立的优先队列，代理和文件的大流量压不到它们后面。
- **断开前排空**：断开连接时先等队列写完（最多 1 秒）再关通道，对端不会收到半帧。

接收侧的解码器在遇到 CRC 错误时不再清空整个缓冲，而是逐字节滑动重新对齐，一个坏帧不会让后续内容全部失效。

## 网络代理

每台机器可以开若干个**入口端口**，把浏览器或其它程序的 HTTP 代理指向它，请求就会经蓝牙送到对端，由对端出网：

```
浏览器 → 127.0.0.1:18080 ──蓝牙──▶ 对方 BlueLink ──▶ 目标地址
```

出口有两种：

| 出口 | 含义 |
|---|---|
| 经对方直连出网 | 用对端自己的网络直连，不套任何代理。默认端口 `18080` 就是它 |
| 经对方指定代理 | 对端用它「本机代理」列表里的那条代理出去（HTTP / HTTPS / SOCKS4 / SOCKS5） |

两台机器的 `18080` 互为出口：你连自己的 `18080`，流量从对方的网络出去；连对方的 `18080`，流量从你的网络出去。想走对方的某条代理，就在本机新增一个端口（例如 `18081`）并绑定对方清单里的条目。

- 「本机代理」列表是**给对方绑定用**的；关掉卡片右上角的开关，对方发来的借用请求一律拒绝。
- 端口只监听 `127.0.0.1`，不对外网开放。
- 未连上对方时入口端口直接返回 `503`，不会把客户端挂在那里。
- 支持普通 HTTP（绝对 URI 会被改写成路径）与 `CONNECT`（HTTPS 隧道）；SOCKS4/5 只作为上游使用。
- 配置存在 `<应用目录>/BlueLink/proxies.json`，默认入口是 `18080`。

## 开发

```bash
# 协议与会话单测（不需要蓝牙硬件）
cd src-tauri && cargo test

# 运行应用（前端是静态目录，不需要 dev server，也不需要 tauri-cli）
cargo run

# 打包安装包（需要 tauri-cli）
npm install -g @tauri-apps/cli@2 && cargo tauri build

# 只预览前端（浏览器模式，使用 mock 数据）
python3 -m http.server 8791 --bind 127.0.0.1
# 打开 http://127.0.0.1:8791/ui/index.html
```

前端在非 Tauri 环境下自动走 `mockInvoke`，可独立预览全部界面与交互。

## 前端与后端契约

命令：`app_info`、`discover_devices`、`connect_peer`、`listen_peer`、`disconnect`、`send_text`、`file_offer`、`file_chunk`、`file_finish`、`set_input_sync`、`save_settings`、`pick_download_dir`、`open_path`

事件：`peer-connected`、`peer-disconnected`、`message`、`transfer-progress`、`transfer-done`、`input-sync-changed`、`input-event`、`error`

命令另有 `cancel_transfer`、`log_path`。

> Tauri 2 命令参数默认 camelCase → snake_case，前端传 `xferId` 对应后端 `xfer_id`。
