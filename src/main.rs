mod app;
mod config;
mod model;
mod store;

use eframe::egui;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1080.0, 720.0])
            .with_min_inner_size([820.0, 560.0])
            .with_title("ClaudeConfSwap — Claude Code 配置切换器"),
        ..Default::default()
    };

    eframe::run_native(
        "ClaudeConfSwap",
        options,
        Box::new(|cc| {
            app::install_fonts(cc);
            match app::ClaudeConfSwapApp::new() {
                Ok(a) => Ok(Box::new(a) as Box<dyn eframe::App>),
                Err(e) => Err(Box::new(std::io::Error::other(format!("初始化失败: {}", e)))
                    as Box<dyn std::error::Error + Send + Sync>),
            }
        }),
    )
}
