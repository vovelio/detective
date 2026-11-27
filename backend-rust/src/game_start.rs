//! Pure construction and initial deal for an existing v1 room.
use rand::{Rng, rngs::OsRng, seq::SliceRandom};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    game_invariants::{InvariantError, validate_invariants},
    game_save::{
        SavedGame, SavedHand, SavedPhase, SavedPlayer, SavedPosition, SavedPublishedCard,
        SavedScenario,
    },
    scenario_manifest::validate_manifest,
};

#[derive(Deserialize)]
struct CaseCards {
    start_card: CardId,
    play_cards: Vec<CardId>,
}

#[derive(Deserialize)]
struct CardId {
    id: String,
}

pub fn create_game(
    game_id: String,
    manifest: &Value,
    players: Vec<SavedPlayer>,
    host_id: String,
) -> Result<SavedGame, InvariantError> {
    validate_manifest(manifest).map_err(|_| InvariantError("INVALID_CASE"))?;
    let manifest_json = manifest.to_string();
    let cards = case_cards(&manifest_json)?;
    let hands = players
        .iter()
        .map(|player| SavedHand {
            player_id: player.id.clone(),
            card_ids: Vec::new(),
        })
        .collect();
    let state = SavedGame {
        game_id,
        scenario: SavedScenario { manifest_json },
        players,
        host_id,
        phase: SavedPhase::Lobby,
        revision: 0,
        hands,
        deck: cards.play_cards.into_iter().map(|card| card.id).collect(),
        published: Vec::new(),
        discarded: Vec::new(),
        turn_order: Vec::new(),
        active_player_id: None,
        finish_proposed_by: None,
        answers: Vec::new(),
        result: None,
    };
    validate_invariants(&state)?;
    Ok(state)
}

pub fn start_game(state: SavedGame, actor_id: &str) -> Result<SavedGame, InvariantError> {
    start_with_rng(state, actor_id, &mut OsRng)
}

fn start_with_rng<R: Rng + ?Sized>(
    mut state: SavedGame,
    actor_id: &str,
    rng: &mut R,
) -> Result<SavedGame, InvariantError> {
    validate_invariants(&state)?;
    if !state.players.iter().any(|player| player.id == actor_id) {
        return Err(InvariantError("NOT_A_MEMBER"));
    }
    if !matches!(state.phase, SavedPhase::Lobby) {
        return Err(InvariantError("WRONG_PHASE"));
    }
    if state.host_id != actor_id {
        return Err(InvariantError("HOST_ONLY"));
    }
    let cards = case_cards(&state.scenario.manifest_json)?;
    let mut order: Vec<_> = (0..state.players.len()).collect();
    state.deck.shuffle(rng);
    order.shuffle(rng);
    let count = if order.len() == 2 { 3 } else { 2 };
    let deal_len = order.len() * count;
    if state.deck.len() < deal_len {
        return Err(InvariantError("INVALID_CASE"));
    }
    for (recipient, card) in order.iter().cycle().zip(state.deck.drain(..deal_len)) {
        state.hands[*recipient].card_ids.push(card);
    }
    state.turn_order = order
        .into_iter()
        .map(|index| state.players[index].id.clone())
        .collect();
    state.published = vec![SavedPublishedCard {
        card_id: cards.start_card.id,
        position: SavedPosition {
            x: 0.into(),
            y: 0.into(),
        },
    }];
    state.phase = SavedPhase::Intro;
    state.revision = state
        .revision
        .checked_add(1)
        .ok_or(InvariantError("INVALID_STATE"))?;
    validate_invariants(&state)?;
    Ok(state)
}

fn case_cards(manifest_json: &str) -> Result<CaseCards, InvariantError> {
    serde_json::from_str(manifest_json).map_err(|_| InvariantError("INVALID_CASE"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{SeedableRng, rngs::StdRng};

    fn lobby(player_count: usize) -> SavedGame {
        let manifest =
            serde_json::from_str(include_str!("../../docs/examples/demo-case.json")).unwrap();
        let players = (0..player_count)
            .map(|index| SavedPlayer {
                id: format!("p{index}"),
                nickname: format!("Player {index}"),
            })
            .collect();
        create_game("game".into(), &manifest, players, "p0".into()).unwrap()
    }

    #[test]
    fn deals_the_specified_number_of_cards_and_keeps_all_zones_valid() {
        for (player_count, hand_size) in [(2, 3), (3, 2), (8, 2)] {
            let state = lobby(player_count);
            let before = state.deck.len();
            let started = start_with_rng(state, "p0", &mut StdRng::seed_from_u64(7)).unwrap();
            assert!(matches!(started.phase, SavedPhase::Intro));
            assert_eq!(started.revision, 1);
            assert!(started.active_player_id.is_none());
            assert_eq!(started.deck.len(), before - player_count * hand_size);
            assert_eq!(started.published.len(), 1);
            assert!(
                started
                    .hands
                    .iter()
                    .all(|hand| hand.card_ids.len() == hand_size)
            );
            assert!(validate_invariants(&started).is_ok());
        }
    }

    #[test]
    fn requires_a_member_who_hosts_the_room_and_can_only_start_once() {
        assert!(matches!(
            start_game(lobby(2), "unknown"),
            Err(InvariantError("NOT_A_MEMBER"))
        ));
        assert!(matches!(
            start_game(lobby(2), "p1"),
            Err(InvariantError("HOST_ONLY"))
        ));
        let started = start_game(lobby(2), "p0").unwrap();
        assert!(matches!(
            start_game(started, "p0"),
            Err(InvariantError("WRONG_PHASE"))
        ));
    }
}
