mod auth;
mod blossom;
mod db;
mod push;
mod rate_limit;
mod relay;

use anyhow::Result;
use axum::extract::DefaultBodyLimit;
use axum::{
    Json, Router,
    extract::{ConnectInfo, State},
    http::{StatusCode, Uri},
    response::IntoResponse,
    routing::{any, delete, get, head, put},
    serve,
};
use axum_raw_websocket::RawSocketUpgrade;
use blossom::file_store::FileStoreApi;
use clap::Parser;
use deadpool_postgres::Manager;
use deadpool_postgres::ManagerConfig;
use deadpool_postgres::Pool;
use deadpool_postgres::RecyclingMethod;
use nostr::types::Url;
use nostr_sdk::local_relay::LocalRelay;
use push::device_store::DeviceStoreApi;
use relay::RelayConfig;
use serde::Serialize;
use std::{net::SocketAddr, sync::Arc};
use tokio_postgres::NoTls;
use tower_http::cors::{Any, CorsLayer};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"))
        .add_directive(
            "nostr_relay_builder::local::inner=off"
                .parse()
                .expect("valid tracing directive"),
        );
    tracing_subscriber::fmt().with_env_filter(env_filter).init();
    info!("Starting relay...");

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let config = RelayConfig::parse();

    let app_state = AppState::new(&config).await?;
    let app = Router::new()
        .route("/list/{pub_key}", get(blossom::handle_list))
        .route("/mirror", put(blossom::handle_mirror))
        .route("/media", any(blossom::handle_media))
        .route("/report", any(blossom::handle_report))
        .route(
            "/upload",
            put(blossom::handle_upload).layer(DefaultBodyLimit::max(config.max_file_size_bytes)),
        )
        .route("/upload", head(blossom::handle_upload_head))
        .route("/{hash}", get(blossom::handle_get_file))
        .route("/{hash}", head(blossom::handle_get_file_head))
        .route("/", delete(blossom::handle_delete))
        .route("/relay_features", get(features_handler))
        .route("/health", get(health))
        .route("/", any(websocket_handler))
        .fallback(handle_404);
    let app = if app_state.cfg.push_enabled {
        app.route(
            "/push",
            put(push::handle_device)
                .delete(push::handle_device)
                .layer(DefaultBodyLimit::max(push::MAX_BODY_BYTES)),
        )
    } else {
        app
    }
    .with_state(app_state)
    .layer(cors);

    info!("Listening on {}", &config.listen_address);
    if let Ok(listener) = tokio::net::TcpListener::bind(&config.listen_address).await {
        serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await?;
    } else {
        error!(
            "Failed to bind to listen address {}",
            &config.listen_address
        );
    }
    Ok(())
}

async fn websocket_handler(
    ws: RawSocketUpgrade,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    ws.on_upgrade(async move |socket| state.relay.take_connection(socket, address).await.unwrap())
}

#[derive(Debug, Clone, Serialize)]
struct RelayFeatures {
    pub relay_version: String,
    pub features: Vec<RelayFeature>,
}

#[derive(Debug, Clone, Serialize)]
struct RelayFeature {
    pub name: String,
    pub version: String,
}

/// An endpoint to check the capabilities of this relay in the context of our custom relay implementations
async fn features_handler(State(state): State<AppState>) -> impl IntoResponse {
    let mut features = vec![RelayFeature {
        name: "file_upload".to_string(),
        version: "1".to_string(),
    }];
    if state.cfg.push_enabled {
        features.push(RelayFeature {
            name: "push".to_string(),
            version: "1".to_string(),
        });
    }
    let features = RelayFeatures {
        relay_version: "0.1.0".to_string(),
        features,
    };
    (StatusCode::OK, Json(features)).into_response()
}

/// Handle all 404 errors as a fallback
async fn handle_404(uri: Uri) -> impl IntoResponse {
    info!("404 not found: {uri}");
    StatusCode::NOT_FOUND
}

pub async fn health() -> &'static str {
    "{ \"status\": \"OK\" }"
}

#[derive(Clone)]
struct AppConfig {
    pub host_url: Url,
    pub max_file_size_bytes: usize,
    pub push_enabled: bool,
}

#[derive(Clone)]
struct AppState {
    pub relay: LocalRelay,
    pub cfg: AppConfig,
    pub file_store: Arc<dyn FileStoreApi>,
    pub device_store: Arc<dyn DeviceStoreApi>,
    pub http_client: Arc<reqwest::Client>,
}

impl AppState {
    pub async fn new(config: &RelayConfig) -> Result<Self> {
        let pool = postgres_connection_pool(&config.db_connection_string()).await?;
        let db = db::PostgresStore::new(pool.clone());
        db.init().await?;
        let store = Arc::new(db);

        let http_client = Arc::new(
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(
                    config.mirror_timeout_seconds,
                ))
                .build()?,
        );

        Ok(Self {
            relay: relay::init(config, pool, store.clone()).await?,
            cfg: AppConfig {
                host_url: config.host_url.clone(),
                max_file_size_bytes: config.max_file_size_bytes,
                push_enabled: config.fcm_credentials_file.is_some(),
            },
            file_store: store.clone(),
            device_store: store,
            http_client,
        })
    }
}

async fn postgres_connection_pool(db_url: &str) -> Result<Pool> {
    let cfg: tokio_postgres::Config = db_url.parse()?;
    let mgr_config = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };
    Ok(Pool::builder(Manager::from_config(cfg, NoTls, mgr_config))
        .max_size(16)
        .build()?)
}
