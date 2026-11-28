//! Opt-in v1 bootstrap for local compatibility runs.
use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::post,
};
use detective_server::{
    room_memberships::RoomMemberships,
    session_store::{SessionStore, StoredSession},
    session_tokens::{csrf_token, new_cookie_token, token_hash, verify_csrf},
};
use serde_json::json;
use tokio::time::timeout;
use uuid::Uuid;

const COOKIE: &str = "detective_session";
const LIFETIME_DAYS: i32 = 30;
const BODY_TIMEOUT: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BODY: usize = 32 * 1024;

#[derive(Clone)]
pub struct SessionHttp {
    origin: Arc<str>,
    host: Arc<str>,
    pepper: Arc<[u8]>,
    store: SessionStore,
    memberships: RoomMemberships,
}

impl SessionHttp {
    pub fn new(
        origin: &str,
        pepper: String,
        store: SessionStore,
        memberships: RoomMemberships,
    ) -> Option<Self> {
        let uri: Uri = origin.parse().ok()?;
        let authority = uri.authority()?;
        if uri.scheme_str() != Some("http")
            || origin != format!("http://{authority}")
            || authority.port_u16() == Some(0)
            || !matches!(authority.host(), "127.0.0.1" | "localhost" | "[::1]")
            || pepper.len() < 32
        {
            return None;
        }
        Some(Self {
            origin: Arc::from(origin),
            host: Arc::from(authority.as_str()),
            pepper: Arc::from(pepper.into_bytes()),
            store,
            memberships,
        })
    }

    pub fn routes(self) -> Router {
        Router::new()
            .route("/api/v1/sessions", post(bootstrap))
            .with_state(self)
    }
}

pub(crate) type Failure = (StatusCode, &'static str);
const UNAVAILABLE: Failure = (StatusCode::SERVICE_UNAVAILABLE, "DATABASE_UNAVAILABLE");

fn cookie(headers: &HeaderMap) -> Result<Option<&str>, Failure> {
    let mut token = None;
    for line in headers.get_all(header::COOKIE) {
        let line = line
            .to_str()
            .map_err(|_| (StatusCode::UNAUTHORIZED, "SESSION_REQUIRED"))?;
        for item in line.split(';') {
            if let Some((name, value)) = item.split_once('=')
                && name.trim() == COOKIE
            {
                if token.is_some() {
                    return Err((StatusCode::UNAUTHORIZED, "SESSION_REQUIRED"));
                }
                token = Some(value.trim());
            }
        }
    }
    Ok(token)
}

fn one_header<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    let mut values = headers.get_all(key).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

impl SessionHttp {
    pub(crate) fn validate_headers(&self, headers: &HeaderMap, post: bool) -> Result<(), Failure> {
        if !one_header(headers, "host").is_some_and(|host| host.eq_ignore_ascii_case(&self.host)) {
            return Err((StatusCode::BAD_REQUEST, "HOST_DENIED"));
        }
        if !post {
            return Ok(());
        }
        if one_header(headers, "origin") != Some(self.origin.as_ref())
            || headers
                .get_all("sec-fetch-site")
                .iter()
                .any(|value| value == "cross-site")
        {
            return Err((StatusCode::FORBIDDEN, "ORIGIN_DENIED"));
        }
        if one_header(headers, "content-type")
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            != Some("application/json")
        {
            return Err((StatusCode::UNSUPPORTED_MEDIA_TYPE, "JSON_REQUIRED"));
        }
        Ok(())
    }

    async fn lookup(&self, token: &str) -> Result<StoredSession, Failure> {
        let hash = token_hash(token, &self.pepper)
            .ok_or((StatusCode::UNAUTHORIZED, "SESSION_REQUIRED"))?;
        self.store
            .find_active_by_token_hash(&hash)
            .await
            .map_err(|_| UNAVAILABLE)?
            .ok_or((StatusCode::UNAUTHORIZED, "SESSION_EXPIRED_OR_INVALID"))
    }

    pub(crate) async fn authenticate(
        &self,
        headers: &HeaderMap,
        csrf: bool,
    ) -> Result<StoredSession, Failure> {
        let token = cookie(headers)?.ok_or((StatusCode::UNAUTHORIZED, "SESSION_REQUIRED"))?;
        let session = timeout(TIMEOUT, self.lookup(token))
            .await
            .map_err(|_| UNAVAILABLE)??;
        if csrf
            && !one_header(headers, "x-csrf-token")
                .is_some_and(|proof| verify_csrf(&session.id, &self.pepper, proof))
        {
            return Err((StatusCode::FORBIDDEN, "CSRF_FAILED"));
        }
        Ok(session)
    }
}

pub(crate) async fn read_body(request: Request) -> Result<axum::body::Bytes, Failure> {
    timeout(BODY_TIMEOUT, to_bytes(request.into_body(), MAX_BODY))
        .await
        .map_err(|_| (StatusCode::REQUEST_TIMEOUT, "REQUEST_TIMEOUT"))?
        .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "REQUEST_TOO_LARGE"))
}

async fn handle(state: SessionHttp, request: Request) -> Result<Response, Failure> {
    state.validate_headers(request.headers(), true)?;
    let token = cookie(request.headers())?.map(str::to_owned);
    let body = read_body(request).await?;
    if !body.is_empty() && serde_json::from_slice::<serde_json::Value>(&body).is_err() {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, "INVALID_REQUEST"));
    }

    let (session, issued) = timeout(TIMEOUT, async {
        if let Some(token) = token {
            let session = state.lookup(&token).await?;
            Ok((session, None))
        } else {
            let token = new_cookie_token()
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR"))?;
            let hash = token_hash(&token, &state.pepper)
                .ok_or((StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR"))?;
            let id = Uuid::new_v4().to_string();
            let session = state
                .store
                .insert(&id, &hash, LIFETIME_DAYS)
                .await
                .map_err(|_| UNAVAILABLE)?;
            Ok((session, Some(token)))
        }
    })
    .await
    .map_err(|_| UNAVAILABLE)??;

    let rooms = if issued.is_some() {
        Vec::new()
    } else {
        timeout(TIMEOUT, state.memberships.list_for_session(&session.id))
            .await
            .map_err(|_| UNAVAILABLE)?
            .map_err(|_| UNAVAILABLE)?
    };
    let mut response = Json(json!({
        "csrf_token": csrf_token(&session.id, &state.pepper),
        "rooms": rooms,
    }))
    .into_response();
    if let Some(token) = issued {
        let cookie = format!(
            "{COOKIE}={token}; HttpOnly; Max-Age={}; Path=/; SameSite=lax",
            LIFETIME_DAYS * 86400
        );
        response.headers_mut().insert(
            header::SET_COOKIE,
            HeaderValue::from_str(&cookie)
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR"))?,
        );
    }
    Ok(response)
}

async fn bootstrap(State(state): State<SessionHttp>, request: Request) -> Response {
    safe_response(match handle(state, request).await {
        Ok(response) => response,
        Err((status, code)) => error_response(status, code, None),
    })
}

pub(crate) fn error_response(
    status: StatusCode,
    code: &'static str,
    revision: Option<i64>,
) -> Response {
    let mut body = json!({"error": {"code": code, "message": code}});
    if let Some(revision) = revision {
        body["revision"] = json!(revision);
    }
    (status, Json(body)).into_response()
}

pub(crate) fn safe_response(mut response: Response) -> Response {
    for (name, value) in [
        ("cache-control", "no-store, private"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-resource-policy", "same-origin"),
    ] {
        response.headers_mut().insert(
            header::HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_session_cookie_and_rejects_duplicate_values() {
        let mut headers = HeaderMap::new();
        assert_eq!(cookie(&headers), Ok(None));
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("other=x; detective_session=abc"),
        );
        assert_eq!(cookie(&headers), Ok(Some("abc")));
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("detective_session=def"),
        );
        assert_eq!(
            cookie(&headers),
            Err((StatusCode::UNAUTHORIZED, "SESSION_REQUIRED"))
        );
    }
}
