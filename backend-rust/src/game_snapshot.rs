//! Personalized v1 game and result projections from a consistent database snapshot.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Map, Value, json};
use sqlx::PgPool;
use thiserror::Error;

use crate::{
    game_invariants::validate_invariants,
    game_save::{SavedGame, SavedPhase, restore_game},
    room_memberships::{RoomInfo, RoomPlayer},
    scenario_manifest::validate_manifest,
    session_store::{schema_identifier, valid_uuid},
};

#[derive(Clone)]
pub struct GameSnapshots {
    pool: PgPool,
    game: String,
    players: String,
    objects: String,
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum SnapshotError {
    #[error("INVALID_SCHEMA")]
    InvalidSchema,
    #[error("INVALID_SESSION_ID")]
    InvalidSessionId,
    #[error("ROOM_NOT_FOUND")]
    RoomNotFound,
    #[error("NOT_A_MEMBER")]
    NotAMember,
    #[error("GAME_NOT_FOUND")]
    GameNotFound,
    #[error("RESULT_NOT_AVAILABLE")]
    ResultNotAvailable(i64),
    #[error("INVALID_SAVED_STATE")]
    InvalidSavedState,
    #[error("DATABASE_UNAVAILABLE")]
    Unavailable,
}

pub struct BoardRow {
    pub id: String,
    pub kind: String,
    pub version: i32,
    pub payload: Value,
}

type GameRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i32>,
    Option<String>,
);

impl GameSnapshots {
    pub fn new(pool: PgPool, schema: &str) -> Result<Self, SnapshotError> {
        let schema = schema_identifier(schema).map_err(|_| SnapshotError::InvalidSchema)?;
        let game = format!(
            "SELECT room.id::text, room.host_member_id::text, room.selected_case_id,
                    member.id::text, game.id::text, game.phase, game.revision, NULLIF(game.state, 'null'::jsonb)::text
             FROM {schema}.rooms AS room
             LEFT JOIN {schema}.members AS member
               ON member.room_id = room.id AND member.session_id = $2::text::uuid
             LEFT JOIN {schema}.games AS game
               ON game.room_id = room.id AND member.id IS NOT NULL
             WHERE room.code = $1"
        );
        let players = format!(
            "SELECT id::text, nickname, seat FROM {schema}.members
             WHERE room_id = $1::text::uuid ORDER BY seat"
        );
        let objects = format!(
            "SELECT id, kind, version, payload::text FROM {schema}.board_objects
             WHERE game_id = $1::text::uuid AND deleted_at IS NULL ORDER BY id"
        );
        Ok(Self {
            pool,
            game,
            players,
            objects,
        })
    }

    /// The caller authenticates the session. Room membership is checked here.
    pub async fn get(
        &self,
        code: &str,
        session_id: &str,
        result_only: bool,
    ) -> Result<Value, SnapshotError> {
        if !valid_uuid(session_id) {
            return Err(SnapshotError::InvalidSessionId);
        }
        let mut db = self
            .pool
            .begin()
            .await
            .map_err(|_| SnapshotError::Unavailable)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *db)
            .await
            .map_err(|_| SnapshotError::Unavailable)?;
        let (room, host_id, selected_case_id, member, game, phase, revision, saved) =
            sqlx::query_as::<_, GameRow>(&self.game)
                .bind(code)
                .bind(session_id)
                .fetch_optional(&mut *db)
                .await
                .map_err(|_| SnapshotError::Unavailable)?
                .ok_or(SnapshotError::RoomNotFound)?;
        let member_id = member.ok_or(SnapshotError::NotAMember)?;
        let game_id = game.ok_or(SnapshotError::GameNotFound)?;
        let revision = revision.ok_or(SnapshotError::GameNotFound)?;
        let Some(saved) = saved else {
            if result_only {
                return Err(SnapshotError::ResultNotAvailable(revision.into()));
            }
            let players = sqlx::query_as::<_, (String, String, i32)>(&self.players)
                .bind(room)
                .fetch_all(&mut *db)
                .await
                .map_err(|_| SnapshotError::Unavailable)?
                .into_iter()
                .map(|(id, nickname, seat)| RoomPlayer { id, nickname, seat })
                .collect();
            db.commit().await.map_err(|_| SnapshotError::Unavailable)?;
            return Ok(json!(RoomInfo {
                code: code.to_owned(),
                member_id,
                host_id,
                selected_case_id,
                phase: phase.ok_or(SnapshotError::GameNotFound)?,
                revision,
                players,
            }));
        };
        let state = restore_game(&saved).map_err(|_| SnapshotError::InvalidSavedState)?;
        let case = verified_manifest(&state)?;
        if result_only && !result_visible(&state.phase) {
            return Err(SnapshotError::ResultNotAvailable(state.revision));
        }
        let rows = sqlx::query_as::<_, (String, String, i32, String)>(&self.objects)
            .bind(game_id)
            .fetch_all(&mut *db)
            .await
            .map_err(|_| SnapshotError::Unavailable)?;
        db.commit().await.map_err(|_| SnapshotError::Unavailable)?;
        let board = rows
            .into_iter()
            .map(|(id, kind, version, payload)| {
                Ok(BoardRow {
                    id,
                    kind,
                    version,
                    payload: serde_json::from_str(&payload)
                        .map_err(|_| SnapshotError::InvalidSavedState)?,
                })
            })
            .collect::<Result<Vec<_>, SnapshotError>>()?;
        project(&state, &case, &member_id, &board)
    }
}

fn verified_manifest(state: &SavedGame) -> Result<Value, SnapshotError> {
    let case = serde_json::from_str(&state.scenario.manifest_json)
        .map_err(|_| SnapshotError::InvalidSavedState)?;
    validate_manifest(&case).map_err(|_| SnapshotError::InvalidSavedState)?;
    validate_invariants(state).map_err(|_| SnapshotError::InvalidSavedState)?;
    Ok(case)
}

pub fn project_game(
    state: &SavedGame,
    member_id: &str,
    board: &[BoardRow],
) -> Result<Value, SnapshotError> {
    let case = verified_manifest(state)?;
    project(state, &case, member_id, board)
}

fn project(
    state: &SavedGame,
    case: &Value,
    member_id: &str,
    board: &[BoardRow],
) -> Result<Value, SnapshotError> {
    let hands: HashMap<_, _> = state
        .hands
        .iter()
        .map(|hand| (hand.player_id.as_str(), &hand.card_ids))
        .collect();
    let hand = hands.get(member_id).ok_or(SnapshotError::NotAMember)?;
    let all_cards: Vec<_> = std::iter::once(&case["start_card"])
        .chain(array(&case["play_cards"]))
        .collect();
    let card_by_id: HashMap<_, _> = all_cards
        .iter()
        .map(|&card| (string(&card["id"]), card))
        .collect();
    let questions = array(&case["questions"]);
    let reveal = result_visible(&state.phase);
    let hand_cards: Vec<_> = hand
        .iter()
        .map(|id| public_card(card_by_id[id.as_str()]))
        .collect();

    let mut board_rows: BTreeMap<_, _> = board.iter().map(|row| (row.id.as_str(), row)).collect();
    let mut published = Vec::with_capacity(state.published.len());
    let mut objects = Vec::new();
    for card in &state.published {
        let id = format!("card:{}", card.card_id);
        let row = board_rows.remove(id.as_str());
        let (position, rotation, version) = if let Some(row) = row {
            (
                xy(&row.payload)?,
                number(&row.payload["rotation"])?,
                row.version,
            )
        } else {
            (
                json!({"x": card.position.x, "y": card.position.y}),
                json!(0),
                0,
            )
        };
        objects.push(json!({
            "id": id,
            "kind": "card_position",
            "version": version,
            "payload": {
                "card_id": card.card_id, "x": position["x"], "y": position["y"],
                "rotation": rotation,
            },
        }));
        published.push(json!({
            "card": public_card(card_by_id[card.card_id.as_str()]), "position": position,
        }));
    }
    for row in board_rows.into_values() {
        let payload = match row.kind.as_str() {
            "stroke" => {
                let points = row.payload["points"]
                    .as_array()
                    .ok_or(SnapshotError::InvalidSavedState)?
                    .iter()
                    .map(xy)
                    .collect::<Result<Vec<_>, _>>()?;
                json!({"points": points})
            }
            "arrow" => json!({"from": xy(&row.payload["from"])?, "to": xy(&row.payload["to"])?}),
            "note" => json!({
                "x": number(&row.payload["x"])?,
                "y": number(&row.payload["y"])?,
                "text": row.payload["text"].as_str().ok_or(SnapshotError::InvalidSavedState)?,
            }),
            _ => continue,
        };
        objects.push(json!({
            "id": row.id, "kind": row.kind, "version": row.version, "payload": payload,
        }));
    }

    let mut private = json!({
        "hand": hand_cards,
        "assets": assets(case, hand_cards.iter()),
    });
    if matches!(state.phase, SavedPhase::Review) && member_id == state.host_id {
        private["answer_key"] = answer_key(questions);
        private["reviewed_answers"] =
            json!(state.answers.iter().map(|answer| json!({
            "question_id": answer.question_id, "reviewed_correct": answer.reviewed_correct,
        })).collect::<Vec<_>>());
    }
    let public_assets = if reveal {
        assets(case, all_cards.iter().copied())
    } else {
        assets(case, published.iter().map(|published| &published["card"]))
    };
    let mut view = json!({
        "game_id": state.game_id,
        "revision": state.revision,
        "phase": state.phase,
        "host_id": state.host_id,
        "players": state.players.iter().map(|p| json!({
            "id": p.id, "nickname": p.nickname, "hand_count": hands[p.id.as_str()].len(),
        })).collect::<Vec<_>>(),
        "active_player_id": state.active_player_id,
        "turn_order": state.turn_order,
        "deck_count": state.deck.len(),
        "discarded_count": state.discarded.len(),
        "case": select(case, &["id", "meta"]),
        "published": published,
        "finish_proposed_by": state.finish_proposed_by,
        "answers": state.answers.iter().map(|answer| {
            let mut view = json!({
                "question_id": answer.question_id, "option_id": answer.option_id,
            });
            if reveal {
                view["reviewed_correct"] = json!(answer.reviewed_correct);
            }
            view
        }).collect::<Vec<_>>(),
        "assets": public_assets,
        "private": private,
        "board": {"objects": objects},
    });
    if !matches!(state.phase, SavedPhase::Lobby) {
        view["intro"] = case["intro"].clone();
    }
    if matches!(state.phase, SavedPhase::Answering | SavedPhase::Review) || reveal {
        view["questions"] = json!(
            questions
                .iter()
                .map(|question| select(question, &["id", "text", "options"]))
                .collect::<Vec<_>>()
        );
    }
    if reveal {
        view["solution"] = case["solution"].clone();
        view["answer_key"] = answer_key(questions);
        view["cards"] = json!(all_cards);
        view["discarded"] = json!(state.discarded);
        view["result"] = json!(state.result);
    }
    Ok(view)
}

fn result_visible(phase: &SavedPhase) -> bool {
    matches!(phase, SavedPhase::Results | SavedPhase::Finished)
}

fn array(value: &Value) -> &[Value] {
    value.as_array().expect("validated scenario array")
}

fn string(value: &Value) -> &str {
    value.as_str().expect("validated scenario identifier")
}

fn select(value: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|&key| value.get(key).map(|item| (key.to_owned(), item.clone())))
            .collect::<Map<_, _>>(),
    )
}

fn public_card(card: &Value) -> Value {
    select(card, &["id", "title", "blocks", "kind"])
}

fn answer_key(questions: &[Value]) -> Value {
    json!(
        questions
            .iter()
            .map(|question| select(
                question,
                &[
                    "id",
                    "correct_option_id",
                    "explanation",
                    "evidence_card_ids"
                ]
            ))
            .collect::<Vec<_>>()
    )
}

fn assets<'a>(case: &Value, cards: impl Iterator<Item = &'a Value>) -> Value {
    let referenced: HashSet<_> = cards
        .flat_map(|card| array(&card["blocks"]))
        .filter(|block| block["type"] == "image")
        .map(|block| string(&block["asset_id"]))
        .collect();
    json!(
        array(&case["assets"])
            .iter()
            .filter(|asset| referenced.contains(string(&asset["id"])))
            .collect::<Vec<_>>()
    )
}

fn number(value: &Value) -> Result<Value, SnapshotError> {
    value
        .as_number()
        .cloned()
        .map(Value::Number)
        .ok_or(SnapshotError::InvalidSavedState)
}

fn xy(value: &Value) -> Result<Value, SnapshotError> {
    Ok(json!({"x": number(&value["x"])?, "y": number(&value["y"])?}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        game_resolution::{ResolutionCommand, apply_resolution},
        game_save::decode_save,
    };

    fn saved_game() -> SavedGame {
        let fixture: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/rust_parity_v1.json")).unwrap();
        decode_save(&fixture["game"]["envelope"].to_string()).unwrap()
    }

    #[test]
    fn player_gets_only_their_cards_and_referenced_assets_before_results() {
        let mut state = saved_game();
        let host = state.host_id.clone();
        let guest = state
            .players
            .iter()
            .find(|p| p.id != host)
            .unwrap()
            .id
            .clone();
        let guest_hand = &state
            .hands
            .iter()
            .find(|hand| hand.player_id == guest)
            .unwrap()
            .card_ids;
        let mut case: Value = serde_json::from_str(&state.scenario.manifest_json).unwrap();
        case["assets"].as_array_mut().unwrap().push(json!({
            "id": "private-image", "mime": "image/png", "path": "assets/private-image.png",
            "alt": "Частная улика",
        }));
        let guest_card = case["play_cards"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|card| card["id"] == guest_hand[0])
            .unwrap();
        guest_card["blocks"].as_array_mut().unwrap().push(json!({
            "type": "image", "asset_id": "private-image", "caption": "Приложение",
        }));
        state.scenario.manifest_json = case.to_string();
        let host_view = project_game(&state, &host, &[]).unwrap();
        let guest_view = project_game(&state, &guest, &[]).unwrap();
        assert_eq!(
            array(&guest_view["private"]["hand"]).len(),
            guest_hand.len()
        );
        assert_eq!(guest_view["private"]["assets"][0]["id"], "private-image");
        assert!(
            array(&host_view["private"]["assets"])
                .iter()
                .all(|a| a["id"] != "private-image")
        );
        assert!(
            array(&guest_view["assets"])
                .iter()
                .all(|a| a["id"] != "private-image")
        );
        for hidden in [
            "questions",
            "solution",
            "answer_key",
            "deck",
            "discarded",
            "hands",
        ] {
            assert!(host_view.get(hidden).is_none());
        }
        assert!(guest_view["private"]["hand"][0].get("role").is_none());
        assert!(
            guest_view["private"]["hand"][0]
                .get("logic_notes")
                .is_none()
        );
        assert_eq!(
            project_game(&state, "outsider", &[]),
            Err(SnapshotError::NotAMember)
        );
    }

    #[test]
    fn review_key_is_host_private_until_public_results() {
        use ResolutionCommand::*;
        let mut state = saved_game();
        let host = state.host_id.clone();
        let guest = state
            .players
            .iter()
            .find(|p| p.id != host)
            .unwrap()
            .id
            .clone();
        let case = verified_manifest(&state).unwrap();
        state.discarded.append(&mut state.deck);
        for hand in &mut state.hands {
            state.discarded.append(&mut hand.card_ids);
        }
        state.phase = SavedPhase::Discussion;
        state.active_player_id = None;
        state = apply_resolution(state, &guest, ProposeFinish).unwrap();
        state = apply_resolution(state, &host, ConfirmFinish).unwrap();
        for question in array(&case["questions"]) {
            state = apply_resolution(
                state,
                &guest,
                SelectAnswer {
                    question_id: string(&question["id"]),
                    option_id: string(&question["options"][0]["id"]),
                },
            )
            .unwrap();
        }
        let view = project_game(&state, &host, &[]).unwrap();
        assert!(view["questions"][0].get("explanation").is_none());
        assert!(view["private"].get("answer_key").is_none());

        state = apply_resolution(state, &host, SubmitAnswers).unwrap();
        let host_view = project_game(&state, &host, &[]).unwrap();
        let guest_view = project_game(&state, &guest, &[]).unwrap();
        assert!(host_view.get("answer_key").is_none());
        assert!(host_view["private"]["answer_key"][0]["correct_option_id"].is_string());
        assert!(guest_view["private"].get("reviewed_answers").is_none());
        assert!(guest_view["private"].get("answer_key").is_none());
        assert!(guest_view.get("solution").is_none());

        for question in array(&case["questions"]) {
            state = apply_resolution(
                state,
                &host,
                ReviewAnswer {
                    question_id: string(&question["id"]),
                    correct: false,
                },
            )
            .unwrap();
        }
        let view = project_game(&state, &guest, &[]).unwrap();
        assert_eq!(view["phase"], "RESULTS");
        assert!(view["solution"].is_object());
        assert!(view["answer_key"][0]["correct_option_id"].is_string());
        assert!(view["cards"][1]["role"].is_string());
        assert_eq!(view["answers"][0]["reviewed_correct"], false);
        assert_eq!(view["result"]["score"], 0);
    }

    #[test]
    fn board_exposes_legacy_shapes_only_and_ignores_unpublished_transforms() {
        let state = saved_game();
        let card = &state.published[0];
        let board = [
            BoardRow {
                id: format!("card:{}", card.card_id),
                kind: "card_position".into(),
                version: 7,
                payload: json!({"x": 8, "y": -9.5, "rotation": 15, "secret": true}),
            },
            BoardRow {
                id: "card:unpublished".into(),
                kind: "card_position".into(),
                version: 1,
                payload: json!({"x": 1, "y": 2, "rotation": 0}),
            },
            BoardRow {
                id: "stroke-a".into(),
                kind: "stroke".into(),
                version: 2,
                payload: json!({"points": [{"x": 1, "y": 2, "hidden": true}], "internal": true}),
            },
        ];
        let view = project_game(&state, &state.host_id, &board).unwrap();
        assert_eq!(view["published"][0]["position"], json!({"x": 8, "y": -9.5}));
        assert_eq!(
            view["board"]["objects"],
            json!([
                {"id": board[0].id, "kind": "card_position", "version": 7,
                 "payload": {"card_id": card.card_id, "x": 8, "y": -9.5, "rotation": 15}},
                {"id": "stroke-a", "kind": "stroke", "version": 2,
                 "payload": {"points": [{"x":1, "y":2}]}},
            ])
        );
    }
}
