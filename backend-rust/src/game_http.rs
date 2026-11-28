//! Local v1 game HTTP adapters. Room creation and case selection still use FastAPI.
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use detective_server::{
    game_snapshot::{GameSnapshots, SnapshotError},
    game_store::{GameActionRequest, GameStore},
};
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::time::timeout;
use uuid::Uuid;

use crate::session_http::{Failure, SessionHttp, error_response, read_body, safe_response};

const INVALID: Failure = (StatusCode::UNPROCESSABLE_ENTITY, "INVALID_REQUEST");
const UNAVAILABLE: Failure = (StatusCode::SERVICE_UNAVAILABLE, "DATABASE_UNAVAILABLE");
const DB_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub(crate) struct GameHttp {
    pub auth: SessionHttp,
    pub commands: GameStore,
    pub snapshots: GameSnapshots,
}

impl GameHttp {
    pub fn routes(self) -> Router {
        Router::new()
            .route("/api/v1/rooms/{code}/start", post(start))
            .route("/api/v1/rooms/{code}/actions", post(action))
            .route("/api/v1/rooms/{code}/snapshot", get(snapshot))
            .route("/api/v1/rooms/{code}/result", get(result))
            .with_state(self)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    client_action_id: String,
    expected_revision: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Action<'a> {
    client_action_id: String,
    expected_revision: i32,
    #[serde(rename = "type")]
    kind: String,
    #[serde(borrow, default, deserialize_with = "required_payload")]
    payload: Option<&'a RawValue>,
}

fn required_payload<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> Result<Option<&'de RawValue>, D::Error> {
    // Missing defaults to {}, while explicit null still gets rejected by the store.
    <&RawValue>::deserialize(decoder).map(Some)
}

async fn execute(
    state: GameHttp,
    code: String,
    request: Request,
    start: bool,
) -> Result<Response, Failure> {
    state.auth.validate_headers(request.headers(), true)?;
    let headers = request.headers().clone();
    let body = read_body(request).await?;
    if body
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
        != Some(b'{')
    {
        return Err(INVALID);
    }
    let empty: &RawValue = serde_json::from_str("{}").expect("valid constant JSON");
    let (id, revision, kind, payload) = if start {
        let body: Start = serde_json::from_slice(&body).map_err(|_| INVALID)?;
        (
            body.client_action_id,
            body.expected_revision,
            "start_game".into(),
            empty,
        )
    } else {
        let body: Action<'_> = serde_json::from_slice(&body).map_err(|_| INVALID)?;
        if body.kind == "start_game" {
            return Err(INVALID);
        }
        (
            body.client_action_id,
            body.expected_revision,
            body.kind,
            body.payload.unwrap_or(empty),
        )
    };
    let id = Uuid::parse_str(&id).map_err(|_| INVALID)?.to_string();
    if revision < 0 || !payload.get().starts_with('{') {
        return Err(INVALID);
    }
    let session = state.auth.authenticate(&headers, true).await?;
    let command = GameActionRequest {
        code: &code,
        session_id: &session.id,
        action_id: &id,
        expected_revision: revision,
        kind: &kind,
        payload,
    };
    Ok(
        match timeout(DB_TIMEOUT, state.commands.execute(command))
            .await
            .map_err(|_| UNAVAILABLE)?
        {
            Ok(receipt) => Json(receipt).into_response(),
            Err(error) => error_response(
                StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                error.code,
                error.revision,
            ),
        },
    )
}

async fn read(
    state: GameHttp,
    code: String,
    request: Request,
    result_only: bool,
) -> Result<Response, Failure> {
    state.auth.validate_headers(request.headers(), false)?;
    let session = state.auth.authenticate(request.headers(), false).await?;
    let outcome = timeout(
        DB_TIMEOUT,
        state.snapshots.get(&code, &session.id, result_only),
    )
    .await
    .map_err(|_| UNAVAILABLE)?;
    use SnapshotError::*;
    Ok(match outcome {
        Ok(view) => Json(view).into_response(),
        Err(RoomNotFound) => error_response(StatusCode::NOT_FOUND, "ROOM_NOT_FOUND", None),
        Err(NotAMember) => error_response(StatusCode::FORBIDDEN, "NOT_A_MEMBER", None),
        Err(GameNotFound) => error_response(StatusCode::NOT_FOUND, "GAME_NOT_FOUND", None),
        Err(ResultNotAvailable(revision)) => {
            error_response(StatusCode::CONFLICT, "RESULT_NOT_AVAILABLE", Some(revision))
        }
        Err(InvalidSavedState) => {
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", None)
        }
        Err(_) => error_response(UNAVAILABLE.0, UNAVAILABLE.1, None),
    })
}

fn finish(result: Result<Response, Failure>) -> Response {
    safe_response(result.unwrap_or_else(|(status, code)| error_response(status, code, None)))
}

async fn start(
    State(state): State<GameHttp>,
    Path(code): Path<String>,
    request: Request,
) -> Response {
    finish(execute(state, code, request, true).await)
}

async fn action(
    State(state): State<GameHttp>,
    Path(code): Path<String>,
    request: Request,
) -> Response {
    finish(execute(state, code, request, false).await)
}

async fn snapshot(
    State(state): State<GameHttp>,
    Path(code): Path<String>,
    request: Request,
) -> Response {
    finish(read(state, code, request, false).await)
}

async fn result(
    State(state): State<GameHttp>,
    Path(code): Path<String>,
    request: Request,
) -> Response {
    finish(read(state, code, request, true).await)
}
