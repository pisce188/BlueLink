# 双端实测清单（M0：Win ↔ Mac RFCOMM 连通性）

目标：验证两台机器经典蓝牙 RFCOMM 能否建立连接，并传 1 MB 数据做 SHA-256 校验。

> 本机（macOS 15.1 arm64）已具备 Rust 1.100.0 与 cargo 代理配置，**无需重新安装 Rust**，直接跳到 §2。

## 1. 环境准备

### macOS

```bash
xcode-select -p                 # 已有输出即可；没有则 xcode-select --install
~/.cargo/bin/cargo --version    # 1.100.0
cd BlueLink/src-tauri && cargo check
```

首次运行会弹「终端想要使用蓝牙」，选允许。

### Windows

```powershell
# 1) Rust（MSVC toolchain）
winget install Rustlang.Rustup
# 2) Visual Studio Build Tools（C++ 生成工具 + Windows SDK），rustup 会自动检测
# 3) 验证
cargo --version
cd BlueLink\src-tauri; cargo check
```

### 两端共同

```bash
cd BlueLink && npm install -g @tauri-apps/cli@2   # 仅首次
cargo tauri dev                                    # 在 src-tauri 下
```

## 2. 代码就绪度自检（不需要蓝牙硬件）

| 命令 | 预期 |
|---|---|
| `cd src-tauri && cargo test` | protocol 3 个单测 + session 2 个单测通过 |
| `cargo check` | 0 error（macOS 蓝牙实现已就位） |
| `cargo run` | 弹出 1040×680 窗口，显示连接页；无需 tauri-cli |
| `cargo xwin check --target x86_64-pc-windows-msvc` | 0 error（Windows 蓝牙实现交叉编译通过） |

前端在 Tauri 里用真实 `invoke`。第一次点「扫描附近设备」会触发系统蓝牙授权弹窗。

## 3. 蓝牙实现现状（已写完，直接可测）

不再需要补代码，两端实现都已落地并通过编译。

### macOS `transport_mac.rs`（objc2 + IOBluetooth 运行时消息）

- `discover()`：`+[IOBluetoothDevice pairedDevices]`，只返回已配对设备
- `connect()`：`-[IOBluetoothDevice openRFCOMMChannelSync:withChannelID:delegate:]`，channel = 12
- `accept()`：`+[IOBluetoothRFCOMMChannel registerForChannelOpenNotifications:selector:withChannelID:direction:]`，
  回调 `rfcommChannelOpened:withChannel:` 里取出 channel；等待上限 120 s
- 收数据：delegate 的 `rfcommChannelData:data:length:` → `mpsc` → `Link::read`
- 发数据：`-[IOBluetoothRFCOMMChannel writeSync:length:]`
- 注意：**IOBluetooth 任何调用在未授权时同步阻塞**。第一次调用会弹「BlueLink 想使用蓝牙」，
  或需手动去「系统设置 → 隐私与安全性 → 蓝牙」勾选。卡住不弹窗时先看那里。

### Windows `transport_win.rs`（Winsock AF_BTH，windows-sys）

- `discover()`：`WSALookupServiceBeginW/NextW`（`NS_BTH` 命名空间）
- `connect()`：`socket(AF_BTH, SOCK_STREAM, BTHPROTO_RFCOMM)` + `connect()`，`SOCKADDR_BTH.port = 12`
- `accept()`：`bind(port = 12)` + `listen` + `accept`
- 读写：`send` / `recv`；超时：`setsockopt(SO_RCVTIMEO)`
- 错误信息会带 WSA 错误码与中文原因（10061 连接被拒绝、10060 超时等）

两端约定：固定 RFCOMM 通道 12，不依赖 SDP 服务发现。所以**必须先配对、再连**；
且对端必须先点「等待对方连接」把监听挂上。

## 4. 实测顺序

1. 两端 `cargo test` 全绿
2. 系统蓝牙里完成配对（**先配对再连**，RFCOMM 不做配对协商）
3. Mac 点「等待连接」，Windows 点「扫描 → 连接」；反向再来一次
4. 发一条文本，确认 `peer-connected` 与 `message` 事件到达
5. 发 1 MB 随机文件，双端比对 SHA-256
6. 传 100 MB 文件，观察速率、进度是否平滑、断点续传是否生效
7. 拔掉一端蓝牙（或关开关），确认另一端收到 `peer-disconnected` 且不卡死

## 5. 需要记录的结果

| 项 | 结果 |
|---|---|
| 配对是否成功（双向） | |
| RFCOMM 连接建立耗时 | |
| 1 MB 传输耗时 / 实际速率 | |
| 100 MB 传输耗时 / 速率是否稳定 | |
| SHA-256 是否一致 | |
| 断开后能否重连 | |
| 传输时 UI 是否卡顿 | |

把结果回填到本表，我据此决定：是否调整分块大小（当前 64 KB）、是否需要压缩、是否加 BLE 辅助发现。

## 6. 已知会遇到的坑

| 现象 | 原因 | 处理 |
|---|---|---|
| `Unsupported` 错误 | 平台 transport 还是 stub | 按 §3 实现 |
| 连接立即断开 | 两端 channel 不一致 | 确认都是 12，或改用 SDP 查询 |
| Mac 无权限 | 未授权蓝牙/辅助功能 | 系统设置 → 隐私与安全性 |
| Windows 编译失败缺 `windows` crate | Cargo.toml 目前未引入 | 实现时取消注释对应依赖 |
| 传文件很慢 | 经典蓝牙 EDR 上限 ~250 KB/s | 属正常，UI 已显示 ETA |
