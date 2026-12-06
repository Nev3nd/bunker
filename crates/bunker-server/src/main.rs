use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Result, ensure};
use axum_server::tls_rustls::RustlsConfig;
use serde::Deserialize;

mod rooms;

#[derive(Deserialize)]
struct Config {
    bind: SocketAddr,
    certificate: PathBuf,
    private_key: PathBuf,
    reconnect_grace_seconds: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("Usage: bunker-server <config.toml>"))?;
    let config: Config = toml::from_str(&std::fs::read_to_string(path)?)?;
    ensure!(
        (1..=600).contains(&config.reconnect_grace_seconds),
        "Invalid reconnect grace period"
    );
    let tls = RustlsConfig::from_pem_file(config.certificate, config.private_key).await?;
    let state = Arc::new(rooms::Rooms::new(Duration::from_secs(
        config.reconnect_grace_seconds,
    )));
    let expiry = state.clone();
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(5));
        loop {
            timer.tick().await;
            expiry.expire_vacant_rooms();
        }
    });
    let listener = std::net::TcpListener::bind(config.bind)?;
    eprintln!("Bunker signaling listening on {}", listener.local_addr()?);
    let handle = axum_server::Handle::new();
    let shutdown = handle.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            shutdown.graceful_shutdown(Some(Duration::from_secs(2)));
        }
    });
    axum_server::from_tcp_rustls(listener, tls)?
        .handle(handle)
        .serve(rooms::router(state).into_make_service())
        .await?;
    Ok(())
}
