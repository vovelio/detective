//! Pure turn transitions. The caller owns authentication and persistence.

use crate::{
    game_invariants::{InvariantError, validate_invariants},
    game_save::{SavedGame, SavedPhase, SavedPosition, SavedPublishedCard},
};

#[derive(Clone, Copy)]
pub enum PlayMode {
    Reveal,
    Discard,
}

pub struct PlayCard<'a> {
    pub card_id: &'a str,
    pub mode: PlayMode,
    /// Required for reveal; discard has no position.
    pub position: Option<SavedPosition>,
    pub confirmed: bool,
}

fn active_member(state: &SavedGame, actor_id: &str) -> Result<(), InvariantError> {
    if state.players.iter().any(|player| player.id == actor_id) {
        Ok(())
    } else {
        Err(InvariantError("NOT_A_MEMBER"))
    }
}

fn commit(mut state: SavedGame) -> Result<SavedGame, InvariantError> {
    state.revision = state
        .revision
        .checked_add(1)
        .ok_or(InvariantError("INVALID_STATE"))?;
    validate_invariants(&state)?;
    Ok(state)
}

/// Start the first turn as the host. A successful transition increments the revision.
pub fn begin_play(mut state: SavedGame, actor_id: &str) -> Result<SavedGame, InvariantError> {
    validate_invariants(&state)?;
    active_member(&state, actor_id)?;
    if !matches!(state.phase, SavedPhase::Intro) {
        return Err(InvariantError("WRONG_PHASE"));
    }
    if actor_id != state.host_id {
        return Err(InvariantError("HOST_ONLY"));
    }
    state.phase = SavedPhase::Playing;
    state.active_player_id = Some(state.turn_order[0].clone());
    commit(state)
}

/// Play one card and draw at most one replacement. An accepted cancellation
/// returns the same state and revision, so the caller emits no change notification.
pub fn play_card(
    mut state: SavedGame,
    actor_id: &str,
    command: PlayCard<'_>,
) -> Result<SavedGame, InvariantError> {
    validate_invariants(&state)?;
    active_member(&state, actor_id)?;
    if !matches!(state.phase, SavedPhase::Playing) {
        return Err(InvariantError("WRONG_PHASE"));
    }
    if state.active_player_id.as_deref() != Some(actor_id) {
        return Err(InvariantError("NOT_YOUR_TURN"));
    }

    let hand = state
        .hands
        .iter_mut()
        .find(|hand| hand.player_id == actor_id)
        .ok_or(InvariantError("INVALID_HAND_OWNERS"))?;
    let card_index = hand
        .card_ids
        .iter()
        .position(|id| id == command.card_id)
        .ok_or(InvariantError("CARD_NOT_IN_HAND"))?;
    let position = match (command.mode, command.position) {
        (PlayMode::Reveal, Some(position))
            if [&position.x, &position.y]
                .into_iter()
                .all(|number| number.as_f64().is_some_and(f64::is_finite)) =>
        {
            Some(position)
        }
        (PlayMode::Discard, None) => None,
        _ => return Err(InvariantError("INVALID_POSITION")),
    };
    if !command.confirmed {
        return Ok(state);
    }

    let card_id = hand.card_ids.remove(card_index);
    if !state.deck.is_empty() {
        hand.card_ids.push(state.deck.remove(0));
    }
    if let Some(position) = position {
        state
            .published
            .push(SavedPublishedCard { card_id, position });
    } else {
        state.discarded.push(card_id);
    }

    let turn_index = state
        .turn_order
        .iter()
        .position(|id| id == actor_id)
        .ok_or(InvariantError("INVALID_TURN_ORDER"))?;
    let (previous, next) = state.turn_order.split_at(turn_index + 1);
    state.active_player_id = next
        .iter()
        .chain(previous)
        .find(|candidate| {
            state
                .hands
                .iter()
                .any(|hand| hand.player_id == **candidate && !hand.card_ids.is_empty())
        })
        .cloned();
    if state.active_player_id.is_none() {
        state.phase = SavedPhase::Discussion;
    }
    commit(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_save::{decode_save, encode_save};

    fn started_game() -> SavedGame {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/rust_parity_v1.json")).unwrap();
        decode_save(&fixture["game"]["envelope"].to_string()).unwrap()
    }

    fn playing_game() -> SavedGame {
        let intro = started_game();
        let host = intro.host_id.clone();
        begin_play(intro, &host).unwrap()
    }

    fn discard(card_id: &str) -> PlayCard<'_> {
        PlayCard {
            card_id,
            mode: PlayMode::Discard,
            position: None,
            confirmed: true,
        }
    }

    #[test]
    fn only_host_can_begin_play_and_first_turn_follows_the_saved_order() {
        let state = started_game();
        let other = state
            .players
            .iter()
            .find(|player| player.id != state.host_id)
            .unwrap()
            .id
            .clone();
        assert_eq!(
            begin_play(state, &other).err(),
            Some(InvariantError("HOST_ONLY"))
        );
        assert_eq!(
            begin_play(started_game(), "outside").err(),
            Some(InvariantError("NOT_A_MEMBER"))
        );
        let state = playing_game();
        assert!(matches!(state.phase, SavedPhase::Playing));
        assert_eq!(state.active_player_id.as_ref(), state.turn_order.first());
        assert_eq!(state.revision, started_game().revision + 1);
        let host = state.host_id.clone();
        assert_eq!(
            begin_play(state, &host).err(),
            Some(InvariantError("WRONG_PHASE"))
        );
    }

    #[test]
    fn rejects_out_of_turn_card_and_invalid_position_and_keeps_cancel_unchanged() {
        let state = playing_game();
        let other = state.turn_order[1].clone();
        assert_eq!(
            play_card(state, &other, discard("unknown")).err(),
            Some(InvariantError("NOT_YOUR_TURN"))
        );
        let state = playing_game();
        let actor = state.turn_order[0].clone();
        assert_eq!(
            play_card(state, &actor, discard("unknown")).err(),
            Some(InvariantError("CARD_NOT_IN_HAND"))
        );

        let state = playing_game();
        let card = state
            .hands
            .iter()
            .find(|hand| hand.player_id == actor)
            .unwrap()
            .card_ids[0]
            .clone();
        let invalid = PlayCard {
            mode: PlayMode::Reveal,
            confirmed: false,
            ..discard(&card)
        };
        assert_eq!(
            play_card(state, &actor, invalid).err(),
            Some(InvariantError("INVALID_POSITION"))
        );

        let state = playing_game();
        let before = encode_save(&state).unwrap();
        let cancel = PlayCard {
            confirmed: false,
            ..discard(&card)
        };
        let after = play_card(state, &actor, cancel).unwrap();
        assert_eq!(encode_save(&after).unwrap(), before);
    }

    #[test]
    fn reveal_moves_one_card_draws_one_and_passes_the_turn() {
        let state = playing_game();
        let first = state.turn_order[0].clone();
        let next = state.turn_order[1].clone();
        let hand = state
            .hands
            .iter()
            .find(|hand| hand.player_id == first)
            .unwrap();
        let mut expected_hand = hand.card_ids.clone();
        let card = expected_hand.remove(0);
        expected_hand.push(state.deck[0].clone());
        let remaining_deck = state.deck[1..].to_owned();
        let revision = state.revision;
        let state = play_card(
            state,
            &first,
            PlayCard {
                card_id: &card,
                mode: PlayMode::Reveal,
                position: Some(SavedPosition {
                    x: (-3).into(),
                    y: 6.into(),
                }),
                confirmed: true,
            },
        )
        .unwrap();
        let hand = state
            .hands
            .iter()
            .find(|hand| hand.player_id == first)
            .unwrap();
        let published = state.published.last().unwrap();
        assert_eq!(published.card_id, card);
        assert_eq!(published.position.x.as_i64(), Some(-3));
        assert_eq!(published.position.y.as_i64(), Some(6));
        assert_eq!(hand.card_ids, expected_hand);
        assert_eq!(state.deck, remaining_deck);
        assert!(state.discarded.is_empty());
        assert_eq!(state.active_player_id.as_deref(), Some(next.as_str()));
        assert_eq!(state.revision, revision + 1);
    }

    #[test]
    fn skips_an_empty_hand_and_moves_the_last_card_to_discussion() {
        let mut state = playing_game();
        let active = state.turn_order[0].clone();
        state.discarded.append(&mut state.deck);
        let mut active_cards = None;
        for hand in &mut state.hands {
            if hand.player_id == active {
                state.discarded.extend(hand.card_ids.split_off(2));
                active_cards = Some(hand.card_ids.clone());
            } else {
                state.discarded.append(&mut hand.card_ids);
            }
        }
        let cards = active_cards.unwrap();
        let state = play_card(state, &active, discard(&cards[0])).unwrap();
        assert_eq!(state.active_player_id.as_deref(), Some(active.as_str()));
        assert!(matches!(state.phase, SavedPhase::Playing));
        let state = play_card(state, &active, discard(&cards[1])).unwrap();
        assert!(matches!(state.phase, SavedPhase::Discussion));
        assert_eq!(state.active_player_id, None);
        assert_eq!(
            &state.discarded[state.discarded.len() - 2..],
            cards.as_slice()
        );
    }
}
