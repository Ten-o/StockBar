// release 构建下不弹控制台窗口；debug 构建保留，方便看日志。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod config;
mod icon;
mod market;
#[cfg(windows)]
mod ui;

use anyhow::Result;

/// 日志开关。`STOCKBAR_LOG` 按 `tracing` 的语法写，比如 `debug` 或
/// `StockBar::market=debug`。
///
/// 默认那条过滤器必须拿 `CARGO_CRATE_NAME` 拼：包名是 `StockBar`，日志的 target
/// 就是 `StockBar::market::east` 这种，而 `EnvFilter` 比对 target 是分大小写的。
/// 以前这儿写死成小写的 `stockbar=info`，一条都对不上——所有 `warn!` 全被过滤器
/// 吃掉了，界面报「拉取失败」而控制台一片干净。
fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_env("STOCKBAR_LOG")
        .unwrap_or_else(|_| EnvFilter::new(concat!(env!("CARGO_CRATE_NAME"), "=info")));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn main() -> Result<()> {
    init_tracing();
    run()
}

#[cfg(windows)]
fn run() -> Result<()> {
    use std::sync::Arc;

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();

    // 行情抓取与配置读写全跑在这个运行时里，界面线程只发命令、收快照。
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;

    // 先建好宿主窗口，拿到投递更新的入口，再启动业务任务。
    let host = match ui::Host::new(cmd_tx) {
        Ok(host) => host,
        Err(err) => {
            // 多半是「已经在运行了」，安静退出就好，别弹窗骚扰。
            tracing::warn!("界面未启动：{err:#}");
            return Ok(());
        }
    };
    let sink = host.sink();
    runtime.spawn(app::run(cmd_rx, Arc::new(move |update| sink.send(update))));

    host.run();

    // 消息循环退出后不等后台任务收尾，直接结束。
    runtime.shutdown_background();
    Ok(())
}

#[cfg(not(windows))]
fn run() -> Result<()> {
    anyhow::bail!("StockBar 依赖 Windows 任务栏与托盘 API，暂不支持当前平台")
}
