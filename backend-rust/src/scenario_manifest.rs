//! Structural and mechanical checks for the server-only v1 scenario manifest.

use std::{collections::HashSet, sync::LazyLock};

use serde_json::Value;
use thiserror::Error;

const SCHEMA: &str = include_str!("../../docs/schema/detective-case.schema.json");
const MAX_ISSUES: usize = 64;

static SCHEMA_VALIDATOR: LazyLock<Option<jsonschema::Validator>> = LazyLock::new(|| {
    let mut schema: Value = serde_json::from_str(SCHEMA).ok()?;
    match_python_anchors(&mut schema);
    jsonschema::draft202012::options().build(&schema).ok()
});

fn match_python_anchors(schema: &mut Value) {
    match schema {
        Value::Object(fields) => {
            if let Some(Value::String(pattern)) = fields.get_mut("pattern")
                && matches!(
                    pattern.as_str(),
                    "^[a-z][a-z0-9-]*$"
                        | "^[a-e]$"
                        | "^assets/[A-Za-z0-9_-]+[.](png|jpg|jpeg|webp)$"
                )
            {
                // Python jsonschema uses re.search: $ also matches immediately
                // before a single terminal LF. Preserve accepted stored values
                // and leave the original strings and schema length checks intact.
                pattern.insert_str(pattern.len() - 1, r"\n?");
            }
            for field in fields.values_mut() {
                match_python_anchors(field);
            }
        }
        Value::Array(items) => {
            for item in items {
                match_python_anchors(item);
            }
        }
        _ => {}
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ManifestIssue {
    /// JSON pointer with schema-owned field names and indexes only.
    pub path: String,
    pub code: &'static str,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ManifestError {
    #[error("scenario manifest schema unavailable")]
    SchemaUnavailable,
    #[error("invalid scenario manifest")]
    Invalid(Vec<ManifestIssue>),
}

/// Validate a decoded manifest. A package reader must separate this from
/// limits, UTF-8/JSON parsing, duplicate JSON keys, ZIP and image checks.
pub fn validate_manifest(case: &Value) -> Result<(), ManifestError> {
    let schema = SCHEMA_VALIDATOR
        .as_ref()
        .ok_or(ManifestError::SchemaUnavailable)?;
    let mut issues: Vec<_> = schema
        .iter_errors(case)
        .take(MAX_ISSUES)
        .map(|error| {
            let path = error.instance_path.to_string();
            ManifestIssue {
                path: if path.is_empty() {
                    "/".to_owned()
                } else {
                    path
                },
                code: "SCHEMA_INVALID",
            }
        })
        .collect();
    if !issues.is_empty() {
        return Err(ManifestError::Invalid(issues));
    }

    // The checked-in schema guarantees these shapes after validation.
    let play_cards = required_array(case, "play_cards");
    let start_card = &case["start_card"];
    let mut card_ids = unique(play_cards, "/play_cards", "id", &mut issues);
    if !card_ids.insert(required_string(start_card, "id")) {
        issue(&mut issues, "/start_card/id", "DUPLICATE");
    }
    let questions = required_array(case, "questions");
    let question_ids = unique(questions, "/questions", "id", &mut issues);
    let assets = required_array(case, "assets");
    let asset_ids = unique(assets, "/assets", "id", &mut issues);
    unique(assets, "/assets", "path", &mut issues);

    for (index, question) in questions.iter().enumerate() {
        let path = format!("/questions/{index}");
        let options = unique(
            required_array(question, "options"),
            &format!("{path}/options"),
            "id",
            &mut issues,
        );
        if !options.contains(required_string(question, "correct_option_id")) {
            issue(
                &mut issues,
                format!("{path}/correct_option_id"),
                "UNKNOWN_OPTION",
            );
        }
        check_references(
            required_array(question, "evidence_card_ids"),
            &card_ids,
            &format!("{path}/evidence_card_ids"),
            "UNKNOWN_CARD",
            &mut issues,
        );
    }

    check_card(
        start_card,
        "/start_card",
        &question_ids,
        &asset_ids,
        &mut issues,
    );
    for (index, card) in play_cards.iter().enumerate() {
        check_card(
            card,
            &format!("/play_cards/{index}"),
            &question_ids,
            &asset_ids,
            &mut issues,
        );
    }

    let meta = &case["meta"];
    // JSON Schema accepts an integral JSON float such as 8.0 as an integer.
    let min_players = meta["min_players"].as_f64().expect("validated min_players");
    let max_players = meta["max_players"].as_f64().expect("validated max_players");
    if min_players > max_players {
        issue(&mut issues, "/meta/min_players", "INVALID_PLAYER_RANGE");
    }
    let needed = if max_players == 2.0 {
        6
    } else {
        max_players as usize * 2
    };
    if play_cards.len() < needed {
        issue(&mut issues, "/meta/max_players", "INSUFFICIENT_CARDS");
    }
    if play_cards
        .iter()
        .filter(|card| card["role"] == "red_herring")
        .count()
        < 6
    {
        issue(&mut issues, "/play_cards", "INSUFFICIENT_RED_HERRINGS");
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(ManifestError::Invalid(issues))
    }
}

fn required_array<'a>(value: &'a Value, field: &str) -> &'a [Value] {
    value[field].as_array().expect("schema-validated array")
}

fn required_string<'a>(value: &'a Value, field: &str) -> &'a str {
    value[field].as_str().expect("schema-validated string")
}

fn unique<'a>(
    items: &'a [Value],
    path: &str,
    field: &str,
    issues: &mut Vec<ManifestIssue>,
) -> HashSet<&'a str> {
    let mut seen = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        if !seen.insert(required_string(item, field)) {
            issue(issues, format!("{path}/{index}/{field}"), "DUPLICATE");
        }
    }
    seen
}

fn check_references(
    references: &[Value],
    known: &HashSet<&str>,
    path: &str,
    code: &'static str,
    issues: &mut Vec<ManifestIssue>,
) {
    for reference in references {
        if !known.contains(reference.as_str().expect("schema-validated reference")) {
            issue(issues, path, code);
        }
    }
}

fn check_card(
    card: &Value,
    path: &str,
    question_ids: &HashSet<&str>,
    asset_ids: &HashSet<&str>,
    issues: &mut Vec<ManifestIssue>,
) {
    if let Some(references) = card["supports_questions"].as_array() {
        check_references(
            references,
            question_ids,
            &format!("{path}/supports_questions"),
            "UNKNOWN_QUESTION",
            issues,
        );
    }
    for (index, block) in required_array(card, "blocks").iter().enumerate() {
        if block["type"] == "image" && !asset_ids.contains(required_string(block, "asset_id")) {
            issue(
                issues,
                format!("{path}/blocks/{index}/asset_id"),
                "UNKNOWN_ASSET",
            );
        }
    }
}

fn issue(issues: &mut Vec<ManifestIssue>, path: impl Into<String>, code: &'static str) {
    if issues.len() < MAX_ISSUES {
        issues.push(ManifestIssue {
            path: path.into(),
            code,
        });
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn demo() -> Value {
        serde_json::from_str(include_str!("../../docs/examples/demo-case.json")).unwrap()
    }

    fn issues(case: &Value) -> Vec<ManifestIssue> {
        match validate_manifest(case) {
            Err(ManifestError::Invalid(issues)) => issues,
            result => panic!("expected manifest validation failure, got {result:?}"),
        }
    }

    #[test]
    fn accepts_demo_and_integral_floats_in_player_range() {
        let mut case = demo();
        assert_eq!(validate_manifest(&case), Ok(()));
        case["meta"]["max_players"] = json!(8.0);
        assert_eq!(validate_manifest(&case), Ok(()));
    }

    #[test]
    fn preserves_python_matching_at_a_single_terminal_lf() {
        let mut case = demo();
        case["id"] = json!("demo\n");
        case["questions"][0]["options"][0]["id"] = json!("a\n");
        case["questions"][0]["correct_option_id"] = json!("a\n");
        assert_eq!(validate_manifest(&case), Ok(()));

        for id in [
            "demo\r\n",
            "demo\n\n",
            "demo\t",
            "demo\u{2028}",
            "demo\nextra",
        ] {
            case["id"] = json!(id);
            assert_eq!(
                issues(&case),
                vec![ManifestIssue {
                    path: "/id".to_owned(),
                    code: "SCHEMA_INVALID",
                }]
            );
        }
    }

    #[test]
    fn structural_errors_do_not_include_submitted_fields_or_values() {
        let mut case = demo();
        case["meta"]["original_work"] = json!("private marker");
        case["private extra field"] = json!("secret answer");
        let error = issues(&case);
        assert!(error.iter().all(|issue| issue.code == "SCHEMA_INVALID"));
        assert_eq!(
            error
                .iter()
                .map(|issue| issue.path.as_str())
                .collect::<HashSet<_>>(),
            HashSet::from(["/", "/meta/original_work"])
        );
        let diagnostics = format!("{error:?}");
        for private_input in ["private marker", "private extra field", "secret answer"] {
            assert!(!diagnostics.contains(private_input));
        }
    }

    #[test]
    fn checks_identifiers_and_references_across_the_manifest() {
        let mut case = demo();
        case["start_card"]["id"] = case["play_cards"][0]["id"].clone();
        case["start_card"]["blocks"][0] =
            json!({"type": "image", "asset_id": "missing-asset", "caption": "Caption"});
        case["play_cards"][0]["supports_questions"] = json!(["missing-question"]);
        case["questions"][0]["correct_option_id"] = json!("e");
        case["questions"][0]["options"][1]["id"] = json!("a");
        case["questions"][0]["evidence_card_ids"] = json!(["clue-01", "missing-card"]);
        case["assets"] = json!([
            {"id": "same", "path": "assets/same.png", "mime": "image/png", "alt": "One"},
            {"id": "same", "path": "assets/same.png", "mime": "image/png", "alt": "Two"}
        ]);
        let errors = issues(&case);
        let actual: Vec<_> = errors.iter().map(|i| (i.path.as_str(), i.code)).collect();
        assert_eq!(
            actual,
            [
                ("/start_card/id", "DUPLICATE"),
                ("/assets/1/id", "DUPLICATE"),
                ("/assets/1/path", "DUPLICATE"),
                ("/questions/0/options/1/id", "DUPLICATE"),
                ("/questions/0/correct_option_id", "UNKNOWN_OPTION"),
                ("/questions/0/evidence_card_ids", "UNKNOWN_CARD"),
                ("/start_card/blocks/0/asset_id", "UNKNOWN_ASSET"),
                ("/play_cards/0/supports_questions", "UNKNOWN_QUESTION"),
            ]
        );
    }

    #[test]
    fn validates_player_range_card_count_and_minimum_red_herrings() {
        let mut case = demo();
        case["meta"]["min_players"] = json!(8);
        case["meta"]["max_players"] = json!(7);
        case["play_cards"].as_array_mut().unwrap().truncate(10);
        let errors = issues(&case);
        assert!(
            errors
                .iter()
                .any(|issue| issue.code == "INVALID_PLAYER_RANGE")
        );
        assert!(
            errors
                .iter()
                .any(|issue| issue.code == "INSUFFICIENT_CARDS")
        );
        assert!(
            errors
                .iter()
                .any(|issue| issue.code == "INSUFFICIENT_RED_HERRINGS")
        );

        let mut case = demo();
        case["meta"]["max_players"] = json!(2);
        case["play_cards"].as_array_mut().unwrap().drain(..10);
        // The fixture now contains only the six red herrings. Drop references to
        // removed clue cards to isolate the special two-player minimum.
        for question in case["questions"].as_array_mut().unwrap() {
            question["evidence_card_ids"] = json!(["clue-11", "clue-12"]);
        }
        assert_eq!(validate_manifest(&case), Ok(()));
    }
}
