//! Server-authoritative invariants shared by construction, restore and transitions.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;

use crate::{
    game_save::{SavedGame, SavedPhase, SavedResult},
    scoring::{ScoringError, calculate_result},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvariantError(pub &'static str);

#[derive(Deserialize)]
struct Manifest {
    meta: PlayerRange,
    play_cards: Vec<Identifier>,
    start_card: Identifier,
    questions: Vec<Question>,
}

#[derive(Deserialize)]
struct PlayerRange {
    min_players: f64,
    max_players: f64,
}

#[derive(Deserialize)]
struct Identifier {
    id: String,
}

#[derive(Deserialize)]
struct Question {
    id: String,
    options: Vec<Identifier>,
}

fn require(condition: bool, code: &'static str) -> Result<(), InvariantError> {
    condition.then_some(()).ok_or(InvariantError(code))
}

fn card_counts<'a>(cards: impl Iterator<Item = &'a str>) -> HashMap<&'a str, usize> {
    let mut counts = HashMap::new();
    for card in cards {
        *counts.entry(card).or_insert(0) += 1;
    }
    counts
}

fn result_fields(result: &SavedResult) -> [i64; 8] {
    [
        result.correct_answers,
        result.irrelevant_revealed,
        result.discarded,
        result.missing_discards,
        result.answer_points,
        result.irrelevant_penalty,
        result.missing_discard_penalty,
        result.score,
    ]
}

/// Validate a typed game against the invariants in Python's game engine.
/// The scenario importer separately checks the full manifest and its assets.
pub fn validate_invariants(state: &SavedGame) -> Result<(), InvariantError> {
    use SavedPhase::*;

    let case: Manifest = serde_json::from_str(&state.scenario.manifest_json)
        .map_err(|_| InvariantError("INVALID_SAVED_STATE"))?;
    let ids: HashSet<_> = state
        .players
        .iter()
        .map(|player| player.id.as_str())
        .collect();
    let player_count = state.players.len();
    require(
        !state.game_id.is_empty() && state.revision >= 0,
        "INVALID_STATE",
    )?;
    require(
        (2..=8).contains(&player_count) && ids.len() == player_count && !ids.contains(""),
        "INVALID_PLAYERS",
    )?;
    let count = player_count as f64;
    require(
        case.meta.min_players <= count && count <= case.meta.max_players,
        "INVALID_PLAYER_COUNT",
    )?;
    require(ids.contains(state.host_id.as_str()), "INVALID_HOST")?;
    require(
        state
            .hands
            .iter()
            .map(|hand| &hand.player_id)
            .eq(state.players.iter().map(|player| &player.id)),
        "INVALID_HAND_OWNERS",
    )?;
    require(
        state
            .finish_proposed_by
            .as_deref()
            .is_none_or(|player| ids.contains(player)),
        "INVALID_PROPOSAL",
    )?;

    let mut expected = card_counts(case.play_cards.iter().map(|card| card.id.as_str()));
    let hands_empty = state.hands.iter().all(|hand| hand.card_ids.is_empty());
    if matches!(state.phase, Lobby) {
        require(
            state.turn_order.is_empty()
                && state.published.is_empty()
                && state.discarded.is_empty()
                && hands_empty,
            "INVALID_LOBBY",
        )?;
    } else {
        let start_id = case.start_card.id.as_str();
        *expected.entry(start_id).or_insert(0) += 1;
        require(
            state
                .published
                .iter()
                .filter(|card| card.card_id == start_id)
                .count()
                == 1,
            "INVALID_START_CARD",
        )?;
        require(
            state.turn_order.len() == player_count
                && state
                    .turn_order
                    .iter()
                    .map(String::as_str)
                    .collect::<HashSet<_>>()
                    == ids,
            "INVALID_TURN_ORDER",
        )?;
    }
    let actual = card_counts(
        state
            .deck
            .iter()
            .chain(&state.discarded)
            .chain(state.hands.iter().flat_map(|hand| &hand.card_ids))
            .chain(state.published.iter().map(|card| &card.card_id))
            .map(String::as_str),
    );
    require(actual == expected, "INVALID_CARD_ZONES")?;
    require(
        state.published.iter().all(|card| {
            [&card.position.x, &card.position.y]
                .into_iter()
                .all(|value| value.as_f64().is_some_and(f64::is_finite))
        }),
        "INVALID_POSITION",
    )?;

    if matches!(state.phase, Playing) {
        let player = state
            .active_player_id
            .as_deref()
            .filter(|id| ids.contains(id))
            .ok_or(InvariantError("INVALID_ACTIVE_PLAYER"))?;
        require(
            state
                .hands
                .iter()
                .any(|hand| hand.player_id == player && !hand.card_ids.is_empty()),
            "EMPTY_ACTIVE_HAND",
        )?;
    } else {
        require(state.active_player_id.is_none(), "INVALID_ACTIVE_PLAYER")?;
    }
    let answering = matches!(state.phase, Answering | Review | Results | Finished);
    if answering || matches!(state.phase, Discussion) {
        require(state.deck.is_empty() && hands_empty, "CARDS_REMAIN")?;
    }
    if matches!(state.phase, Intro) {
        let hand_size = if player_count == 2 { 3 } else { 2 };
        require(
            state
                .hands
                .iter()
                .all(|hand| hand.card_ids.len() == hand_size)
                && state.discarded.is_empty()
                && state.published.len() == 1,
            "INVALID_DEAL",
        )?;
    }

    let questions: HashMap<_, HashSet<_>> = case
        .questions
        .iter()
        .map(|question| {
            (
                question.id.as_str(),
                question
                    .options
                    .iter()
                    .map(|option| option.id.as_str())
                    .collect(),
            )
        })
        .collect();
    let answer_ids: HashSet<_> = state
        .answers
        .iter()
        .map(|answer| answer.question_id.as_str())
        .collect();
    require(answer_ids.len() == state.answers.len(), "DUPLICATE_ANSWER")?;
    require(
        state.answers.iter().all(|answer| {
            questions
                .get(answer.question_id.as_str())
                .is_some_and(|options| options.contains(answer.option_id.as_str()))
        }),
        "INVALID_ANSWER",
    )?;
    require(answering || state.answers.is_empty(), "EARLY_ANSWERS")?;
    if matches!(state.phase, Review | Results | Finished) {
        require(answer_ids.len() == questions.len(), "ANSWERS_INCOMPLETE")?;
    } else {
        require(
            state
                .answers
                .iter()
                .all(|answer| answer.reviewed_correct.is_none()),
            "EARLY_REVIEW",
        )?;
    }
    if matches!(state.phase, Results | Finished) {
        let computed = calculate_result(state).map_err(|error| match error {
            ScoringError::InvalidSavedState => InvariantError("INVALID_SAVED_STATE"),
            ScoringError::ReviewIncomplete => InvariantError("REVIEW_INCOMPLETE"),
        })?;
        require(
            state
                .result
                .as_ref()
                .is_some_and(|result| result_fields(result) == result_fields(&computed)),
            "INVALID_RESULT",
        )?;
    } else {
        require(state.result.is_none(), "EARLY_RESULT")?;
    }
    if matches!(state.phase, Review) {
        require(
            state
                .answers
                .iter()
                .any(|answer| answer.reviewed_correct.is_none()),
            "REVIEW_ALREADY_COMPLETE",
        )?;
    }
    if answering {
        require(state.finish_proposed_by.is_some(), "MISSING_PROPOSAL")?;
    } else if !matches!(state.phase, Discussion) {
        require(state.finish_proposed_by.is_none(), "EARLY_PROPOSAL")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_save::{SavedAnswer, decode_save};

    fn started_game() -> SavedGame {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/rust_parity_v1.json")).unwrap();
        decode_save(&fixture["game"]["envelope"].to_string()).unwrap()
    }

    #[test]
    fn accepts_python_save_and_checks_card_zones_and_turn_order() {
        let mut state = started_game();
        assert_eq!(validate_invariants(&state), Ok(()));
        let card = state.hands[0].card_ids[0].clone();
        state.deck.push(card);
        assert_eq!(
            validate_invariants(&state),
            Err(InvariantError("INVALID_CARD_ZONES"))
        );
        state.deck.pop();
        state.turn_order[0] = state.turn_order[1].clone();
        assert_eq!(
            validate_invariants(&state),
            Err(InvariantError("INVALID_TURN_ORDER"))
        );
    }

    #[test]
    fn checks_membership_and_hand_ownership_order() {
        let mut state = started_game();
        state.hands.swap(0, 1);
        assert_eq!(
            validate_invariants(&state),
            Err(InvariantError("INVALID_HAND_OWNERS"))
        );
        state.hands.swap(0, 1);
        state.active_player_id = Some("outside".into());
        assert_eq!(
            validate_invariants(&state),
            Err(InvariantError("INVALID_ACTIVE_PLAYER"))
        );
    }

    #[test]
    fn checks_answers_review_proposal_and_result() {
        let mut state = started_game();
        state.discarded.append(&mut state.deck);
        for hand in &mut state.hands {
            state.discarded.append(&mut hand.card_ids);
        }
        state.phase = SavedPhase::Answering;
        state.active_player_id = None;
        assert_eq!(
            validate_invariants(&state),
            Err(InvariantError("MISSING_PROPOSAL"))
        );
        state.finish_proposed_by = Some(state.host_id.clone());
        let case: Manifest = serde_json::from_str(&state.scenario.manifest_json).unwrap();
        state.answers = case
            .questions
            .iter()
            .map(|question| SavedAnswer {
                question_id: question.id.clone(),
                option_id: question.options[0].id.clone(),
                reviewed_correct: None,
            })
            .collect();
        assert_eq!(validate_invariants(&state), Ok(()));
        state.answers[0].option_id = "absent".into();
        assert_eq!(
            validate_invariants(&state),
            Err(InvariantError("INVALID_ANSWER"))
        );
        state.answers[0].option_id = case.questions[0].options[0].id.clone();
        state.answers[0].reviewed_correct = Some(true);
        assert_eq!(
            validate_invariants(&state),
            Err(InvariantError("EARLY_REVIEW"))
        );
        state.phase = SavedPhase::Review;
        assert_eq!(validate_invariants(&state), Ok(()));
        for answer in &mut state.answers {
            answer.reviewed_correct = Some(true);
        }
        assert_eq!(
            validate_invariants(&state),
            Err(InvariantError("REVIEW_ALREADY_COMPLETE"))
        );
        state.phase = SavedPhase::Results;
        assert_eq!(
            validate_invariants(&state),
            Err(InvariantError("INVALID_RESULT"))
        );
        state.result = Some(calculate_result(&state).unwrap());
        assert_eq!(validate_invariants(&state), Ok(()));
        state.result.as_mut().unwrap().score += 1;
        assert_eq!(
            validate_invariants(&state),
            Err(InvariantError("INVALID_RESULT"))
        );
    }
}
