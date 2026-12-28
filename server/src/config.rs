//! Server configuration. Defaults suit local dev; production overrides
//! via environment variables (see `infra/README.md`).

use std::time::Duration;

/// Runtime configuration for [`crate::app::AppState`].
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Address to bind, e.g. `0.0.0.0:8080`.
    pub bind_addr: String,
    /// HS256 secret for JWT signing. Must be overridden in production.
    pub jwt_secret: String,
    /// JWT lifetime.
    pub jwt_ttl: Duration,
    /// Default per-turn clock when a room does not specify one.
    pub default_turn_timeout: Duration,
    /// Delay before a bot / AFK / disconnected seat moves.
    pub bot_delay: Duration,
    /// How long a backgrounded/disconnected player may return
    /// before being removed from the room completely (owner
    /// 2026-12-27: 90s, then thrown out — no spectator seat).
    pub reconnect_window: Duration,
    /// Consecutive turn timeouts before a seat is marked AFK.
    pub max_consecutive_timeouts: u32,
    /// Fixed match seed for tests (deterministic deals). `None` in
    /// production: seeds come from OS randomness and are never sent to
    /// clients.
    pub fixed_seed: Option<[u8; 32]>,
    /// Test override for the opening ceremony grace before the
    /// first turn clock starts. `None` in production: the grace
    /// is derived from the game/player count so the ace-draw /
    /// dealing animation never consumes the 15s turn timer.
    pub opening_grace_override: Option<Duration>,
    /// Per-user WebSocket message bucket: (burst capacity, refill/sec).
    pub user_rate: (f64, f64),
    /// Per-IP bucket for HTTP + WebSocket: (burst capacity, refill/sec).
    pub ip_rate: (f64, f64),
    /// Per-user chat bucket: (burst capacity, refill/sec).
    pub chat_rate: (f64, f64),
    /// Google OAuth Web client ID (audience for ID tokens).
    /// None until the owner creates it in Google Cloud Console.
    pub google_client_id: Option<String>,
    /// SMTP for email verification codes (owner provides via env:
    /// SMTP_HOST, SMTP_PORT, SMTP_USER, SMTP_PASS, SMTP_FROM).
    pub smtp_host: Option<String>,
    pub smtp_port: u16,
    pub smtp_user: Option<String>,
    pub smtp_pass: Option<String>,
    pub smtp_from: Option<String>,
    /// Two-server sync peer URL (docs/two-server-redundancy.md).
    /// Env name stays `PRIMARY_SERVER_URL` for compatibility: the
    /// Iran auto-update installer does not touch
    /// `/etc/hokm-shah/env`, so installing the Iran-primary binary
    /// must flip roles with NO env edit. Semantics in this binary:
    /// when set (Iran), THIS server is the local PRIMARY for
    /// account/شاهی/rating/news/shop/chat and the URL is the
    /// peer/mirror/fallback server (Altare) that Iran reconciles
    /// to/from with Iran-initiated sync. Reads/writes never wait
    /// on the peer. `None` + `sync_secret` (Altare) = mirror/
    /// fallback: local data serves fallback traffic and its
    /// `/internal/*` API accepts Iran's push/snapshot/chat.
    /// `None` + no secret = standalone.
    pub primary_server_url: Option<String>,
    /// Shared secret for the `/internal/*` sync API. Required on
    /// BOTH servers when sync is on; never sent to clients.
    pub sync_secret: Option<String>,
    /// Admin panel token (ADMIN_TOKEN). None = /admin closed (404).
    pub admin_token: Option<String>,
    /// Read-only bug-log token (LOG_READ_TOKEN). When set, it is
    /// accepted ONLY for GET /admin/api/logs (same x-admin-token
    /// header) and grants no other admin access. None = only
    /// ADMIN_TOKEN can read logs, as before.
    pub log_read_token: Option<String>,
    /// Public lobby chat (چت عمومی) master switch. Default ON
    /// since owner 2026-12-27 («چت رو فعال کن ولی وقتی که از یه
    /// سطحی عبور کرد کاربر» — level 2): everyone may read, but
    /// posting/inviting needs player level >= 2 (enforced in
    /// app.rs). PUBLIC_CHAT_ENABLED=0/false/no/off in the env
    /// is only an emergency kill switch; no env change is
    /// needed to open chat. کری/friends are unaffected.
    pub public_chat_enabled: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: "0.0.0.0:8080".to_string(),
            jwt_secret: "dev-only-secret-change-me".to_string(),
            jwt_ttl: Duration::from_secs(30 * 24 * 3600),
            default_turn_timeout: Duration::from_secs(15),
            bot_delay: Duration::from_millis(1200),
            reconnect_window: Duration::from_secs(90),
            max_consecutive_timeouts: 3,
            fixed_seed: None,
            opening_grace_override: None,
            user_rate: (60.0, 30.0),
            ip_rate: (300.0, 100.0),
            chat_rate: (5.0, 1.0),
            google_client_id: None,
            smtp_host: None,
            smtp_port: 587,
            smtp_user: None,
            smtp_pass: None,
            smtp_from: None,
            primary_server_url: None,
            sync_secret: None,
            admin_token: None,
            log_read_token: None,
            public_chat_enabled: true,
        }
    }
}

impl ServerConfig {
    /// True when this server is the local primary and
    /// `primary_server_url` is its peer/mirror (Iran-primary mode).
    pub fn is_local_primary(&self) -> bool {
        self.primary_server_url.is_some()
    }

    /// Role label for admin stats / logs. `iran-primary` = local
    /// authority with a peer mirror; `mirror` = fallback server
    /// whose `/internal/*` API is open for the primary's sync;
    /// `primary` = standalone (no sync peer configured).
    pub fn server_role(&self) -> &'static str {
        if self.primary_server_url.is_some() {
            "iran-primary"
        } else if self.sync_secret.is_some() {
            "mirror"
        } else {
            "primary"
        }
    }

    /// Builds config from environment variables, falling back to defaults.
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(v) = std::env::var("BIND_ADDR") {
            cfg.bind_addr = v;
        } else if let Ok(v) = std::env::var("PORT") {
            // PaaS hosts (e.g. Altare) assign the port via $PORT.
            if v.parse::<u16>().is_ok() {
                cfg.bind_addr = format!("0.0.0.0:{v}");
            }
        }
        if let Ok(v) = std::env::var("JWT_SECRET") {
            cfg.jwt_secret = v;
        }
        // Owner 2026-12-27 fixed rule: each light is 15s and
        // the return window is 90s. TURN_TIMEOUT_MS /
        // RECONNECT_WINDOW_MS are deliberately NOT honoured:
        // a production env still pinning the old 30s/60s
        // values must not resurrect them on deploy.
        if let Ok(v) = std::env::var("BOT_DELAY_MS") {
            if let Ok(ms) = v.parse::<u64>() {
                cfg.bot_delay = Duration::from_millis(ms);
            }
        }
        if let Ok(v) = std::env::var("GOOGLE_CLIENT_ID") {
            if !v.trim().is_empty() {
                cfg.google_client_id = Some(v);
            }
        }
        for (key, slot) in [
            ("SMTP_HOST", &mut cfg.smtp_host),
            ("SMTP_USER", &mut cfg.smtp_user),
            ("SMTP_PASS", &mut cfg.smtp_pass),
            ("SMTP_FROM", &mut cfg.smtp_from),
        ] {
            if let Ok(v) = std::env::var(key) {
                if !v.trim().is_empty() { *slot = Some(v); }
            }
        }
        if let Ok(v) = std::env::var("SMTP_PORT") {
            if let Ok(port) = v.parse::<u16>() { cfg.smtp_port = port; }
        }
        if let Ok(v) = std::env::var("PRIMARY_SERVER_URL") {
            let v = v.trim().trim_end_matches('/').to_string();
            if !v.is_empty() { cfg.primary_server_url = Some(v); }
        }
        if let Ok(v) = std::env::var("SYNC_SECRET") {
            if !v.trim().is_empty() { cfg.sync_secret = Some(v); }
        }
        if let Ok(v) = std::env::var("ADMIN_TOKEN") {
            if !v.trim().is_empty() { cfg.admin_token = Some(v.trim().to_string()); }
        }
        if let Ok(v) = std::env::var("LOG_READ_TOKEN") {
            if !v.trim().is_empty() { cfg.log_read_token = Some(v); }
        }
        if let Ok(v) = std::env::var("PUBLIC_CHAT_ENABLED") {
            cfg.public_chat_enabled = !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            );
        }
        cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Owner 2026-12-27: 15s lights / 90s return window are
    /// fixed. A stale production env pinning the old
    /// TURN_TIMEOUT_MS=30000 / RECONNECT_WINDOW_MS=60000 must
    /// not change them.
    #[test]
    fn env_cannot_pin_old_turn_or_reconnect_values() {
        std::env::set_var("TURN_TIMEOUT_MS", "30000");
        std::env::set_var("RECONNECT_WINDOW_MS", "60000");
        let cfg = ServerConfig::from_env();
        std::env::remove_var("TURN_TIMEOUT_MS");
        std::env::remove_var("RECONNECT_WINDOW_MS");
        assert_eq!(cfg.default_turn_timeout, Duration::from_secs(15));
        assert_eq!(cfg.reconnect_window, Duration::from_secs(90));
    }

    /// Iran-primary flip needs no env edit: the existing
    /// PRIMARY_SERVER_URL on Iran now means peer/mirror URL with
    /// local authority; Altare (SYNC_SECRET only) is the mirror.
    #[test]
    fn existing_primary_server_url_env_means_iran_primary() {
        let mut cfg = ServerConfig::default();
        assert_eq!(cfg.server_role(), "primary");
        cfg.sync_secret = Some("s".to_string());
        assert_eq!(cfg.server_role(), "mirror");
        assert!(!cfg.is_local_primary());
        cfg.primary_server_url = Some("https://peer.example".to_string());
        assert_eq!(cfg.server_role(), "iran-primary");
        assert!(cfg.is_local_primary());
    }
}
