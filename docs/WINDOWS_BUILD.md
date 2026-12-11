# 在 macOS 上构建 Windows 便携版

目标：产出一个双击即用的 `bluelink.exe`（前端资源已内嵌进二进制），用户机器无需安装 Rust / Node。

> 结论先说：**能编译，但必须在真实的 Windows 上验证运行**。跨平台构建只保证「产物生成」，跑不跑得起来取决于 WebView2 运行时与蓝牙栈。

## 1. 环境（本机已配好）

| 件 | 版本/位置 | 作用 |
|---|---|---|
| Rust | 1.100.0，`~/.cargo/bin/cargo` | 不在 PATH 里，命令前先 `export PATH="$HOME/.cargo/bin:$PATH"` |
| 目标 | `x86_64-pc-windows-msvc` | `rustup target add x86_64-pc-windows-msvc` |
| cargo-xwin | 0.24.2 | 自动下载 MSVC CRT / Windows SDK 头与导入库 |
| LLVM | `/opt/homebrew/opt/llvm/bin` | 提供 `llvm-rc`，编译 exe 图标与版本资源 |
| 代理 | `~/.cargo/config.toml` 已配 `http://127.0.0.1:7897` | 拉 crate 与 SDK |

## 2. 构建命令

```bash
cd BlueLink/src-tauri
export PATH="/opt/homebrew/opt/llvm/bin:$HOME/.cargo/bin:$PATH"

# 类型检查（快）
cargo xwin check --target x86_64-pc-windows-msvc

# 出 release 可执行文件（5–10 分钟）
cargo xwin build --release --target x86_64-pc-windows-msvc
```

产物：`src-tauri/target/x86_64-pc-windows-msvc/release/bluelink.exe`

## 3. 产物说明

- **单文件便携版**：Tauri 在构建期把 `ui/` 全部资源嵌进 exe，不需要附带任何文件。
- **运行依赖 WebView2 Runtime**：Windows 11 与近两年的 Windows 10（安装了 Edge）默认自带。若目标机器提示缺少 WebView2，装一次 Evergreen Runtime 即可（约 2 MB 引导器）。
- **图标**：来自 `src-tauri/icons/icon.ico`（涂鸦风 BlueLink 标），由 `llvm-rc` 写进 exe 资源。
- **蓝牙**：exe 运行后首次扫描/连接会走系统蓝牙；未配对设备会明确报错。配对建议先在 Windows 设置里完成，再点应用内的「扫描附近设备」。

## 4. 在 Windows 上验证的清单

1. 把 `bluelink.exe` 拷到 Windows，双击启动，能看到连接页（说明 WebView2 与内嵌资源正常）。
2. 系统设置 → 蓝牙，与 Mac 完成配对。
3. 一端点「等待对方连接」，另一端点「扫描附近设备 → 连接」。
4. 发文本、发 1 MB 文件，双端比对 SHA-256。
5. 传 100 MB+ 文件，观察进度与断点续传。
6. 关闭一端蓝牙，确认另一端收到断开事件、进程不卡死。

## 5. 已知限制

- 交叉编译**不做** MSI/NSIS 安装包（Windows 专有工具链），只出便携 exe。需要安装包时在 Windows 上跑 `cargo tauri build`。
- `cargo xwin build` 首次会下载约 500 MB 的 MSVC SDK 到 `~/.cache/cargo-xwin`，之后复用。
- 若改了 `TAURI_*` 环境相关配置，记得同时重建前端资源（本项目的 `ui/` 是静态目录，无构建步骤）。

## 运行时的文件位置

便携 exe 第一次运行会在**自己所在目录**建 `BlueLink\`：

```
BlueLink.exe
BlueLink\
  downloads\     收到的文件
  logs\bluelink.log
  proxies.json   入口端口与本机代理清单（首次改动后才生成）
```

换机器时整个文件夹一起拷走即可，不写注册表、不写 `%APPDATA%`。

## 为什么要求管理员权限

`src-tauri/app.manifest` 里声明了 `requireAdministrator`，Windows 构建启动时会弹 UAC。

原因：输入同步要往别的窗口注入鼠标键盘，而 Windows 的 UIPI 规定「完整性级别低的进程不能向级别高的窗口注入」。不自动提权的话，对端点开任何以管理员运行的应用，穿越过去的鼠标就会停住。

代价：

- 每次启动都会弹一次 UAC
- 从资源管理器往窗口里拖文件，可能被跨完整性级别的限制挡掉（拖拽走的是 OLE 拖放，提权窗口是否收得到需要在真机上确认）
