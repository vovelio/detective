//! Server-only Python v1 save format. Domain invariants belong to the game engine.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Number;

const VERSION: i64 = 1;

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("INVALID_SAVED_STATE")]
    InvalidSavedState,
    #[error("UNSUPPORTED_STATE_VERSION")]
    UnsupportedStateVersion,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    state_version: i64,
    state: SavedGame,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedGame {
    pub game_id: String,
    pub scenario: SavedScenario,
    pub players: Vec<SavedPlayer>,
    pub host_id: String,
    pub phase: SavedPhase,
    pub revision: i64,
    pub hands: Vec<SavedHand>,
    pub deck: Vec<String>,
    pub published: Vec<SavedPublishedCard>,
    pub discarded: Vec<String>,
    pub turn_order: Vec<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub active_player_id: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub finish_proposed_by: Option<String>,
    pub answers: Vec<SavedAnswer>,
    #[serde(deserialize_with = "required_nullable")]
    pub result: Option<SavedResult>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedScenario {
    pub manifest_json: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedPlayer {
    pub id: String,
    pub nickname: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SavedPhase {
    Lobby,
    Intro,
    Playing,
    Discussion,
    Answering,
    Review,
    Results,
    Finished,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedHand {
    pub player_id: String,
    pub card_ids: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedPublishedCard {
    pub card_id: String,
    pub position: SavedPosition,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedPosition {
    pub x: Number,
    pub y: Number,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedAnswer {
    pub question_id: String,
    pub option_id: String,
    #[serde(deserialize_with = "required_nullable")]
    pub reviewed_correct: Option<bool>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedResult {
    pub correct_answers: i64,
    pub irrelevant_revealed: i64,
    pub discarded: i64,
    pub missing_discards: i64,
    pub answer_points: i64,
    pub irrelevant_penalty: i64,
    pub missing_discard_penalty: i64,
    pub score: i64,
}

fn required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

pub fn decode_save(json: &str) -> Result<SavedGame, SaveError> {
    let envelope: Envelope =
        serde_json::from_str(json).map_err(|_| SaveError::InvalidSavedState)?;
    if envelope.state_version != VERSION {
        return Err(SaveError::UnsupportedStateVersion);
    }
    Ok(envelope.state)
}

/// Read persisted state before a game operation. Check the private manifest
/// and domain invariants before callers can use the recovered state.
pub fn restore_game(json: &str) -> Result<SavedGame, SaveError> {
    let state = decode_save(json)?;
    let manifest = serde_json::from_str(&state.scenario.manifest_json)
        .map_err(|_| SaveError::InvalidSavedState)?;
    crate::scenario_manifest::validate_manifest(&manifest)
        .map_err(|_| SaveError::InvalidSavedState)?;
    crate::game_invariants::validate_invariants(&state)
        .map_err(|_| SaveError::InvalidSavedState)?;
    Ok(state)
}

pub fn encode_save(state: &SavedGame) -> Result<String, SaveError> {
    #[derive(Serialize)]
    struct EnvelopeRef<'a> {
        state_version: i64,
        state: &'a SavedGame,
    }

    serde_json::to_string(&EnvelopeRef {
        state_version: VERSION,
        state,
    })
    .map_err(|_| SaveError::InvalidSavedState)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn restores_only_valid_scenarios_and_card_zones() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/rust_parity_v1.json")).unwrap();
        let mut state = restore_game(&fixture["game"]["envelope"].to_string()).unwrap();
        state.scenario.manifest_json = "{}".into();
        assert!(matches!(
            restore_game(&encode_save(&state).unwrap()),
            Err(SaveError::InvalidSavedState)
        ));
        let mut state = restore_game(&fixture["game"]["envelope"].to_string()).unwrap();
        state.deck.clear();
        assert!(matches!(
            restore_game(&encode_save(&state).unwrap()),
            Err(SaveError::InvalidSavedState)
        ));
    }

    fn golden() -> Value {
        let fixture: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/rust_parity_v1.json")).unwrap();
        fixture["game"]["envelope"].clone()
    }

    #[test]
    fn round_trips_python_jsonb_without_reshuffling() {
        let golden = golden();
        let decoded = decode_save(&golden.to_string()).unwrap();
        let encoded: Value = serde_json::from_str(&encode_save(&decoded).unwrap()).unwrap();
        assert_eq!(encoded, golden);
    }

    #[test]
    fn rejects_missing_nullable_and_unknown_nested_fields() {
        let mut missing = golden();
        missing["state"].as_object_mut().unwrap().remove("result");
        assert!(matches!(
            decode_save(&missing.to_string()),
            Err(SaveError::InvalidSavedState)
        ));

        let mut unknown = golden();
        unknown["state"]["players"][0]["unexpected"] = json!(true);
        assert!(matches!(
            decode_save(&unknown.to_string()),
            Err(SaveError::InvalidSavedState)
        ));
    }

    #[test]
    fn validates_version_and_rejects_duplicate_keys() {
        let mut wrong_version = golden();
        wrong_version["state_version"] = json!(2);
        assert!(matches!(
            decode_save(&wrong_version.to_string()),
            Err(SaveError::UnsupportedStateVersion)
        ));
        wrong_version["state_version"] = json!(true);
        assert!(matches!(
            decode_save(&wrong_version.to_string()),
            Err(SaveError::InvalidSavedState)
        ));

        let duplicate = format!(r#"{{"state_version":1,{}"#, &golden().to_string()[1..]);
        assert!(matches!(
            decode_save(&duplicate),
            Err(SaveError::InvalidSavedState)
        ));
    }
}
