//! Storage for the Python v1 anonymous_sessions PostgreSQL table.

use sqlx::PgPool;
use thiserror::Error;

#[derive(Clone)]
pub struct SessionStore {
    pool: PgPool,
    lookup: String,
    insert: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredSession {
    /// Canonical lowercase, hyphenated UUID.
    pub id: String,
    pub expires_at_unix_micros: i64,
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum SessionStoreError {
    #[error("invalid session storage schema")]
    InvalidSchema,
    #[error("invalid session storage input")]
    InvalidInput,
    #[error("session id or token hash already registered")]
    Conflict,
    #[error("session storage unavailable")]
    Unavailable,
}

impl SessionStore {
    pub fn new(pool: PgPool, schema: &str) -> Result<Self, SessionStoreError> {
        let table = format!("{}.anonymous_sessions", schema_identifier(schema)?);
        let projection = "id::text, (extract(epoch from expires_at) * 1000000)::bigint";
        Ok(Self {
            pool,
            lookup: format!(
                "SELECT {projection} FROM {table}
                 WHERE token_hash = $1 AND expires_at > CURRENT_TIMESTAMP"
            ),
            insert: format!(
                "INSERT INTO {table} (id, token_hash, created_at, expires_at)
                 VALUES ($1::text::uuid, $2, CURRENT_TIMESTAMP,
                         CURRENT_TIMESTAMP + $3::integer * interval '24 hours')
                 RETURNING {projection}"
            ),
        })
    }

    pub async fn find_active_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<StoredSession>, SessionStoreError> {
        validate_token_hash(token_hash)?;
        sqlx::query_as::<_, (String, i64)>(&self.lookup)
            .bind(token_hash)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.map(StoredSession::from))
            .map_err(|_| SessionStoreError::Unavailable)
    }

    /// The database uses one timestamp for both columns, and each day is 24 hours.
    pub async fn insert(
        &self,
        id: &str,
        token_hash: &str,
        session_days: i32,
    ) -> Result<StoredSession, SessionStoreError> {
        validate_token_hash(token_hash)?;
        if !valid_uuid(id) || !(1..=365).contains(&session_days) {
            return Err(SessionStoreError::InvalidInput);
        }
        sqlx::query_as::<_, (String, i64)>(&self.insert)
            .bind(id)
            .bind(token_hash)
            .bind(session_days)
            .fetch_one(&self.pool)
            .await
            .map(StoredSession::from)
            .map_err(|error| match error.as_database_error() {
                Some(database) if database.is_unique_violation() => SessionStoreError::Conflict,
                _ => SessionStoreError::Unavailable,
            })
    }
}

impl From<(String, i64)> for StoredSession {
    fn from((id, expires_at_unix_micros): (String, i64)) -> Self {
        Self {
            id,
            expires_at_unix_micros,
        }
    }
}

/// Match the v1 DATABASE_SCHEMA grammar before quoting an identifier.
pub(crate) fn schema_identifier(schema: &str) -> Result<String, SessionStoreError> {
    let mut bytes = schema.bytes();
    if schema.len() > 63
        || !bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        || !bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(SessionStoreError::InvalidSchema);
    }
    Ok(format!("\"{schema}\""))
}

fn validate_token_hash(hash: &str) -> Result<(), SessionStoreError> {
    if hash.len() == 64 && hash.bytes().all(is_lowercase_hex) {
        Ok(())
    } else {
        Err(SessionStoreError::InvalidInput)
    }
}

fn is_lowercase_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')
}

pub(crate) fn valid_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                is_lowercase_hex(byte)
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{RngCore, rngs::OsRng};
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use std::str::FromStr;

    const ID: &str = "426addc6-2c30-4fa0-8c7a-7d8be9c3d022";

    #[test]
    fn input_grammar_matches_v1() {
        assert_eq!(schema_identifier("public").unwrap(), "\"public\"");
        assert!(schema_identifier(&"a".repeat(63)).is_ok());
        for bad in [
            "",
            "PUBLIC",
            "a.b",
            "2test",
            "a;drop",
            "a\"b",
            "a\n",
            &"a".repeat(64),
        ] {
            assert_eq!(
                schema_identifier(bad),
                Err(SessionStoreError::InvalidSchema)
            );
        }
        assert!(validate_token_hash(&"0abc".repeat(16)).is_ok());
        assert_eq!(
            validate_token_hash(&"A".repeat(64)),
            Err(SessionStoreError::InvalidInput)
        );
        assert!(valid_uuid(ID));
        assert!(!valid_uuid("426addc62c304fa08c7a7d8be9c3d022"));
    }

    #[tokio::test]
    #[ignore = "requires an isolated PostgreSQL database"]
    async fn postgres_session_lookup_and_expiration() {
        let url = std::env::var("DETECTIVE_RUST_SESSION_TEST_DATABASE_URL")
            .expect("set DETECTIVE_RUST_SESSION_TEST_DATABASE_URL");
        let options = PgConnectOptions::from_str(&url).expect("invalid session test database URL");
        assert!(
            options
                .get_database()
                .is_some_and(|name| name.starts_with("detective_test")),
            "session integration test requires a detective_test database"
        );
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .expect("cannot connect to session test database");

        let mut random = [0; 12];
        OsRng.fill_bytes(&mut random);
        let schema = format!("rust_session_{}", hex::encode(random));
        let qualified_schema = schema_identifier(&schema).unwrap();
        sqlx::query(&format!("CREATE SCHEMA {qualified_schema}"))
            .execute(&pool)
            .await
            .expect("cannot create disposable session test schema");

        let checks = tokio::spawn(check_storage(
            pool.clone(),
            schema,
            qualified_schema.clone(),
        ))
        .await;
        let cleanup = sqlx::query(&format!("DROP SCHEMA {qualified_schema} CASCADE"))
            .execute(&pool)
            .await;
        assert!(
            cleanup.is_ok(),
            "cannot drop disposable session test schema"
        );
        checks.expect("session store integration checks failed");
    }

    async fn check_storage(pool: PgPool, schema: String, qualified_schema: String) {
        let table = format!("{qualified_schema}.anonymous_sessions");
        sqlx::query(&format!(
            "CREATE TABLE {table} (id uuid PRIMARY KEY, token_hash varchar(64) NOT NULL UNIQUE,
             created_at timestamptz NOT NULL DEFAULT now(), expires_at timestamptz NOT NULL)"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let store = SessionStore::new(pool.clone(), &schema).unwrap();
        let hash = "a".repeat(64);
        assert_eq!(store.find_active_by_token_hash(&hash).await.unwrap(), None);
        assert_eq!(
            store.insert(ID, &hash, 0).await,
            Err(SessionStoreError::InvalidInput)
        );
        assert_eq!(
            store.insert(ID, &hash, 366).await,
            Err(SessionStoreError::InvalidInput)
        );
        let inserted = store.insert(ID, &hash, 30).await.unwrap();
        assert_eq!(inserted.id, ID);
        assert_eq!(
            store.find_active_by_token_hash(&hash).await.unwrap(),
            Some(inserted)
        );
        assert_eq!(
            store.insert(ID, &hash, 30).await,
            Err(SessionStoreError::Conflict)
        );
        let duration: i64 = sqlx::query_scalar(&format!(
            "SELECT extract(epoch from expires_at - created_at)::bigint FROM {table}"
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(duration, 30 * 86_400);
        sqlx::query(&format!(
            "UPDATE {table} SET expires_at = CURRENT_TIMESTAMP"
        ))
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(store.find_active_by_token_hash(&hash).await.unwrap(), None);
    }
}
