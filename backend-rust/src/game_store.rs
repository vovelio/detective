//! Python v1 game transactions on the existing PostgreSQL schema.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Number, Value, json, value::RawValue};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    action_fingerprint::action_fingerprint,
    board_store::{BoardError, BoardMutation},
    game_invariants::InvariantError,
    game_resolution::{ResolutionCommand, apply_resolution},
    game_save::{SavedGame, SavedPhase, SavedPlayer, SavedPosition, encode_save, restore_game},
    game_start::{create_game, start_game},
    game_turn::{PlayCard, PlayMode, begin_play, play_card},
    session_store::{schema_identifier, valid_uuid},
};

#[derive(Clone)]
pub struct GameStore {
    pool: PgPool,
    schema: String,
}

pub struct GameActionRequest<'a> {
    pub code: &'a str,
    /// Canonical ID of the authenticated session. Membership is checked in the transaction.
    pub session_id: &'a str,
    pub action_id: &'a str,
    pub expected_revision: i32,
    pub kind: &'a str,
    /// The original JSON object, before converting numeric values for the game engine.
    pub payload: &'a RawValue,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct GameReceipt {
    pub client_action_id: String,
    pub revision: i32,
    pub phase: String,
}

#[derive(Clone, Copy, Debug, thiserror::Error, PartialEq, Eq)]
#[error("{code}")]
pub struct GameStoreError {
    pub code: &'static str,
    pub status: u16,
    pub revision: Option<i64>,
}

impl GameStoreError {
    fn new(code: &'static str, status: u16) -> Self {
        Self {
            code,
            status,
            revision: None,
        }
    }

    fn at(code: &'static str, status: u16, revision: i32) -> Self {
        Self {
            code,
            status,
            revision: Some(i64::from(revision)),
        }
    }
}

impl From<sqlx::Error> for GameStoreError {
    fn from(_: sqlx::Error) -> Self {
        Self::new("DATABASE_UNAVAILABLE", 503)
    }
}

enum Command {
    Board(BoardMutation),
    StartGame,
    BeginPlay,
    PlayCard(PlayPayload),
    ProposeFinish,
    ConfirmFinish,
    Answer(AnswerPayload),
    SubmitAnswers,
    ReviewAnswer(ReviewPayload),
    FinishGame,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlayPayload {
    card_id: String,
    mode: WireMode,
    x: Option<Number>,
    y: Option<Number>,
    confirmed: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireMode {
    Reveal,
    Discard,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerPayload {
    question_id: String,
    option_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewPayload {
    question_id: String,
    correct: bool,
}

fn invalid_request() -> GameStoreError {
    GameStoreError::new("INVALID_REQUEST", 422)
}

fn parse_payload<T: DeserializeOwned>(payload: &RawValue) -> Result<T, GameStoreError> {
    // Derived Rust structs also accept positional JSON arrays. Python v1 accepts only an object.
    if !payload.get().trim_start().starts_with('{') {
        return Err(invalid_request());
    }
    // The v1 JSON decoder uses the last occurrence of a repeated object key.
    let value = serde_json::from_str(payload.get()).map_err(|_| invalid_request())?;
    serde_json::from_value(value).map_err(|_| invalid_request())
}

fn valid_object_id(id: &str) -> bool {
    (2..=100).contains(&id.chars().count())
}

impl Command {
    fn decode(kind: &str, payload: &RawValue) -> Result<Self, GameStoreError> {
        Ok(match kind {
            "play_card" => {
                let play: PlayPayload = parse_payload(payload)?;
                if !valid_object_id(&play.card_id)
                    || play.x.is_some() != play.y.is_some()
                    || [&play.x, &play.y]
                        .into_iter()
                        .flatten()
                        .any(|coord| !coord.as_f64().is_some_and(f64::is_finite))
                {
                    return Err(invalid_request());
                }
                Self::PlayCard(play)
            }
            "answer" => {
                let answer: AnswerPayload = parse_payload(payload)?;
                if !valid_object_id(&answer.question_id)
                    || !matches!(answer.option_id.as_bytes(), [b'a'..=b'e'])
                {
                    return Err(invalid_request());
                }
                Self::Answer(answer)
            }
            "review_answer" => {
                let answer: ReviewPayload = parse_payload(payload)?;
                if !valid_object_id(&answer.question_id) {
                    return Err(invalid_request());
                }
                Self::ReviewAnswer(answer)
            }
            "board_mutation" => {
                Self::Board(BoardMutation::decode(payload).ok_or_else(invalid_request)?)
            }
            _ => {
                let _: Empty = parse_payload(payload)?;
                match kind {
                    "start_game" => Self::StartGame,
                    "begin_play" => Self::BeginPlay,
                    "propose_finish" => Self::ProposeFinish,
                    "confirm_finish" => Self::ConfirmFinish,
                    "submit_answers" => Self::SubmitAnswers,
                    "finish_game" => Self::FinishGame,
                    _ => return Err(invalid_request()),
                }
            }
        })
    }

    fn apply(self, state: SavedGame, actor: &str) -> Result<SavedGame, InvariantError> {
        let command = match self {
            Self::Board(_) => return Err(InvariantError("INVALID_COMMAND")),
            Self::StartGame => return start_game(state, actor),
            Self::BeginPlay => return begin_play(state, actor),
            Self::PlayCard(payload) => {
                let position = payload.x.zip(payload.y).map(|(x, y)| SavedPosition {
                    // Python HTTP validates both coordinates as floats.
                    x: Number::from_f64(x.as_f64().unwrap()).unwrap(),
                    y: Number::from_f64(y.as_f64().unwrap()).unwrap(),
                });
                return play_card(
                    state,
                    actor,
                    PlayCard {
                        card_id: &payload.card_id,
                        mode: match payload.mode {
                            WireMode::Reveal => PlayMode::Reveal,
                            WireMode::Discard => PlayMode::Discard,
                        },
                        position,
                        confirmed: payload.confirmed,
                    },
                );
            }
            Self::ProposeFinish => ResolutionCommand::ProposeFinish,
            Self::ConfirmFinish => ResolutionCommand::ConfirmFinish,
            Self::Answer(ref answer) => ResolutionCommand::SelectAnswer {
                question_id: &answer.question_id,
                option_id: &answer.option_id,
            },
            Self::SubmitAnswers => ResolutionCommand::SubmitAnswers,
            Self::ReviewAnswer(ref answer) => ResolutionCommand::ReviewAnswer {
                question_id: &answer.question_id,
                correct: answer.correct,
            },
            Self::FinishGame => ResolutionCommand::FinishGame,
        };
        apply_resolution(state, actor, command)
    }
}

impl GameStore {
    pub fn new(pool: PgPool, schema: &str) -> Result<Self, GameStoreError> {
        let schema =
            schema_identifier(schema).map_err(|_| GameStoreError::new("INVALID_SCHEMA", 500))?;
        Ok(Self { pool, schema })
    }

    /// Commit game state, a retry receipt, and the safe invalidation event together.
    /// A no-op cancellation still commits its receipt, with no revision change or new event.
    pub async fn execute(
        &self,
        request: GameActionRequest<'_>,
    ) -> Result<GameReceipt, GameStoreError> {
        if !valid_uuid(request.session_id)
            || !valid_uuid(request.action_id)
            || request.expected_revision < 0
        {
            return Err(invalid_request());
        }
        let command = Command::decode(request.kind, request.payload)?;
        let fingerprint = action_fingerprint(
            request.kind,
            i64::from(request.expected_revision),
            request.payload,
        )
        .map_err(|_| invalid_request())?;
        let schema = &self.schema;
        let mut tx = self.pool.begin().await?;
        // Start, join and case selection serialize on the room, before taking a game lock.
        let (room_id, host_id, selected_case) =
            sqlx::query_as::<_, (String, String, Option<String>)>(&format!(
                "SELECT id::text, host_member_id::text, selected_case_id
                 FROM {schema}.rooms WHERE code = $1 FOR UPDATE"
            ))
            .bind(request.code)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(GameStoreError::new("ROOM_NOT_FOUND", 404))?;
        let member_id = sqlx::query_scalar::<_, String>(&format!(
            "SELECT id::text FROM {schema}.members
             WHERE room_id = $1::text::uuid AND session_id = $2::text::uuid"
        ))
        .bind(&room_id)
        .bind(request.session_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(GameStoreError::new("NOT_A_MEMBER", 403))?;
        let (game_id, phase, revision, stored) =
            sqlx::query_as::<_, (String, String, i32, Option<String>)>(&format!(
                "SELECT id::text, phase, revision, NULLIF(state, 'null'::jsonb)::text
                 FROM {schema}.games WHERE room_id = $1::text::uuid FOR UPDATE"
            ))
            .bind(&room_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(GameStoreError::new("GAME_NOT_FOUND", 404))?;
        let previous = sqlx::query_as::<_, (String, String)>(&format!(
            "SELECT request_hash, result_json::text FROM {schema}.game_actions
             WHERE game_id = $1::text::uuid AND session_id = $2::text::uuid
               AND client_action_id = $3::text::uuid"
        ))
        .bind(&game_id)
        .bind(request.session_id)
        .bind(request.action_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((hash, result)) = previous {
            if hash != fingerprint {
                return Err(GameStoreError::at("ACTION_ID_REUSED", 409, revision));
            }
            let receipt = serde_json::from_str(&result).map_err(|_| internal())?;
            tx.commit().await?;
            return Ok(receipt);
        }
        if request.expected_revision > revision
            || (!matches!(&command, Command::Board(_)) && request.expected_revision != revision)
        {
            return Err(GameStoreError::at("REVISION_CONFLICT", 409, revision));
        }

        let (state, scenario_id) = if let Some(stored) = stored {
            let state = restore_game(&stored).map_err(|_| internal())?;
            if state.game_id != game_id
                || state.host_id != host_id
                || state.revision != i64::from(revision)
                || phase_name(&state.phase) != phase
            {
                return Err(internal());
            }
            (state, None)
        } else {
            if !matches!(&command, Command::StartGame) {
                return Err(GameStoreError::at("GAME_NOT_STARTED", 409, revision));
            }
            if host_id != member_id {
                return Err(GameStoreError::new("HOST_ONLY", 403));
            }
            if phase != "LOBBY" || revision != 0 {
                return Err(internal());
            }
            let scenario_id =
                selected_case.ok_or(GameStoreError::at("CASE_REQUIRED", 409, revision))?;
            let state = self
                .load_lobby(&mut tx, &room_id, &game_id, &host_id, &scenario_id)
                .await?;
            (state, Some(scenario_id))
        };
        let state = match command {
            Command::Board(board) => {
                let mut state = state;
                board
                    .apply(&mut tx, schema, &game_id, &state)
                    .await
                    .map_err(|error| match error {
                        BoardError::Rule(code) => GameStoreError::at(code, 409, revision),
                        BoardError::Database(error) => error.into(),
                    })?;
                state.revision += 1;
                state
            }
            command => command.apply(state, &member_id).map_err(|error| {
                let status = if matches!(error.0, "HOST_ONLY" | "NOT_A_MEMBER") {
                    403
                } else {
                    409
                };
                GameStoreError::at(error.0, status, revision)
            })?,
        };
        let new_revision = i32::try_from(state.revision).map_err(|_| internal())?;
        let next_phase = phase_name(&state.phase);
        let saved = encode_save(&state).map_err(|_| internal())?;
        let receipt = GameReceipt {
            client_action_id: request.action_id.to_owned(),
            revision: new_revision,
            phase: next_phase.into(),
        };

        sqlx::query(&format!(
            "UPDATE {schema}.games
             SET state = $2::text::jsonb, revision = $3, phase = $4,
                 scenario_id = COALESCE($5, scenario_id)
             WHERE id = $1::text::uuid"
        ))
        .bind(&game_id)
        .bind(saved)
        .bind(new_revision)
        .bind(next_phase)
        .bind(scenario_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(&format!(
            "INSERT INTO {schema}.game_actions
                (id, game_id, session_id, client_action_id, request_hash, game_revision,
                 command_type, result_json)
             VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4::text::uuid,
                     $5, $6, $7, $8::text::jsonb)"
        ))
        .bind(Uuid::new_v4().to_string())
        .bind(&game_id)
        .bind(request.session_id)
        .bind(request.action_id)
        .bind(fingerprint)
        .bind(new_revision)
        .bind(request.kind)
        .bind(serde_json::to_string(&receipt).map_err(|_| internal())?)
        .execute(&mut *tx)
        .await?;
        if new_revision != revision {
            sqlx::query(&format!(
                "INSERT INTO {schema}.game_events (id, game_id, revision, event_type, public_json)
                 VALUES ($1::text::uuid, $2::text::uuid, $3, 'state_changed', $4::text::jsonb)"
            ))
            .bind(Uuid::new_v4().to_string())
            .bind(&game_id)
            .bind(new_revision)
            .bind(json!({ "revision": new_revision, "phase": next_phase }).to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(receipt)
    }

    async fn load_lobby(
        &self,
        tx: &mut PgConnection,
        room_id: &str,
        game_id: &str,
        host_id: &str,
        scenario_id: &str,
    ) -> Result<SavedGame, GameStoreError> {
        let schema = &self.schema;
        let manifest = sqlx::query_scalar::<_, String>(&format!(
            "SELECT manifest::text FROM {schema}.scenarios
             WHERE id = $1 AND (scope_room_id IS NULL OR scope_room_id = $2::text::uuid)"
        ))
        .bind(scenario_id)
        .bind(room_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(GameStoreError::at("CASE_REQUIRED", 409, 0))?;
        let players = sqlx::query_as::<_, (String, String)>(&format!(
            "SELECT id::text, nickname FROM {schema}.members
             WHERE room_id = $1::text::uuid ORDER BY seat"
        ))
        .bind(room_id)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|(id, nickname)| SavedPlayer { id, nickname })
        .collect();
        let manifest: Value = serde_json::from_str(&manifest).map_err(|_| internal())?;
        create_game(game_id.to_owned(), &manifest, players, host_id.to_owned())
            .map_err(|error| GameStoreError::at(error.0, 409, 0))
    }
}

fn internal() -> GameStoreError {
    GameStoreError::new("INTERNAL_ERROR", 500)
}

fn phase_name(phase: &SavedPhase) -> &'static str {
    match phase {
        SavedPhase::Lobby => "LOBBY",
        SavedPhase::Intro => "INTRO",
        SavedPhase::Playing => "PLAYING",
        SavedPhase::Discussion => "DISCUSSION",
        SavedPhase::Answering => "ANSWERING",
        SavedPhase::Review => "REVIEW",
        SavedPhase::Results => "RESULTS",
        SavedPhase::Finished => "FINISHED",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(kind: &str, json: &'static str) -> Result<Command, GameStoreError> {
        Command::decode(kind, serde_json::from_str(json).unwrap())
    }

    #[test]
    fn validates_v1_action_body_before_any_database_work() {
        assert!(decode("start_game", "{}").is_ok());
        assert!(decode("start_game", "[]").is_err());
        assert!(decode("propose_finish", r#"{"actor_id":"forged"}"#).is_err());
        assert!(
            decode(
                "play_card",
                r#"{"card_id":"c1","mode":"reveal","confirmed":true,"x":1,"y":2.5}"#
            )
            .is_ok()
        );
        assert!(
            decode(
                "play_card",
                r#"{"card_id":"c1","mode":"reveal","confirmed":true,"x":1}"#
            )
            .is_err()
        );
        assert!(
            decode(
                "play_card",
                r#"{"card_id":"c1","mode":"discard","confirmed":1}"#
            )
            .is_err()
        );
        assert!(decode("answer", r#"{"question_id":"q1","option_id":"b"}"#).is_ok());
        assert!(decode("answer", r#"{"question_id":"q1","option_id":"f"}"#).is_err());
        assert!(decode("review_answer", r#"{"question_id":"q1","correct":false}"#).is_ok());
        assert!(decode("board_mutation", "{}").is_err_and(|error| error.status == 422));
        assert!(matches!(
            decode(
                "board_mutation",
                r#"{"op":"card_transform","card_id":"c1","x":1,"y":2,"rotation":0,"expected_version":0}"#
            ),
            Ok(Command::Board(_))
        ));
    }
}
