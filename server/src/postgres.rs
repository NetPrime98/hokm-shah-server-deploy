//! Postgres (sqlx) implementation of the user/match repositories.
//! Feature-gated (`postgres`); selected by `DATABASE_URL` in `main`.
//! Runtime queries only — no compile-time database needed to build.

use crate::client_logs::{LogRecord, LogRepository, MAX_LIST_LIMIT, MAX_ROWS, RETENTION_SECS};
use crate::repo::{
    AdminAudit, AdminMatch, AdminReport, AdminRepository, AdminStats, AdminTrendDay, AdminUser, AdminUserDetail, MatchRecord, MatchRepository, RepoError,
    NewsItem, RepoResult, UserRecord, UserRepository,
};
use async_trait::async_trait;
use sqlx::postgres::PgPoolOptions;
use sqlx::Row;
use uuid::Uuid;

pub struct PostgresRepo {
    pool: sqlx::PgPool,
}

impl PostgresRepo {
    pub async fn connect(url: &str) -> RepoResult<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .connect(url)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(Self { pool })
    }

    async fn insert_welcome_news(&self, user_id: Uuid) {
        let _ = sqlx::query(
            "INSERT INTO user_news (id, user_id, kind, title, body, created_at) \
             VALUES ($1,$2,'welcome',$3,$4,$5) ON CONFLICT (user_id, kind) DO NOTHING",
        ).bind(Uuid::new_v4()).bind(user_id)
        .bind(crate::repo::WELCOME_NEWS_TITLE)
        .bind(crate::repo::WELCOME_NEWS_BODY)
        .bind(crate::repo::now_unix())
        .execute(&self.pool).await;
    }

    /// Applies `server/migrations/*.sql` in order (idempotent).
    pub async fn run_migrations(&self) -> RepoResult<()> {
        for sql in [
            include_str!("../migrations/0001_init.sql"),
            include_str!("../migrations/0002_shop.sql"),
            include_str!("../migrations/0003_reports.sql"),
            include_str!("../migrations/0004_social.sql"),
            include_str!("../migrations/0005_haft.sql"),
            include_str!("../migrations/0006_rating.sql"),
            include_str!("../migrations/0007_email.sql"),
            include_str!("../migrations/0008_device.sql"),
            include_str!("../migrations/0009_admin.sql"),
            include_str!("../migrations/0010_client_logs.sql"),
            include_str!("../migrations/0011_shop_catalog_seed.sql"),
            include_str!("../migrations/0012_bot_learning.sql"),
            include_str!("../migrations/0013_news.sql"),
            include_str!("../migrations/0014_admin_pro.sql"),
            include_str!("../migrations/0015_xp.sql"),
            include_str!("../migrations/0016_missions.sql"),
            include_str!("../migrations/0017_shop_admin.sql"),
            include_str!("../migrations/0018_user_news.sql"),
            include_str!("../migrations/0019_wheel.sql"),
            include_str!("../migrations/0020_wheel_prizes.sql"),
            include_str!("../migrations/0021_deck_prices_double.sql"),
        ] {
            sqlx::raw_sql(sql)
                .execute(&self.pool)
                .await
                .map_err(|e| RepoError(e.to_string()))?;
        }
        Ok(())
    }
}

#[async_trait]
impl UserRepository for PostgresRepo {
    async fn create_user(&self, display_name: &str) -> RepoResult<UserRecord> {
        let user = UserRecord {
            id: Uuid::new_v4(),
            display_name: display_name.to_string(),
            username: None,
            google_sub: None,
            email: None,
            device_id: None,
            avatar_id: 1,
            created_at: crate::repo::now_unix(),
            username_changed_at: None,
        };
        sqlx::query("INSERT INTO users (id, display_name, created_at) VALUES ($1, $2, $3)")
            .bind(user.id)
            .bind(&user.display_name)
            .bind(user.created_at)
            .execute(&self.pool)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        self.insert_welcome_news(user.id).await;
        Ok(user)
    }

    async fn get_user(&self, id: Uuid) -> RepoResult<Option<UserRecord>> {
        let row = sqlx::query("SELECT id, display_name, username, google_sub, avatar_id, created_at, username_changed_at, email, device_id FROM users WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(row.map(|row| UserRecord {
            id: row.get("id"),
            display_name: row.get("display_name"),
            username: row.try_get("username").ok().flatten(),
            google_sub: row.try_get("google_sub").ok().flatten(),
            avatar_id: row.try_get("avatar_id").unwrap_or(1),
            created_at: row.get("created_at"),
            username_changed_at: row.try_get("username_changed_at").ok().flatten(),
            email: row.try_get("email").ok().flatten(),
            device_id: row.try_get("device_id").ok().flatten(),
        }))
    }

    async fn get_or_create_google_user(
        &self,
        google_sub: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        let row = sqlx::query(
            "SELECT id, display_name, username, google_sub, avatar_id, created_at, \
             username_changed_at, email, device_id FROM users WHERE google_sub = $1",
        )
        .bind(google_sub)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        if let Some(row) = row {
            return Ok(UserRecord {
                id: row.get("id"),
                display_name: row.get("display_name"),
                username: row.try_get("username").ok().flatten(),
                google_sub: row.try_get("google_sub").ok().flatten(),
                avatar_id: row.try_get("avatar_id").unwrap_or(1),
                created_at: row.get("created_at"),
                username_changed_at: row.try_get("username_changed_at").ok().flatten(),
                email: row.try_get("email").ok().flatten(),
            device_id: row.try_get("device_id").ok().flatten(),
            });
        }
        let user = UserRecord {
            id: Uuid::new_v4(),
            display_name: display_name.to_string(),
            username: None,
            google_sub: Some(google_sub.to_string()),
            email: None,
            device_id: None,
            avatar_id: 1,
            created_at: crate::repo::now_unix(),
            username_changed_at: None,
        };
        sqlx::query(
            "INSERT INTO users (id, display_name, google_sub, avatar_id, created_at) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(user.id)
        .bind(&user.display_name)
        .bind(&user.google_sub)
        .bind(user.avatar_id)
        .bind(user.created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        self.insert_welcome_news(user.id).await;
        Ok(user)
    }

    async fn get_or_create_email_user(
        &self,
        email: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        let row = sqlx::query(
            "SELECT id, display_name, username, google_sub, avatar_id, created_at, \
             username_changed_at, email, device_id FROM users WHERE lower(email) = lower($1)",
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        if let Some(row) = row {
            return Ok(UserRecord {
                id: row.get("id"),
                display_name: row.get("display_name"),
                username: row.try_get("username").ok().flatten(),
                google_sub: row.try_get("google_sub").ok().flatten(),
                email: row.try_get("email").ok().flatten(),
            device_id: row.try_get("device_id").ok().flatten(),
                avatar_id: row.try_get("avatar_id").unwrap_or(1),
                created_at: row.get("created_at"),
                username_changed_at: row.try_get("username_changed_at").ok().flatten(),
            });
        }
        let user = UserRecord {
            id: Uuid::new_v4(),
            display_name: display_name.to_string(),
            username: None,
            google_sub: None,
            email: Some(email.to_string()),
            device_id: None,
            avatar_id: 1,
            created_at: crate::repo::now_unix(),
            username_changed_at: None,
        };
        sqlx::query(
            "INSERT INTO users (id, display_name, email, avatar_id, created_at) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(user.id)
        .bind(&user.display_name)
        .bind(&user.email)
        .bind(user.avatar_id)
        .bind(user.created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        self.insert_welcome_news(user.id).await;
        Ok(user)
    }

    async fn get_or_create_device_user(
        &self,
        device_id: &str,
        display_name: &str,
    ) -> RepoResult<UserRecord> {
        let row = sqlx::query(
            "SELECT id, display_name, username, google_sub, avatar_id, created_at, \
             username_changed_at, email, device_id FROM users WHERE device_id = $1",
        )
        .bind(device_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        if let Some(row) = row {
            return Ok(UserRecord {
                id: row.get("id"),
                display_name: row.get("display_name"),
                username: row.try_get("username").ok().flatten(),
                google_sub: row.try_get("google_sub").ok().flatten(),
                email: row.try_get("email").ok().flatten(),
                device_id: row.try_get("device_id").ok().flatten(),
                avatar_id: row.try_get("avatar_id").unwrap_or(1),
                created_at: row.get("created_at"),
                username_changed_at: row.try_get("username_changed_at").ok().flatten(),
            });
        }
        let user = UserRecord {
            id: Uuid::new_v4(),
            display_name: display_name.to_string(),
            username: None,
            google_sub: None,
            email: None,
            device_id: Some(device_id.to_string()),
            avatar_id: 1,
            created_at: crate::repo::now_unix(),
            username_changed_at: None,
        };
        sqlx::query(
            "INSERT INTO users (id, display_name, device_id, avatar_id, created_at) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(user.id)
        .bind(&user.display_name)
        .bind(&user.device_id)
        .bind(user.avatar_id)
        .bind(user.created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        self.insert_welcome_news(user.id).await;
        Ok(user)
    }

    async fn username_taken(&self, username: &str, except: Option<Uuid>) -> RepoResult<bool> {
        let row = sqlx::query(
            "SELECT id FROM users WHERE lower(username) = lower($1) \
             AND ($2::uuid IS NULL OR id <> $2)",
        )
        .bind(username)
        .bind(except)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(row.is_some())
    }

    async fn set_username(
        &self,
        id: Uuid,
        username: &str,
        avatar_id: i64,
    ) -> RepoResult<UserRecord> {
        if self.username_taken(username, Some(id)).await? {
            return Err(RepoError("username_taken".into()));
        }
        let current = self
            .get_user(id)
            .await?
            .ok_or_else(|| RepoError("user_not_found".into()))?;
        let same_name = current
            .username
            .as_deref()
            .map(|u| u.eq_ignore_ascii_case(username))
            .unwrap_or(false);
        if current.username.is_some() && !same_name {
            if let Some(changed) = current.username_changed_at {
                if crate::repo::now_unix() - changed < 30 * 24 * 3600 {
                    return Err(RepoError("username_change_too_soon".into()));
                }
            }
        }
        sqlx::query(
            "UPDATE users SET username = $1, display_name = $1, avatar_id = $2, \
             username_changed_at = $3 WHERE id = $4",
        )
        .bind(username)
        .bind(crate::repo::fixed_avatar(current.avatar_id, avatar_id))
        .bind(crate::repo::now_unix())
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        self.get_user(id)
            .await?
            .ok_or_else(|| RepoError("user_not_found".into()))
    }
    async fn set_avatar(&self, id: Uuid, avatar_id: i64) -> RepoResult<UserRecord> {
        let current = self
            .get_user(id)
            .await?
            .ok_or_else(|| RepoError("user_not_found".into()))?;
        sqlx::query("UPDATE users SET avatar_id = $1 WHERE id = $2")
            .bind(crate::repo::fixed_avatar(current.avatar_id, avatar_id))
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        self.get_user(id)
            .await?
            .ok_or_else(|| RepoError("user_not_found".into()))
    }
    async fn find_google_user(&self, google_sub: &str) -> RepoResult<Option<UserRecord>> {
        let row = sqlx::query(
            "SELECT id, display_name, username, google_sub, avatar_id, created_at, \
             username_changed_at, email, device_id FROM users WHERE google_sub = $1",
        ).bind(google_sub).fetch_optional(&self.pool).await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(row.map(|row| UserRecord {
            id: row.get("id"), display_name: row.get("display_name"),
            username: row.try_get("username").ok().flatten(),
            google_sub: row.try_get("google_sub").ok().flatten(),
            avatar_id: row.try_get("avatar_id").unwrap_or(1),
            created_at: row.get("created_at"),
            username_changed_at: row.try_get("username_changed_at").ok().flatten(),
            email: row.try_get("email").ok().flatten(),
            device_id: row.try_get("device_id").ok().flatten(),
        }))
    }

    async fn find_email_user(&self, email: &str) -> RepoResult<Option<UserRecord>> {
        let row = sqlx::query(
            "SELECT id, display_name, username, google_sub, avatar_id, created_at, \
             username_changed_at, email, device_id FROM users WHERE lower(email) = lower($1)",
        ).bind(email).fetch_optional(&self.pool).await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(row.map(|row| UserRecord {
            id: row.get("id"), display_name: row.get("display_name"),
            username: row.try_get("username").ok().flatten(),
            google_sub: row.try_get("google_sub").ok().flatten(),
            avatar_id: row.try_get("avatar_id").unwrap_or(1),
            created_at: row.get("created_at"),
            username_changed_at: row.try_get("username_changed_at").ok().flatten(),
            email: row.try_get("email").ok().flatten(),
            device_id: row.try_get("device_id").ok().flatten(),
        }))
    }

    async fn find_device_user(&self, device_id: &str) -> RepoResult<Option<UserRecord>> {
        let row = sqlx::query(
            "SELECT id, display_name, username, google_sub, avatar_id, created_at, \
             username_changed_at, email, device_id FROM users WHERE device_id = $1",
        ).bind(device_id).fetch_optional(&self.pool).await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(row.map(|row| UserRecord {
            id: row.get("id"), display_name: row.get("display_name"),
            username: row.try_get("username").ok().flatten(),
            google_sub: row.try_get("google_sub").ok().flatten(),
            avatar_id: row.try_get("avatar_id").unwrap_or(1),
            created_at: row.get("created_at"),
            username_changed_at: row.try_get("username_changed_at").ok().flatten(),
            email: row.try_get("email").ok().flatten(),
            device_id: row.try_get("device_id").ok().flatten(),
        }))
    }

    async fn find_username_user(&self, username: &str) -> RepoResult<Option<UserRecord>> {
        let row = sqlx::query(
            "SELECT id, display_name, username, google_sub, avatar_id, created_at, \
             username_changed_at, email, device_id FROM users \
             WHERE lower(username) = lower($1)",
        ).bind(username).fetch_optional(&self.pool).await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(row.map(|row| UserRecord {
            id: row.get("id"), display_name: row.get("display_name"),
            username: row.try_get("username").ok().flatten(),
            google_sub: row.try_get("google_sub").ok().flatten(),
            avatar_id: row.try_get("avatar_id").unwrap_or(1),
            created_at: row.get("created_at"),
            username_changed_at: row.try_get("username_changed_at").ok().flatten(),
            email: row.try_get("email").ok().flatten(),
            device_id: row.try_get("device_id").ok().flatten(),
        }))
    }

    async fn update_user_identity(&self, user: &UserRecord) -> RepoResult<UserRecord> {
        sqlx::query(
            "UPDATE users SET display_name = $2, username = $3, google_sub = $4, \
             email = $5, device_id = $6, avatar_id = $7, username_changed_at = $8 \
             WHERE id = $1",
        )
        .bind(user.id).bind(&user.display_name).bind(&user.username)
        .bind(&user.google_sub).bind(&user.email).bind(&user.device_id)
        .bind(user.avatar_id).bind(user.username_changed_at)
        .execute(&self.pool).await
        .map_err(|e| RepoError(e.to_string()))?;
        self.get_user(user.id).await?
            .ok_or_else(|| RepoError("user_not_found".into()))
    }
}

#[async_trait]
impl MatchRepository for PostgresRepo {
    async fn save_match(&self, record: &MatchRecord) -> RepoResult<()> {
        sqlx::query(
            "INSERT INTO matches (id, game, room_code, rules, seed_hex, action_log, \
             winner_team, scores, players, started_at, finished_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(record.id)
        .bind(&record.game)
        .bind(&record.room_code)
        .bind(&record.rules)
        .bind(&record.seed_hex)
        .bind(&record.action_log)
        .bind(record.winner_team)
        .bind(&record.scores)
        .bind(&record.players)
        .bind(record.started_at)
        .bind(record.finished_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(())
    }

    async fn get_match(&self, id: Uuid) -> RepoResult<Option<MatchRecord>> {
        let row = sqlx::query(
            "SELECT id, game, room_code, rules, seed_hex, action_log, winner_team, \
             scores, players, started_at, finished_at FROM matches WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(row.map(|row| MatchRecord {
            id: row.get("id"),
            game: row.get("game"),
            room_code: row.get("room_code"),
            rules: row.get("rules"),
            seed_hex: row.get("seed_hex"),
            action_log: row.get("action_log"),
            winner_team: row.get("winner_team"),
            scores: row.get("scores"),
            players: row.get("players"),
            started_at: row.get("started_at"),
            finished_at: row.get("finished_at"),
        }))
    }
}

use crate::repo::{LedgerEntry, WalletRepository};

#[async_trait]
impl WalletRepository for PostgresRepo {
    async fn balance(&self, user_id: Uuid) -> RepoResult<i64> {
        let row = sqlx::query("SELECT balance_shahi FROM wallets WHERE user_id = $1")
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(row.map(|r| r.get("balance_shahi")).unwrap_or(0))
    }

    async fn credit(
        &self,
        user_id: Uuid,
        amount_shahi: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        self.apply_delta(user_id, amount_shahi, reason, reference)
            .await
    }

    async fn debit(
        &self,
        user_id: Uuid,
        amount_shahi: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        self.apply_delta(user_id, -amount_shahi, reason, reference)
            .await
    }

    async fn ledger(&self, user_id: Uuid) -> RepoResult<Vec<LedgerEntry>> {
        let rows = sqlx::query(
            "SELECT id, user_id, delta_shahi, balance_after, reason, reference, created_at \
             FROM wallet_ledger WHERE user_id = $1 ORDER BY created_at, id",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|row| LedgerEntry {
                id: row.get("id"),
                user_id: row.get("user_id"),
                delta_shahi: row.get("delta_shahi"),
                balance_after: row.get("balance_after"),
                reason: row.get("reason"),
                reference: row.get("reference"),
                created_at: row.get("created_at"),
            })
            .collect())
    }

    async fn grant_item(&self, user_id: Uuid, item_id: &str) -> RepoResult<()> {
        // inventory.item_id FK -> catalog_items: ensure row exists
        // (missing seed caused purchase 503, 2026-12-24).
        sqlx::query(
            "INSERT INTO catalog_items (id, item_type, price_shahi, active) \
             VALUES ($1, 'marker', 0, FALSE) ON CONFLICT (id) DO NOTHING",
        ).bind(item_id).execute(&self.pool).await
        .map_err(|e| RepoError(e.to_string()))?;
        sqlx::query(
            "INSERT INTO inventory (user_id, item_id, acquired_at) VALUES ($1,$2,$3) \
             ON CONFLICT (user_id, item_id) DO NOTHING",
        )
        .bind(user_id)
        .bind(item_id)
        .bind(crate::repo::now_unix())
        .execute(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(())
    }

    async fn inventory(&self, user_id: Uuid) -> RepoResult<Vec<String>> {
        let rows = sqlx::query(
            "SELECT item_id FROM inventory WHERE user_id = $1 ORDER BY acquired_at, item_id",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        let mut items: Vec<String> =
            rows.into_iter().map(|row| row.get("item_id")).collect();
        // Unexpired temp grants (wheel temp_* prizes) ride along;
        // expired ones drop out, permanent rows are untouched.
        let temp_rows = sqlx::query(
            "SELECT item_id FROM temp_item_grants \
             WHERE user_id = $1 AND expires_at > $2 ORDER BY expires_at, item_id",
        )
        .bind(user_id)
        .bind(crate::repo::now_unix())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        for row in temp_rows {
            let item_id: String = row.get("item_id");
            if !items.contains(&item_id) {
                items.push(item_id);
            }
        }
        Ok(items)
    }

    async fn permanent_inventory(&self, user_id: Uuid) -> RepoResult<Vec<String>> {
        let rows = sqlx::query(
            "SELECT item_id FROM inventory WHERE user_id = $1 ORDER BY acquired_at, item_id",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(rows.into_iter().map(|row| row.get("item_id")).collect())
    }

    async fn grant_temp_item(
        &self,
        user_id: Uuid,
        item_id: &str,
        expires_at: i64,
        reference: &str,
    ) -> RepoResult<()> {
        sqlx::query(
            "INSERT INTO temp_item_grants \
             (reference, user_id, item_id, expires_at, created_at) \
             VALUES ($1,$2,$3,$4,$5) ON CONFLICT (user_id, reference) DO NOTHING",
        )
        .bind(reference)
        .bind(user_id)
        .bind(item_id)
        .bind(expires_at)
        .bind(crate::repo::now_unix())
        .execute(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(())
    }

    async fn grant_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<()> {
        sqlx::query(
            "INSERT INTO entry_tickets (grant_reference, user_id, granted_at) \
             VALUES ($1,$2,$3) ON CONFLICT (user_id, grant_reference) DO NOTHING",
        )
        .bind(reference)
        .bind(user_id)
        .bind(crate::repo::now_unix())
        .execute(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(())
    }

    async fn entry_ticket_count(&self, user_id: Uuid) -> RepoResult<i64> {
        let row = sqlx::query(
            "SELECT COUNT(*) AS n FROM entry_tickets \
             WHERE user_id = $1 AND consumed_at IS NULL",
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(row.try_get("n").unwrap_or(0))
    }

    async fn consume_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<bool> {
        // Same entry reference already ticket-paid: retry, do
        // not burn another ticket.
        let existing = sqlx::query(
            "SELECT grant_reference FROM entry_tickets \
             WHERE user_id = $1 AND consume_reference = $2",
        )
        .bind(user_id)
        .bind(reference)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        if existing.is_some() {
            return Ok(true);
        }
        // Atomically take the oldest unconsumed ticket. The
        // unique consume_reference also stops two concurrent
        // calls for the same entry burning two tickets: the
        // loser gets a unique violation and re-reads as paid.
        let updated = sqlx::query(
            "UPDATE entry_tickets SET consumed_at = $3, consume_reference = $2 \
             WHERE grant_reference = ( \
                 SELECT grant_reference FROM entry_tickets \
                 WHERE user_id = $1 AND consumed_at IS NULL \
                 ORDER BY granted_at, grant_reference LIMIT 1 \
                 FOR UPDATE SKIP LOCKED) \
             RETURNING grant_reference",
        )
        .bind(user_id)
        .bind(reference)
        .bind(crate::repo::now_unix())
        .fetch_optional(&self.pool)
        .await;
        match updated {
            Ok(row) => Ok(row.is_some()),
            Err(e) if e.to_string().contains("duplicate") || e.to_string().contains("unique") => {
                let existing = sqlx::query(
                    "SELECT grant_reference FROM entry_tickets \
                     WHERE user_id = $1 AND consume_reference = $2",
                )
                .bind(user_id)
                .bind(reference)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| RepoError(e.to_string()))?;
                Ok(existing.is_some())
            }
            Err(e) => Err(RepoError(e.to_string())),
        }
    }

    async fn release_entry_ticket(&self, user_id: Uuid, reference: &str) -> RepoResult<bool> {
        let updated = sqlx::query(
            "UPDATE entry_tickets SET consumed_at = NULL, consume_reference = NULL \
             WHERE user_id = $1 AND consume_reference = $2 \
             RETURNING grant_reference",
        )
        .bind(user_id)
        .bind(reference)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(updated.is_some())
    }


    async fn catalog_item(&self, item_id: &str) -> RepoResult<Option<crate::repo::CatalogItem>> {
        let row = sqlx::query(
            "SELECT id, name_fa, item_type, currency, price_shahi, active \
             FROM catalog_items WHERE id = $1",
        ).bind(item_id).fetch_optional(&self.pool).await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(row.map(|r| crate::repo::CatalogItem {
            id: r.get("id"), name_fa: r.get("name_fa"),
            item_type: r.get("item_type"), currency: r.get("currency"),
            price: r.get("price_shahi"), active: r.get("active"),
        }))
    }
    async fn catalog(&self) -> RepoResult<Vec<crate::repo::CatalogItem>> {
        let rows = sqlx::query(
            "SELECT id, name_fa, item_type, currency, price_shahi, active \
             FROM catalog_items WHERE item_type <> 'marker' ORDER BY item_type, id",
        ).fetch_all(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(rows.iter().map(|r| crate::repo::CatalogItem {
            id: r.get("id"), name_fa: r.get("name_fa"),
            item_type: r.get("item_type"), currency: r.get("currency"),
            price: r.get("price_shahi"), active: r.get("active"),
        }).collect())
    }

    async fn purchase_item(
        &self,
        user_id: Uuid,
        item_id: &str,
        price_shahi: i64,
    ) -> RepoResult<(i64, bool)> {
        if price_shahi <= 0 {
            return Err(RepoError("invalid shop price".into()));
        }
        let mut tx = self.pool.begin().await.map_err(|e| RepoError(e.to_string()))?;
        sqlx::query(
            "INSERT INTO wallets (user_id, balance_shahi, updated_at) VALUES ($1, 0, $2) \
             ON CONFLICT (user_id) DO NOTHING",
        ).bind(user_id).bind(crate::repo::now_unix())
        .execute(&mut *tx).await.map_err(|e| RepoError(e.to_string()))?;
        let row = sqlx::query("SELECT balance_shahi FROM wallets WHERE user_id = $1 FOR UPDATE")
            .bind(user_id).fetch_one(&mut *tx).await.map_err(|e| RepoError(e.to_string()))?;
        let current: i64 = row.get("balance_shahi");
        let owned = sqlx::query("SELECT item_id FROM inventory WHERE user_id = $1 AND item_id = $2")
            .bind(user_id).bind(item_id).fetch_optional(&mut *tx).await
            .map_err(|e| RepoError(e.to_string()))?;
        if owned.is_some() {
            return Ok((current, true));
        }
        if current < price_shahi {
            return Err(RepoError("insufficient شاهی balance".into()));
        }
        let balance = current - price_shahi;
        sqlx::query("UPDATE wallets SET balance_shahi = $2, updated_at = $3 WHERE user_id = $1")
            .bind(user_id).bind(balance).bind(crate::repo::now_unix())
            .execute(&mut *tx).await.map_err(|e| RepoError(e.to_string()))?;
        sqlx::query(
            "INSERT INTO wallet_ledger \
             (id, user_id, delta_shahi, balance_after, reason, reference, created_at) \
             VALUES ($1,$2,$3,$4,'shop_purchase',$5,$6)",
        ).bind(Uuid::new_v4()).bind(user_id).bind(-price_shahi).bind(balance)
        .bind(item_id).bind(crate::repo::now_unix())
        .execute(&mut *tx).await.map_err(|e| RepoError(e.to_string()))?;
        sqlx::query(
            "INSERT INTO catalog_items (id, item_type, price_shahi, active) \
             VALUES ($1, 'shop', $2, TRUE) ON CONFLICT (id) DO NOTHING",
        ).bind(item_id).bind(price_shahi)
        .execute(&mut *tx).await.map_err(|e| RepoError(e.to_string()))?;
        sqlx::query(
            "INSERT INTO inventory (user_id, item_id, acquired_at) VALUES ($1,$2,$3) \
             ON CONFLICT (user_id, item_id) DO NOTHING",
        ).bind(user_id).bind(item_id).bind(crate::repo::now_unix())
        .execute(&mut *tx).await.map_err(|e| RepoError(e.to_string()))?;
        tx.commit().await.map_err(|e| RepoError(e.to_string()))?;
        Ok((balance, false))
    }
}

impl PostgresRepo {
    /// Transactional شاهی delta: lock wallet row, idempotency check via
    /// the ledger unique index, balance update + ledger insert atomically.
    async fn apply_delta(
        &self,
        user_id: Uuid,
        delta: i64,
        reason: &str,
        reference: Option<&str>,
    ) -> RepoResult<i64> {
        if delta == 0 {
            return Err(RepoError("zero شاهی delta".into()));
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        sqlx::query(
            "INSERT INTO wallets (user_id, balance_shahi, updated_at) VALUES ($1, 0, $2) \
             ON CONFLICT (user_id) DO NOTHING",
        )
        .bind(user_id)
        .bind(crate::repo::now_unix())
        .execute(&mut *tx)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        let row = sqlx::query("SELECT balance_shahi FROM wallets WHERE user_id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        let current: i64 = row.get("balance_shahi");
        if let Some(reference) = reference {
            let existing = sqlx::query(
                "SELECT id FROM wallet_ledger \
                 WHERE user_id = $1 AND reason = $2 AND reference = $3",
            )
            .bind(user_id)
            .bind(reason)
            .bind(reference)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
            if existing.is_some() {
                return Ok(current);
            }
        }
        let balance = current + delta;
        if balance < 0 {
            return Err(RepoError("insufficient شاهی balance".into()));
        }
        sqlx::query("UPDATE wallets SET balance_shahi = $2, updated_at = $3 WHERE user_id = $1")
            .bind(user_id)
            .bind(balance)
            .bind(crate::repo::now_unix())
            .execute(&mut *tx)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        sqlx::query(
            "INSERT INTO wallet_ledger \
             (id, user_id, delta_shahi, balance_after, reason, reference, created_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7)",
        )
        .bind(Uuid::new_v4())
        .bind(user_id)
        .bind(delta)
        .bind(balance)
        .bind(reason)
        .bind(reference)
        .bind(crate::repo::now_unix())
        .execute(&mut *tx)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        tx.commit().await.map_err(|e| RepoError(e.to_string()))?;
        Ok(balance)
    }
}

use crate::repo::{ModerationRepository, ReportRecord};

#[async_trait]
impl ModerationRepository for PostgresRepo {
    async fn save_report(&self, record: &ReportRecord) -> RepoResult<()> {
        sqlx::query(
            "INSERT INTO reports (id, reporter_user_id, reported_user_id, room_id, reason, created_at) \
             VALUES ($1,$2,$3,$4,$5,$6)",
        )
        .bind(record.id)
        .bind(record.reporter_user_id)
        .bind(record.reported_user_id)
        .bind(record.room_id)
        .bind(&record.reason)
        .bind(record.created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(())
    }
}

use crate::rating::RatingRecord;
use crate::repo::RatingRepository;

fn rating_from_row(row: &sqlx::postgres::PgRow) -> RatingRecord {
    RatingRecord {
        user_id: row.get("user_id"),
        points: row.get("points"),
        wins: row.get("wins"),
        losses: row.get("losses"),
        streak: row.get("streak"),
        best_streak: row.get("best_streak"),
        last_delta: row.get("last_delta"),
        updated_at: row.get("updated_at"),
        xp: row.try_get("xp").ok().flatten().unwrap_or(0),
    }
}

/// شمار بازیکن in Postgres (migration 0006). Until now rating lived
/// only in memory and reset on every restart; wiring it here makes
/// the primary server's rating durable and shared with the
/// secondary through the sync API.
#[async_trait]
impl RatingRepository for PostgresRepo {
    async fn rating(&self, user_id: Uuid) -> RepoResult<RatingRecord> {
        let row = sqlx::query(
            "SELECT user_id, points, wins, losses, streak, best_streak, \
             last_delta, updated_at, xp FROM player_ratings WHERE user_id = $1",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(row
            .map(|r| rating_from_row(&r))
            .unwrap_or_else(|| RatingRecord::new(user_id)))
    }

    async fn add_xp(&self, user_id: Uuid, amount: i64, reference: &str) -> RepoResult<i64> {
        if amount <= 0 {
            return Err(RepoError("invalid xp amount".into()));
        }
        let mut tx = self.pool.begin().await.map_err(|e| RepoError(e.to_string()))?;
        // Idempotency row first: only the first writer bumps XP.
        let inserted = sqlx::query(
            "INSERT INTO xp_grants (user_id, reference, amount, created_at)              VALUES ($1,$2,$3,$4) ON CONFLICT (user_id, reference) DO NOTHING",
        )
        .bind(user_id)
        .bind(reference)
        .bind(amount)
        .bind(crate::repo::now_unix())
        .execute(&mut *tx)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        if inserted.rows_affected() > 0 {
            // Bump from effective XP (stored can lag the
            // retroactive wins/losses conversion).
            sqlx::query(
                "INSERT INTO player_ratings (user_id, xp, updated_at) VALUES ($1,$2,$3)                  ON CONFLICT (user_id) DO UPDATE SET                  xp = GREATEST(player_ratings.xp,                                player_ratings.wins * 30 + player_ratings.losses * 12) + $2,                  updated_at = $3",
            )
            .bind(user_id)
            .bind(amount)
            .bind(crate::repo::now_unix())
            .execute(&mut *tx)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        }
        let row = sqlx::query(
            "SELECT xp, wins, losses FROM player_ratings WHERE user_id = $1",
        )
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        tx.commit().await.map_err(|e| RepoError(e.to_string()))?;
        Ok(row
            .map(|r| {
                let xp: i64 = r.try_get("xp").unwrap_or(0);
                let wins: i64 = r.try_get("wins").unwrap_or(0);
                let losses: i64 = r.try_get("losses").unwrap_or(0);
                xp.max(wins * 30 + losses * 12)
            })
            .unwrap_or(0))
    }

    async fn apply_match_rating(
        &self,
        match_id: Uuid,
        players: &serde_json::Value,
        winner_team: i16,
    ) -> RepoResult<Vec<(Uuid, i64)>> {
        let seats: Vec<Option<Uuid>> = players
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|v| v.as_str().and_then(|t| Uuid::parse_str(t).ok()))
                    .collect()
            })
            .unwrap_or_default();
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        // Idempotency: first writer wins, replays are no-ops.
        let inserted = sqlx::query(
            "INSERT INTO rating_applied_matches (match_id, applied_at) VALUES ($1, $2) \
             ON CONFLICT (match_id) DO NOTHING",
        )
        .bind(match_id)
        .bind(crate::repo::now_unix())
        .execute(&mut *tx)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        if inserted.rows_affected() == 0 {
            return Ok(Vec::new());
        }
        // Load (or seed) every human seat's row, locked for update.
        let mut records: std::collections::HashMap<Uuid, RatingRecord> =
            std::collections::HashMap::new();
        for user_id in seats.iter().flatten() {
            sqlx::query(
                "INSERT INTO player_ratings (user_id) VALUES ($1) \
                 ON CONFLICT (user_id) DO NOTHING",
            )
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
            let row = sqlx::query(
                "SELECT user_id, points, wins, losses, streak, best_streak, \
                 last_delta, updated_at, xp FROM player_ratings \
                 WHERE user_id = $1 FOR UPDATE",
            )
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
            records.insert(*user_id, rating_from_row(&row));
        }
        let points_of = |seat: usize| -> i64 {
            seats
                .get(seat)
                .copied()
                .flatten()
                .and_then(|id| records.get(&id))
                .map(|r| r.points)
                .unwrap_or(crate::rating::START)
        };
        let team_avg = |team: i16| -> i64 {
            let members: Vec<i64> = (0..seats.len())
                .filter(|seat| (*seat as i16) % 2 == team)
                .map(points_of)
                .collect();
            if members.is_empty() {
                crate::rating::START
            } else {
                members.iter().sum::<i64>() / members.len() as i64
            }
        };
        let avg = [team_avg(0), team_avg(1)];
        let now = crate::repo::now_unix();
        let mut changes = Vec::new();
        for (seat, occupant) in seats.iter().enumerate() {
            let Some(user_id) = occupant else { continue };
            let team = (seat as i16) % 2;
            let Some(record) = records.get_mut(user_id) else { continue };
            let change = crate::rating::apply(
                record,
                avg[(1 - team) as usize],
                team == winner_team,
                now,
            );
            sqlx::query(
                "UPDATE player_ratings SET points = $2, wins = $3, losses = $4, \
                 streak = $5, best_streak = $6, last_delta = $7, updated_at = $8, xp = $9 \
                 WHERE user_id = $1",
            )
            .bind(user_id)
            .bind(record.points)
            .bind(record.wins)
            .bind(record.losses)
            .bind(record.streak)
            .bind(record.best_streak)
            .bind(record.last_delta)
            .bind(record.updated_at)
            .bind(record.xp())
            .execute(&mut *tx)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
            changes.push((*user_id, change));
        }
        tx.commit().await.map_err(|e| RepoError(e.to_string()))?;
        Ok(changes)
    }

    async fn leaderboard(&self, limit: usize) -> RepoResult<Vec<RatingRecord>> {
        let rows = sqlx::query(
            "SELECT user_id, points, wins, losses, streak, best_streak, \
             last_delta, updated_at, xp FROM player_ratings \
             ORDER BY points DESC, wins DESC LIMIT $1",
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(rows.iter().map(rating_from_row).collect())
    }
    async fn merge_rating(&self, canonical: Uuid, other: Uuid) -> RepoResult<()> {
        if canonical == other { return Ok(()); }
        let can = self.rating(canonical).await?;
        let oth = self.rating(other).await?;
        let points = (can.points + oth.points - crate::rating::START)
            .max(crate::rating::FLOOR);
        let now = crate::repo::now_unix();
        sqlx::query(
            "INSERT INTO player_ratings (user_id, points, wins, losses, streak, \
             best_streak, last_delta, updated_at, xp) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) \
             ON CONFLICT (user_id) DO UPDATE SET points=$2, wins=$3, losses=$4, \
             streak=$5, best_streak=$6, last_delta=$7, updated_at=$8, xp=$9",
        )
        .bind(canonical).bind(points).bind(can.wins + oth.wins)
        .bind(can.losses + oth.losses).bind(can.streak)
        .bind(can.best_streak.max(oth.best_streak)).bind(can.last_delta).bind(now)
        .bind(can.xp() + oth.xp())
        .execute(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        sqlx::query(
            "INSERT INTO player_ratings (user_id, points, wins, losses, streak, \
             best_streak, last_delta, updated_at, xp) VALUES ($1,$2,0,0,0,0,0,$3,0) \
             ON CONFLICT (user_id) DO UPDATE SET points=$2, wins=0, losses=0, \
             streak=0, best_streak=0, last_delta=0, updated_at=$3, xp=0",
        )
        .bind(other).bind(crate::rating::START).bind(now)
        .execute(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(())
    }

    async fn bot_profile(
        &self,
        user_id: Uuid,
        game: &str,
    ) -> RepoResult<hokm_engine::adaptive::BotProfile> {
        let row = sqlx::query(
            "SELECT profile FROM bot_learning WHERE user_id = $1 AND game = $2",
        )
        .bind(user_id)
        .bind(game)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(row
            .and_then(|r| {
                use sqlx::Row;
                let value: serde_json::Value = r.try_get("profile").ok()?;
                serde_json::from_value(value).ok()
            })
            .unwrap_or_default())
    }

    async fn apply_bot_learning(
        &self,
        match_id: Uuid,
        game: &str,
        players: &serde_json::Value,
        winner_team: i16,
        scores: &serde_json::Value,
        action_log: &serde_json::Value,
    ) -> RepoResult<()> {
        let inserted = sqlx::query(
            "INSERT INTO bot_learning_applied_matches (match_id, applied_at) \
             VALUES ($1, $2) ON CONFLICT (match_id) DO NOTHING",
        )
        .bind(match_id)
        .bind(crate::repo::now_unix())
        .execute(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        if inserted.rows_affected() == 0 {
            return Ok(());
        }
        let player_count = players.as_array().map(|a| a.len()).unwrap_or(4);
        let margin = crate::repo::match_margin(scores);
        for (seat, user_id) in crate::repo::human_seats(players) {
            let mut profile = self.bot_profile(user_id, game).await?;
            crate::repo::learn_from_match(
                &mut profile,
                game,
                seat,
                player_count,
                (seat % 2) as i16 == winner_team,
                margin,
                action_log,
            );
            sqlx::query(
                "INSERT INTO bot_learning (user_id, game, profile, updated_at) \
                 VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (user_id, game) DO UPDATE \
                 SET profile = $3, updated_at = $4",
            )
            .bind(user_id)
            .bind(game)
            .bind(serde_json::to_value(&profile).unwrap_or_default())
            .bind(crate::repo::now_unix())
            .execute(&self.pool)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        }
        Ok(())
    }
}


#[async_trait]
impl AdminRepository for PostgresRepo {
    async fn admin_stats(&self, now: i64) -> RepoResult<AdminStats> {
        let day = now - now.rem_euclid(86_400);
        let row = sqlx::query(
            "SELECT \
             (SELECT COUNT(*) FROM users) AS total_users, \
             (SELECT COUNT(*) FROM users WHERE username IS NOT NULL) AS registered_users, \
             (SELECT COUNT(DISTINCT device_id) FROM users WHERE device_id IS NOT NULL) AS device_installs, \
             (SELECT COUNT(*) FROM users WHERE last_seen_at >= $1) AS active_7d, \
             (SELECT COUNT(*) FROM users WHERE last_seen_at >= $2) AS active_30d, \
             (SELECT COUNT(*) FROM users WHERE created_at >= $3) AS new_today, \
             (SELECT COUNT(*) FROM users WHERE banned_at IS NOT NULL AND (ban_until IS NULL OR ban_until > $4)) AS banned_users, \
             (SELECT COUNT(*) FROM matches) AS total_matches, \
             (SELECT COUNT(*) FROM matches WHERE finished_at >= $3) AS matches_today, \
             (SELECT COUNT(*) FROM matches WHERE game='hokm') AS matches_hokm, \
             (SELECT COUNT(*) FROM matches WHERE game='shelem') AS matches_shelem, \
             (SELECT COUNT(*) FROM matches WHERE game='haft') AS matches_haft, \
             (SELECT COALESCE(SUM(balance_shahi),0)::bigint FROM wallets) AS total_shahi, \
             (SELECT COUNT(*) FROM reports) AS reports, \
             (SELECT COUNT(*) FROM users WHERE last_seen_at >= $3) AS active_today, \
             (SELECT COUNT(*) FROM users WHERE created_at >= $1) AS new_7d, \
             (SELECT COUNT(*) FROM users WHERE created_at >= $2) AS new_30d, \
             (SELECT COUNT(*) FROM matches WHERE finished_at >= $1) AS matches_7d, \
             (SELECT COUNT(*) FROM matches WHERE finished_at >= $2) AS matches_30d, \
             (SELECT COALESCE(SUM(delta_shahi),0)::bigint FROM wallet_ledger WHERE delta_shahi > 0) AS shahi_issued, \
             (SELECT COALESCE(SUM(-delta_shahi),0)::bigint FROM wallet_ledger WHERE delta_shahi < 0) AS shahi_spent, \
             (SELECT COUNT(*) FROM wallet_ledger WHERE reason='referral') AS referrals, \
             (SELECT COUNT(*) FROM wallet_ledger WHERE reason='shop_purchase') AS purchases, \
             (SELECT COUNT(*) FROM friendships) AS friendships, \
             (SELECT COUNT(*) FROM news) AS news_count, \
             (SELECT COUNT(*) FROM reports WHERE COALESCE(status,'open')='open') AS reports_open",
        )
        .bind(now - 7 * 86_400).bind(now - 30 * 86_400).bind(day).bind(now)
        .fetch_one(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(AdminStats {
            total_users: row.get("total_users"),
            registered_users: row.get("registered_users"),
            device_installs: row.get("device_installs"),
            active_7d: row.get("active_7d"),
            active_30d: row.get("active_30d"),
            new_today: row.get("new_today"),
            banned_users: row.get("banned_users"),
            total_matches: row.get("total_matches"),
            matches_today: row.get("matches_today"),
            matches_hokm: row.get("matches_hokm"),
            matches_shelem: row.get("matches_shelem"),
            matches_haft: row.get("matches_haft"),
            total_shahi: row.get("total_shahi"),
            reports: row.get("reports"),
            active_today: row.get("active_today"),
            new_7d: row.get("new_7d"),
            new_30d: row.get("new_30d"),
            matches_7d: row.get("matches_7d"),
            matches_30d: row.get("matches_30d"),
            shahi_issued: row.get("shahi_issued"),
            shahi_spent: row.get("shahi_spent"),
            referrals: row.get("referrals"),
            purchases: row.get("purchases"),
            friendships: row.get("friendships"),
            news_count: row.get("news_count"),
            reports_open: row.get("reports_open"),
        })
    }
    async fn admin_list_users(&self, query: &str, limit: i64, offset: i64, sort: &str, filter: &str)
        -> RepoResult<Vec<AdminUser>> {
        let pattern = format!("%{}%", query.to_lowercase());
        let order = match sort {
            "shahi" => "balance_shahi DESC",
            "points" => "points DESC",
            "wins" => "wins DESC",
            "last_seen" => "u.last_seen_at DESC NULLS LAST",
            "oldest" => "u.created_at ASC",
            _ => "u.created_at DESC",
        };
        let now = crate::repo::now_unix();
        let sql = format!(
            "SELECT u.id, u.username, u.display_name, u.email, u.avatar_id, \
             u.created_at, u.last_seen_at, \
             (u.banned_at IS NOT NULL AND (u.ban_until IS NULL OR u.ban_until > {now})) AS banned, \
             u.ban_reason, u.ban_until, \
             COALESCE(w.balance_shahi,0) AS balance_shahi, \
             COALESCE(r.points,1000) AS points, COALESCE(r.wins,0) AS wins, \
             COALESCE(r.losses,0) AS losses, COALESCE(r.streak,0) AS streak, \
             COALESCE(r.best_streak,0) AS best_streak, \
             (SELECT COUNT(*) FROM inventory i WHERE i.user_id = u.id) AS inventory_count, \
             (SELECT COUNT(*) FROM friendships f WHERE f.user_a = u.id OR f.user_b = u.id) AS friends_count, \
             (SELECT COUNT(*) FROM reports rp WHERE rp.reported_user_id = u.id) AS reports_against \
             FROM users u \
             LEFT JOIN wallets w ON w.user_id = u.id \
             LEFT JOIN player_ratings r ON r.user_id = u.id \
             WHERE ($1 = '%%' OR lower(COALESCE(u.username,'')) LIKE $1 \
                OR lower(u.display_name) LIKE $1 \
                OR lower(COALESCE(u.email,'')) LIKE $1) \
             AND CASE $4 \
                WHEN 'registered' THEN u.username IS NOT NULL \
                WHEN 'guest' THEN u.username IS NULL \
                WHEN 'banned' THEN u.banned_at IS NOT NULL \
                WHEN 'active7' THEN u.last_seen_at >= {active7} \
                ELSE TRUE END \
             ORDER BY {order} LIMIT $2 OFFSET $3",
            active7 = now - 7 * 86_400);
        let rows = sqlx::query(&sql)
        .bind(pattern).bind(limit.clamp(1, 5000)).bind(offset.max(0)).bind(filter)
        .fetch_all(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(rows.iter().map(|row| AdminUser {
            id: row.get("id"), username: row.get("username"),
            display_name: row.get("display_name"), email: row.get("email"),
            avatar_id: row.get("avatar_id"), created_at: row.get("created_at"),
            last_seen_at: row.try_get("last_seen_at").ok().flatten(),
            banned: row.get("banned"),
            balance_shahi: row.get("balance_shahi"),
            points: row.get("points"), wins: row.get("wins"),
            losses: row.get("losses"),
            gender: crate::repo::avatar_gender(row.get("avatar_id")).map(|g| g.to_string()),
            streak: row.get("streak"), best_streak: row.get("best_streak"),
            ban_reason: row.try_get("ban_reason").ok().flatten(),
            ban_until: row.try_get("ban_until").ok().flatten(),
            inventory_count: row.get("inventory_count"),
            friends_count: row.get("friends_count"),
            reports_against: row.get("reports_against"),
        }).collect())
    }
    async fn admin_trends(&self, now: i64, days: i64) -> RepoResult<Vec<AdminTrendDay>> {
        let days = days.clamp(1, 90);
        let today = now - now.rem_euclid(86_400);
        let mut out = Vec::new();
        for i in (0..days).rev() {
            let day = today - i * 86_400;
            let row = sqlx::query(
                "SELECT (SELECT COUNT(*) FROM users WHERE created_at >= $1 AND created_at < $2) AS new_users, \
                 (SELECT COUNT(*) FROM matches WHERE finished_at >= $1 AND finished_at < $2) AS matches, \
                 (SELECT COALESCE(SUM(delta_shahi),0)::bigint FROM wallet_ledger \
                  WHERE delta_shahi > 0 AND created_at >= $1 AND created_at < $2) AS shahi_issued",
            ).bind(day).bind(day + 86_400)
            .fetch_one(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
            out.push(AdminTrendDay { day, new_users: row.get("new_users"),
                matches: row.get("matches"), shahi_issued: row.get("shahi_issued") });
        }
        Ok(out)
    }
    async fn admin_user_detail(&self, id: Uuid) -> RepoResult<Option<AdminUserDetail>> {
        let users = self.admin_list_users("", 5000, 0, "newest", "all").await?;
        let Some(user) = users.into_iter().find(|u| u.id == id) else { return Ok(None) };
        let ledger_rows = sqlx::query(
            "SELECT id, user_id, delta_shahi, balance_after, reason, reference, created_at \
             FROM wallet_ledger WHERE user_id = $1 ORDER BY created_at DESC LIMIT 50",
        ).bind(id).fetch_all(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        let ledger = ledger_rows.iter().map(|row| crate::repo::LedgerEntry {
            id: row.get("id"), user_id: row.get("user_id"),
            delta_shahi: row.get("delta_shahi"), balance_after: row.get("balance_after"),
            reason: row.get("reason"), reference: row.try_get("reference").ok().flatten(),
            created_at: row.get("created_at"),
        }).collect();
        let inv_rows = sqlx::query("SELECT item_id FROM inventory WHERE user_id = $1 ORDER BY acquired_at")
            .bind(id).fetch_all(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        let inventory = inv_rows.iter().map(|r| r.get::<String, _>("item_id")).collect();
        let match_rows = sqlx::query(
            "SELECT id, game, winner_team, scores, started_at, finished_at FROM matches \
             WHERE players::text LIKE $1 ORDER BY finished_at DESC LIMIT 20",
        ).bind(format!("%{id}%")).fetch_all(&self.pool).await
        .map_err(|e| RepoError(e.to_string()))?;
        let recent_matches = match_rows.iter().map(|row| AdminMatch {
            id: row.get("id"), game: row.get("game"),
            winner_team: row.try_get("winner_team").ok().flatten(),
            scores: row.get("scores"), started_at: row.get("started_at"),
            finished_at: row.get("finished_at"),
        }).collect();
        Ok(Some(AdminUserDetail { user, ledger, inventory, recent_matches }))
    }
    async fn admin_reports(&self, limit: i64) -> RepoResult<Vec<AdminReport>> {
        let rows = sqlx::query(
            "SELECT r.id, r.reporter_user_id, r.reported_user_id, r.reason, \
             COALESCE(r.status,'open') AS status, r.created_at, \
             COALESCE(ru.username, ru.display_name, '') AS reporter_name, \
             COALESCE(tu.username, tu.display_name) AS reported_name \
             FROM reports r \
             LEFT JOIN users ru ON ru.id = r.reporter_user_id \
             LEFT JOIN users tu ON tu.id = r.reported_user_id \
             ORDER BY r.created_at DESC LIMIT $1",
        ).bind(limit.clamp(1, 500)).fetch_all(&self.pool).await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(rows.iter().map(|row| AdminReport {
            id: row.get("id"), reporter_user_id: row.get("reporter_user_id"),
            reporter_name: row.get("reporter_name"),
            reported_user_id: row.try_get("reported_user_id").ok().flatten(),
            reported_name: row.try_get("reported_name").ok().flatten(),
            reason: row.try_get("reason").ok().flatten(),
            status: row.get("status"), created_at: row.get("created_at"),
        }).collect())
    }
    async fn admin_set_report_status(&self, id: Uuid, status: &str) -> RepoResult<bool> {
        let res = sqlx::query("UPDATE reports SET status = $2 WHERE id = $1")
            .bind(id).bind(status).execute(&self.pool).await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(res.rows_affected() > 0)
    }
    async fn admin_audit_list(&self, limit: i64) -> RepoResult<Vec<AdminAudit>> {
        let rows = sqlx::query(
            "SELECT id, action, detail, created_at FROM admin_audit ORDER BY created_at DESC LIMIT $1",
        ).bind(limit.clamp(1, 500)).fetch_all(&self.pool).await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(rows.iter().map(|row| AdminAudit {
            id: row.get("id"), action: row.get("action"),
            detail: row.get("detail"), created_at: row.get("created_at"),
        }).collect())
    }
    async fn admin_audit_add(&self, action: &str, detail: &str) -> RepoResult<()> {
        sqlx::query("INSERT INTO admin_audit (id, action, detail, created_at) VALUES ($1,$2,$3,$4)")
            .bind(Uuid::new_v4()).bind(action).bind(detail).bind(crate::repo::now_unix())
            .execute(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(())
    }
    async fn admin_set_banned(&self, id: Uuid, banned: bool, reason: Option<&str>, until: Option<i64>) -> RepoResult<bool> {
        let res = sqlx::query(
            "UPDATE users SET banned_at = CASE WHEN $2 THEN $3 ELSE NULL END, \
             ban_reason = CASE WHEN $2 THEN $4 ELSE NULL END, \
             ban_until = CASE WHEN $2 THEN $5 ELSE NULL END WHERE id = $1",
        ).bind(id).bind(banned).bind(crate::repo::now_unix()).bind(reason).bind(until)
        .execute(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(res.rows_affected() > 0)
    }
    async fn admin_is_banned(&self, id: Uuid) -> RepoResult<bool> {
        let row = sqlx::query(
            "SELECT (banned_at IS NOT NULL AND (ban_until IS NULL OR ban_until > $2)) AS banned \
             FROM users WHERE id = $1",
        ).bind(id).bind(crate::repo::now_unix()).fetch_optional(&self.pool).await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(row.map(|r| r.get::<bool, _>("banned")).unwrap_or(false))
    }
    async fn admin_touch_last_seen(&self, id: Uuid, now: i64) -> RepoResult<()> {
        sqlx::query("UPDATE users SET last_seen_at = $2 WHERE id = $1")
            .bind(id).bind(now).execute(&self.pool).await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(())
    }
    async fn list_news(&self, limit: i64) -> RepoResult<Vec<NewsItem>> {
        let now = crate::repo::now_unix();
        let rows = sqlx::query(
            "SELECT id, title, body, created_at, publish_at, expires_at FROM news \
             WHERE COALESCE(publish_at, created_at) <= $2 \
               AND (expires_at IS NULL OR expires_at > $2) \
             ORDER BY created_at DESC LIMIT $1",
        )
        .bind(limit.clamp(1, 100)).bind(now)
        .fetch_all(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(rows.iter().map(|row| NewsItem {
            id: row.get("id"), title: row.get("title"),
            body: row.get("body"), created_at: row.get("created_at"),
            publish_at: row.try_get("publish_at").ok().flatten(),
            expires_at: row.try_get("expires_at").ok().flatten(),
        }).collect())
    }
    async fn admin_list_news(&self, limit: i64) -> RepoResult<Vec<NewsItem>> {
        let rows = sqlx::query(
            "SELECT id, title, body, created_at, publish_at, expires_at FROM news \
             ORDER BY created_at DESC LIMIT $1",
        )
        .bind(limit.clamp(1, 100))
        .fetch_all(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(rows.iter().map(|row| NewsItem {
            id: row.get("id"), title: row.get("title"),
            body: row.get("body"), created_at: row.get("created_at"),
            publish_at: row.try_get("publish_at").ok().flatten(),
            expires_at: row.try_get("expires_at").ok().flatten(),
        }).collect())
    }
    async fn create_news(&self, title: &str, body: &str, publish_at: Option<i64>, expires_at: Option<i64>) -> RepoResult<NewsItem> {
        let item = NewsItem {
            id: Uuid::new_v4(),
            title: title.to_string(),
            body: body.to_string(),
            created_at: crate::repo::now_unix(),
            publish_at, expires_at,
        };
        sqlx::query(
            "INSERT INTO news (id, title, body, created_at, publish_at, expires_at) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(item.id).bind(&item.title).bind(&item.body).bind(item.created_at)
        .bind(item.publish_at).bind(item.expires_at)
        .execute(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(item)
    }
    async fn delete_news(&self, id: Uuid) -> RepoResult<bool> {
        let res = sqlx::query("DELETE FROM news WHERE id = $1")
            .bind(id).execute(&self.pool).await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(res.rows_affected() > 0)
    }
    async fn list_user_news(&self, user_id: Uuid, limit: i64)
        -> RepoResult<Vec<crate::repo::NewsItem>> {
        let rows = sqlx::query(
            "SELECT id, title, body, created_at FROM user_news \
             WHERE user_id=$1 ORDER BY created_at DESC LIMIT $2",
        ).bind(user_id).bind(limit.clamp(1, 100))
        .fetch_all(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(rows.iter().map(|r| crate::repo::NewsItem {
            id: r.get("id"), title: r.get("title"), body: r.get("body"),
            created_at: r.get("created_at"), publish_at: None, expires_at: None,
        }).collect())
    }
    async fn admin_shop(&self) -> RepoResult<crate::repo::AdminShop> {
        let item_rows = sqlx::query(
            "SELECT c.id, c.name_fa, c.item_type, c.currency, c.price_shahi, c.active, \
             (SELECT COUNT(*) FROM inventory i WHERE i.item_id = c.id) AS owners, \
             (SELECT COUNT(*) FROM wallet_ledger l WHERE l.reason='shop_purchase' AND l.reference=c.id) AS sales, \
             (SELECT COALESCE(SUM(-l.delta_shahi),0) FROM wallet_ledger l \
               WHERE l.reason='shop_purchase' AND l.reference=c.id \
               AND NOT EXISTS (SELECT 1 FROM wallet_ledger r \
                 WHERE r.reason='shop_refund' AND r.reference=l.id::text)) AS revenue \
             FROM catalog_items c WHERE c.item_type <> 'marker' \
             ORDER BY c.item_type, c.id",
        ).fetch_all(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        let items: Vec<crate::repo::AdminShopItem> = item_rows.iter().map(|r| {
            crate::repo::AdminShopItem {
                item: crate::repo::CatalogItem {
                    id: r.get("id"), name_fa: r.get("name_fa"),
                    item_type: r.get("item_type"), currency: r.get("currency"),
                    price: r.get("price_shahi"), active: r.get("active"),
                },
                owners: r.get("owners"), sales: r.get("sales"),
                revenue_shahi: r.get("revenue"),
            }
        }).collect();
        let recent_rows = sqlx::query(
            "SELECT l.id, l.user_id, u.username, u.display_name, l.reference, \
             -l.delta_shahi AS price, l.created_at, \
             EXISTS (SELECT 1 FROM wallet_ledger r WHERE r.reason='shop_refund' \
               AND r.reference=l.id::text) AS refunded \
             FROM wallet_ledger l JOIN users u ON u.id=l.user_id \
             WHERE l.reason='shop_purchase' ORDER BY l.created_at DESC LIMIT 100",
        ).fetch_all(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        let recent_purchases = recent_rows.iter().map(|r| crate::repo::AdminPurchase {
            ledger_id: r.get("id"), user_id: r.get("user_id"),
            username: r.try_get("username").ok().flatten(),
            display_name: r.get("display_name"),
            item_id: r.try_get::<Option<String>, _>("reference").ok().flatten().unwrap_or_default(),
            price_shahi: r.get("price"), created_at: r.get("created_at"),
            refunded: r.get("refunded"),
        }).collect();
        let top_rows = sqlx::query(
            "SELECT l.user_id, u.username, u.display_name, COUNT(*) AS purchases, \
             COALESCE(SUM(-l.delta_shahi),0) AS spent \
             FROM wallet_ledger l JOIN users u ON u.id=l.user_id \
             WHERE l.reason='shop_purchase' \
             GROUP BY l.user_id, u.username, u.display_name \
             ORDER BY spent DESC LIMIT 20",
        ).fetch_all(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        let top_buyers = top_rows.iter().map(|r| crate::repo::AdminTopBuyer {
            user_id: r.get("user_id"),
            username: r.try_get("username").ok().flatten(),
            display_name: r.get("display_name"),
            purchases: r.get("purchases"), spent_shahi: r.get("spent"),
        }).collect();
        Ok(crate::repo::AdminShop {
            total_sales: items.iter().map(|i| i.sales).sum(),
            total_revenue_shahi: items.iter().map(|i| i.revenue_shahi).sum(),
            items, recent_purchases, top_buyers,
        })
    }
    async fn admin_shop_set_price(&self, item_id: &str, price: i64) -> RepoResult<bool> {
        let res = sqlx::query("UPDATE catalog_items SET price_shahi=$2 WHERE id=$1")
            .bind(item_id).bind(price).execute(&self.pool).await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(res.rows_affected() > 0)
    }
    async fn admin_shop_set_active(&self, item_id: &str, active: bool) -> RepoResult<bool> {
        let res = sqlx::query("UPDATE catalog_items SET active=$2 WHERE id=$1")
            .bind(item_id).bind(active).execute(&self.pool).await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(res.rows_affected() > 0)
    }
    async fn admin_shop_grant(&self, user_id: Uuid, item_id: &str) -> RepoResult<bool> {
        let user = sqlx::query("SELECT id FROM users WHERE id=$1")
            .bind(user_id).fetch_optional(&self.pool).await
            .map_err(|e| RepoError(e.to_string()))?;
        if user.is_none() { return Err(RepoError("unknown user".into())); }
        if self.catalog_item(item_id).await?.is_none() {
            return Err(RepoError("unknown item".into()));
        }
        let res = sqlx::query(
            "INSERT INTO inventory (user_id, item_id, acquired_at) VALUES ($1,$2,$3) \
             ON CONFLICT (user_id, item_id) DO NOTHING",
        ).bind(user_id).bind(item_id).bind(crate::repo::now_unix())
        .execute(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(res.rows_affected() > 0)
    }
    async fn admin_shop_refund(&self, ledger_id: Uuid) -> RepoResult<(Uuid, String, i64)> {
        let mut tx = self.pool.begin().await.map_err(|e| RepoError(e.to_string()))?;
        let row = sqlx::query(
            "SELECT user_id, reference, -delta_shahi AS amount FROM wallet_ledger \
             WHERE id=$1 AND reason='shop_purchase' FOR UPDATE",
        ).bind(ledger_id).fetch_optional(&mut *tx).await
        .map_err(|e| RepoError(e.to_string()))?;
        let Some(row) = row else { return Err(RepoError("unknown purchase".into())); };
        let user_id: Uuid = row.get("user_id");
        let item_id: String = row.try_get::<Option<String>, _>("reference")
            .ok().flatten().unwrap_or_default();
        let amount: i64 = row.get("amount");
        let already = sqlx::query(
            "SELECT id FROM wallet_ledger WHERE reason='shop_refund' AND reference=$1",
        ).bind(ledger_id.to_string()).fetch_optional(&mut *tx).await
        .map_err(|e| RepoError(e.to_string()))?;
        if already.is_some() { return Err(RepoError("already refunded".into())); }
        sqlx::query(
            "INSERT INTO wallets (user_id, balance_shahi, updated_at) VALUES ($1,0,$2) \
             ON CONFLICT (user_id) DO NOTHING",
        ).bind(user_id).bind(crate::repo::now_unix())
        .execute(&mut *tx).await.map_err(|e| RepoError(e.to_string()))?;
        let wrow = sqlx::query("SELECT balance_shahi FROM wallets WHERE user_id=$1 FOR UPDATE")
            .bind(user_id).fetch_one(&mut *tx).await
            .map_err(|e| RepoError(e.to_string()))?;
        let balance: i64 = wrow.get::<i64, _>("balance_shahi") + amount;
        sqlx::query("UPDATE wallets SET balance_shahi=$2, updated_at=$3 WHERE user_id=$1")
            .bind(user_id).bind(balance).bind(crate::repo::now_unix())
            .execute(&mut *tx).await.map_err(|e| RepoError(e.to_string()))?;
        sqlx::query(
            "INSERT INTO wallet_ledger \
             (id, user_id, delta_shahi, balance_after, reason, reference, created_at) \
             VALUES ($1,$2,$3,$4,'shop_refund',$5,$6)",
        ).bind(Uuid::new_v4()).bind(user_id).bind(amount).bind(balance)
        .bind(ledger_id.to_string()).bind(crate::repo::now_unix())
        .execute(&mut *tx).await.map_err(|e| RepoError(e.to_string()))?;
        sqlx::query("DELETE FROM inventory WHERE user_id=$1 AND item_id=$2")
            .bind(user_id).bind(&item_id)
            .execute(&mut *tx).await.map_err(|e| RepoError(e.to_string()))?;
        tx.commit().await.map_err(|e| RepoError(e.to_string()))?;
        Ok((user_id, item_id, amount))
    }
}

/// Bug/crash logs (migration 0010). Rows arrive already sanitized
/// (client_logs.rs); this layer only stores, prunes (30-day
/// retention + MAX_ROWS cap on every insert/read) and lists.
#[async_trait]
impl LogRepository for PostgresRepo {
    async fn insert_logs(&self, logs: Vec<LogRecord>) -> RepoResult<usize> {
        let mut stored = 0usize;
        for log in &logs {
            let res = sqlx::query(
                "INSERT INTO client_logs (id, created_at, source, level, category, \
                 app_version, device_model, android_version, message, stack, context) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT (id) DO NOTHING",
            )
            .bind(log.id).bind(log.created_at).bind(&log.source).bind(&log.level)
            .bind(&log.category).bind(&log.app_version).bind(&log.device_model)
            .bind(&log.android_version).bind(&log.message).bind(&log.stack)
            .bind(&log.context)
            .execute(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
            stored += res.rows_affected() as usize;
        }
        self.prune_logs().await?;
        Ok(stored)
    }

    async fn list_logs(
        &self,
        limit: i64,
        since: Option<i64>,
        category: Option<&str>,
    ) -> RepoResult<Vec<LogRecord>> {
        self.prune_logs().await?;
        let rows = sqlx::query(
            "SELECT id, created_at, source, level, category, app_version, \
             device_model, android_version, message, stack, context \
             FROM client_logs \
             WHERE ($1::bigint IS NULL OR created_at >= $1) \
               AND ($2::text IS NULL OR category = $2) \
             ORDER BY created_at DESC, id DESC LIMIT $3",
        )
        .bind(since).bind(category).bind(limit.clamp(1, MAX_LIST_LIMIT))
        .fetch_all(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(rows.iter().map(|row| LogRecord {
            id: row.get("id"),
            created_at: row.get("created_at"),
            source: row.get("source"),
            level: row.get("level"),
            category: row.get("category"),
            app_version: row.try_get("app_version").ok().flatten(),
            device_model: row.try_get("device_model").ok().flatten(),
            android_version: row.try_get("android_version").ok().flatten(),
            message: row.get("message"),
            stack: row.try_get("stack").ok().flatten(),
            context: row.try_get("context").ok().flatten(),
        }).collect())
    }

    async fn prune_logs(&self) -> RepoResult<()> {
        let cutoff = crate::repo::now_unix() - RETENTION_SECS;
        sqlx::query("DELETE FROM client_logs WHERE created_at < $1")
            .bind(cutoff)
            .execute(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        sqlx::query(
            "DELETE FROM client_logs WHERE id IN \
             (SELECT id FROM client_logs ORDER BY created_at DESC, id DESC OFFSET $1)",
        )
        .bind(MAX_ROWS as i64)
        .execute(&self.pool).await.map_err(|e| RepoError(e.to_string()))?;
        Ok(())
    }
}

// ماموریت روزانه (daily missions, owner 2026-12-27).
use crate::repo::MissionRepository;

#[async_trait]
impl MissionRepository for PostgresRepo {
    async fn record_match_missions(
        &self,
        match_id: Uuid,
        game: &str,
        players: &serde_json::Value,
        winner_team: i16,
        day_key: &str,
    ) -> RepoResult<()> {
        let applied = sqlx::query(
            "INSERT INTO mission_applied_matches (match_id, applied_at) VALUES ($1,$2) \
             ON CONFLICT (match_id) DO NOTHING",
        )
        .bind(match_id)
        .bind(crate::repo::now_unix())
        .execute(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        if applied.rows_affected() == 0 {
            return Ok(());
        }
        for (seat, user_id) in crate::repo::human_seats(players) {
            let won = (seat as i16) % 2 == winner_team;
            sqlx::query(
                "INSERT INTO mission_progress \
                 (user_id, day, played, won, won_hokm, won_shelem, won_haft) \
                 VALUES ($1,$2,1,$3,$4,$5,$6) \
                 ON CONFLICT (user_id, day) DO UPDATE SET \
                 played = mission_progress.played + 1, \
                 won = mission_progress.won + EXCLUDED.won, \
                 won_hokm = mission_progress.won_hokm + EXCLUDED.won_hokm, \
                 won_shelem = mission_progress.won_shelem + EXCLUDED.won_shelem, \
                 won_haft = mission_progress.won_haft + EXCLUDED.won_haft",
            )
            .bind(user_id)
            .bind(day_key)
            .bind(i64::from(won))
            .bind(i64::from(won && game == "hokm"))
            .bind(i64::from(won && game == "shelem"))
            .bind(i64::from(won && game == "haft"))
            .execute(&self.pool)
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        }
        Ok(())
    }

    async fn mission_counters(
        &self,
        user_id: Uuid,
        day_keys: &[String],
    ) -> RepoResult<crate::missions::MissionCounters> {
        let row = sqlx::query(
            "SELECT COALESCE(SUM(played),0) AS played, COALESCE(SUM(won),0) AS won, \
             COALESCE(SUM(won_hokm),0) AS won_hokm, \
             COALESCE(SUM(won_shelem),0) AS won_shelem, \
             COALESCE(SUM(won_haft),0) AS won_haft \
             FROM mission_progress WHERE user_id = $1 AND day = ANY($2)",
        )
        .bind(user_id)
        .bind(day_keys)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(crate::missions::MissionCounters {
            played: row.try_get("played").unwrap_or(0),
            won: row.try_get("won").unwrap_or(0),
            won_hokm: row.try_get("won_hokm").unwrap_or(0),
            won_shelem: row.try_get("won_shelem").unwrap_or(0),
            won_haft: row.try_get("won_haft").unwrap_or(0),
            referrals: 0,
        })
    }

    async fn wheel_spins(
        &self,
        user_id: Uuid,
        day_key: &str,
    ) -> RepoResult<Vec<crate::wheel::WheelSpinRecord>> {
        let rows = sqlx::query(
            "SELECT user_id, day, spin_index, kind, segment, reward_shahi, \
             reward_ashrafi, prize_kind, label_fa, reward_xp, item_id, \
             duration_hours, expires_at, reference, created_at FROM wheel_spins \
             WHERE user_id = $1 AND day = $2 ORDER BY spin_index",
        )
        .bind(user_id)
        .bind(day_key)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(rows
            .iter()
            .map(|row| crate::wheel::WheelSpinRecord {
                user_id: row.try_get("user_id").unwrap_or(user_id),
                day: row.try_get("day").unwrap_or_default(),
                spin_index: row.try_get("spin_index").unwrap_or(0),
                kind: row.try_get("kind").unwrap_or_default(),
                segment: row.try_get("segment").unwrap_or(0),
                reward_shahi: row.try_get("reward_shahi").unwrap_or(0),
                reward_ashrafi: row.try_get("reward_ashrafi").unwrap_or(0),
                prize_kind: row.try_get("prize_kind").unwrap_or_default(),
                label_fa: row.try_get("label_fa").unwrap_or_default(),
                reward_xp: row.try_get("reward_xp").unwrap_or(0),
                item_id: row.try_get("item_id").ok().flatten(),
                duration_hours: row.try_get("duration_hours").unwrap_or(0),
                expires_at: row.try_get("expires_at").ok().flatten(),
                reference: row.try_get("reference").unwrap_or_default(),
                created_at: row.try_get("created_at").unwrap_or(0),
            })
            .collect())
    }

    async fn record_wheel_spin(
        &self,
        record: &crate::wheel::WheelSpinRecord,
    ) -> RepoResult<bool> {
        let inserted = sqlx::query(
            "INSERT INTO wheel_spins \
             (user_id, day, spin_index, kind, segment, reward_shahi, \
              reward_ashrafi, prize_kind, label_fa, reward_xp, item_id, \
              duration_hours, expires_at, reference, created_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15) \
             ON CONFLICT DO NOTHING",
        )
        .bind(record.user_id)
        .bind(&record.day)
        .bind(record.spin_index)
        .bind(&record.kind)
        .bind(record.segment)
        .bind(record.reward_shahi)
        .bind(record.reward_ashrafi)
        .bind(&record.prize_kind)
        .bind(&record.label_fa)
        .bind(record.reward_xp)
        .bind(&record.item_id)
        .bind(record.duration_hours)
        .bind(record.expires_at)
        .bind(&record.reference)
        .bind(record.created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RepoError(e.to_string()))?;
        Ok(inserted.rows_affected() > 0)
    }
}
