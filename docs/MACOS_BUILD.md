# macOS 打包

这个项目没有装 `tauri-cli`（`cargo install tauri-cli` 要编译一大串依赖），
所以 `.app` 是手工组装的。Tauri 2 在编译期已经把前端资源嵌进可执行文件，
单二进制就是完整应用。

## 构建

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release --manifest-path src-tauri/Cargo.toml
```

产物：`src-tauri/target/release/bluelink`（arm64，约 8.3 MB）。

## 组装 .app

```bash
mkdir -p dist/macos/BlueLink.app/Contents/{MacOS,Resources}
cp src-tauri/target/release/bluelink dist/macos/BlueLink.app/Contents/MacOS/bluelink
cp src-tauri/icons/icon.icns     dist/macos/BlueLink.app/Contents/Resources/icon.icns
printf 'APPL????' > dist/macos/BlueLink.app/Contents/PkgInfo
# Info.plist 见仓库里的 dist/macos/BlueLink.app/Contents/Info.plist
codesign --force --deep --sign - dist/macos/BlueLink.app
```

`Info.plist` 里两个键是必需的，缺了蓝牙会直接失败：

- `NSBluetoothAlwaysUsageDescription`：系统弹蓝牙授权时显示的说明
- `NSBluetoothPeripheralUsageDescription`：旧系统（10.13 前）用

`codesign ... --sign -` 是 ad-hoc 签名。Apple Silicon 上 arm64 二进制必须至少
有 ad-hoc 签名才能运行，`cargo build` 其实已经给二进制签过，但重新组装 .app
后要再对整个包签一次。

## 数据目录

- `.app` 放在可写目录时：`.app` 同级的 `BlueLink/`（`downloads/`、`logs/`、`proxies.json`）
- `.app` 放在 `/Applications` 等不可写位置时：`~/Library/Application Support/BlueLink/`
- 设置页显示的是**实际**生效路径，不会显示成理想值

## 权限

| 权限 | 用途 | 在哪开 |
| --- | --- | --- |
| 蓝牙 | 扫描/连接对端 | 首次调用时系统弹窗 |
| 辅助功能 / 输入监控 | 采集本机鼠标键盘、注入对端事件 | 系统设置 → 隐私与安全性 → 辅助功能 / 输入监控 |

**重新签名后权限会重置**：TCC 按代码签名指纹识别应用，每次 `codesign` 后
列表里的旧条目就失效了，需要重新勾选（有时要先把旧条目减号删掉再加）。

## 已知限制

- 只做了 ad-hoc 签名，没有开发者证书和公证。本机构建的 `.app` 没有
  quarantine 属性，可以直接双击；但通过 AirDrop/浏览器传给别的 Mac 会被
  Gatekeeper 拦，需要对方在「隐私与安全性」里点「仍要打开」。
- 打包的是 arm64。Intel Mac 需要用 `cargo build --release --target x86_64-apple-darwin`
  单独构建（或做 universal binary）。
- `cargo tauri build` 能出 dmg 和正式签名，但需要先装 `tauri-cli`。
