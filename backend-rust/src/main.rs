mod game_http;
mod lobby_http;
mod session_http;

use std::{
    env,
    net::{IpAddr, SocketAddr},
    str::FromStr,
    time::Duration,
};

use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use detective_server::{
    game_snapshot::GameSnapshots, game_store::GameStore, lobby_store::LobbyStore,
    room_memberships::RoomMemberships, session_store::SessionStore,
};
use game_http::GameHttp;
use lobby_http::LobbyHttp;
use serde_json::{Value, json};
use session_http::SessionHttp;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use thiserror::Error;
use tokio::{net::TcpListener, signal, time::timeout};

const SCHEMA_REVISION: &str = "c6e20a4f9137";
const DATABASE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
enum StartupError {
    #[error("DETECTIVE_RUST_ADDR must be a loopback socket address")]
    Address,
    #[error("DATABASE_URL must be a PostgreSQL connection URL")]
    Database,
    #[error("DATABASE_SCHEMA must be a lowercase PostgreSQL identifier")]
    Schema,
    #[error("local session mode requires a valid loopback origin and TOKEN_HASH_PEPPER")]
    Session,
    #[error("the Rust listener could not bind")]
    Bind,
    #[error("the Rust listener stopped unexpectedly")]
    Serve,
}

#[derive(Clone)]
struct Health {
    pool: PgPool,
    schema_revision_query: String,
}

fn address(value: &str) -> Result<SocketAddr, StartupError> {
    value
        .parse::<SocketAddr>()
        .ok()
        .filter(|addr| IpAddr::is_loopback(&addr.ip()))
        .ok_or(StartupError::Address)
}

fn schema_revision_query(schema: &str) -> Result<String, StartupError> {
    let mut bytes = schema.bytes();
    if schema.len() > 63
        || !bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        || !bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return Err(StartupError::Schema);
    }
    Ok(format!(
        r#"SELECT version_num FROM "{schema}".alembic_version LIMIT 2"#
    ))
}

fn database_options(url: &str) -> Result<PgConnectOptions, StartupError> {
    let rest = url
        .strip_prefix("postgresql+asyncpg://")
        .or_else(|| url.strip_prefix("postgresql://"))
        .ok_or(StartupError::Database)?;
    PgConnectOptions::from_str(&format!("postgresql://{rest}")).map_err(|_| StartupError::Database)
}

async fn live() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

async fn ready(State(health): State<Health>) -> (StatusCode, Json<Value>) {
    let probe =
        sqlx::query_scalar::<_, String>(&health.schema_revision_query).fetch_all(&health.pool);
    match timeout(DATABASE_TIMEOUT, probe).await {
        Ok(Ok(revisions)) if revisions.as_slice() == [SCHEMA_REVISION] => {
            (StatusCode::OK, live().await)
        }
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"code": "SCHEMA_NOT_READY"}})),
        ),
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        if let Ok(mut terminate) = signal::unix::signal(signal::unix::SignalKind::terminate()) {
            tokio::select! {
                _ = signal::ctrl_c() => {},
                _ = terminate.recv() => {},
            }
            return;
        }
    }
    let _ = signal::ctrl_c().await;
}

async fn run() -> Result<(), StartupError> {
    let listen =
        address(&env::var("DETECTIVE_RUST_ADDR").unwrap_or_else(|_| "127.0.0.1:8001".into()))?;
    let url = env::var("DATABASE_URL").map_err(|_| StartupError::Database)?;
    let schema = env::var("DATABASE_SCHEMA").unwrap_or_else(|_| "public".into());
    let health = Health {
        pool: PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(DATABASE_TIMEOUT)
            .connect_lazy_with(database_options(&url)?),
        schema_revision_query: schema_revision_query(&schema)?,
    };
    let mut app = Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .with_state(health.clone());
    if let Ok(origin) = env::var("DETECTIVE_RUST_SESSION_ORIGIN") {
        if env::var("APP_ENV").as_deref() == Ok("production") {
            return Err(StartupError::Session);
        }
        let pepper = env::var("TOKEN_HASH_PEPPER").map_err(|_| StartupError::Session)?;
        let store =
            SessionStore::new(health.pool.clone(), &schema).map_err(|_| StartupError::Schema)?;
        let memberships =
            RoomMemberships::new(health.pool.clone(), &schema).map_err(|_| StartupError::Schema)?;
        let sessions =
            SessionHttp::new(&origin, pepper, store, memberships).ok_or(StartupError::Session)?;
        let game = GameHttp {
            auth: sessions.clone(),
            commands: GameStore::new(health.pool.clone(), &schema)
                .map_err(|_| StartupError::Schema)?,
            snapshots: GameSnapshots::new(health.pool.clone(), &schema)
                .map_err(|_| StartupError::Schema)?,
        };
        let lobby = LobbyHttp {
            auth: sessions.clone(),
            lobby: LobbyStore::new(health.pool.clone(), &schema)
                .map_err(|_| StartupError::Schema)?,
        };
        app = app
            .merge(sessions.routes())
            .merge(game.routes())
            .merge(lobby.routes());
    }

    let listener = TcpListener::bind(listen)
        .await
        .map_err(|_| StartupError::Bind)?;
    tracing::info!(%listen, "Rust listener started");
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;
    health.pool.close().await;
    result.map_err(|_| StartupError::Serve)
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt().with_target(false).init();
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_loopback_listeners() {
        assert!(address("127.0.0.1:8001").is_ok());
        assert!(address("[::1]:8001").is_ok());
        assert!(address("0.0.0.0:8001").is_err());
    }

    #[test]
    fn validates_schema_identifier_before_building_query() {
        assert_eq!(
            schema_revision_query("test_123").unwrap(),
            r#"SELECT version_num FROM "test_123".alembic_version LIMIT 2"#,
        );
        assert!(schema_revision_query("public;").is_err());
        assert!(schema_revision_query("").is_err());
        assert!(schema_revision_query(&"a".repeat(64)).is_err());
    }

    #[test]
    fn accepts_existing_asyncpg_configuration() {
        assert!(database_options("postgresql+asyncpg://sample@127.0.0.1/test").is_ok());
        assert!(database_options("sqlite:///local").is_err());
    }
}
