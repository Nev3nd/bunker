use anyhow::{Context, Result, ensure};
use eframe::egui;

mod call_ui;
mod chat;
mod locale;
mod probe;
mod ui;
mod video;
mod voice;

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next().unwrap_or_default();
    if first == "--version" {
        println!("Bunker {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if first == "--audio-probe" {
        return probe::devices();
    }
    if first == "--encode-probe" {
        let seconds = args
            .next()
            .and_then(|value| value.into_string().ok())
            .and_then(|value| value.parse().ok())
            .unwrap_or(5);
        return probe::encode_load(seconds);
    }
    if first == "--system-probe" {
        let seconds = args
            .next()
            .and_then(|value| value.into_string().ok())
            .and_then(|value| value.parse().ok())
            .unwrap_or(3);
        let output = args.next().and_then(|value| value.into_string().ok());
        return probe::system_audio(seconds, output.as_deref());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    if first == "--wss-probe" {
        let endpoint = args
            .next()
            .and_then(|value| value.into_string().ok())
            .context("Missing WSS URL")?;
        return runtime.block_on(probe::wss(&endpoint));
    }
    if first == "--video-probe" {
        let endpoint = args
            .next()
            .and_then(|value| value.into_string().ok())
            .context("Missing WSS URL")?;
        let ca = args.next().context("Missing trusted CA path")?;
        let relay_only = args.next().is_some_and(|arg| arg == "--relay");
        return runtime.block_on(probe::video(&endpoint, ca.into(), relay_only));
    }
    if first == "--capture-probe" {
        let seconds = args
            .next()
            .and_then(|value| value.into_string().ok())
            .and_then(|value| value.parse().ok())
            .unwrap_or(5);
        return runtime.block_on(probe::capture(seconds));
    }
    if first == "--direct-probe" {
        let endpoint = args
            .next()
            .and_then(|value| value.into_string().ok())
            .context("Missing WSS URL")?;
        let ca = args.next().context("Missing trusted CA path")?;
        let device_audio = args.next().is_some_and(|arg| arg == "--device-audio");
        return runtime.block_on(probe::direct(&endpoint, ca.into(), device_audio));
    }
    let invite = first.into_string().unwrap_or_default();
    ensure!(
        invite.is_empty() || invite.starts_with("bunker://join/"),
        "Usage: bunker [bunker://join/…]"
    );
    let (path, settings) = probe::settings_path()?;
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_app_id("bunker")
            .with_inner_size([1160.0, 740.0])
            .with_min_inner_size([560.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Bunker",
        options,
        Box::new(move |cc| {
            Ok(Box::new(ui::Bunker::new(
                &cc.egui_ctx,
                path,
                settings,
                invite,
                runtime,
            )))
        }),
    )
    .map_err(|error| anyhow::anyhow!("{error}"))
}
