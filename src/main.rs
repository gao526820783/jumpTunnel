#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod autostart;
mod command;
mod config;
mod fonts;
mod js_tunnel;
mod jumpserver;
mod probe;
mod process;
mod terminal;
mod tray;

fn main() -> eframe::Result {
    use eframe::egui;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1024.0, 720.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Jump Tunnel",
        options,
        Box::new(|cc| Ok(Box::new(app::JumpApp::new(cc)))),
    )
}
