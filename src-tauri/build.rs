fn main() {
    // Windows 资源清单：要求以管理员身份运行。
    // 不加这个，输入同步在对方点开「管理员权限应用」之后就会失效（UIPI 拦截注入）。
    let attrs = tauri_build::Attributes::new().windows_attributes(
        tauri_build::WindowsAttributes::new()
            .app_manifest(include_str!("app.manifest")),
    );
    tauri_build::try_build(attrs).expect("failed to run tauri-build");
}
