//! Server binary. Config via env (see `infra/README.md`):
//! `BIND_ADDR`, `JWT_SECRET`, `DATABASE_URL` (needs `--features
//! postgres`), `REDIS_URL` (needs `--features redis-backend`).
//! Without the features / URLs, in-memory stores are used (dev only).
//!
//! Two-server account sync (docs/two-server-sync.md): set
//! `PRIMARY_SERVER_URL` + `SYNC_SECRET` on the SECONDARY server and
//! its accounts/شاهی/رتبه are forwarded to the primary; set only
//! `SYNC_SECRET` on the primary to open its `/internal/*` API.
//! Both servers must share the same `JWT_SECRET`.

use hokm_server::client_logs::{InMemoryLogStore, LogRepository};
use hokm_server::repo::{
    AdminRepository, InMemoryPresence, InMemoryRepo, MatchRepository, ModerationRepository,
    PresenceStore, RatingRepository, UserRepository, WalletRepository,
};
use hokm_server::sync::RemoteAccountRepo;
use hokm_server::{build_app, AppState, ServerConfig};
use std::sync::Arc;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "hokm_server=info".into()),
        )
        .init();

    let config = ServerConfig::from_env();
    if config.jwt_secret == ServerConfig::default().jwt_secret {
        tracing::warn!("JWT_SECRET not set; using dev secret (never in production)");
    }

    // Local stores: matches/moderation always local; users/wallet/
    // rating local too unless this server forwards to a primary.
    let (local_users, matches, moderation, local_wallets, local_ratings, local_admin, local_logs): (
        Arc<dyn UserRepository>,
        Arc<dyn MatchRepository>,
        Arc<dyn ModerationRepository>,
        Arc<dyn WalletRepository>,
        Arc<dyn RatingRepository>,
        Arc<dyn AdminRepository>,
        Arc<dyn LogRepository>,
    ) = match std::env::var("DATABASE_URL") {
        Ok(url) => connect_postgres(&url).await,
        Err(_) => {
            tracing::warn!("DATABASE_URL not set; using in-memory store (dev only)");
            let repo = Arc::new(InMemoryRepo::new());
            (
                repo.clone(),
                repo.clone(),
                repo.clone(),
                repo.clone(),
                repo.clone(),
                repo,
                Arc::new(InMemoryLogStore::new()),
            )
        }
    };

    // Bug/crash logs live on the primary too: a secondary forwards
    // its batches there (see sync::RemoteAccountRepo LogRepository).
    let (users, wallets, ratings, logs): (
        Arc<dyn UserRepository>,
        Arc<dyn WalletRepository>,
        Arc<dyn RatingRepository>,
        Arc<dyn LogRepository>,
    ) = match (&config.primary_server_url, &config.sync_secret) {
        (Some(primary), Some(secret)) => {
            tracing::info!(%primary, "secondary server: account data forwarded to primary");
            let remote = Arc::new(RemoteAccountRepo::new(primary, secret));
            (remote.clone(), remote.clone(), remote.clone(), remote)
        }
        (Some(_), None) => {
            panic!("PRIMARY_SERVER_URL set but SYNC_SECRET missing; refusing to start");
        }
        (None, Some(_)) => {
            tracing::info!("primary server: /internal sync API open for the secondary");
            (local_users, local_wallets, local_ratings, local_logs)
        }
        (None, None) => (local_users, local_wallets, local_ratings, local_logs),
    };

    let presence: Arc<dyn PresenceStore> = match std::env::var("REDIS_URL") {
        Ok(url) => connect_redis(&url),
        Err(_) => Arc::new(InMemoryPresence::new()),
    };

    let state = AppState::with_account_repos(
        config.clone(),
        users,
        matches,
        moderation,
        presence,
        wallets,
        ratings,
    );
    // Admin panel only where account data lives (primary server).
    if config.primary_server_url.is_none() && config.admin_token.is_some() {
        state.enable_admin(local_admin);
        tracing::info!("admin panel enabled at /admin");
    }
    state.enable_log_store(logs);
    // Panics land in the same log table (source=server) before the
    // previous hook prints them to stderr as before.
    {
        let weak = Arc::downgrade(&state);
        hokm_server::client_logs::install_panic_hook(move |record| {
            if let Some(state) = weak.upgrade() {
                state.log_server_record(record);
            }
        });
    }
    let app = build_app(state);
    let listener = tokio::net::TcpListener::bind(&config.bind_addr)
        .await
        .expect("bind address");
    tracing::info!(addr = %config.bind_addr, "hokm_server listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .expect("server run");
}

#[cfg(feature = "postgres")]
async fn connect_postgres(
    url: &str,
) -> (
    Arc<dyn UserRepository>,
    Arc<dyn MatchRepository>,
    Arc<dyn ModerationRepository>,
    Arc<dyn WalletRepository>,
    Arc<dyn RatingRepository>,
    Arc<dyn AdminRepository>,
    Arc<dyn LogRepository>,
) {
    let repo = hokm_server::postgres::PostgresRepo::connect(url)
        .await
        .expect("connect to Postgres (DATABASE_URL)");
    repo.run_migrations().await.expect("run migrations");
    let repo = Arc::new(repo);
    (
        repo.clone(),
        repo.clone(),
        repo.clone(),
        repo.clone(),
        repo.clone(),
        repo.clone(),
        repo,
    )
}

#[cfg(not(feature = "postgres"))]
async fn connect_postgres(
    _url: &str,
) -> (
    Arc<dyn UserRepository>,
    Arc<dyn MatchRepository>,
    Arc<dyn ModerationRepository>,
    Arc<dyn WalletRepository>,
    Arc<dyn RatingRepository>,
    Arc<dyn AdminRepository>,
    Arc<dyn LogRepository>,
) {
    panic!("DATABASE_URL set but server built without --features postgres");
}

#[cfg(feature = "redis-backend")]
fn connect_redis(url: &str) -> Arc<dyn PresenceStore> {
    Arc::new(
        hokm_server::redis_store::RedisPresence::connect(url)
            .expect("connect to Redis (REDIS_URL)"),
    )
}

#[cfg(not(feature = "redis-backend"))]
fn connect_redis(_url: &str) -> Arc<dyn PresenceStore> {
    panic!("REDIS_URL set but server built without --features redis-backend");
}
