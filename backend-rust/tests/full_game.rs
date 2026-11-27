use detective_server::{
    game_resolution::{ResolutionCommand, apply_resolution},
    game_save::{SavedPhase, SavedPlayer, encode_save, restore_game},
    game_start::{create_game, start_game},
    game_turn::{PlayCard, PlayMode, begin_play, play_card},
};
use serde_json::Value;

#[test]
fn two_players_complete_a_game_with_the_original_scenario() {
    let manifest: Value =
        serde_json::from_str(include_str!("../../docs/examples/demo-case.json")).unwrap();
    let players = ["host", "guest"]
        .into_iter()
        .map(|id| SavedPlayer {
            id: id.into(),
            nickname: id.into(),
        })
        .collect();
    let lobby = create_game("game".into(), &manifest, players, "host".into()).unwrap();
    let intro = start_game(lobby, "host").unwrap();
    let recovered = restore_game(&encode_save(&intro).unwrap()).unwrap();
    let mut game = begin_play(recovered, "host").unwrap();
    while let Some(player) = game.active_player_id.clone() {
        let card = game
            .hands
            .iter()
            .find(|hand| hand.player_id == player)
            .unwrap()
            .card_ids[0]
            .clone();
        game = play_card(
            game,
            &player,
            PlayCard {
                card_id: &card,
                mode: PlayMode::Discard,
                position: None,
                confirmed: true,
            },
        )
        .unwrap();
    }
    assert!(matches!(game.phase, SavedPhase::Discussion));
    assert_eq!(
        game.discarded.len(),
        manifest["play_cards"].as_array().unwrap().len()
    );
    game = apply_resolution(game, "guest", ResolutionCommand::ProposeFinish).unwrap();
    game = apply_resolution(game, "host", ResolutionCommand::ConfirmFinish).unwrap();
    let questions = manifest["questions"].as_array().unwrap();
    for question in questions {
        game = apply_resolution(
            game,
            "guest",
            ResolutionCommand::SelectAnswer {
                question_id: question["id"].as_str().unwrap(),
                option_id: question["options"][0]["id"].as_str().unwrap(),
            },
        )
        .unwrap();
    }
    game = apply_resolution(game, "host", ResolutionCommand::SubmitAnswers).unwrap();
    for question in questions {
        game = apply_resolution(
            game,
            "host",
            ResolutionCommand::ReviewAnswer {
                question_id: question["id"].as_str().unwrap(),
                correct: true,
            },
        )
        .unwrap();
    }
    assert!(matches!(game.phase, SavedPhase::Results));
    let game = apply_resolution(game, "host", ResolutionCommand::FinishGame).unwrap();
    assert!(matches!(game.phase, SavedPhase::Finished));
    assert_eq!(game.result.unwrap().score, 2 * questions.len() as i64);
}
