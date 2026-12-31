#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod app;
mod clip;
mod config;
mod decode;
mod demo;
mod discord;
mod engine;
mod ext;
mod fmp4;
mod guard;
mod images;
mod lyrics;
mod market;
mod model;
mod net;
mod plugins;
mod queue;
mod soloist;
mod stream;
mod theme;
mod tools;
mod ui;
mod web;
#[cfg(windows)]
mod win;
mod wnp;

use slint::ComponentHandle;
use std::time::Duration;

/// Abre minimizado; é assim que o Windows o chama ao ligar.
pub const QUIET: &str = "--minimizado";

fn main() -> anyhow::Result<()> {
    engine::init_logging();
    guard::harden();
    #[cfg(windows)]
    win::announce();
    let quiet = std::env::args().any(|a| a == QUIET);
    let demo = std::env::args().any(|a| a == "--demo");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("spotirust")
        .enable_all()
        .build()?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let win = ui::build(tx.clone(), rt.handle().clone())?;
    let app = app::App::new(config::home(), demo, tx.clone(), ui::sender());
    rt.spawn(app.run(rx));
    let _ = tx.send(app::Cmd::Start);

    win.show()?;
    if quiet {
        ui::minimize();
    }
    ui::icons();
    // Só termina com quit_event_loop, para fechar a janela da letra não encerrar o app.
    slint::run_event_loop_until_quit()?;

    let (done, wait) = tokio::sync::oneshot::channel();
    let _ = tx.send(app::Cmd::Quit(done));
    let _ = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), wait).await });
    ui::teardown();
    rt.shutdown_timeout(Duration::from_secs(1));
    Ok(())
}
