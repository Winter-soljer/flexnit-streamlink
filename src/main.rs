mod api;
mod catalog;
mod config;
mod engine;
mod matcher;
mod resolver;
mod selection;
mod stream;
mod tmdb;
mod tpb;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::info;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

use crate::{api::AppState, catalog::Catalog, config::Config, engine::Engine, tmdb::Tmdb};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,flexnit_engine=debug")),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // Load .env file if present; ignore error if absent
    let _ = dotenvy::from_filename(".env");

    let cfg = Config::parse();

    std::fs::create_dir_all(&cfg.data_dir)
        .with_context(|| format!("creating data dir {}", cfg.data_dir.display()))?;

    let catalog = Catalog::open(&cfg.data_dir.join("catalog.sqlite"))?;
    catalog.init(&cfg.seed)?;
    if cfg.import_seed {
        let count = catalog.import_seed(&cfg.seed)?;
        info!(count, "seed import requested");
    }

    let tmdb = Tmdb::new(cfg.tmdb_api_key.clone(), Some(cfg.tmdb_base.clone()));
    info!(configured = tmdb.is_some(), "tmdb metadata lookup");

    let resolver: Option<Arc<dyn resolver::Resolver>> = if cfg.no_resolver {
        None
    } else {
        Some(Arc::new(tpb::TPB::new()))
    };
    info!(
        configured = resolver.as_ref().map(|r| r.name()),
        "source resolver"
    );

    let engine = Arc::new(
        Engine::new(
            &cfg.data_dir.join("downloads"),
            cfg.cache_cap_bytes(),
            cfg.no_dht,
            Duration::from_secs(cfg.metadata_timeout_secs),
            Duration::from_secs(cfg.availability_timeout_secs),
        )
        .await?,
    );

    // Idle reaper: free torrents and files nobody has read for the TTL. The
    // client's explicit release covers completed downloads; this catches
    // closed players and abandoned transfers.
    let idle_ttl = Duration::from_secs(cfg.idle_ttl_secs);
    if idle_ttl.is_zero() {
        info!("idle media release disabled");
    } else {
        let reaper = Arc::clone(&engine);
        let interval = Duration::from_secs(cfg.reap_interval_secs.max(5));
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let removed = reaper.reap_idle(idle_ttl).await;
                if removed > 0 {
                    info!(count = removed, "idle media reaped");
                }
            }
        });
    }

    let state = AppState {
        engine,
        catalog,
        tmdb,
        resolver,
        metrics: Arc::default(),
        api_key: cfg.api_key.as_deref().map(Arc::from),
        started_at: std::time::Instant::now(),
        stall_timeout: Duration::from_secs(cfg.stall_timeout_secs),
        seed_path: cfg.seed.clone(),
    };

    let app = api::router(state);
    let addr = format!("{}:{}", cfg.bind, cfg.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("binding {addr}"))?;

    info!("listening on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("http server")?;

    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    info!("shutting down");
}
