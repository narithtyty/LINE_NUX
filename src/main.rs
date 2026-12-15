use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use tracing::info;
use tracing_subscriber::EnvFilter;

use line_nux::bridge;
use line_nux::config::AppPaths;
use line_nux::protocol::line_rs_adapter::LineRsAdapter;
use line_nux::protocol::mock_backend::MockLineBackend;
use line_nux::protocol::LineBackend;
use line_nux::ui;

fn print_usage() {
    println!("Usage: line-nux [--mock] [--help]");
    println!();
    println!("Options:");
    println!("  --mock      Run in offline interactive demo mode with isolated mock storage");
    println!("  -h, --help  Print this help message and exit");
}

fn main() -> Result<()> {
    let mut is_mock = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            "--mock" => {
                is_mock = true;
            }
            other => {
                print_usage();
                bail!("unknown argument: {other}");
            }
        }
    }

    let (cursor_theme, cursor_size) = line_nux::config::sync_ubuntu_cursor_env();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,line_nux=debug")),
        )
        .init();

    let base_paths = AppPaths::resolve_ubuntu()?;
    let effective_paths = if is_mock {
        AppPaths::from_base_dirs(
            base_paths.data_dir.join("mock"),
            base_paths.cache_dir.join("mock"),
            base_paths.config_dir.join("mock"),
        )
    } else {
        base_paths
    };
    effective_paths.ensure_dirs()?;

    info!(
        mode = if is_mock { "mock" } else { "live" },
        data_dir = %effective_paths.data_dir.display(),
        cache_dir = %effective_paths.cache_dir.display(),
        cursor_theme = cursor_theme.as_deref().unwrap_or("system-default"),
        cursor_size = ?cursor_size,
        "Starting LINE_NUX"
    );

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to build Tokio runtime")?;
    let rt_handle = rt.handle().clone();

    let backend: Arc<dyn LineBackend> = if is_mock {
        Arc::new(MockLineBackend::new(false))
    } else {
        Arc::new(LineRsAdapter::new(effective_paths.session_path.clone()))
    };

    let window_title = if is_mock {
        "LINE_NUX (Mock Demo)"
    } else {
        "LINE_NUX"
    };

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(window_title)
            .with_inner_size([1120.0, 740.0])
            .with_min_inner_size([760.0, 520.0]),
        ..Default::default()
    };

    eframe::run_native(
        window_title,
        native_options,
        Box::new(move |cc| {
            egui_extras::install_image_loaders(&cc.egui_ctx);
            let thai_font = ui::fonts::configure_thai_fonts(&cc.egui_ctx);
            ui::theme::apply_theme(&cc.egui_ctx, false, ui::theme::FontScale::Standard);

            let app_paths = effective_paths.clone();
            let repaint_ctx = cc.egui_ctx.clone();
            let bridge_handle = bridge::spawn_backend(
                &rt_handle,
                backend,
                effective_paths,
                Arc::new(move || repaint_ctx.request_repaint()),
            )
            .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { err.into() })?;

            Ok(Box::new(ui::LineNuxApp::new(
                bridge_handle,
                is_mock,
                thai_font,
                app_paths,
            )))
        }),
    )
    .map_err(|err| anyhow!("eframe failed to run: {err}"))?;

    // Keep Tokio runtime explicitly alive until eframe exits cleanly.
    drop(rt);
    Ok(())
}
