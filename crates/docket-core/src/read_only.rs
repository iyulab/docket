//! Refusing every write while reads keep working (ADR-0030).
//!
//! Lives in the binary beside `auth`, for the same reason: whether a deployment
//! takes writes is a property of its edge, not of the work-queue vocabulary.

use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use docket_core::Store;

use crate::ErrorBody;

/// Largest body read to find out who is calling. The same ceiling axum puts on
/// a JSON body, so no write that would have been accepted goes unattributed.
const MAX_BODY: usize = 2 * 1024 * 1024;

/// Longest identity or client string kept. Both are caller-supplied.
const MAX_LABEL_CHARS: usize = 200;

/// The line a refused write is answered with, or none when writes are accepted.
#[derive(Clone, Default)]
pub struct ReadOnly(Option<Arc<str>>);

impl ReadOnly {
    /// Builds the mode from the raw `DOCKET_READ_ONLY` value: unset accepts
    /// writes, and a line of text refuses them with that text.
    ///
    /// Set but blank is an error, as is more than one line. An operator who set
    /// it meant to freeze the server, and a typo must not leave it writable.
    pub fn from_env(message: Option<String>) -> Result<Self, String> {
        let Some(message) = message else {
            return Ok(Self(None));
        };
        let message = message.trim();
        if message.is_empty() || message.contains(['\n', '\r']) {
            return Err(
                "DOCKET_READ_ONLY must be one line of text, which refused writes are answered \
                 with; unset it to accept writes"
                    .to_string(),
            );
        }
        Ok(Self(Some(message.into())))
    }

    pub fn message(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

/// Answers a write with `403` and the configured line, and counts it.
///
/// Decided by method rather than by a list of routes, so a write endpoint added
/// later is refused without anyone remembering to add it here. Runs inside the
/// auth gate: a request that could not have written anyway is not counted.
pub async fn refuse_writes(
    Extension(mode): Extension<ReadOnly>,
    State(store): State<Arc<Store>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(message) = mode.message() else {
        return next.run(request).await;
    };
    if matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        return next.run(request).await;
    }

    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("", |path| path.as_str());
    let operation = format!(
        "{} {}",
        request.method(),
        route.strip_prefix("/api").unwrap_or(route)
    );
    let client = client(request.headers());
    let identity = match to_bytes(request.into_body(), MAX_BODY).await {
        Ok(body) => identity(&body),
        Err(_) => None,
    }
    .unwrap_or_else(|| "unknown".to_string());
    // A failed count must not turn a refusal into an accepted write or a 500
    // that invites a retry.
    if let Err(e) = store.record_refused_write(&identity, &operation, &client) {
        eprintln!("could not count a refused write ({operation}): {e}");
    }
    (
        StatusCode::FORBIDDEN,
        Json(ErrorBody {
            error: message.to_string(),
        }),
    )
        .into_response()
}

fn client(headers: &HeaderMap) -> String {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(clip)
        .unwrap_or_default()
}

/// Who a write's JSON body says is calling. `id` is last: only
/// `register_worker` carries it, and there it is the worker itself.
fn identity(body: &[u8]) -> Option<String> {
    let body: serde_json::Value = serde_json::from_slice(body).ok()?;
    ["worker_id", "author", "requester", "id"]
        .iter()
        .filter_map(|key| body.get(key)?.as_str())
        .map(str::trim)
        .find(|who| !who.is_empty())
        .map(clip)
}

fn clip(text: &str) -> String {
    text.chars().take(MAX_LABEL_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_accepts_writes_and_a_line_is_kept_trimmed() {
        assert!(ReadOnly::from_env(None).unwrap().message().is_none());
        let mode = ReadOnly::from_env(Some("  moved elsewhere \r\n".to_string())).unwrap();
        assert_eq!(mode.message(), Some("moved elsewhere"));
    }

    #[test]
    fn blank_or_multi_line_is_refused_rather_than_treated_as_unset() {
        for bad in ["", "   ", "one\ntwo"] {
            assert!(
                ReadOnly::from_env(Some(bad.to_string())).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn identity_prefers_the_acting_party_and_is_bounded() {
        let who = |json: &str| identity(json.as_bytes());
        assert_eq!(
            who(r#"{"requester":"acme/r","author":"acme/a"}"#).as_deref(),
            Some("acme/a")
        );
        assert_eq!(who(r#"{"id":"acme/w"}"#).as_deref(), Some("acme/w"));
        assert_eq!(who(r#"{"author":"  "}"#), None);
        assert_eq!(who("not json"), None);
        let long = format!(r#"{{"author":"{}"}}"#, "é".repeat(500));
        assert_eq!(who(&long).unwrap().chars().count(), MAX_LABEL_CHARS);
    }
}
