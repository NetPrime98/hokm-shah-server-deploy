//! Redis (redis-rs) presence / room registry. Feature-gated
//! (`redis-backend`); selected by `REDIS_URL` in `main`.
//!
//! Keys: `presence:{user_id}` -> room id, with a TTL refreshed on write,
//! so presence can be shared when rooms spread across instances.

use crate::repo::{PresenceStore, RepoError, RepoResult};
use async_trait::async_trait;
use redis::AsyncCommands;
use uuid::Uuid;

const PRESENCE_TTL_SECS: u64 = 3600;

pub struct RedisPresence {
    client: redis::Client,
}

impl RedisPresence {
    pub fn connect(url: &str) -> RepoResult<Self> {
        let client = redis::Client::open(url).map_err(|e| RepoError(e.to_string()))?;
        Ok(Self { client })
    }

    async fn conn(&self) -> RepoResult<redis::aio::MultiplexedConnection> {
        self.client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| RepoError(e.to_string()))
    }
}

fn key(user_id: Uuid) -> String {
    format!("presence:{user_id}")
}

#[async_trait]
impl PresenceStore for RedisPresence {
    async fn set_presence(&self, user_id: Uuid, room_id: Uuid) -> RepoResult<()> {
        let mut conn = self.conn().await?;
        conn.set_ex::<_, _, ()>(key(user_id), room_id.to_string(), PRESENCE_TTL_SECS)
            .await
            .map_err(|e| RepoError(e.to_string()))
    }

    async fn clear_presence(&self, user_id: Uuid) -> RepoResult<()> {
        let mut conn = self.conn().await?;
        conn.del::<_, ()>(key(user_id))
            .await
            .map_err(|e| RepoError(e.to_string()))
    }

    async fn get_presence(&self, user_id: Uuid) -> RepoResult<Option<Uuid>> {
        let mut conn = self.conn().await?;
        let value: Option<String> = conn
            .get(key(user_id))
            .await
            .map_err(|e| RepoError(e.to_string()))?;
        Ok(value.and_then(|v| Uuid::parse_str(&v).ok()))
    }
}
