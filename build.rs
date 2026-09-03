//! 两件事：给 exe 塞一份依赖 comctl32 v6 的清单，否则面板里的按钮和列表会
//! 退回 Windows 95 外观；再把 icon.ico 编进资源段，让托盘和任务管理器有图标。

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=icon.ico");

    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }

    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bins=/MANIFESTDEPENDENCY:type='win32' \
         name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
         processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
    );

    // 缺 rc.exe 的机器上只是没图标，不该把整个构建带崩。
    if let Err(err) = winresource::WindowsResource::new()
        .set_icon("icon.ico")
        .compile()
    {
        println!("cargo:warning=图标嵌入失败，exe 将使用默认图标：{err}");
    }
}
