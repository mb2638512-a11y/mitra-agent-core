use mitra_omnicontent_agent::{router, AppState};
use std::net::SocketAddr;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let port = std::env::var("MITRA_CONTENT_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(8788);
    let database_url = std::env::var("MITRA_CONTENT_DATABASE_URL")
        .unwrap_or_else(|_| "sqlite://data/omnicontent.db".to_owned());

    if database_url.starts_with("sqlite://") {
        if let Err(error) = std::fs::create_dir_all("data") {
            tracing::error!(%error, "could not create database directory");
            std::process::exit(1);
        }
    }

    let media_root =
        std::env::var("MITRA_CONTENT_MEDIA_DIR").unwrap_or_else(|_| "data/media".to_owned());

    let state = match AppState::open_with_media_root(&database_url, media_root).await {
        Ok(state) => state,
        Err(error) => {
            tracing::error!(%error, "could not initialize content database");
            std::process::exit(1);
        }
    };

    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .expect("failed to bind local content-agent listener");

    tracing::info!(%address, %database_url, "MITRA OmniContent Rust agent listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .expect("content-agent server failed");
}
