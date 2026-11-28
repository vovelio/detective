//! Loopback v1 room lifecycle HTTP routes.
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use detective_server::lobby_store::{LobbyError, LobbyStore};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::time::timeout;

use crate::session_http::{Failure, SessionHttp, error_response, read_body, safe_response};

const INVALID: Failure = (StatusCode::UNPROCESSABLE_ENTITY, "INVALID_REQUEST");
const UNAVAILABLE: Failure = (StatusCode::SERVICE_UNAVAILABLE, "DATABASE_UNAVAILABLE");
const DB_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub(crate) struct LobbyHttp {
    pub auth: SessionHttp,
    pub lobby: LobbyStore,
}

impl LobbyHttp {
    pub fn routes(self) -> Router {
        Router::new()
            .route("/api/v1/cases", get(cases))
            .route("/api/v1/rooms", post(create))
            .route("/api/v1/rooms/{code}", get(room))
            .route("/api/v1/rooms/{code}/join", post(join))
            .route("/api/v1/rooms/{code}/cases", get(room_cases))
            .route("/api/v1/rooms/{code}/cases/select", post(select_case))
            .with_state(self)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nickname {
    nickname: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    case_id: String,
}

async fn post_body<T: DeserializeOwned>(
    auth: &SessionHttp,
    request: Request,
) -> Result<(String, T), Failure> {
    auth.validate_headers(request.headers(), true)?;
    let headers = request.headers().clone();
    let bytes = read_body(request).await?;
    if bytes
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
        != Some(b'{')
    {
        return Err(INVALID);
    }
    let body = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    let session = auth.authenticate(&headers, true).await?;
    Ok((session.id, body))
}

async fn reply<T: Serialize>(job: impl Future<Output = Result<T, LobbyError>>) -> Response {
    safe_response(match timeout(DB_TIMEOUT, job).await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error_response(
            StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            error.code,
            None,
        ),
        Err(_) => error_response(UNAVAILABLE.0, UNAVAILABLE.1, None),
    })
}

fn failed((status, code): Failure) -> Response {
    safe_response(error_response(status, code, None))
}

async fn create(State(state): State<LobbyHttp>, request: Request) -> Response {
    let (session, body): (_, Nickname) = match post_body(&state.auth, request).await {
        Ok(data) => data,
        Err(error) => return failed(error),
    };
    reply(state.lobby.create_room(&session, &body.nickname)).await
}

async fn join(
    State(state): State<LobbyHttp>,
    Path(code): Path<String>,
    request: Request,
) -> Response {
    let (session, body): (_, Nickname) = match post_body(&state.auth, request).await {
        Ok(data) => data,
        Err(error) => return failed(error),
    };
    reply(state.lobby.join_room(&code, &session, &body.nickname)).await
}

async fn room(
    State(state): State<LobbyHttp>,
    Path(code): Path<String>,
    request: Request,
) -> Response {
    if let Err(error) = state.auth.validate_headers(request.headers(), false) {
        return failed(error);
    }
    let session = match state.auth.authenticate(request.headers(), false).await {
        Ok(session) => session,
        Err(error) => return failed(error),
    };
    reply(state.lobby.room_info(&code, &session.id)).await
}

async fn select_case(
    State(state): State<LobbyHttp>,
    Path(code): Path<String>,
    request: Request,
) -> Response {
    let (session, body): (_, Case) = match post_body(&state.auth, request).await {
        Ok(data) => data,
        Err(error) => return failed(error),
    };
    reply(state.lobby.select_case(&code, &session, &body.case_id)).await
}

async fn catalog(state: LobbyHttp, code: Option<String>, request: Request) -> Response {
    if let Err(error) = state.auth.validate_headers(request.headers(), false) {
        return failed(error);
    }
    let session = match state.auth.authenticate(request.headers(), false).await {
        Ok(session) => session,
        Err(error) => return failed(error),
    };
    let scope = code.as_deref().map(|code| (code, session.id.as_str()));
    reply(state.lobby.list_cases(scope)).await
}

async fn cases(State(state): State<LobbyHttp>, request: Request) -> Response {
    catalog(state, None, request).await
}

async fn room_cases(
    State(state): State<LobbyHttp>,
    Path(code): Path<String>,
    request: Request,
) -> Response {
    catalog(state, Some(code), request).await
}
