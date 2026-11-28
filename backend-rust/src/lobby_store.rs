//! v1 room membership and catalog operations on the shared PostgreSQL schema.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::{RngCore, rngs::OsRng};
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use thiserror::Error;
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};
use uuid::Uuid;

use crate::{
    room_memberships::{RoomInfo, RoomPlayer},
    session_store::{schema_identifier, valid_uuid},
};

#[derive(Clone)]
pub struct LobbyStore {
    pool: PgPool,
    schema: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("{code}")]
pub struct LobbyError {
    pub code: &'static str,
    pub status: u16,
}

impl LobbyError {
    fn new(code: &'static str, status: u16) -> Self {
        Self { code, status }
    }
}

impl From<sqlx::Error> for LobbyError {
    fn from(_: sqlx::Error) -> Self {
        Self::new("DATABASE_UNAVAILABLE", 503)
    }
}

#[derive(Debug, Serialize)]
pub struct CaseInfo {
    pub id: String,
    pub meta: Value,
}

struct Room {
    id: String,
    host_id: String,
    selected_case_id: Option<String>,
}

struct Member {
    player: RoomPlayer,
    session_id: String,
    nickname_key: String,
}

struct Game {
    phase: String,
    revision: i32,
    started: bool,
}

fn invalid() -> LobbyError {
    LobbyError::new("INVALID_REQUEST", 422)
}

fn check_session(id: &str) -> Result<(), LobbyError> {
    valid_uuid(id).then_some(()).ok_or_else(invalid)
}

fn nickname(value: &str) -> Result<(String, String), LobbyError> {
    if value.chars().count() > 100 {
        return Err(invalid());
    }
    // Python also strips the ASCII information separators U+001C..U+001F.
    let trimmed =
        value.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
    // Reject scalars that were still unassigned before the newer NFC tables.
    if trimmed.chars().any(assigned_after_15_1) {
        return Err(invalid());
    }
    let name: String = trimmed.nfc().collect();
    if !(2..=20).contains(&name.chars().count())
        || name
            .chars()
            .any(|c| c.general_category_group() == GeneralCategoryGroup::Other)
    {
        return Err(invalid());
    }
    let mut key = String::new();
    for character in name.chars() {
        if let Some(folded) = casefold_15_1_delta(character) {
            key.push(folded);
        } else {
            key.extend(character.case_fold());
        }
    }
    Ok((name, key))
}

fn check_case_id(id: &str) -> Result<(), LobbyError> {
    let mut bytes = id.bytes();
    if (2..=100).contains(&id.len())
        && bytes.next().is_some_and(|c| c.is_ascii_lowercase())
        && bytes.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn member_id(members: &[Member], session_id: &str) -> Result<String, LobbyError> {
    members
        .iter()
        .find(|member| member.session_id == session_id)
        .map(|member| member.player.id.clone())
        .ok_or(LobbyError::new("NOT_A_MEMBER", 403))
}

fn room_info(
    code: &str,
    room: Room,
    game: Game,
    member_id: String,
    members: Vec<Member>,
) -> RoomInfo {
    RoomInfo {
        code: code.into(),
        member_id,
        host_id: room.host_id,
        selected_case_id: room.selected_case_id,
        phase: game.phase,
        revision: game.revision,
        players: members.into_iter().map(|member| member.player).collect(),
    }
}

impl LobbyStore {
    pub fn new(pool: PgPool, schema: &str) -> Result<Self, LobbyError> {
        let schema =
            schema_identifier(schema).map_err(|_| LobbyError::new("INVALID_SCHEMA", 500))?;
        Ok(Self { pool, schema })
    }

    pub async fn create_room(&self, session_id: &str, value: &str) -> Result<RoomInfo, LobbyError> {
        check_session(session_id)?;
        let (nickname, nickname_key) = nickname(value)?;
        let room_id = Uuid::new_v4().to_string();
        let host_id = Uuid::new_v4().to_string();
        let game_id = Uuid::new_v4().to_string();
        let schema = &self.schema;
        let mut tx = self.pool.begin().await?;
        let mut code = None;
        for _ in 0..4 {
            let mut random = [0u8; 9];
            OsRng
                .try_fill_bytes(&mut random)
                .map_err(|_| LobbyError::new("INTERNAL_ERROR", 500))?;
            let candidate = URL_SAFE_NO_PAD.encode(random);
            let inserted = sqlx::query(&format!(
                "INSERT INTO {schema}.rooms (id, code, host_member_id)
                 VALUES ($1::text::uuid, $2, $3::text::uuid) ON CONFLICT (code) DO NOTHING"
            ))
            .bind(&room_id)
            .bind(&candidate)
            .bind(&host_id)
            .execute(&mut *tx)
            .await?;
            if inserted.rows_affected() == 1 {
                code = Some(candidate);
                break;
            }
        }
        let code = code.ok_or(LobbyError::new("INTERNAL_ERROR", 500))?;
        let host = Member {
            player: RoomPlayer {
                id: host_id.clone(),
                nickname,
                seat: 0,
            },
            session_id: session_id.to_owned(),
            nickname_key,
        };
        self.insert_member(&mut tx, &room_id, &host).await?;
        sqlx::query(&format!(
            "INSERT INTO {schema}.games (id, room_id, phase, revision)
             VALUES ($1::text::uuid, $2::text::uuid, 'LOBBY', 0)"
        ))
        .bind(&game_id)
        .bind(&room_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(RoomInfo {
            code,
            member_id: host_id.clone(),
            host_id,
            selected_case_id: None,
            phase: "LOBBY".into(),
            revision: 0,
            players: vec![host.player],
        })
    }

    pub async fn join_room(
        &self,
        code: &str,
        session_id: &str,
        value: &str,
    ) -> Result<RoomInfo, LobbyError> {
        check_session(session_id)?;
        let (nickname, nickname_key) = nickname(value)?;
        let mut tx = self.pool.begin().await?;
        let room = self.room(&mut tx, code, true).await?;
        let game = self.game(&mut tx, &room.id, true).await?;
        let mut members = self.members(&mut tx, &room.id).await?;
        if let Ok(existing) = member_id(&members, session_id) {
            tx.commit().await?;
            return Ok(room_info(code, room, game, existing, members));
        }
        if game.started {
            return Err(LobbyError::new("GAME_ALREADY_STARTED", 409));
        }
        if members.len() >= 8 {
            return Err(LobbyError::new("ROOM_FULL", 409));
        }
        if members
            .iter()
            .any(|member| member.nickname_key == nickname_key)
        {
            return Err(LobbyError::new("NICKNAME_TAKEN", 409));
        }
        let id = Uuid::new_v4().to_string();
        let seat = members.len() as i32;
        let joining = Member {
            player: RoomPlayer {
                id: id.clone(),
                nickname,
                seat,
            },
            session_id: session_id.to_owned(),
            nickname_key,
        };
        self.insert_member(&mut tx, &room.id, &joining).await?;
        members.push(joining);
        tx.commit().await?;
        Ok(room_info(code, room, game, id, members))
    }

    pub async fn select_case(
        &self,
        code: &str,
        session_id: &str,
        case_id: &str,
    ) -> Result<RoomInfo, LobbyError> {
        check_session(session_id)?;
        check_case_id(case_id)?;
        let mut tx = self.pool.begin().await?;
        let mut room = self.room(&mut tx, code, true).await?;
        let members = self.members(&mut tx, &room.id).await?;
        let member = member_id(&members, session_id)?;
        if member != room.host_id {
            return Err(LobbyError::new("HOST_ONLY", 403));
        }
        let game = self.game(&mut tx, &room.id, true).await?;
        if game.started {
            return Err(LobbyError::new("GAME_ALREADY_STARTED", 409));
        }
        let schema = &self.schema;
        // Include scope in the mutation itself so a foreign case stays indistinguishable
        // from a missing case.
        let result = sqlx::query(&format!(
            "UPDATE {schema}.rooms AS room SET selected_case_id = $2
             WHERE room.id = $1::text::uuid AND EXISTS (
                SELECT 1 FROM {schema}.scenarios AS scenario WHERE scenario.id = $2
                AND (scenario.scope_room_id IS NULL OR scenario.scope_room_id = room.id)
             )"
        ))
        .bind(&room.id)
        .bind(case_id)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() == 0 {
            return Err(LobbyError::new("CASE_NOT_FOUND", 404));
        }
        room.selected_case_id = Some(case_id.to_owned());
        tx.commit().await?;
        Ok(room_info(code, room, game, member, members))
    }

    pub async fn room_info(&self, code: &str, session_id: &str) -> Result<RoomInfo, LobbyError> {
        check_session(session_id)?;
        let mut tx = self.read_transaction().await?;
        let room = self.room(&mut tx, code, false).await?;
        let members = self.members(&mut tx, &room.id).await?;
        let member = member_id(&members, session_id)?;
        let game = self.game(&mut tx, &room.id, false).await?;
        tx.commit().await?;
        Ok(room_info(code, room, game, member, members))
    }

    /// Callers authenticate the session before using the global catalog.
    pub async fn list_cases(
        &self,
        room_and_session: Option<(&str, &str)>,
    ) -> Result<Vec<CaseInfo>, LobbyError> {
        let mut tx = self.read_transaction().await?;
        let room_id = if let Some((code, session_id)) = room_and_session {
            check_session(session_id)?;
            let room = self.room(&mut tx, code, false).await?;
            member_id(&self.members(&mut tx, &room.id).await?, session_id)?;
            Some(room.id)
        } else {
            None
        };
        let schema = &self.schema;
        let rows = sqlx::query_as::<_, (String, String)>(&format!(
            "SELECT id, (manifest -> 'meta')::text FROM {schema}.scenarios
             WHERE scope_room_id IS NULL OR scope_room_id = $1::text::uuid ORDER BY id"
        ))
        .bind(room_id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.into_iter()
            .map(|(id, meta)| {
                Ok(CaseInfo {
                    id,
                    meta: serde_json::from_str(&meta)
                        .map_err(|_| LobbyError::new("INTERNAL_ERROR", 500))?,
                })
            })
            .collect()
    }

    async fn read_transaction(&self) -> Result<Transaction<'_, Postgres>, LobbyError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }

    async fn room(
        &self,
        db: &mut PgConnection,
        code: &str,
        lock: bool,
    ) -> Result<Room, LobbyError> {
        let schema = &self.schema;
        let lock = if lock { " FOR UPDATE" } else { "" };
        let (id, host_id, selected_case_id) =
            sqlx::query_as::<_, (String, String, Option<String>)>(&format!(
                "SELECT id::text, host_member_id::text, selected_case_id
             FROM {schema}.rooms WHERE code = $1{lock}"
            ))
            .bind(code)
            .fetch_optional(db)
            .await?
            .ok_or(LobbyError::new("ROOM_NOT_FOUND", 404))?;
        Ok(Room {
            id,
            host_id,
            selected_case_id,
        })
    }

    async fn game(
        &self,
        db: &mut PgConnection,
        room: &str,
        lock: bool,
    ) -> Result<Game, LobbyError> {
        let schema = &self.schema;
        let lock = if lock { " FOR UPDATE" } else { "" };
        let (phase, revision, started) = sqlx::query_as::<_, (String, i32, bool)>(&format!(
            "SELECT phase, revision, NULLIF(state, 'null'::jsonb) IS NOT NULL
             FROM {schema}.games WHERE room_id = $1::text::uuid{lock}"
        ))
        .bind(room)
        .fetch_optional(db)
        .await?
        .ok_or(LobbyError::new("GAME_NOT_FOUND", 404))?;
        Ok(Game {
            phase,
            revision,
            started,
        })
    }

    async fn members(&self, db: &mut PgConnection, room: &str) -> Result<Vec<Member>, LobbyError> {
        let schema = &self.schema;
        let rows = sqlx::query_as::<_, (String, String, i32, String, String)>(&format!(
            "SELECT id::text, nickname, seat, session_id::text, nickname_key
             FROM {schema}.members WHERE room_id = $1::text::uuid ORDER BY seat"
        ))
        .bind(room)
        .fetch_all(db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, nickname, seat, session_id, nickname_key)| Member {
                player: RoomPlayer { id, nickname, seat },
                session_id,
                nickname_key,
            })
            .collect())
    }

    async fn insert_member(
        &self,
        db: &mut PgConnection,
        room_id: &str,
        member: &Member,
    ) -> Result<(), LobbyError> {
        let schema = &self.schema;
        sqlx::query(&format!(
            "INSERT INTO {schema}.members (id, room_id, session_id, nickname, nickname_key, seat)
             VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4, $5, $6)"
        ))
        .bind(&member.player.id)
        .bind(room_id)
        .bind(&member.session_id)
        .bind(&member.player.nickname)
        .bind(&member.nickname_key)
        .bind(member.player.seat)
        .execute(db)
        .await?;
        Ok(())
    }
}

// Full, non-Turkic Unicode 15.1 casefold additions to unicode-casefold 0.2's
// Unicode 9 table. Obtained by comparing each accepted scalar's
// Python 3.13 str.casefold() with c.case_fold(); all differences are single scalars.
fn casefold_15_1_delta(character: char) -> Option<char> {
    let code = character as u32;
    let folded = match code {
        0x1c90..=0x1cba | 0x1cbd..=0x1cbf => code - 3008,
        0x2c2f => code + 48,
        0xa7b8 | 0xa7ba | 0xa7bc | 0xa7be | 0xa7c0 | 0xa7c2 | 0xa7c7 | 0xa7c9 | 0xa7d0 | 0xa7d6
        | 0xa7d8 | 0xa7f5 => code + 1,
        0xa7c4 => code - 48,
        0xa7c5 => code - 42307,
        0xa7c6 => code - 35384,
        0x10570..=0x1057a | 0x1057c..=0x1058a | 0x1058c..=0x10592 | 0x10594..=0x10595 => code + 39,
        0x16e40..=0x16e5f => code + 32,
        _ => return None,
    };
    char::from_u32(folded)
}

// Category-group differences between CPython 3.13 UCD 15.1 and
// unicode-properties 0.1.5 UCD 18. Generate by scanning Unicode scalar values
// and coalescing adjacent values where !category_group(Other) is true in the
// Rust table but unicodedata.category(chr(cp)).startswith("C") is true in Python.
const POST_15_1_ASSIGNMENTS: &[(u32, u32)] = &[
    (0x0558, 0x0558),
    (0x058b, 0x058c),
    (0x05c8, 0x05c9),
    (0x088f, 0x088f),
    (0x0897, 0x0897),
    (0x0b53, 0x0b54),
    (0x0c5c, 0x0c5c),
    (0x0cdc, 0x0cdc),
    (0x1acf, 0x1af0),
    (0x1b4e, 0x1b4f),
    (0x1b7f, 0x1b7f),
    (0x1c89, 0x1c8a),
    (0x208f, 0x208f),
    (0x209d, 0x209f),
    (0x20c1, 0x20c4),
    (0x2427, 0x2429),
    (0x2b96, 0x2b96),
    (0x2e60, 0x2e63),
    (0x31e4, 0x31e5),
    (0xa7cb, 0xa7cf),
    (0xa7d2, 0xa7d2),
    (0xa7d4, 0xa7d4),
    (0xa7da, 0xa7dd),
    (0xa7e2, 0xa7e2),
    (0xa7f1, 0xa7f1),
    (0xab6c, 0xab6d),
    (0xfbc3, 0xfbd2),
    (0xfd90, 0xfd91),
    (0xfdc8, 0xfdce),
    (0x105c0, 0x105f3),
    (0x107bb, 0x107bf),
    (0x10940, 0x10959),
    (0x10d40, 0x10d65),
    (0x10d69, 0x10d85),
    (0x10d8e, 0x10d8f),
    (0x10ec2, 0x10ec7),
    (0x10ec9, 0x10eee),
    (0x10ef0, 0x10efc),
    (0x11380, 0x11389),
    (0x1138b, 0x1138b),
    (0x1138e, 0x1138e),
    (0x11390, 0x113b5),
    (0x113b7, 0x113c0),
    (0x113c2, 0x113c2),
    (0x113c5, 0x113c5),
    (0x113c7, 0x113ca),
    (0x113cc, 0x113d5),
    (0x113d7, 0x113d8),
    (0x113e1, 0x113e2),
    (0x116d0, 0x116e3),
    (0x11b0a, 0x11b0a),
    (0x11b60, 0x11b67),
    (0x11bc0, 0x11be1),
    (0x11bf0, 0x11bf9),
    (0x11db0, 0x11ddb),
    (0x11de0, 0x11de9),
    (0x11df0, 0x11df1),
    (0x11f5a, 0x11f5a),
    (0x1246f, 0x1246f),
    (0x12475, 0x1247f),
    (0x12550, 0x12686),
    (0x13460, 0x143fa),
    (0x16100, 0x16139),
    (0x16d40, 0x16d79),
    (0x16ea0, 0x16eb8),
    (0x16ebb, 0x16ed3),
    (0x16ff2, 0x16ff6),
    (0x187f8, 0x187ff),
    (0x18cd6, 0x18cda),
    (0x18cff, 0x18cff),
    (0x18d09, 0x18d20),
    (0x18d80, 0x18df2),
    (0x18e00, 0x19191),
    (0x191a0, 0x191d2),
    (0x1b123, 0x1b128),
    (0x1b168, 0x1b168),
    (0x1cc00, 0x1ccfc),
    (0x1cd00, 0x1ceb3),
    (0x1ceba, 0x1ced0),
    (0x1ced2, 0x1ced4),
    (0x1cedd, 0x1cefd),
    (0x1d127, 0x1d128),
    (0x1d1eb, 0x1d1ff),
    (0x1d250, 0x1d281),
    (0x1d6a6, 0x1d6a6),
    (0x1db00, 0x1db1c),
    (0x1df1f, 0x1df24),
    (0x1df2b, 0x1df81),
    (0x1df90, 0x1df96),
    (0x1dfcd, 0x1dfff),
    (0x1e5d0, 0x1e5fa),
    (0x1e5ff, 0x1e5ff),
    (0x1e6c0, 0x1e6de),
    (0x1e6e0, 0x1e6f5),
    (0x1e6fe, 0x1e6ff),
    (0x1f1ae, 0x1f1ae),
    (0x1f6d8, 0x1f6d9),
    (0x1f777, 0x1f77a),
    (0x1f7da, 0x1f7db),
    (0x1f7f1, 0x1f7ff),
    (0x1f8b2, 0x1f8bb),
    (0x1f8c0, 0x1f8c1),
    (0x1f8d0, 0x1f8d8),
    (0x1fa54, 0x1fa57),
    (0x1fa89, 0x1fa8f),
    (0x1fabe, 0x1fabe),
    (0x1fac6, 0x1fac6),
    (0x1fac8, 0x1fac8),
    (0x1facc, 0x1facd),
    (0x1fadc, 0x1fadd),
    (0x1fadf, 0x1fadf),
    (0x1fae9, 0x1faeb),
    (0x1faef, 0x1faef),
    (0x1faf9, 0x1fafa),
    (0x1fbcb, 0x1fbef),
    (0x1fbfa, 0x1fbfa),
    (0x2b73a, 0x2b73f),
    (0x2b81e, 0x2b81e),
    (0x2cea2, 0x2cead),
    (0x323b0, 0x33479),
    (0x3d000, 0x3fc3f),
];

fn assigned_after_15_1(character: char) -> bool {
    let code = character as u32;
    let index = POST_15_1_ASSIGNMENTS.partition_point(|&(_, end)| end < code);
    POST_15_1_ASSIGNMENTS
        .get(index)
        .is_some_and(|&(start, _)| start <= code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_nickname_normalization_and_fold() {
        assert_eq!(
            nickname("  Jose\u{301}\u{1f} ").unwrap(),
            ("José".into(), "josé".into())
        );
        assert_eq!(
            nickname("Straße").unwrap().1,
            nickname("STRASSE").unwrap().1
        );
        assert_eq!(
            nickname("\u{1c90}\u{10570}").unwrap().1,
            "\u{10d0}\u{10597}"
        );
        assert_eq!(
            nickname("\u{2c2f}\u{16e40}").unwrap().1,
            "\u{2c5f}\u{16e60}"
        );
        assert_eq!(
            nickname("\u{a7c4}\u{a7c5}\u{a7c6}").unwrap().1,
            "\u{a794}\u{282}\u{1d8e}"
        );
        for invalid in [
            " A ",
            "a\u{200d}b",
            "ab\u{e000}",
            "ab\u{378}",
            "ab\u{558}",
            "a\0b",
        ] {
            assert_eq!(nickname(invalid), Err(super::invalid()));
        }
    }

    #[test]
    fn case_ids_use_the_existing_ascii_grammar() {
        assert!(check_case_id("abc-12").is_ok());
        for invalid in ["a", "ABC", "a--б", "a\nb", "1abc", "tra/verse"] {
            assert_eq!(check_case_id(invalid), Err(super::invalid()));
        }
    }
}
