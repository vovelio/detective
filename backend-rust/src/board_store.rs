//! Durable v1 annotations in the same PostgreSQL transaction as their game command.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::game_save::{SavedGame, SavedPhase};

const MAX_ACTIVE_OBJECTS: i64 = 512;
const MAX_TOTAL_OBJECTS: i64 = 1024;
const MAX_POINTS: i64 = 65_536;
const MAX_COORDINATE: f64 = 1_000_000.0;

#[derive(Deserialize, Serialize)]
#[serde(try_from = "BTreeMap<String, f64>")]
struct Point {
    x: f64,
    y: f64,
}

impl TryFrom<BTreeMap<String, f64>> for Point {
    type Error = &'static str;

    fn try_from(fields: BTreeMap<String, f64>) -> Result<Self, Self::Error> {
        let (Some(&x), Some(&y)) = (fields.get("x"), fields.get("y")) else {
            return Err("INVALID_REQUEST");
        };
        if fields.len() != 2 || !valid_position(x, y) {
            return Err("INVALID_REQUEST");
        }
        Ok(Self { x, y })
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum WireMutation {
    CardTransform {
        card_id: String,
        x: f64,
        y: f64,
        rotation: f64,
        expected_version: u64,
    },
    StrokeCreate {
        object_id: String,
        points: Vec<Point>,
    },
    ArrowCreate {
        object_id: String,
        from: Point,
        to: Point,
    },
    ArrowUpdate {
        object_id: String,
        from: Point,
        to: Point,
        expected_version: u64,
    },
    NoteCreate {
        object_id: String,
        x: f64,
        y: f64,
        text: String,
    },
    NoteUpdate {
        object_id: String,
        x: f64,
        y: f64,
        text: String,
        expected_version: u64,
    },
    ObjectDelete {
        object_id: String,
        expected_version: u64,
    },
}

enum Mutation {
    CardTransform {
        id: String,
        expected_version: u64,
        payload: Value,
    },
    Create {
        id: String,
        kind: &'static str,
        payload: Value,
        stroke_points: i32,
    },
    Update {
        id: String,
        kind: &'static str,
        expected_version: u64,
        payload: Value,
    },
    Delete {
        id: String,
        expected_version: u64,
    },
}

pub(crate) struct BoardMutation(Mutation);

pub(crate) enum BoardError {
    Rule(&'static str),
    Database(sqlx::Error),
}

impl From<sqlx::Error> for BoardError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

const TARGET_INVALID: BoardError = BoardError::Rule("BOARD_TARGET_INVALID");
const VERSION_CONFLICT: BoardError = BoardError::Rule("BOARD_VERSION_CONFLICT");

fn valid_position(x: f64, y: f64) -> bool {
    [x, y]
        .into_iter()
        .all(|coordinate| (-MAX_COORDINATE..=MAX_COORDINATE).contains(&coordinate))
}

fn note_payload(x: f64, y: f64, text: &str) -> Option<Value> {
    if valid_position(x, y)
        && (1..=1000).contains(&text.chars().count())
        && text
            .chars()
            .all(|ch| ch >= ' ' || matches!(ch, '\n' | '\t'))
    {
        Some(json!({ "x": x, "y": y, "text": text }))
    } else {
        None
    }
}

fn object_id(input: &str) -> Option<String> {
    Uuid::parse_str(input).ok().map(|id| id.to_string())
}

fn normalize_rotation(rotation: f64) -> f64 {
    let remainder = rotation % 360.0;
    if remainder < 0.0 {
        remainder + 360.0
    } else if remainder == 0.0 {
        0.0
    } else {
        remainder
    }
}

impl BoardMutation {
    pub(crate) fn decode(payload: &RawValue) -> Option<Self> {
        // V1 uses the last value of a repeated key. Wire v2 enforces its own stricter decoder.
        let raw_fields: BTreeMap<String, &RawValue> = serde_json::from_str(payload.get()).ok()?;
        let fields = raw_fields
            .into_iter()
            .map(|(key, field)| {
                let value = if key == "expected_version" {
                    let number = field.get();
                    if number == "-0" {
                        Value::from(0u64)
                    } else if number.len() <= 4300
                        && !number.is_empty()
                        && number.bytes().all(|byte| byte.is_ascii_digit())
                    {
                        // Values past bigint cannot match a stored integer version.
                        Value::from(number.parse::<u64>().unwrap_or(u64::MAX))
                    } else {
                        return None;
                    }
                } else {
                    serde_json::from_str(field.get()).ok()?
                };
                Some((key, value))
            })
            .collect::<Option<_>>()?;
        let wire: WireMutation = serde_json::from_value(Value::Object(fields)).ok()?;
        let mutation = match wire {
            WireMutation::CardTransform {
                card_id,
                x,
                y,
                rotation,
                expected_version,
            } => {
                if !(2..=100).contains(&card_id.chars().count())
                    || !valid_position(x, y)
                    || !rotation.is_finite()
                {
                    return None;
                }
                Mutation::CardTransform {
                    id: card_id.clone(),
                    expected_version,
                    payload: json!({
                        "card_id": card_id, "x": x, "y": y, "rotation": normalize_rotation(rotation),
                    }),
                }
            }
            WireMutation::StrokeCreate {
                object_id: input,
                points,
            } => {
                if !(2..=256).contains(&points.len()) {
                    return None;
                }
                Mutation::Create {
                    id: object_id(&input)?,
                    kind: "stroke",
                    stroke_points: points.len() as i32,
                    payload: json!({ "points": points }),
                }
            }
            WireMutation::ArrowCreate {
                object_id: input,
                from,
                to,
            } => Mutation::Create {
                id: object_id(&input)?,
                kind: "arrow",
                payload: json!({ "from": from, "to": to }),
                stroke_points: 0,
            },
            WireMutation::ArrowUpdate {
                object_id: input,
                from,
                to,
                expected_version,
            } => {
                if expected_version == 0 {
                    return None;
                }
                Mutation::Update {
                    id: object_id(&input)?,
                    kind: "arrow",
                    expected_version,
                    payload: json!({ "from": from, "to": to }),
                }
            }
            WireMutation::NoteCreate {
                object_id: input,
                x,
                y,
                text,
            } => Mutation::Create {
                id: object_id(&input)?,
                kind: "note",
                payload: note_payload(x, y, &text)?,
                stroke_points: 0,
            },
            WireMutation::NoteUpdate {
                object_id: input,
                x,
                y,
                text,
                expected_version,
            } => {
                if expected_version == 0 {
                    return None;
                }
                Mutation::Update {
                    id: object_id(&input)?,
                    kind: "note",
                    expected_version,
                    payload: note_payload(x, y, &text)?,
                }
            }
            WireMutation::ObjectDelete {
                object_id: input,
                expected_version,
            } => {
                if expected_version == 0 {
                    return None;
                }
                Mutation::Delete {
                    id: object_id(&input)?,
                    expected_version,
                }
            }
        };
        Some(Self(mutation))
    }

    /// Called only after locking the game row through the shared v1 GameStore.
    /// Schema is the prevalidated and SQL-quoted identifier from GameStore.
    pub(crate) async fn apply(
        self,
        db: &mut PgConnection,
        schema: &str,
        game_id: &str,
        state: &SavedGame,
    ) -> Result<(), BoardError> {
        if !matches!(
            state.phase,
            SavedPhase::Intro | SavedPhase::Playing | SavedPhase::Discussion
        ) {
            return Err(BoardError::Rule("BOARD_PHASE_INVALID"));
        }
        let table = format!("{schema}.board_objects");
        match self.0 {
            Mutation::CardTransform {
                id,
                expected_version,
                payload,
            } => {
                if !state.published.iter().any(|card| card.card_id == id) {
                    return Err(TARGET_INVALID);
                }
                let id = format!("card:{id}");
                let previous = lookup(db, &table, game_id, &id).await?;
                check_version(expected_version, previous.as_ref().map_or(0, |row| row.1))?;
                if previous.is_some() {
                    set_payload(db, &table, game_id, &id, payload).await?;
                } else {
                    insert(db, &table, game_id, &id, "card_position", payload, 0).await?;
                }
            }
            Mutation::Create {
                id,
                kind,
                payload,
                stroke_points,
            } => {
                if lookup(db, &table, game_id, &id).await?.is_some() {
                    // Tombstones retain the identifier forever.
                    return Err(VERSION_CONFLICT);
                }
                insert(db, &table, game_id, &id, kind, payload, stroke_points).await?;
            }
            Mutation::Update {
                id,
                kind,
                expected_version,
                payload,
            } => {
                let previous_kind =
                    active_annotation(db, &table, game_id, &id, expected_version).await?;
                if previous_kind != kind {
                    return Err(TARGET_INVALID);
                }
                set_payload(db, &table, game_id, &id, payload).await?;
            }
            Mutation::Delete {
                id,
                expected_version,
            } => {
                active_annotation(db, &table, game_id, &id, expected_version).await?;
                sqlx::query(&format!(
                    "UPDATE {table} SET deleted_at = clock_timestamp(), version = version + 1
                     WHERE game_id = $1::text::uuid AND id = $2"
                ))
                .bind(game_id)
                .bind(id)
                .execute(db)
                .await?;
            }
        };
        Ok(())
    }
}

async fn lookup(
    db: &mut PgConnection,
    table: &str,
    game_id: &str,
    id: &str,
) -> Result<Option<(String, i32, bool)>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT kind, version, deleted_at IS NOT NULL FROM {table}
         WHERE game_id = $1::text::uuid AND id = $2"
    ))
    .bind(game_id)
    .bind(id)
    .fetch_optional(db)
    .await
}

fn check_version(expected: u64, actual: i32) -> Result<(), BoardError> {
    if u64::try_from(actual).ok() == Some(expected) {
        Ok(())
    } else {
        Err(VERSION_CONFLICT)
    }
}

async fn active_annotation(
    db: &mut PgConnection,
    table: &str,
    game_id: &str,
    id: &str,
    expected_version: u64,
) -> Result<String, BoardError> {
    let (kind, version, deleted) = lookup(db, table, game_id, id)
        .await?
        .ok_or(TARGET_INVALID)?;
    if deleted || kind == "card_position" {
        return Err(TARGET_INVALID);
    }
    check_version(expected_version, version)?;
    Ok(kind)
}

async fn insert(
    db: &mut PgConnection,
    table: &str,
    game_id: &str,
    id: &str,
    kind: &str,
    payload: Value,
    stroke_points: i32,
) -> Result<(), BoardError> {
    let (total, active, points): (i64, i64, i64) = sqlx::query_as(&format!(
        "SELECT count(*), count(*) FILTER (WHERE deleted_at IS NULL),
                COALESCE(SUM(CASE WHEN $2 > 0 AND kind = 'stroke' AND deleted_at IS NULL
                                  THEN jsonb_array_length(payload->'points') ELSE 0 END), 0)
         FROM {table} WHERE game_id = $1::text::uuid"
    ))
    .bind(game_id)
    .bind(stroke_points)
    .fetch_one(&mut *db)
    .await?;
    if total >= MAX_TOTAL_OBJECTS
        || active >= MAX_ACTIVE_OBJECTS
        || points + i64::from(stroke_points) > MAX_POINTS
    {
        return Err(BoardError::Rule("BOARD_LIMIT"));
    }
    sqlx::query(&format!(
        "INSERT INTO {table} (game_id, id, kind, payload, version)
         VALUES ($1::text::uuid, $2, $3, $4::text::jsonb, 1)"
    ))
    .bind(game_id)
    .bind(id)
    .bind(kind)
    .bind(payload.to_string())
    .execute(db)
    .await?;
    Ok(())
}

async fn set_payload(
    db: &mut PgConnection,
    table: &str,
    game_id: &str,
    id: &str,
    payload: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(&format!(
        "UPDATE {table} SET payload = $3::text::jsonb, version = version + 1
         WHERE game_id = $1::text::uuid AND id = $2"
    ))
    .bind(game_id)
    .bind(id)
    .bind(payload.to_string())
    .execute(db)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(payload: Value) -> Option<Mutation> {
        let raw = serde_json::value::to_raw_value(&payload).unwrap();
        BoardMutation::decode(&raw).map(|mutation| mutation.0)
    }

    #[test]
    fn board_transforms_preserve_bounds_and_python_rotation() {
        let mut transform = json!({
            "op": "card_transform", "card_id": "first-card", "x": -1_000_000, "y": 1_000_000,
            "rotation": -90, "expected_version": 0,
        });
        let Some(Mutation::CardTransform { payload, .. }) = decode(transform.clone()) else {
            panic!("valid transform rejected");
        };
        assert_eq!(
            payload,
            json!({ "card_id": "first-card", "x": -1_000_000.0, "y": 1_000_000.0, "rotation": 270.0 })
        );
        for (key, invalid) in [
            ("x", json!(1_000_001)),
            ("y", json!(true)),
            ("rotation", json!("0")),
            ("expected_version", json!(1.0)),
            ("expected_version", json!(-1)),
            ("card_id", json!("z")),
        ] {
            let mut attempt = transform.clone();
            attempt[key] = invalid;
            assert!(decode(attempt).is_none(), "{key}");
        }
        transform["actor_id"] = json!("not-authoritative");
        assert!(decode(transform).is_none());
        assert_eq!(normalize_rotation(-720.0).to_bits(), 0.0f64.to_bits());
        assert_eq!(normalize_rotation(-5e-324), 360.0);
        for (input, expected) in [("-0", 0), ("18446744073709551616", u64::MAX)] {
            let raw = format!(
                r#"{{"op":"card_transform","card_id":"c1","x":0,"y":0,"rotation":0,"expected_version":{input}}}"#
            );
            assert!(matches!(
                BoardMutation::decode(serde_json::from_str(&raw).unwrap()).map(|result| result.0),
                Some(Mutation::CardTransform { expected_version, .. }) if expected_version == expected
            ));
        }
    }

    #[test]
    fn validates_shapes_and_budgets_before_any_board_work() {
        let id = "52f151a5-591b-41a5-ab56-1acbe0c74f4a";
        let point = json!({"x":0,"y":0});
        for count in [0, 1, 2, 256, 257] {
            assert_eq!(
                decode(json!({"op":"stroke_create","object_id":id,"points": vec![point.clone(); count]})).is_some(),
                (2..=256).contains(&count),
            );
        }
        let mut arrow = json!({"op":"arrow_update","object_id":id,"from":point,"to":{"x":1,"y":2},"expected_version":1});
        assert!(decode(arrow.clone()).is_some());
        arrow["to"] = json!([1, 2]);
        assert!(decode(arrow.clone()).is_none());
        arrow["to"] = json!({"x":1,"y":2,"extra":true});
        assert!(decode(arrow).is_none());

        let mut note = json!({"op":"note_create","object_id":id,"x":0,"y":0,"text":"заметка\n\t1"});
        assert!(decode(note.clone()).is_some());
        note["text"] = json!("bad\rtext");
        assert!(decode(note).is_none());
        assert!(
            decode(json!({"op":"object_delete","object_id":id,"expected_version":0})).is_none()
        );
        assert!(
            decode(json!({"op":"object_delete","object_id":id,"expected_version":1})).is_some()
        );
    }
}
