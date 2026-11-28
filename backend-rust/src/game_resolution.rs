//! Pure transitions for team answers, manual review, and finishing the game.

use serde::Deserialize;

use crate::{
    game_invariants::{InvariantError, validate_invariants},
    game_save::{SavedAnswer, SavedGame, SavedPhase},
    scoring::{ScoringError, calculate_result},
};

#[derive(Clone, Copy)]
pub enum ResolutionCommand<'a> {
    ProposeFinish,
    ConfirmFinish,
    SelectAnswer {
        question_id: &'a str,
        option_id: &'a str,
    },
    SubmitAnswers,
    ReviewAnswer {
        question_id: &'a str,
        correct: bool,
    },
    FinishGame,
}

#[derive(Deserialize)]
struct Questionnaire {
    questions: Vec<Question>,
}

#[derive(Deserialize)]
struct Question {
    id: String,
    options: Vec<OptionId>,
}

#[derive(Deserialize)]
struct OptionId {
    id: String,
}

fn questions(state: &SavedGame) -> Result<Vec<Question>, InvariantError> {
    serde_json::from_str::<Questionnaire>(&state.scenario.manifest_json)
        .map(|manifest| manifest.questions)
        .map_err(|_| InvariantError("INVALID_SAVED_STATE"))
}

/// The actor is the member ID resolved by the service, independent of the payload.
/// A successful call advances the revision once. The service publishes only after commit.
pub fn apply_resolution(
    mut state: SavedGame,
    actor_id: &str,
    command: ResolutionCommand<'_>,
) -> Result<SavedGame, InvariantError> {
    use ResolutionCommand::*;
    use SavedPhase::*;

    validate_invariants(&state)?;
    if !state.players.iter().any(|player| player.id == actor_id) {
        return Err(InvariantError("NOT_A_MEMBER"));
    }
    let (required_phase, host_only) = match command {
        ProposeFinish => (Discussion, false),
        ConfirmFinish => (Discussion, true),
        SelectAnswer { .. } => (Answering, false),
        SubmitAnswers => (Answering, true),
        ReviewAnswer { .. } => (Review, true),
        FinishGame => (Results, true),
    };
    if std::mem::discriminant(&state.phase) != std::mem::discriminant(&required_phase) {
        return Err(InvariantError("WRONG_PHASE"));
    }
    if host_only && state.host_id != actor_id {
        return Err(InvariantError("HOST_ONLY"));
    }

    match command {
        ProposeFinish => {
            if state.finish_proposed_by.is_some() {
                return Err(InvariantError("ALREADY_PROPOSED"));
            }
            state.finish_proposed_by = Some(actor_id.to_owned());
        }
        ConfirmFinish => {
            if state.finish_proposed_by.is_none() {
                return Err(InvariantError("NO_PROPOSAL"));
            }
            state.phase = Answering;
        }
        SelectAnswer {
            question_id,
            option_id,
        } => {
            let question = questions(&state)?
                .into_iter()
                .rev()
                .find(|question| question.id == question_id)
                .ok_or(InvariantError("UNKNOWN_QUESTION"))?;
            if !question.options.iter().any(|option| option.id == option_id) {
                return Err(InvariantError("UNKNOWN_OPTION"));
            }
            state
                .answers
                .retain(|answer| answer.question_id != question_id);
            state.answers.push(SavedAnswer {
                question_id: question_id.to_owned(),
                option_id: option_id.to_owned(),
                reviewed_correct: None,
            });
        }
        SubmitAnswers => {
            if state.answers.len() != questions(&state)?.len() {
                return Err(InvariantError("ANSWERS_INCOMPLETE"));
            }
            state.phase = Review;
        }
        ReviewAnswer {
            question_id,
            correct,
        } => {
            let answer = state
                .answers
                .iter_mut()
                .find(|answer| answer.question_id == question_id)
                .ok_or(InvariantError("UNKNOWN_QUESTION"))?;
            answer.reviewed_correct = Some(correct);
            if state
                .answers
                .iter()
                .all(|answer| answer.reviewed_correct.is_some())
            {
                state.phase = Results;
                state.result = Some(calculate_result(&state).map_err(|error| match error {
                    ScoringError::InvalidSavedState => InvariantError("INVALID_SAVED_STATE"),
                    ScoringError::ReviewIncomplete => InvariantError("REVIEW_INCOMPLETE"),
                })?);
            }
        }
        FinishGame => state.phase = Finished,
    };

    state.revision = state
        .revision
        .checked_add(1)
        .ok_or(InvariantError("INVALID_STATE"))?;
    validate_invariants(&state)?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_save::decode_save;

    fn discussion() -> SavedGame {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/rust_parity_v1.json")).unwrap();
        let mut state = decode_save(&fixture["game"]["envelope"].to_string()).unwrap();
        state.discarded.append(&mut state.deck);
        for hand in &mut state.hands {
            state.discarded.append(&mut hand.card_ids);
        }
        state.phase = SavedPhase::Discussion;
        state.active_player_id = None;
        state
    }

    fn advance(state: SavedGame, actor: &str, command: ResolutionCommand<'_>) -> SavedGame {
        let old_revision = state.revision;
        let next = apply_resolution(state, actor, command).unwrap();
        assert_eq!(next.revision, old_revision + 1);
        next
    }

    #[test]
    fn team_answers_are_replaceable_until_manual_review() {
        use ResolutionCommand::*;

        let mut state = discussion();
        let host = state.host_id.clone();
        let guest = state
            .players
            .iter()
            .find(|p| p.id != host)
            .unwrap()
            .id
            .clone();
        let questions = questions(&state).unwrap();
        state = advance(state, &guest, ProposeFinish);
        assert_eq!(state.finish_proposed_by.as_deref(), Some(guest.as_str()));
        state = advance(state, &host, ConfirmFinish);
        for question in &questions {
            state = advance(
                state,
                &guest,
                SelectAnswer {
                    question_id: &question.id,
                    option_id: &question.options[0].id,
                },
            );
        }
        let first = &questions[0];
        state = advance(
            state,
            &host,
            SelectAnswer {
                question_id: &first.id,
                option_id: &first.options[1].id,
            },
        );
        let last = state.answers.last().unwrap();
        assert_eq!(last.question_id, first.id);
        assert_eq!(last.option_id, first.options[1].id);

        state = advance(state, &host, SubmitAnswers);
        assert!(matches!(state.phase, SavedPhase::Review));
        state = advance(
            state,
            &host,
            ReviewAnswer {
                question_id: &first.id,
                correct: false,
            },
        );
        assert!(state.result.is_none());
        state = advance(
            state,
            &host,
            ReviewAnswer {
                question_id: &first.id,
                correct: true,
            },
        );
        for question in &questions[1..] {
            state = advance(
                state,
                &host,
                ReviewAnswer {
                    question_id: &question.id,
                    correct: true,
                },
            );
        }
        assert!(matches!(state.phase, SavedPhase::Results));
        let result = state.result.as_ref().unwrap();
        assert_eq!(result.correct_answers, questions.len() as i64);
        assert_eq!(result.score, 2 * questions.len() as i64);
        state = advance(state, &host, FinishGame);
        assert!(matches!(state.phase, SavedPhase::Finished));
        assert_eq!(
            apply_resolution(state, &host, FinishGame).err(),
            Some(InvariantError("WRONG_PHASE"))
        );
    }

    #[test]
    fn checks_membership_phase_and_host_before_action_specific_rules() {
        use ResolutionCommand::*;

        let state = discussion();
        let host = state.host_id.clone();
        let guest = state
            .players
            .iter()
            .find(|p| p.id != host)
            .unwrap()
            .id
            .clone();
        for (actor, command, error) in [
            ("outsider", ConfirmFinish, "NOT_A_MEMBER"),
            (&guest, SubmitAnswers, "WRONG_PHASE"),
            (&guest, ConfirmFinish, "HOST_ONLY"),
            (&host, ConfirmFinish, "NO_PROPOSAL"),
        ] {
            assert_eq!(
                apply_resolution(discussion(), actor, command).err(),
                Some(InvariantError(error))
            );
        }

        let proposed = advance(discussion(), &guest, ProposeFinish);
        assert_eq!(
            apply_resolution(proposed, &host, ProposeFinish).err(),
            Some(InvariantError("ALREADY_PROPOSED"))
        );
        for (actor, command, error) in [
            (&guest, SubmitAnswers, "HOST_ONLY"),
            (&host, SubmitAnswers, "ANSWERS_INCOMPLETE"),
            (
                &guest,
                SelectAnswer {
                    question_id: "missing",
                    option_id: "a",
                },
                "UNKNOWN_QUESTION",
            ),
            (
                &guest,
                SelectAnswer {
                    question_id: "q1",
                    option_id: "missing",
                },
                "UNKNOWN_OPTION",
            ),
        ] {
            let proposed = advance(discussion(), &guest, ProposeFinish);
            let answering = advance(proposed, &host, ConfirmFinish);
            assert_eq!(
                apply_resolution(answering, actor, command).err(),
                Some(InvariantError(error))
            );
        }
    }
}
