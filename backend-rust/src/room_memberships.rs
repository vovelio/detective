//! v1 session bootstrap reads only lobby metadata for the authenticated session.

use serde::Serialize;
use sqlx::PgPool;
use thiserror::Error;

use crate::session_store::{schema_identifier, valid_uuid};

#[derive(Clone)]
pub struct RoomMemberships {
    pool: PgPool,
    list: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RoomInfo {
    pub code: String,
    pub member_id: String,
    pub host_id: String,
    pub selected_case_id: Option<String>,
    pub phase: String,
    pub revision: i32,
    pub players: Vec<RoomPlayer>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RoomPlayer {
    pub id: String,
    pub nickname: String,
    pub seat: i32,
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum RoomMembershipsError {
    #[error("invalid room membership storage schema")]
    InvalidSchema,
    #[error("invalid session id")]
    InvalidSessionId,
    #[error("a joined room has no game")]
    MissingGame,
    #[error("room memberships unavailable")]
    Unavailable,
}

type PlayerRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<i32>,
    String,
    String,
    i32,
);

impl RoomMemberships {
    pub fn new(pool: PgPool, schema: &str) -> Result<Self, RoomMembershipsError> {
        let schema = schema_identifier(schema).map_err(|_| RoomMembershipsError::InvalidSchema)?;
        // Gate every room by the caller's membership, then read its public seat
        // list from the same PostgreSQL statement snapshot.
        let list = format!(
            "SELECT room.code, membership.id::text, room.host_member_id::text,
                    room.selected_case_id, game.phase, game.revision,
                    player.id::text, player.nickname, player.seat
             FROM {schema}.members AS membership
             JOIN {schema}.rooms AS room ON room.id = membership.room_id
             LEFT JOIN {schema}.games AS game ON game.room_id = room.id
             JOIN {schema}.members AS player ON player.room_id = room.id
             WHERE membership.session_id = $1::text::uuid
             ORDER BY room.code COLLATE \"C\", player.seat"
        );
        Ok(Self { pool, list })
    }

    /// The caller must authenticate the active session before requesting its view.
    pub async fn list_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<RoomInfo>, RoomMembershipsError> {
        if !valid_uuid(session_id) {
            return Err(RoomMembershipsError::InvalidSessionId);
        }
        let rows = sqlx::query_as::<_, PlayerRow>(&self.list)
            .bind(session_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|_| RoomMembershipsError::Unavailable)?;
        group_room_rows(rows)
    }
}

fn group_room_rows(rows: Vec<PlayerRow>) -> Result<Vec<RoomInfo>, RoomMembershipsError> {
    let mut rooms: Vec<RoomInfo> = Vec::new();
    for (code, member_id, host_id, selected_case_id, phase, revision, id, nickname, seat) in rows {
        let player = RoomPlayer { id, nickname, seat };
        if let Some(room) = rooms.last_mut().filter(|room| room.code == code) {
            room.players.push(player);
        } else {
            rooms.push(RoomInfo {
                code,
                member_id,
                host_id,
                selected_case_id,
                phase: phase.ok_or(RoomMembershipsError::MissingGame)?,
                revision: revision.ok_or(RoomMembershipsError::MissingGame)?,
                players: vec![player],
            });
        }
    }
    Ok(rooms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(code: &str, nickname: &str, seat: i32) -> PlayerRow {
        (
            code.to_owned(),
            "caller".to_owned(),
            "host".to_owned(),
            None,
            Some("LOBBY".to_owned()),
            Some(0),
            format!("{code}-seat-{seat}"),
            nickname.to_owned(),
            seat,
        )
    }

    #[test]
    fn serializes_lobby_summary_and_empty_memberships_like_v1() {
        let view = group_room_rows(vec![
            row("abc", "Ведущий", 0),
            row("abc", "Игрок", 2),
            row("xyz", "Игрок", 0),
        ])
        .unwrap();
        assert_eq!(view.len(), 2);
        assert_eq!(view[1].code, "xyz");
        assert_eq!(
            serde_json::to_value(&view[0]).unwrap(),
            json!({
                "code": "abc",
                "member_id": "caller",
                "host_id": "host",
                "selected_case_id": null,
                "phase": "LOBBY",
                "revision": 0,
                "players": [
                    {"id": "abc-seat-0", "nickname": "Ведущий", "seat": 0},
                    {"id": "abc-seat-2", "nickname": "Игрок", "seat": 2}
                ]
            })
        );
        assert!(group_room_rows(Vec::new()).unwrap().is_empty());
    }

    #[test]
    fn preserves_v1_missing_game_error() {
        let mut missing_game = row("abc", "Игрок", 0);
        missing_game.4 = None;
        missing_game.5 = None;
        assert_eq!(
            group_room_rows(vec![missing_game]),
            Err(RoomMembershipsError::MissingGame)
        );
    }

    #[tokio::test]
    #[ignore = "requires an isolated PostgreSQL database"]
    async fn postgres_bootstrap_only_lists_joined_rooms() {
        use rand::{RngCore, rngs::OsRng};
        use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
        use std::str::FromStr;

        let url = std::env::var("DETECTIVE_RUST_SESSION_TEST_DATABASE_URL")
            .expect("set DETECTIVE_RUST_SESSION_TEST_DATABASE_URL");
        let options = PgConnectOptions::from_str(&url).expect("invalid test database URL");
        assert!(
            options
                .get_database()
                .is_some_and(|db| db.starts_with("detective_test"))
        );
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .unwrap();
        let mut random = [0; 12];
        OsRng.fill_bytes(&mut random);
        let schema = format!("rust_memberships_{}", hex::encode(random));
        let quoted = schema_identifier(&schema).unwrap();
        sqlx::query(&format!("CREATE SCHEMA {quoted}"))
            .execute(&pool)
            .await
            .unwrap();
        let tested = tokio::spawn(check_postgres(pool.clone(), schema, quoted.clone())).await;
        sqlx::query(&format!("DROP SCHEMA {quoted} CASCADE"))
            .execute(&pool)
            .await
            .unwrap();
        tested.expect("membership projection checks failed");
    }

    async fn check_postgres(pool: PgPool, schema: String, quoted: String) {
        sqlx::raw_sql(&format!(
            "CREATE TABLE {quoted}.rooms (id uuid PRIMARY KEY, code text UNIQUE,
                host_member_id uuid, selected_case_id text);
             CREATE TABLE {quoted}.games (room_id uuid UNIQUE, phase text, revision integer);
             CREATE TABLE {quoted}.members (id uuid PRIMARY KEY, room_id uuid,
                session_id uuid, nickname text, seat integer);
             INSERT INTO {quoted}.rooms VALUES
                ('10000000-0000-0000-0000-000000000001', 'JOINED',
                 '30000000-0000-0000-0000-000000000001', 'case-a'),
                ('10000000-0000-0000-0000-000000000002', 'OTHER',
                 '30000000-0000-0000-0000-000000000003', null);
             INSERT INTO {quoted}.games VALUES
                ('10000000-0000-0000-0000-000000000001', 'PLAYING', 7),
                ('10000000-0000-0000-0000-000000000002', 'LOBBY', 0);
             INSERT INTO {quoted}.members VALUES
                ('30000000-0000-0000-0000-000000000002', '10000000-0000-0000-0000-000000000001',
                 '20000000-0000-0000-0000-000000000001', 'Игрок', 2),
                ('30000000-0000-0000-0000-000000000001', '10000000-0000-0000-0000-000000000001',
                 '20000000-0000-0000-0000-000000000002', 'Ведущий', 0),
                ('30000000-0000-0000-0000-000000000003', '10000000-0000-0000-0000-000000000002',
                 '20000000-0000-0000-0000-000000000002', 'Другой ведущий', 0);"
        ))
        .execute(&pool)
        .await
        .unwrap();

        let store = RoomMemberships::new(pool.clone(), &schema).unwrap();
        let caller = "20000000-0000-0000-0000-000000000001";
        let rooms = store.list_for_session(caller).await.unwrap();
        assert_eq!(rooms.len(), 1);
        let room = &rooms[0];
        assert_eq!(room.code, "JOINED");
        assert_eq!(room.member_id, "30000000-0000-0000-0000-000000000002");
        assert_eq!(room.host_id, "30000000-0000-0000-0000-000000000001");
        assert_eq!(room.selected_case_id.as_deref(), Some("case-a"));
        assert_eq!(room.phase, "PLAYING");
        assert_eq!(room.revision, 7);
        assert_eq!(
            room.players.iter().map(|p| p.seat).collect::<Vec<_>>(),
            [0, 2]
        );
        assert!(
            store
                .list_for_session("20000000-0000-0000-0000-000000000003")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.list_for_session("invalid").await,
            Err(RoomMembershipsError::InvalidSessionId)
        );
        sqlx::query(&format!(
            "DELETE FROM {quoted}.games WHERE phase = 'PLAYING'"
        ))
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            store.list_for_session(caller).await,
            Err(RoomMembershipsError::MissingGame)
        );
    }
}
