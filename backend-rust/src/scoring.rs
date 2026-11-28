//! Results follow the host's manual review. Only scoring inputs are decoded.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::Number;

use crate::game_save::{SavedGame, SavedResult};

#[derive(Debug, thiserror::Error)]
pub enum ScoringError {
    #[error("INVALID_SAVED_STATE")]
    InvalidSavedState,
    #[error("REVIEW_INCOMPLETE")]
    ReviewIncomplete,
}

#[derive(Deserialize)]
struct ScoringManifest {
    questions: Vec<Question>,
    play_cards: Vec<Card>,
    scoring: ScoringRules,
}

#[derive(Deserialize)]
struct Question {
    id: String,
}

#[derive(Deserialize)]
struct Card {
    id: String,
    role: Role,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    Essential,
    Supporting,
    RedHerring,
}

#[derive(Deserialize)]
struct ScoringRules {
    points_per_correct: Number,
    penalty_per_irrelevant_revealed: Number,
    minimum_discards: Number,
    penalty_per_missing_discard: Number,
}

const POINTS_PER_CORRECT: i64 = 2;
const PENALTY_PER_IRRELEVANT_REVEALED: i64 = 1;
const MINIMUM_DISCARDS: i64 = 6;
const PENALTY_PER_MISSING_DISCARD: i64 = 3;

fn decode_manifest(json: &str) -> Result<ScoringManifest, ScoringError> {
    let manifest: ScoringManifest =
        serde_json::from_str(json).map_err(|_| ScoringError::InvalidSavedState)?;
    let rules = &manifest.scoring;
    // JSON Schema const considers 2 and 2.0 equal, but rejects a boolean.
    let constants = [
        (&rules.points_per_correct, POINTS_PER_CORRECT),
        (
            &rules.penalty_per_irrelevant_revealed,
            PENALTY_PER_IRRELEVANT_REVEALED,
        ),
        (&rules.minimum_discards, MINIMUM_DISCARDS),
        (
            &rules.penalty_per_missing_discard,
            PENALTY_PER_MISSING_DISCARD,
        ),
    ];
    if constants
        .into_iter()
        .any(|(actual, expected)| actual.as_f64() != Some(expected as f64))
    {
        return Err(ScoringError::InvalidSavedState);
    }
    let mut question_ids = HashSet::new();
    let mut card_ids = HashSet::new();
    if manifest
        .questions
        .iter()
        .any(|question| question.id.is_empty() || !question_ids.insert(&question.id))
        || manifest
            .play_cards
            .iter()
            .any(|card| card.id.is_empty() || !card_ids.insert(&card.id))
    {
        return Err(ScoringError::InvalidSavedState);
    }
    Ok(manifest)
}

/// Calculate a reviewed result. The game engine enforces the phase and state invariants.
pub fn calculate_result(state: &SavedGame) -> Result<SavedResult, ScoringError> {
    let manifest = decode_manifest(&state.scenario.manifest_json)?;
    if state.answers.len() != manifest.questions.len()
        || state
            .answers
            .iter()
            .any(|answer| answer.reviewed_correct.is_none())
    {
        return Err(ScoringError::ReviewIncomplete);
    }

    let red_herrings: HashSet<_> = manifest
        .play_cards
        .iter()
        .filter(|card| matches!(card.role, Role::RedHerring))
        .map(|card| card.id.as_str())
        .collect();
    let irrelevant_revealed = state
        .published
        .iter()
        .filter(|card| red_herrings.contains(card.card_id.as_str()))
        .count() as i64;
    let correct_answers = state
        .answers
        .iter()
        .filter(|answer| answer.reviewed_correct == Some(true))
        .count() as i64;
    let discarded = state.discarded.len() as i64;
    let missing_discards = (MINIMUM_DISCARDS - discarded).max(0);
    let answer_points = correct_answers * POINTS_PER_CORRECT;
    let irrelevant_penalty = irrelevant_revealed * PENALTY_PER_IRRELEVANT_REVEALED;
    let missing_discard_penalty = missing_discards * PENALTY_PER_MISSING_DISCARD;

    Ok(SavedResult {
        correct_answers,
        irrelevant_revealed,
        discarded,
        missing_discards,
        answer_points,
        irrelevant_penalty,
        missing_discard_penalty,
        score: answer_points - irrelevant_penalty - missing_discard_penalty,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json, to_value};

    use super::*;
    use crate::game_save::{SavedAnswer, SavedPosition, SavedPublishedCard, decode_save};

    fn test_game() -> SavedGame {
        let fixture: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/rust_parity_v1.json")).unwrap();
        decode_save(&fixture["game"]["envelope"].to_string()).unwrap()
    }

    fn review_game(state: &mut SavedGame, correct: bool, published: usize, discarded: usize) {
        let manifest = decode_manifest(&state.scenario.manifest_json).unwrap();
        state.answers = manifest
            .questions
            .into_iter()
            .map(|question| SavedAnswer {
                question_id: question.id,
                option_id: "a".into(),
                reviewed_correct: Some(correct),
            })
            .collect();
        state.discarded = manifest
            .play_cards
            .iter()
            .filter(|card| !matches!(card.role, Role::RedHerring))
            .take(discarded)
            .map(|card| card.id.clone())
            .collect();
        // Keep the start card already on the board. Only play-card roles are scored.
        state.published.extend(
            manifest
                .play_cards
                .into_iter()
                .filter(|card| matches!(card.role, Role::RedHerring))
                .take(published)
                .map(|card| SavedPublishedCard {
                    card_id: card.id,
                    position: SavedPosition {
                        x: 0.into(),
                        y: 0.into(),
                    },
                }),
        );
    }

    #[test]
    fn acceptance_example_follows_manual_review() {
        let mut state = test_game();
        review_game(&mut state, true, 2, 5);
        let result = calculate_result(&state).unwrap();
        assert_eq!(
            to_value(result).unwrap(),
            json!({
                "correct_answers": 4, "irrelevant_revealed": 2, "discarded": 5,
                "missing_discards": 1, "answer_points": 8, "irrelevant_penalty": 2,
                "missing_discard_penalty": 3, "score": 3
            })
        );
    }

    #[test]
    fn negative_scores_and_discard_threshold_are_preserved() {
        let mut state = test_game();
        review_game(&mut state, false, 6, 0);
        assert_eq!(calculate_result(&state).unwrap().score, -24);

        let mut state = test_game();
        review_game(&mut state, true, 0, 7);
        assert_eq!(calculate_result(&state).unwrap().missing_discards, 0);
        assert_eq!(calculate_result(&state).unwrap().score, 8);
    }

    #[test]
    fn missing_reviews_and_invalid_manifest_return_stable_errors() {
        let mut state = test_game();
        assert!(matches!(
            calculate_result(&state),
            Err(ScoringError::ReviewIncomplete)
        ));
        review_game(&mut state, true, 2, 5);
        state.answers[0].reviewed_correct = None;
        assert!(matches!(
            calculate_result(&state),
            Err(ScoringError::ReviewIncomplete)
        ));
        let mut manifest: Value = serde_json::from_str(&state.scenario.manifest_json).unwrap();
        manifest["scoring"]["minimum_discards"] = json!("private invalid value");
        state.scenario.manifest_json = manifest.to_string();
        let error = calculate_result(&state).err().unwrap();
        assert_eq!(error.to_string(), "INVALID_SAVED_STATE");
    }
}
