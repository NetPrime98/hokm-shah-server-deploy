//! Server binary. Config via env (see `infra/README.md`):
//! `BIND_ADDR`, `JWT_SECRET`, `DATABASE_URL` (needs `--features
//! postgres`), `REDIS_URL` (needs `--features redis-backend`).
//! Without the features / URLs, in-memory stores are used (dev only).
//!
//! Two-server active-active (docs/two-server-redundancy.md):
//! Iran keeps its existing `PRIMARY_SERVER_URL=<Altare>` +
//! `SYNC_SECRET` env — this binary interprets the URL as the
//! peer/mirror and Iran as local PRIMARY for account/شاهی/
//! rating/news/shop/chat, so the auto-update package flips
//! roles with no env edit. Altare keeps only `SYNC_SECRET`:
//! it stays active (gameplay/chat/account writes), serves
//! fallback traffic, and opens `/internal/*` for Iran-initiated
//! sync. Both servers share the same `JWT_SECRET`.

use hokm_server::client_logs::{InMemoryLogStore, LogRepository};
use hokm_server::repo::{
    AdminRepository, InMemoryPresence, InMemoryRepo, MatchRepository, ModerationRepository,
    MissionRepository, PresenceStore, RatingRepository, UserRepository, WalletRepository,
};
use hokm_server::sync::{
    FallbackLogRepo, FallbackMissionRepo, LocalPrimaryAccountRepo, RemoteAccountRepo,
};
use hokm_server::sync_store::LocalAccountRepository;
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

    // Local store on BOTH servers (active-active): Iran's
    // authoritative data + sync outbox, Altare's mirror +
    // fallback-write store.
    let (local, matches, moderation, local_logs): (
        Arc<dyn LocalAccountRepository>,
        Arc<dyn MatchRepository>,
        Arc<dyn ModerationRepository>,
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
                Arc::new(InMemoryLogStore::new()),
            )
        }
    };

    let (users, wallets, ratings, logs, missions, admin, fallback, remote, fallback_logs): (
        Arc<dyn UserRepository>,
        Arc<dyn WalletRepository>,
        Arc<dyn RatingRepository>,
        Arc<dyn LogRepository>,
        Arc<dyn MissionRepository>,
        Arc<dyn AdminRepository>,
        Option<Arc<LocalPrimaryAccountRepo>>,
        Option<Arc<RemoteAccountRepo>>,
        Option<Arc<FallbackLogRepo>>,
    ) = match (&config.primary_server_url, &config.sync_secret) {
        (Some(peer), Some(secret)) => {
            // Iran-primary: local authority, peer = Altare
            // mirror/fallback. Env name is legacy (see header).
            tracing::info!(
                %peer,
                "iran-primary server: local authority, peer mirror/fallback, active-active sync on"
            );
            let remote = Arc::new(RemoteAccountRepo::new(peer, secret));
            let fallback =
                Arc::new(LocalPrimaryAccountRepo::new(remote.clone(), local.clone()));
            let missions: Arc<dyn MissionRepository> =
                Arc::new(FallbackMissionRepo::new_local_primary(remote.clone(), local.clone()));
            let fallback_logs =
                Arc::new(FallbackLogRepo::new_local_primary(remote.clone(), local_logs));
            let logs: Arc<dyn LogRepository> = fallback_logs.clone();
            (
                fallback.clone(),
                fallback.clone(),
                fallback.clone(),
                logs,
                missions,
                fallback.clone(),
                Some(fallback),
                Some(remote),
                Some(fallback_logs),
            )
        }
        (Some(_), None) => {
            panic!("PRIMARY_SERVER_URL set but SYNC_SECRET missing; refusing to start");
        }
        (None, Some(_)) => {
            tracing::info!(
                "mirror/fallback server: active locally, /internal sync API open for iran-primary"
            );
            (
                local.clone(),
                local.clone(),
                local.clone(),
                local_logs,
                local.clone(),
                local.clone(),
                None,
                None,
                None,
            )
        }
        (None, None) => (
            local.clone(),
            local.clone(),
            local.clone(),
            local_logs,
            local.clone(),
            local.clone(),
            None,
            None,
            None,
        ),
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
    // Admin store always wired (news/ban/sync apply need it);
    // the panel itself stays locked (404) without ADMIN_TOKEN.
    state.enable_admin(admin);
    if config.admin_token.is_some() {
        tracing::info!("admin panel enabled at /admin");
    } else {
        tracing::warn!("ADMIN_TOKEN not set; /admin panel locked on this server");
    }
    state.enable_missions(missions);
    state.enable_log_store(logs.clone());
    state.enable_sync_store(local.clone());
    if let Some(remote) = remote {
        state.enable_chat_relay(remote);
    }
    // Iran-initiated background reconcile: push outbox + local
    // diff to the peer, pull/merge peer-origin writes, relay
    // shared chat both ways. Every 60s, first round shortly
    // after boot. Idempotent throughout; local writes never
    // wait on this.
    if let Some(fallback) = fallback {
        let weak = Arc::downgrade(&state);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            loop {
                match fallback.reconcile().await {
                    Ok(report) => {
                        if report.pushed > 0 || report.remaining_outbox > 0 {
                            tracing::info!(
                                pushed = report.pushed,
                                remaining = report.remaining_outbox,
                                errors = report.errors.len(),
                                "two-server reconcile"
                            );
                        }
                    }
                    Err(err) => {
                        tracing::warn!(%err, "two-server reconcile: peer unreachable");
                    }
                }
                if let Some(logs) = &fallback_logs {
                    let _ = logs.reconcile_logs().await;
                }
                if let Some(state) = weak.upgrade() {
                    state.sync_chat_once().await;
                } else {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
        });
    }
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
    Arc<dyn LocalAccountRepository>,
    Arc<dyn MatchRepository>,
    Arc<dyn ModerationRepository>,
    Arc<dyn LogRepository>,
) {
    let repo = hokm_server::postgres::PostgresRepo::connect(url)
        .await
        .expect("connect to Postgres (DATABASE_URL)");
    repo.run_migrations().await.expect("run migrations");
    let repo = Arc::new(repo);
    (repo.clone(), repo.clone(), repo.clone(), repo)
}

#[cfg(not(feature = "postgres"))]
async fn connect_postgres(
    _url: &str,
) -> (
    Arc<dyn LocalAccountRepository>,
    Arc<dyn MatchRepository>,
    Arc<dyn ModerationRepository>,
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
