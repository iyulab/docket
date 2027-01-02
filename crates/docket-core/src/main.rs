use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use axum::Extension;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::Query as ExtraQuery;
use docket_core::domain::State as ItemState;
use docket_core::domain::{identity_eq_opt_with, topic_matches_with};
use docket_core::{Item, Store, StoreError};
use serde::{Deserialize, Serialize};

mod auth;
mod read_only;

#[tokio::main]
async fn main() {
    let bind = std::env::var("DOCKET_BIND").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port: u16 = std::env::var("DOCKET_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8420);
    let db_path = std::env::var("DOCKET_DB_PATH").unwrap_or_else(|_| "docket.db".to_string());

    let store = Store::open(&db_path).expect("failed to open store");
    let console_dir =
        std::env::var("DOCKET_CONSOLE_DIR").unwrap_or_else(|_| "console/dist".to_string());
    let auth = auth::Auth::from_env(
        std::env::var("DOCKET_TOKEN").ok(),
        std::env::var("DOCKET_PASSWORD").ok(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let read_only = read_only::ReadOnly::from_env(std::env::var("DOCKET_READ_ONLY").ok())
        .unwrap_or_else(|e| panic!("{e}"));
    store
        .set_read_only(read_only.message().is_some())
        .expect("failed to record the read-only state");
    let app = build_router_with(
        Arc::new(store),
        std::path::Path::new(&console_dir),
        auth.clone(),
        read_only.clone(),
    );

    let addr: SocketAddr = format!("{bind}:{port}")
        .parse()
        .expect("DOCKET_BIND/DOCKET_PORT must form a valid socket address");
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|e| panic!("failed to bind {addr}: {e}"));
    // The bound address, not the requested one: with port 0 the OS picks the port,
    // and this line is how whoever started the server learns which.
    let addr = listener
        .local_addr()
        .expect("a bound listener has an address");
    println!("docket-core listening on http://{addr} (db: {db_path})");
    if auth.is_enabled() {
        println!("auth: bearer secret required on the API (DOCKET_TOKEN / DOCKET_PASSWORD)");
    } else if !addr.ip().is_loopback() {
        eprintln!(
            "WARNING: auth is disabled and {addr} is reachable beyond this machine —              anyone who can connect can read and write every item. Set DOCKET_TOKEN."
        );
    }
    if let Some(message) = read_only.message() {
        println!("read-only: every write is refused with \"{message}\" (DOCKET_READ_ONLY)");
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("server error");
}

/// Waits for Ctrl+C so the process doesn't die mid-write — SQLite in WAL
/// mode tolerates a hard kill, but there's no reason to rely on that.
async fn shutdown_signal() {
    tokio::signal::ctrl_c()
        .await
        .expect("failed to install Ctrl+C handler");
}

fn api_routes() -> Router<Arc<Store>> {
    Router::new()
        .route("/workers", post(register_worker))
        .route("/workers/{id}", get(get_worker))
        .route("/items", post(create_item).get(list_items))
        .route(
            "/items/{id}",
            get(get_item).patch(update_item).delete(delete_item),
        )
        .route("/items/{id}/claim", post(claim_item))
        .route("/items/{id}/submit", post(submit_item))
        .route("/items/{id}/approve", post(approve_item))
        .route("/items/{id}/remove", post(remove_item))
        .route("/items/{id}/merge", post(merge_item))
        .route("/items/{id}/force-close", post(force_close_item))
        .route("/items/{id}/force-approve", post(force_approve_item))
        .route("/items/{id}/reject", post(reject_item))
        .route("/items/{id}/reopen", post(reopen_item))
        .route("/items/{id}/block", post(block_item))
        .route("/items/{id}/defer", post(defer_item))
        .route("/items/{id}/archive", post(archive_item))
        .route("/items/{id}/redact", post(redact_item))
        .route(
            "/items/{id}/tags",
            post(add_item_tags).delete(remove_item_tags),
        )
        .route("/items/{id}/comments", post(add_comment).get(list_comments))
        .route(
            "/items/{id}/comments/{comment_id}/redact",
            post(redact_comment),
        )
        // A comment that belongs to a topic, not an item (ADR-0028). The topic
        // goes in the body or the query because it contains `/`.
        .route(
            "/topic-comments",
            post(add_topic_comment).get(list_topic_comments),
        )
        .route(
            "/topic-comments/{comment_id}/redact",
            post(redact_topic_comment),
        )
        .route("/refused-writes", get(refused_writes))
        .route("/tags", get(list_tags))
        .route("/events", get(list_events))
        .route("/topics", get(list_topics))
        .route("/topics/candidates", get(topic_candidates))
        .route("/identities", get(list_identities))
        .route("/identities/candidates", get(identity_candidates))
        .route(
            "/aliases",
            post(put_alias).get(list_aliases).delete(delete_alias),
        )
        .fallback(api_not_found)
}

/// Fallback for unmatched `/api/*` paths. Without an explicit fallback here, axum
/// inherits the nested router's fallback from the outer router (the static SPA
/// fallback) — meaning requests like `/api/nonexistent` would wrongly return
/// `index.html` instead of a JSON error. API routes must always return JSON 404s.
async fn api_not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorBody {
            error: "not found".to_string(),
        }),
    )
}

/// What the static service falls back to when no file matches the request path.
///
/// A browser navigating a client-side console route must get `index.html` back.
/// An API client must not: handing it a `200 text/html` shell turns a
/// mis-shaped path into a *successful* call whose body then fails to parse,
/// which is strictly worse than a 404 — it can't be told apart from a broken
/// transport. That is how an unencoded `/` inside a worker id surfaced:
/// `GET /workers/{org}/{repo}` is two segments, misses the
/// single-segment `/workers/{id}` route, and lands here.
///
/// [`api_not_found`] already guards the `/api` nest, but the same routes are
/// also merged at the root (where every client actually calls them), and there
/// the router's fallback is this static service. Content negotiation is what
/// covers the root without giving up SPA routing: only a request that asks for
/// HTML gets the shell, everything else gets the same JSON 404 the nest
/// returns. A 404'd asset fetch (`Accept: */*`) now reports itself as missing
/// instead of silently resolving to the shell, too.
fn spa_fallback(console_dir: &std::path::Path) -> axum::routing::MethodRouter {
    let index_path = console_dir.join("index.html");
    axum::routing::any(move |headers: HeaderMap| {
        let index_path = index_path.clone();
        async move {
            let wants_html = wants_html(&headers);
            // Read per request rather than at startup so a console rebuilt
            // under a running server can't serve fresh assets against a stale
            // shell (mismatched asset hashes render as a blank page).
            match (wants_html, tokio::fs::read(&index_path).await) {
                (true, Ok(html)) => (
                    [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    html,
                )
                    .into_response(),
                _ => api_not_found().await.into_response(),
            }
        }
    })
}

/// Whether the caller is a browser navigating, as opposed to an API client.
fn wants_html(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| accept.contains("text/html"))
}

/// Tracks when `docket-core` last handled a request, using a monotonic
/// clock so system-time adjustments never skew the idle calculation.
/// `/status` itself is deliberately excluded from touching this (see
/// `build_router`) — otherwise `docket-core-updater`'s own polling would
/// count as activity and the server would never appear idle.
struct LastRequest(Mutex<Instant>);

impl LastRequest {
    fn new() -> Self {
        Self(Mutex::new(Instant::now()))
    }

    fn touch(&self) {
        *self.0.lock().unwrap() = Instant::now();
    }

    fn idle_seconds(&self) -> u64 {
        self.0.lock().unwrap().elapsed().as_secs()
    }
}

async fn track_idle(
    Extension(last_request): Extension<Arc<LastRequest>>,
    request: Request,
    next: Next,
) -> Response {
    last_request.touch();
    next.run(request).await
}

#[derive(Serialize)]
struct StatusBody {
    version: String,
    idle_seconds: u64,
    read_only: bool,
}

/// Not wrapped by `track_idle` (see `build_router`) — polling this endpoint
/// must never reset the idle clock it reports on.
async fn status_handler(
    Extension(last_request): Extension<Arc<LastRequest>>,
    Extension(read_only): Extension<read_only::ReadOnly>,
) -> Json<StatusBody> {
    Json(StatusBody {
        version: format!("v{}", env!("CARGO_PKG_VERSION")),
        idle_seconds: last_request.idle_seconds(),
        read_only: read_only.message().is_some(),
    })
}

/// `console_dir` (the built docket-console, e.g. `console/dist`) can be missing —
/// `ServeDir`/`ServeFile` defer file I/O to request time, so a missing directory
/// only produces 404s per-request, not a server startup failure.
///
/// Serves without authentication; [`build_router_with_auth`] is the gated form.
#[cfg(test)]
fn build_router(store: Arc<Store>, console_dir: &std::path::Path) -> Router {
    build_router_with_auth(store, console_dir, auth::Auth::default())
}

/// Like [`build_router`], with the API routes behind `auth` (ADR-0026).
///
/// Only the API is gated. `/status`, the console's HTML shell and its assets
/// stay open: they hold no item data, and the console has to load before it
/// can ask for a token.
#[cfg(test)]
fn build_router_with_auth(
    store: Arc<Store>,
    console_dir: &std::path::Path,
    auth: auth::Auth,
) -> Router {
    build_router_with(store, console_dir, auth, read_only::ReadOnly::default())
}

/// The full form: [`build_router_with_auth`], refusing writes when `read_only`
/// says so (ADR-0030).
fn build_router_with(
    store: Arc<Store>,
    console_dir: &std::path::Path,
    auth: auth::Auth,
    read_only: read_only::ReadOnly,
) -> Router {
    let static_service =
        tower_http::services::ServeDir::new(console_dir).fallback(spa_fallback(console_dir));
    let last_request = Arc::new(LastRequest::new());

    // `route_layer`, not `layer`: a path that is no route stays a 404 instead of
    // being refused and counted as an attempted write.
    let gated = || {
        api_routes()
            .route_layer(middleware::from_fn_with_state(
                store.clone(),
                read_only::refuse_writes,
            ))
            .layer(middleware::from_fn(auth::require_token))
    };
    let tracked = Router::new()
        .merge(gated())
        .nest("/api", gated())
        .fallback_service(static_service)
        .layer(middleware::from_fn(track_idle))
        .with_state(store.clone());

    Router::new()
        .route("/status", get(status_handler))
        .merge(tracked)
        .layer(Extension(auth))
        .layer(Extension(read_only))
        .layer(Extension(last_request))
}

/// Wraps [`StoreError`] so this binary crate can implement the foreign
/// `IntoResponse` trait for it (orphan rule — `StoreError` lives in the
/// `docket_core` lib crate).
///
/// Maps onto the HTTP status the M1 completion criteria cares about:
/// `Conflict` (losing a claim race, wrong owner) is `409`, not `500` — a
/// worker retrying `list` and claiming elsewhere depends on being able to
/// tell "someone else got it" apart from "the server is broken".
struct ApiError(StoreError);

impl From<StoreError> for ApiError {
    fn from(err: StoreError) -> Self {
        ApiError(err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            StoreError::NotFound => StatusCode::NOT_FOUND,
            StoreError::Conflict(_) => StatusCode::CONFLICT,
            StoreError::Validation(_) => StatusCode::BAD_REQUEST,
            StoreError::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (
            status,
            Json(ErrorBody {
                error: self.0.to_string(),
            }),
        )
            .into_response()
    }
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

#[derive(Deserialize)]
struct RegisterWorkerRequest {
    id: String,
    #[serde(default)]
    topics: Vec<String>,
}

async fn register_worker(
    State(store): State<Arc<Store>>,
    Json(req): Json<RegisterWorkerRequest>,
) -> Result<Json<docket_core::Worker>, ApiError> {
    Ok(Json(store.register_worker(&req.id, &req.topics)?))
}

/// Fetches one worker by id — 404 if never registered. This is the only
/// way a caller can positively confirm registration: `list_items`'s
/// `topic_scope` filter treats an unregistered worker the same as one with
/// no matching topics (empty result, not an error — see the read/write
/// not-found asymmetry in docs/usage.md §4), so it can't answer "does this
/// worker exist" on its own.
async fn get_worker(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
) -> Result<Json<docket_core::Worker>, ApiError> {
    Ok(Json(store.get_worker(&id)?))
}

#[derive(Deserialize)]
struct CreateItemRequest {
    topic: String,
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    /// Who this item is being worked for — see
    /// [ADR-0011](../../../docs/decisions/ADR-0011-requester-assignee-naming.md).
    #[serde(default)]
    requester: Option<String>,
}

async fn create_item(
    State(store): State<Arc<Store>>,
    Json(req): Json<CreateItemRequest>,
) -> Result<(StatusCode, Json<Item>), ApiError> {
    let item = store.create_item(
        &req.topic,
        &req.title,
        req.body.as_deref(),
        &req.tags,
        req.requester.as_deref(),
    )?;
    Ok((StatusCode::CREATED, Json(item)))
}

#[derive(Deserialize)]
struct ListEventsQuery {
    /// The worker id whose activity feed this is -- required, unlike every
    /// other filter param on this API, because there is no meaningful
    /// unfiltered form of this endpoint (see `Store::list_events`'s doc
    /// comment on the `NotFound`-vs-empty asymmetry with
    /// `topic_scope`/`mine`).
    #[serde(rename = "for")]
    for_worker: Option<String>,
    since: Option<i64>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct ListItemsQuery {
    /// Exact-match topic filter.
    topic: Option<String>,
    state: Option<String>,
    /// A worker id — narrows the list to items whose `assignee` is exactly
    /// this worker, folding both case ([ADR-0021](../../../docs/decisions/ADR-0021-case-insensitive-identity.md))
    /// and any declared alias of it ([ADR-0022](../../../docs/decisions/ADR-0022-identity-alias.md))
    /// into the same identity before comparing. See
    /// [ADR-0011](../../../docs/decisions/ADR-0011-requester-assignee-naming.md).
    assignee: Option<String>,
    /// Exact-match on `requester` — symmetric to `assignee`, above, folding
    /// case and declared aliases the same way.
    requester: Option<String>,
    /// A registered worker's id — narrows the list to items under any topic
    /// that worker is registered for (prefix match, see
    /// [`docket_core::domain::topic_matches_with`]) — this is a topic-jurisdiction
    /// filter, unrelated to who currently holds any given item (that's
    /// `assignee`, above). This is the "discover it via list" step of the M1
    /// completion criteria. Was `owned_by`, split and renamed by ADR-0010.
    /// Both the worker's own topics and the item's topic fold case and
    /// declared aliases before the prefix comparison runs (ADR-0021/ADR-0022).
    topic_scope: Option<String>,
    /// A worker id — narrows the list to items that worker actually holds a
    /// live stake in right now, OR should be looking at because nobody has
    /// claimed it yet within its own topic jurisdiction: it currently holds
    /// the item (`assignee` match), or it filed the item and the item is
    /// sitting in `resolved` waiting on that requester's approval, or the
    /// item is `open` (unclaimed) under a topic this worker is registered
    /// for (same jurisdiction test as `topic_scope`, above — this is the
    /// one case where `mine` *does* consult topic jurisdiction, since an
    /// unclaimed item in your topic has no other owner to be "held" by).
    /// Combines what a caller otherwise has to know to run as three
    /// separate queries and merge themselves.
    /// ANDs with every other filter on this struct, same as `assignee`/
    /// `requester` do individually. Every identity comparison here — the
    /// `assignee` match, the `requester` match, and the topic-jurisdiction
    /// test — folds case and declared aliases the same way `assignee`/
    /// `requester`/`topic_scope` do individually (ADR-0021/ADR-0022).
    mine: Option<String>,
    /// Excludes archived items by default (`None`/`Some(false)`); `Some(true)`
    /// returns only archived items. See ADR-0013.
    #[serde(default)]
    archived: Option<bool>,
    /// Epoch milliseconds. Keeps only items whose `updated_at` is strictly
    /// later -- a poller's delta cursor: pass the newest `updated_at` already
    /// seen and get back just what moved since. A comment, a transition and a
    /// tag change all bump `updated_at`, so a thread that got a reply comes
    /// back; one that did not does not.
    #[serde(default)]
    updated_after: Option<i64>,
    /// Comma-separated item fields to return (`id` is always kept). An unknown name is a 400
    /// that lists the valid ones. See ADR-0029.
    #[serde(default)]
    fields: Option<String>,
    /// Stop adding rows once their serialised JSON would exceed this many characters (the first row
    /// is always returned). Rows held back are reported in `X-Omitted` / `X-Next-Offset`. See ADR-0029.
    #[serde(default)]
    max_chars: Option<usize>,
    /// Full-text match against title+body. Presence of `q` and/or `tag`
    /// routes this request through `Store::search_items` instead of
    /// `Store::list_items` — see the branch below.
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    tag: Vec<String>,
    #[serde(default)]
    tag_match: Option<String>,
    /// Max rows returned, applied after every filter above. Defaults to
    /// `DEFAULT_LIST_LIMIT`, clamped to `[1, MAX_LIST_LIMIT]` regardless of
    /// what the caller passes — see ADR-0014.
    #[serde(default)]
    limit: Option<usize>,
    /// Rows to skip before applying `limit`. Defaults to 0.
    #[serde(default)]
    offset: Option<usize>,
    /// When `true`, every returned item's `body` is `null` regardless of
    /// what's stored — a listing/search caller often doesn't need the full
    /// body of every row, only enough to decide which item (if any) to
    /// fetch in full next via `GET /items/{id}` (unaffected by this flag).
    /// See ADR-0014's "summary mode" re-open trigger.
    #[serde(default)]
    summary: Option<bool>,
    /// `asc` or `desc`, sorting by `updated_at`. Defaults to `desc`
    /// (today's fixed behavior); an unrecognized value also falls back to
    /// `desc` rather than erroring, same as an unrecognized `tag_match`.
    /// See [ADR-0020](../../../docs/decisions/ADR-0020-list-search-order-parameter.md).
    #[serde(default)]
    order: Option<String>,
    /// When `true`, each returned item also resolves its own `related:<id>`
    /// tags (both directions) into a `related` field — the same expansion
    /// `get_item` offers for a single item, applied per row here after
    /// pagination (so the cost is bounded by `limit`, not the unpaged
    /// total). Defaults to `false` (byte-identical response to before, no
    /// `related` key on any item).
    #[serde(default)]
    expand_related: Option<bool>,
}

/// See ADR-0014: keeps a single-topic or unfiltered query well under the
/// MCP tool-output token cap that motivated this without a caller having to
/// know to ask for a bound.
const DEFAULT_LIST_LIMIT: usize = 50;
/// However large a caller's explicit `limit` is, the response still can't
/// reproduce the original unbounded-response failure by accident.
const MAX_LIST_LIMIT: usize = 200;

/// No repeated keys on this endpoint, so the plain `axum::extract::Query`
/// (unlike `list_items`, just below) is enough.
async fn list_events(
    State(store): State<Arc<Store>>,
    Query(q): Query<ListEventsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let for_worker = q
        .for_worker
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ApiError(StoreError::Validation("for is required".to_string())))?;
    let since = q.since.unwrap_or(0);
    let limit = q.limit.unwrap_or(DEFAULT_LIST_LIMIT).min(MAX_LIST_LIMIT);
    let (events, cursor) = store.list_events(&for_worker, since, limit)?;
    Ok(Json(
        serde_json::json!({"events": events, "cursor": cursor}),
    ))
}

/// Uses `axum_extra`'s `Query` rather than `axum::extract::Query`: only the
/// former decodes repeated keys (`?tag=a&tag=b`) into a `Vec`, which the
/// plain extractor rejects with a 400.
/// Item keys a caller may name in `fields` (ADR-0029).
const ITEM_FIELDS: &[&str] = &[
    "id",
    "seq",
    "topic",
    "title",
    "body",
    "state",
    "resolution",
    "requester",
    "assignee",
    "turn",
    "open",
    "archived_at",
    "tags",
    "created_at",
    "updated_at",
    "state_since",
    "related",
];

async fn list_items(
    State(store): State<Arc<Store>>,
    ExtraQuery(q): ExtraQuery<ListItemsQuery>,
) -> Result<Response, ApiError> {
    let limit = q
        .limit
        .unwrap_or(DEFAULT_LIST_LIMIT)
        .clamp(1, MAX_LIST_LIMIT);
    let offset = q.offset.unwrap_or(0);
    let fields = q
        .fields
        .as_deref()
        .map(docket_core::shape::parse_fields)
        .unwrap_or_default();
    docket_core::shape::check_fields(&fields, ITEM_FIELDS)
        .map_err(|msg| ApiError(StoreError::Validation(msg)))?;
    let state = q.state.as_deref().and_then(ItemState::parse);
    let order = q
        .order
        .as_deref()
        .and_then(docket_core::domain::SortOrder::parse)
        .unwrap_or_default();
    let items = if q.q.is_some() || !q.tag.is_empty() {
        let tag_match = q
            .tag_match
            .as_deref()
            .and_then(docket_core::domain::TagMatch::parse)
            .unwrap_or(docket_core::domain::TagMatch::Any);
        store.search_items(
            q.topic.as_deref(),
            state,
            &q.tag,
            tag_match,
            q.q.as_deref(),
            q.archived,
            order,
        )?
    } else {
        store.list_items(q.topic.as_deref(), state, q.archived, order)?
    };
    let items: Vec<Item> = match q.updated_after {
        Some(after) => items
            .into_iter()
            .filter(|item| item.updated_at > after)
            .collect(),
        None => items,
    };
    // Loaded once, before the filter chain, so declaring an alias applies
    // retroactively to every comparison below without rewriting any row —
    // see ADR-0021 and the folding comparisons it introduced.
    let aliases = store.alias_map()?;
    let items = match q.topic_scope {
        Some(worker_id) => {
            // An unregistered worker id is treated as "owns no topics", not
            // a 404 — this is a read filter, and every other list_items
            // filter (topic/assignee/requester) answers a non-matching
            // value with an empty result, never an error (see docs/usage.md
            // §4's read/write not-found asymmetry).
            let topics = match store.get_worker(&worker_id) {
                Ok(worker) => worker.topics,
                Err(StoreError::NotFound) => Vec::new(),
                Err(e) => return Err(e.into()),
            };
            items
                .into_iter()
                .filter(|item| {
                    topics
                        .iter()
                        .any(|owned| topic_matches_with(&aliases, owned, &item.topic))
                })
                .collect()
        }
        None => items,
    };
    // Identity comparisons fold case here and everywhere else — see ADR-0021.
    // These filters live in Rust, over rows SQL already returned, which is why
    // a column collation could not have covered them.
    let items = match q.assignee {
        Some(worker_id) => items
            .into_iter()
            .filter(|item| identity_eq_opt_with(&aliases, item.assignee.as_deref(), &worker_id))
            .collect(),
        None => items,
    };
    let items: Vec<Item> = match q.requester {
        Some(requester) => items
            .into_iter()
            .filter(|item| identity_eq_opt_with(&aliases, item.requester.as_deref(), &requester))
            .collect(),
        None => items,
    };
    let items: Vec<Item> = match q.mine {
        Some(worker_id) => {
            // Same not-found-is-empty treatment as `topic_scope`, above — an
            // unregistered worker simply has no topics to match against.
            let topics = match store.get_worker(&worker_id) {
                Ok(worker) => worker.topics,
                Err(StoreError::NotFound) => Vec::new(),
                Err(e) => return Err(e.into()),
            };
            // `mine` is the inbox, not the history: a closed item needs nothing
            // from the worker, and keeping it here made every poll re-read all the
            // work ever finished. Asking for `state=closed` by name still gets it.
            let closed_asked = state == Some(ItemState::Closed);
            items
                .into_iter()
                .filter(|item| {
                    (identity_eq_opt_with(&aliases, item.assignee.as_deref(), &worker_id)
                        && (item.state != ItemState::Closed || closed_asked))
                        || (identity_eq_opt_with(&aliases, item.requester.as_deref(), &worker_id)
                            && item.state == ItemState::Resolved)
                        || (item.state == ItemState::Open
                            && item.assignee.is_none()
                            && topics
                                .iter()
                                .any(|owned| topic_matches_with(&aliases, owned, &item.topic)))
                })
                .collect()
        }
        None => items,
    };
    // Applied last, after every filter above — a SQL-level LIMIT would be
    // computed against the pre-filter row set and could under-fill or empty
    // a page even when more matching rows exist (ADR-0014).
    let total = items.len();
    let mut items: Vec<Item> = items.into_iter().skip(offset).take(limit).collect();
    if q.summary.unwrap_or(false) {
        for item in &mut items {
            item.body = None;
        }
    }
    let expand_related = q.expand_related.unwrap_or(false);
    let items: Vec<ItemWithRelated> = items
        .into_iter()
        .map(|item| -> Result<ItemWithRelated, StoreError> {
            let related = if expand_related {
                Some(store.related_items(&item.id)?)
            } else {
                None
            };
            Ok(ItemWithRelated { item, related })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    let mut headers = HeaderMap::new();
    headers.insert(
        "X-Total-Count",
        HeaderValue::from_str(&total.to_string()).expect("a decimal count is always ASCII"),
    );
    headers.insert("X-Shaped", HeaderValue::from_static("1"));
    // Shaping is only paid for (and only reorders keys) when a caller asked for it.
    if fields.is_empty() && q.max_chars.is_none() {
        set_read_headers(&mut headers, total, offset, items.len());
        return Ok((headers, Json(items)).into_response());
    }
    let rows: Vec<serde_json::Value> = items
        .iter()
        .map(|i| serde_json::to_value(i).expect("an item serialises"))
        .collect();
    let rows = docket_core::shape::project(rows, &fields, &["id"]);
    let (rows, _) = docket_core::shape::within(rows, q.max_chars);
    set_read_headers(&mut headers, total, offset, rows.len());
    Ok((headers, Json(serde_json::Value::Array(rows))).into_response())
}

/// `X-Omitted` (matching rows not in this answer) and `X-Next-Offset` (where to continue), sent only
/// when something was held back (ADR-0029).
fn set_read_headers(headers: &mut HeaderMap, total: usize, offset: usize, kept: usize) {
    let omitted = total.saturating_sub(offset + kept);
    if omitted > 0 {
        headers.insert(
            "X-Omitted",
            HeaderValue::from_str(&omitted.to_string()).expect("a decimal count is always ASCII"),
        );
        headers.insert(
            "X-Next-Offset",
            HeaderValue::from_str(&(offset + kept).to_string())
                .expect("a decimal count is always ASCII"),
        );
    }
}

#[derive(Deserialize)]
struct GetItemQuery {
    /// When `true`, also resolves the item's `related:<id>` tags (both
    /// directions) into a `related` field.
    /// Defaults to `false`, in which case the response is byte-identical to
    /// today's (no `related` key at all, not even an empty array).
    #[serde(default)]
    expand_related: Option<bool>,
}

/// Wraps `Item` so `related` is only ever present in the response when
/// asked for (`skip_serializing_if`) — a request that doesn't set
/// `expand_related` gets a byte-identical response to before this wrapper
/// existed, since `Item` itself never gained this field. Used by `get_item`
/// and, per-row after pagination, by `list_items`/`search_items`
/// (`ListItemsQuery::expand_related`) — every other route returning `Item`
/// (create/claim/...) is unaffected.
#[derive(Serialize)]
struct ItemWithRelated {
    #[serde(flatten)]
    item: Item,
    #[serde(skip_serializing_if = "Option::is_none")]
    related: Option<Vec<docket_core::domain::RelatedItemRef>>,
}

/// `/items/{id}` is the URL people paste — into a comment, a handoff, a chat —
/// and it accepts the short `seq` alias (`/items/83`). A browser following
/// one is a person who wants the item, not its JSON, so a request that asks
/// for HTML is sent to the console's detail view instead. Every other caller
/// gets the JSON as before; content negotiation draws the same line
/// `spa_fallback` does.
async fn get_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Query(q): Query<GetItemQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let item = store.get_item(&id)?;
    if wants_html(&headers) {
        return Ok(axum::response::Redirect::to(&format!("/?item={}", item.seq)).into_response());
    }
    let related = if q.expand_related.unwrap_or(false) {
        Some(store.related_items(&item.id)?)
    } else {
        None
    };
    Ok(Json(ItemWithRelated { item, related }).into_response())
}

#[derive(Deserialize)]
struct UpdateItemRequest {
    /// Corrects `requester` on an existing item. `requester` is normally set
    /// once at creation (ADR-0010); this covers both an item that never got
    /// one and one whose identity drifted (ADR-0019). Optional so a caller
    /// can patch `topic` alone, but at least one of the two must be given —
    /// see `update_item`.
    #[serde(default)]
    requester: Option<String>,
    /// Corrects `topic` on an existing item — the item-level counterpart to
    /// an alias (ADR-0022): an alias is for a spelling people actually use,
    /// declaring one for a one-off typo would make the typo permanent
    /// schema. Editing `title`/`body` post-creation is still a separate,
    /// not-yet-built gap (see ROADMAP.md).
    #[serde(default)]
    topic: Option<String>,
    /// Corrects `assignee` on an existing item — reassignment only, the
    /// item-level counterpart to `requester`. There is no way to clear it
    /// through this field (it is a plain `String`, not nullable):
    /// unassigning an item is `reopen_item`'s job,
    /// not this one's.
    #[serde(default)]
    assignee: Option<String>,
    /// Who made the correction, recorded on the lifecycle comment the change
    /// writes. Optional here and defaulting to `"unknown"`, the same treatment
    /// `POST /items/{id}/comments` gives a direct HTTP caller — `docket-mcp`
    /// requires it be resolvable at its own layer instead.
    #[serde(default)]
    author: Option<String>,
}

/// When more than one of `requester`/`topic`/`assignee` are given, they are
/// applied in sequence — declaration order above — not as a single
/// transaction spanning all of them: if a later field then fails validation,
/// the earlier ones have already been committed and the caller gets a flat
/// `400` with no mention of that; a `GET` on the item is the only way to see
/// what landed.
async fn update_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Json(req): Json<UpdateItemRequest>,
) -> Result<Json<Item>, ApiError> {
    if req.requester.is_none() && req.topic.is_none() && req.assignee.is_none() {
        return Err(ApiError(StoreError::Validation(
            "PATCH /items/{id} requires at least one of requester, topic, or assignee".to_string(),
        )));
    }
    let author = req.author.as_deref().unwrap_or("unknown");
    // Applied in declaration order — requester, then topic, then assignee.
    // Each call is its own atomic store operation (mutex-guarded
    // transaction), so a failure on a later one leaves the earlier
    // correction(s) durably applied rather than reverted, exactly as if the
    // caller had issued separate PATCH requests; the error response names
    // the field that failed, so the caller is never left guessing which one
    // that was.
    let mut item = None;
    if let Some(requester) = req.requester.as_deref() {
        item = Some(store.set_item_requester(&id, author, requester)?);
    }
    if let Some(topic) = req.topic.as_deref() {
        item = Some(store.set_item_topic(&id, author, topic)?);
    }
    if let Some(assignee) = req.assignee.as_deref() {
        item = Some(store.set_item_assignee(&id, author, assignee)?);
    }
    Ok(Json(item.expect(
        "validated above that requester, topic, or assignee is present",
    )))
}

#[derive(Deserialize)]
struct WorkerScopedRequest {
    worker_id: String,
}

async fn claim_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Json(req): Json<WorkerScopedRequest>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(store.claim_item(&id, &req.worker_id)?))
}

#[derive(Deserialize)]
struct SubmitItemRequest {
    worker_id: String,
    /// Optional note recorded as a lifecycle comment with the transition —
    /// what the assignee is handing back, when that isn't just "done". See
    /// ADR-0010's 2026-09-08 update.
    #[serde(default)]
    reason: Option<String>,
}

async fn submit_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Json(req): Json<SubmitItemRequest>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(store.submit_item(
        &id,
        &req.worker_id,
        req.reason.as_deref(),
    )?))
}

#[derive(Deserialize)]
struct AuthoredRequest {
    #[serde(default = "default_comment_author")]
    author: String,
}

/// The four closing operations take an optional body: `author` has a serde
/// default, but `Json<T>` alone rejects a request with no `Content-Type`
/// header with `415` *before* serde ever runs — which broke every bodiless
/// caller. `Option<Json<T>>` uses axum's `OptionalFromRequest` impl, which
/// yields `None` when `Content-Type` is absent entirely (a *wrong*
/// content-type is still a `415`), so an omitted body lands on the same
/// `"unknown"` default an omitted `author` field would. See ADR-0012's
/// "defaults to `"unknown"` if omitted, no hard failure".
fn authored_by(body: Option<Json<AuthoredRequest>>) -> String {
    body.map(|Json(req)| req.author)
        .unwrap_or_else(default_comment_author)
}

async fn approve_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    body: Option<Json<AuthoredRequest>>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(store.approve_item(&id, &authored_by(body))?))
}

async fn remove_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    body: Option<Json<AuthoredRequest>>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(store.remove_item(&id, &authored_by(body))?))
}

/// Unlike the other four admin closes, `merge` has a required field — a
/// `resolution = duplicate` with no reference to what it duplicates is
/// exactly the traceability gap this exists to close, so this can't be
/// bodiless the way `AuthoredRequest`-based ops are. See ADR-0015.
#[derive(Deserialize)]
struct MergeRequest {
    duplicate_of_id: String,
    #[serde(default = "default_comment_author")]
    author: String,
}

async fn merge_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Json(req): Json<MergeRequest>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(store.merge_item(
        &id,
        &req.duplicate_of_id,
        &req.author,
    )?))
}

async fn force_close_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    body: Option<Json<AuthoredRequest>>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(store.force_close_item(&id, &authored_by(body))?))
}

async fn force_approve_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    body: Option<Json<AuthoredRequest>>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(store.force_approve_item(&id, &authored_by(body))?))
}

#[derive(Deserialize)]
struct ReasonedRequest {
    #[serde(default = "default_comment_author")]
    author: String,
    reason: String,
}

async fn reject_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Json(req): Json<ReasonedRequest>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(store.reject_item(&id, &req.author, &req.reason)?))
}

async fn reopen_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Json(req): Json<ReasonedRequest>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(store.reopen_item(&id, &req.author, &req.reason)?))
}

async fn block_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Json(req): Json<ReasonedRequest>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(store.block_item(&id, &req.author, &req.reason)?))
}

async fn defer_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Json(req): Json<ReasonedRequest>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(store.defer_item(&id, &req.author, &req.reason)?))
}

async fn archive_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
) -> Result<Json<Item>, ApiError> {
    Ok(Json(store.archive_item(&id)?))
}

async fn delete_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    store.delete_item(&id)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct TagsRequest {
    tags: Vec<String>,
}

async fn add_item_tags(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Json(req): Json<TagsRequest>,
) -> Result<Json<Vec<String>>, ApiError> {
    Ok(Json(store.add_tags(&id, &req.tags)?))
}

async fn remove_item_tags(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Json(req): Json<TagsRequest>,
) -> Result<Json<Vec<String>>, ApiError> {
    Ok(Json(store.remove_tags(&id, &req.tags)?))
}

/// Who tried to write while the server was read-only, by day (ADR-0030).
async fn refused_writes(
    State(store): State<Arc<Store>>,
) -> Result<Json<docket_core::domain::RefusedWrites>, ApiError> {
    Ok(Json(store.refused_writes()?))
}

#[derive(Deserialize)]
struct ListTagsQuery {
    topic: Option<String>,
}

async fn list_tags(
    State(store): State<Arc<Store>>,
    Query(q): Query<ListTagsQuery>,
) -> Result<Json<Vec<docket_core::domain::TagCount>>, ApiError> {
    Ok(Json(store.list_tags(q.topic.as_deref())?))
}

/// ADR-0029 on the whole-table listings: narrow by name, cap the rows. No default cap here -- the console
/// and older callers read the whole table; an adapter that serves agents passes its own `limit`.
#[derive(Deserialize)]
struct TableQuery {
    /// Case-insensitive substring of the name or a declared alias.
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

/// Serialises a whole table, narrowed and capped per `query`, with the read-contract headers.
fn table_response<T: Serialize>(rows: Vec<T>, query: &TableQuery, name_keys: &[&str]) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert("X-Shaped", HeaderValue::from_static("1"));
    if query.q.is_none() && query.limit.is_none() {
        headers.insert(
            "X-Total-Count",
            HeaderValue::from_str(&rows.len().to_string())
                .expect("a decimal count is always ASCII"),
        );
        return (headers, Json(rows)).into_response();
    }
    let values: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| serde_json::to_value(r).expect("a row serialises"))
        .collect();
    let (kept, total, omitted) =
        docket_core::shape::narrow_table(values, query.q.as_deref(), query.limit, name_keys);
    headers.insert(
        "X-Total-Count",
        HeaderValue::from_str(&total.to_string()).expect("a decimal count is always ASCII"),
    );
    if omitted > 0 {
        headers.insert(
            "X-Omitted",
            HeaderValue::from_str(&omitted.to_string()).expect("a decimal count is always ASCII"),
        );
    }
    (headers, Json(kept)).into_response()
}

async fn list_topics(
    State(store): State<Arc<Store>>,
    Query(q): Query<TableQuery>,
) -> Result<Response, ApiError> {
    Ok(table_response(store.list_topics()?, &q, &["topic"]))
}

#[derive(Deserialize)]
struct TopicCandidatesQuery {
    topic: String,
}

#[derive(Serialize)]
struct TopicCandidatesResponse {
    /// No registered worker's topics match the given one. A mistargeted topic
    /// is nearly always unserved, which is what makes this a high-signal
    /// condition without any similarity scoring.
    unserved: bool,
    candidates: Vec<String>,
    /// Registered workers covering the topic, and the part of them registered
    /// for it itself — the same pair `GET /topics` reports per row, here for a
    /// topic that may have no items yet. A served topic with an empty
    /// `owned_by_exact` is reached only by broad prefix registrations.
    owned_by: Vec<String>,
    owned_by_exact: Vec<String>,
}

/// Advisory only — nothing here rejects or rewrites a topic. Kept a separate
/// read instead of a field on `POST /items` so the item wire shape stays
/// unchanged for `docket-console` and `docket-cc`, and so an owner can ask the
/// same question later about a topic already filed against.
async fn topic_candidates(
    State(store): State<Arc<Store>>,
    Query(q): Query<TopicCandidatesQuery>,
) -> Result<Json<TopicCandidatesResponse>, ApiError> {
    let unserved = !store.topic_is_served(&q.topic)?;
    let candidates = store.topic_candidates(&q.topic)?;
    let (owned_by, owned_by_exact) = store.topic_owners(&q.topic)?;
    Ok(Json(TopicCandidatesResponse {
        unserved,
        candidates,
        owned_by,
        owned_by_exact,
    }))
}

/// The identity-class counterpart of `GET /topics`: every spelling in use
/// across `requester`, `assignee`, `topic` and registered `worker id`, which
/// ADR-0022 made one namespace. Reading the list is how an owner finds a
/// spelling that drifted, since nothing else reports one
/// ([ADR-0025](../../../docs/decisions/ADR-0025-identity-enumeration-and-drift.md)).
async fn list_identities(
    State(store): State<Arc<Store>>,
    Query(q): Query<TableQuery>,
) -> Result<Response, ApiError> {
    Ok(table_response(store.list_identities()?, &q, &["identity"]))
}

#[derive(Deserialize)]
struct IdentityCandidatesQuery {
    identity: String,
}

#[derive(Serialize)]
struct IdentityCandidatesResponse {
    /// Echoed back so a caller holding several of these responses can tell
    /// which spelling each one answered for, without tracking the request.
    identity: String,
    /// The queried spelling is a bare leaf with no `/` scope — the
    /// direction a real drift runs in (a short form written where the
    /// scoped form is established). Carried here so a caller can gate on it
    /// without re-deriving segment structure; this is *not* an `unserved`
    /// analogue, which would have no truthful value for a party identity.
    unscoped: bool,
    candidates: Vec<String>,
}

/// Advisory only, exactly like `/topics/candidates` -- nothing here rejects
/// or rewrites anything. Unlike that endpoint there is no `unserved` field:
/// being registered is not evidence a party identity is correctly spelled
/// (a `requester` is never registered at all), so there is nothing truthful
/// to put there. See `Store::identity_candidates`.
async fn identity_candidates(
    State(store): State<Arc<Store>>,
    Query(q): Query<IdentityCandidatesQuery>,
) -> Result<Json<IdentityCandidatesResponse>, ApiError> {
    let unscoped = store.identity_is_unscoped(&q.identity)?;
    let candidates = store.identity_candidates(&q.identity)?;
    Ok(Json(IdentityCandidatesResponse {
        identity: q.identity,
        unscoped,
        candidates,
    }))
}

#[derive(Deserialize)]
struct PutAliasRequest {
    alias: String,
    canonical: String,
}

/// Declares one identity's alternate spelling. **Deliberately not an MCP
/// tool**: it changes who may approve or reject items under that identity
/// (ADR-0019 as amended by ADR-0022), which is an admin judgment about item
/// disposition, not something a worker decides for itself — the same reasoning
/// that keeps `PATCH /items/{id}` off MCP. See the MCP-exposure rule in
/// docs/architecture.md.
async fn put_alias(
    State(store): State<Arc<Store>>,
    Json(req): Json<PutAliasRequest>,
) -> Result<(StatusCode, Json<docket_core::domain::Alias>), ApiError> {
    let alias = store.put_alias(&req.alias, &req.canonical)?;
    Ok((StatusCode::CREATED, Json(alias)))
}

#[derive(Deserialize)]
struct ListAliasesQuery {
    #[serde(default)]
    canonical: Option<String>,
}

async fn list_aliases(
    State(store): State<Arc<Store>>,
    Query(q): Query<ListAliasesQuery>,
) -> Result<Json<Vec<docket_core::domain::Alias>>, ApiError> {
    Ok(Json(store.list_aliases(q.canonical.as_deref())?))
}

#[derive(Deserialize)]
struct DeleteAliasQuery {
    alias: String,
}

/// Takes the alias as a **query parameter, not a path segment**: an alias is
/// `org/repo`-shaped, and an unencoded `/` splits a single-segment path route
/// so it never matches at all — the failure `GET /workers/{id}` shipped with.
async fn delete_alias(
    State(store): State<Arc<Store>>,
    Query(q): Query<DeleteAliasQuery>,
) -> Result<StatusCode, ApiError> {
    store.delete_alias(&q.alias)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct AddCommentRequest {
    /// Defaults to `"unknown"` if omitted — every comment needs an author
    /// for the thread to be legible, but the design doc doesn't require
    /// the caller to be a registered worker.
    #[serde(default = "default_comment_author")]
    author: String,
    body: String,
}

fn default_comment_author() -> String {
    "unknown".to_string()
}

async fn add_comment(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Json(req): Json<AddCommentRequest>,
) -> Result<(StatusCode, Json<docket_core::domain::Comment>), ApiError> {
    let comment = store.add_comment(&id, &req.author, &req.body)?;
    Ok((StatusCode::CREATED, Json(comment)))
}

/// Where to start and how much to read of a comment thread (ADR-0029).
#[derive(Deserialize)]
struct ListCommentsQuery {
    /// Epoch milliseconds: only comments written strictly after it.
    #[serde(default)]
    since: Option<i64>,
    /// A comment `seq`: only comments numbered after it. The exact cursor -- a
    /// reader resumes from the last `seq` it saw, which a millisecond time
    /// cannot promise when two comments share one (ADR-0028).
    #[serde(default)]
    after: Option<i64>,
    /// Only the newest N (after `since` and `after`, if given).
    #[serde(default)]
    tail: Option<usize>,
    /// A character budget over the returned comments' JSON, spent newest-first; the newest is always
    /// returned.
    #[serde(default)]
    max_chars: Option<usize>,
}

/// What reading a thread needs to know about a row, whichever kind of comment it is.
trait ThreadRow: Serialize + Clone {
    fn written_at(&self) -> i64;
    fn seq(&self) -> i64;
}

impl ThreadRow for docket_core::domain::Comment {
    fn written_at(&self) -> i64 {
        self.created_at
    }
    fn seq(&self) -> i64 {
        self.seq
    }
}

impl ThreadRow for docket_core::domain::TopicComment {
    fn written_at(&self) -> i64 {
        self.created_at
    }
    fn seq(&self) -> i64 {
        self.seq
    }
}

/// Shapes a thread read (ADR-0029): the same `since` / `after` / `tail` / `max_chars` and the same
/// `X-Shaped` / `X-Total-Count` / `X-Omitted` headers for an item's comments and a topic's.
fn shape_thread<T: ThreadRow>(all: Vec<T>, q: &ListCommentsQuery) -> Response {
    let total = all.len();
    let mut headers = HeaderMap::new();
    headers.insert("X-Shaped", HeaderValue::from_static("1"));
    headers.insert(
        "X-Total-Count",
        HeaderValue::from_str(&total.to_string()).expect("a decimal count is always ASCII"),
    );
    if q.since.is_none() && q.after.is_none() && q.tail.is_none() && q.max_chars.is_none() {
        return (headers, Json(all)).into_response();
    }
    let mut kept: Vec<T> = all
        .into_iter()
        .filter(|c| q.since.is_none_or(|s| c.written_at() > s))
        .filter(|c| q.after.is_none_or(|a| c.seq() > a))
        .collect();
    if let Some(n) = q.tail {
        let drop = kept.len().saturating_sub(n);
        kept.drain(..drop);
    }
    let kept = match q.max_chars {
        None => kept,
        Some(budget) => {
            // Newest first: the latest comments are the ones a reader needs, so the
            // budget is spent from the end.
            let rows: Vec<serde_json::Value> = kept
                .iter()
                .rev()
                .map(|c| serde_json::to_value(c).expect("a comment serialises"))
                .collect();
            let (within, _) = docket_core::shape::within(rows, Some(budget));
            let n = within.len();
            kept[kept.len() - n..].to_vec()
        }
    };
    let omitted = total - kept.len();
    if omitted > 0 {
        headers.insert(
            "X-Omitted",
            HeaderValue::from_str(&omitted.to_string()).expect("a decimal count is always ASCII"),
        );
    }
    (headers, Json(kept)).into_response()
}

async fn list_comments(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    Query(q): Query<ListCommentsQuery>,
) -> Result<Response, ApiError> {
    Ok(shape_thread(store.list_comments(&id)?, &q))
}

#[derive(Deserialize)]
struct AddTopicCommentRequest {
    topic: String,
    #[serde(default = "default_comment_author")]
    author: String,
    body: String,
}

async fn add_topic_comment(
    State(store): State<Arc<Store>>,
    Json(req): Json<AddTopicCommentRequest>,
) -> Result<(StatusCode, Json<docket_core::domain::TopicComment>), ApiError> {
    let comment = store.add_topic_comment(&req.topic, &req.author, &req.body)?;
    Ok((StatusCode::CREATED, Json(comment)))
}

/// `ListCommentsQuery` plus the topic. The shaping fields are repeated rather than flattened in:
/// `serde(flatten)` reads a urlencoded number back as a string and rejects it.
#[derive(Deserialize)]
struct ListTopicCommentsQuery {
    topic: Option<String>,
    #[serde(default)]
    since: Option<i64>,
    #[serde(default)]
    after: Option<i64>,
    #[serde(default)]
    tail: Option<usize>,
    #[serde(default)]
    max_chars: Option<usize>,
}

async fn list_topic_comments(
    State(store): State<Arc<Store>>,
    Query(q): Query<ListTopicCommentsQuery>,
) -> Result<Response, ApiError> {
    let topic = q
        .topic
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| ApiError(StoreError::Validation("topic is required".to_string())))?;
    let shape = ListCommentsQuery {
        since: q.since,
        after: q.after,
        tail: q.tail,
        max_chars: q.max_chars,
    };
    Ok(shape_thread(store.list_topic_comments(&topic)?, &shape))
}

#[derive(Deserialize)]
struct RedactItemRequest {
    #[serde(default = "default_comment_author")]
    author: String,
    /// Also redact `title`, not just `body`. Defaults to `false` — `title`
    /// is what every list view renders, so it is touched only when it
    /// itself carries the leak, not by default. See ADR-0023.
    #[serde(default)]
    title: bool,
}

/// HTTP/console-only — deliberately has no MCP tool. Redaction is
/// irreversible (the value it overwrites is gone, not archived), which puts
/// it in the same MCP-exposure bucket as `remove`/`delete` per
/// `docs/architecture.md`'s exposure rule, not the worker-callable bucket
/// `set_item_requester`/`set_item_assignee` are in.
async fn redact_item(
    State(store): State<Arc<Store>>,
    Path(id): Path<String>,
    body: Option<Json<RedactItemRequest>>,
) -> Result<Json<Item>, ApiError> {
    let (author, title) = match body {
        Some(Json(req)) => (req.author, req.title),
        None => (default_comment_author(), false),
    };
    Ok(Json(store.redact_item(&id, &author, title)?))
}

#[derive(Deserialize)]
struct RedactCommentRequest {
    #[serde(default = "default_comment_author")]
    author: String,
}

#[derive(Deserialize)]
struct RedactTopicCommentRequest {
    topic: String,
    #[serde(default = "default_comment_author")]
    author: String,
}

/// HTTP/console-only, same reasoning as `redact_comment` below. The comment is
/// named by its own topic (in the body: a topic contains `/`).
async fn redact_topic_comment(
    State(store): State<Arc<Store>>,
    Path(comment_id): Path<String>,
    Json(req): Json<RedactTopicCommentRequest>,
) -> Result<Json<docket_core::domain::TopicComment>, ApiError> {
    Ok(Json(store.redact_topic_comment(
        &req.topic,
        &comment_id,
        &req.author,
    )?))
}

/// HTTP/console-only, same reasoning as `redact_item` above — no MCP tool.
async fn redact_comment(
    State(store): State<Arc<Store>>,
    Path((id, comment_id)): Path<(String, String)>,
    body: Option<Json<RedactCommentRequest>>,
) -> Result<Json<docket_core::domain::Comment>, ApiError> {
    let author = match body {
        Some(Json(req)) => req.author,
        None => default_comment_author(),
    };
    Ok(Json(store.redact_comment(&id, &comment_id, &author)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::path::PathBuf;
    use tower::ServiceExt;

    fn test_app() -> Router {
        build_router(
            Arc::new(Store::open(":memory:").expect("in-memory store opens")),
            std::path::Path::new("/nonexistent-console-dir-for-tests"),
        )
    }

    async fn json_body(response: Response) -> serde_json::Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).expect("response body is valid JSON")
    }

    fn json_request(method: &str, uri: &str, body: serde_json::Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn get_events_returns_a_cursor_and_folds_relevant_activity() {
        let app = test_app();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/workers",
                serde_json::json!({"id": "acme/bot", "topics": ["acme/widget"]}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "acme/widget", "title": "t1"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let created = json_body(resp).await;
        let item_id = created["id"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/events?for=acme/bot&since=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        let events = body["events"].as_array().unwrap();
        assert!(events.iter().any(|e| e["item_id"] == item_id));
        let cursor = body["cursor"].as_i64().unwrap();
        assert!(cursor > 0);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/events?for=acme/bot&since={cursor}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body2 = json_body(resp).await;
        assert!(body2["events"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn get_events_missing_for_is_400() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/events?since=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn get_events_unregistered_worker_is_404() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/events?for=acme/never-seen&since=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// The M1 completion criterion, end to end through the router: create,
    /// discover via ownership-scoped list, claim, submit, approve.
    #[tokio::test]
    async fn full_lifecycle_through_http() {
        let app = test_app();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let item = json_body(resp).await;
        let id = item["id"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/workers",
                serde_json::json!({"id": "w1", "topics": ["iyulab"]}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?topic_scope=w1&state=open")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let listed = json_body(resp).await;
        assert_eq!(listed.as_array().unwrap().len(), 1);

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/claim"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/submit"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["state"], "resolved");

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/approve"),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let closed = json_body(resp).await;
        assert_eq!(closed["state"], "closed");
        assert_eq!(closed["resolution"], "done");
    }

    /// `requester` round-trips from creation, `assignee` is set by claim,
    /// and `turn` tracks each state transition — see
    /// [ADR-0011](../../../docs/decisions/ADR-0011-requester-assignee-naming.md).
    #[tokio::test]
    async fn requester_assignee_turn_track_the_lifecycle_over_http() {
        let app = test_app();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t", "requester": "reporter-1"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let item = json_body(resp).await;
        let id = item["id"].as_str().unwrap().to_string();
        assert_eq!(item["requester"], "reporter-1");
        assert_eq!(item["assignee"], serde_json::Value::Null);
        assert_eq!(item["turn"], "assignee");

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/claim"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let claimed = json_body(resp).await;
        assert_eq!(claimed["requester"], "reporter-1");
        assert_eq!(claimed["assignee"], "w1");
        assert_eq!(claimed["turn"], "assignee");

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/submit"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["turn"], "requester");

        // ADR-0019: approve must come from the item's requester once one is
        // set — an omitted `author` (defaulting to "unknown") would now
        // conflict against "reporter-1".
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/approve"),
                serde_json::json!({"author": "reporter-1"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["turn"], serde_json::Value::Null);
    }

    /// `assignee` matches exactly against the item's assignee field;
    /// `topic_scope` (the old `owned_by` behavior) matches by the worker's
    /// registered topics instead — the two must stay independent, see
    /// [ADR-0011](../../../docs/decisions/ADR-0011-requester-assignee-naming.md).
    #[tokio::test]
    async fn assignee_filter_matches_assignee_not_topic_scope() {
        let app = test_app();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/workers",
                serde_json::json!({"id": "w1", "topics": ["iyulab"]}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        // w1 is registered for the item's topic, but hasn't claimed it —
        // `assignee=w1` must not match on topic jurisdiction alone.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?assignee=w1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(json_body(resp).await.as_array().unwrap().len(), 0);

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/claim"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?assignee=w1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let listed = json_body(resp).await;
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["id"], id);
    }

    /// `requester` is symmetric to `assignee` (above) — exact match against
    /// the requester field, unaffected by claim/assignment.
    #[tokio::test]
    async fn requester_filter_matches_requester_exactly() {
        let app = test_app();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t", "requester": "reporter-a"}),
            ))
            .await
            .unwrap();
        let id_a = json_body(resp).await["id"].as_str().unwrap().to_string();

        app.clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t", "requester": "reporter-b"}),
            ))
            .await
            .unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?requester=reporter-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let listed = json_body(resp).await;
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["id"], id_a);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/items?requester=nobody-filed-anything-here")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(json_body(resp).await.as_array().unwrap().len(), 0);
    }

    /// An identity with two physical `workers` rows (a bare
    /// spelling and a scoped one, linked by an alias only afterwards) must read
    /// as ONE worker owning the union of their topics. The inbox answered from
    /// whichever row the lookup returned first, so four unclaimed `open`
    /// requests sat in the worker's own topic while `mine` and `topic_scope`
    /// showed none.
    #[tokio::test]
    async fn mine_and_topic_scope_see_the_topics_of_every_row_of_an_identity() {
        let app = test_app();
        for (id, topic) in [
            ("widget-bot", "acme/kit"),
            ("acme/widget-bot", "acme/gadgets"),
        ] {
            let resp = app
                .clone()
                .oneshot(json_request(
                    "POST",
                    "/workers",
                    serde_json::json!({"id": id, "topics": [topic]}),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/aliases",
                serde_json::json!({
                    "alias": "widget-bot",
                    "canonical": "acme/widget-bot",
                }),
            ))
            .await
            .unwrap();
        assert!(
            resp.status().is_success(),
            "alias declared: {}",
            resp.status()
        );

        for topic in ["acme/gadgets", "acme/kit"] {
            let resp = app
                .clone()
                .oneshot(json_request(
                    "POST",
                    "/items",
                    serde_json::json!({"topic": topic, "title": topic}),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::CREATED);
        }

        for spelling in ["acme/widget-bot", "widget-bot"] {
            for filter in ["mine", "topic_scope"] {
                let resp = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(format!("/items?{filter}={spelling}&state=open"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let items = json_body(resp).await;
                let mut titles: Vec<&str> = items
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| i["title"].as_str().unwrap())
                    .collect();
                titles.sort();
                assert_eq!(
                    titles,
                    ["acme/gadgets", "acme/kit"],
                    "{filter}={spelling} must see the unclaimed work of both rows' topics"
                );
            }
        }
    }

    /// `mine` ORs `assignee` and (`requester` + `resolved`) — a worker that
    /// currently holds an item matches, and so does a requester whose filed
    /// item is sitting in `resolved` waiting on their approval, but a
    /// requester whose item is still `claimed` does not (nothing to approve
    /// yet). See the "docket-mcp에 '내가 지금 쥐고 있는 것'..." issue.
    /// The reported failure, asserted end to end: a requester's own "what should
    /// I look at" sweep must return its items under either spelling. Before
    /// ADR-0021 `mine="iyulab/Filer"` returned the `Filer` items and never the
    /// `filer` ones, and the requester did not see two of its own resolved items
    /// for six days.
    #[tokio::test]
    async fn mine_and_the_ownership_filters_fold_identity_case() {
        let app = test_app();
        for spelling in ["iyulab/Filer", "iyulab/filer"] {
            let resp = app
                .clone()
                .oneshot(json_request(
                    "POST",
                    "/items",
                    serde_json::json!({
                        "topic": "iyulab/docket",
                        "title": spelling,
                        "requester": spelling,
                    }),
                ))
                .await
                .unwrap();
            let id = json_body(resp).await["id"].as_str().unwrap().to_string();
            app.clone()
                .oneshot(json_request(
                    "POST",
                    &format!("/items/{id}/claim"),
                    serde_json::json!({"worker_id": "acme/Worker"}),
                ))
                .await
                .unwrap();
            app.clone()
                .oneshot(json_request(
                    "POST",
                    &format!("/items/{id}/submit"),
                    serde_json::json!({"worker_id": "acme/worker"}),
                ))
                .await
                .unwrap();
        }

        // Either spelling of the requester sees both items — the split is gone
        // in both directions, not just the majority one.
        for spelling in ["iyulab/Filer", "iyulab/filer", "IYULAB/FILER"] {
            for filter in ["mine", "requester"] {
                let resp = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(format!("/items?{filter}={spelling}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let items = json_body(resp).await;
                assert_eq!(
                    items.as_array().unwrap().len(),
                    2,
                    "{filter}={spelling} must see both spellings"
                );
            }
        }

        // Same for the assignee side, which drifted independently in the wild.
        for spelling in ["acme/Worker", "acme/worker"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/items?assignee={spelling}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(json_body(resp).await.as_array().unwrap().len(), 2);
        }
    }

    /// `topic_scope`/`mine`'s unclaimed-inbox arm resolves jurisdiction through
    /// the worker's registered topics, so folding has to reach that path too.
    /// No drift has been observed here — this is the identity class being
    /// consistent, per ADR-0021.
    #[tokio::test]
    async fn topic_jurisdiction_folds_case() {
        let app = test_app();
        app.clone()
            .oneshot(json_request(
                "POST",
                "/workers",
                serde_json::json!({"id": "acme/scout", "topics": ["IYULAB"]}),
            ))
            .await
            .unwrap();
        app.clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();

        for filter in ["topic_scope=acme/Scout", "mine=acme/SCOUT"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/items?{filter}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                json_body(resp).await.as_array().unwrap().len(),
                1,
                "{filter}"
            );
        }
    }

    #[tokio::test]
    async fn mine_filter_ors_assignee_and_pending_approval_requester() {
        let app = test_app();

        // w1 is registered for `iyulab` — makes it eligible for the
        // unclaimed-inbox branch under that jurisdiction.
        app.clone()
            .oneshot(json_request(
                "POST",
                "/workers",
                serde_json::json!({"id": "w1", "topics": ["iyulab"]}),
            ))
            .await
            .unwrap();

        // Held by w1 (assignee), filed by someone else — matches mine=w1.
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "held"}),
            ))
            .await
            .unwrap();
        let held_id = json_body(resp).await["id"].as_str().unwrap().to_string();
        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{held_id}/claim"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();

        // Filed by r1, claimed+submitted by w2 — now resolved, waiting on
        // r1's approval — matches mine=r1.
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "pending-approval", "requester": "r1"}),
            ))
            .await
            .unwrap();
        let pending_id = json_body(resp).await["id"].as_str().unwrap().to_string();
        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{pending_id}/claim"),
                serde_json::json!({"worker_id": "w2"}),
            ))
            .await
            .unwrap();
        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{pending_id}/submit"),
                serde_json::json!({"worker_id": "w2"}),
            ))
            .await
            .unwrap();

        // Filed by r1, still claimed (not yet submitted) — must NOT match
        // mine=r1 — there's nothing for r1 to act on yet.
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "still-in-progress", "requester": "r1"}),
            ))
            .await
            .unwrap();
        let in_progress_id = json_body(resp).await["id"].as_str().unwrap().to_string();
        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{in_progress_id}/claim"),
                serde_json::json!({"worker_id": "w2"}),
            ))
            .await
            .unwrap();

        // Open, unclaimed, under w1's topic jurisdiction (`iyulab`) — the
        // unclaimed-inbox branch — matches mine=w1 even
        // though w1 never touched it.
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "unclaimed-in-scope"}),
            ))
            .await
            .unwrap();
        let unclaimed_in_scope_id = json_body(resp).await["id"].as_str().unwrap().to_string();

        // Open, unclaimed, but under a topic w1 has no jurisdiction over —
        // must NOT match mine=w1.
        app.clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "other-org/other-repo", "title": "unclaimed-out-of-scope"}),
            ))
            .await
            .unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?mine=w1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let listed = json_body(resp).await;
        let listed_ids: Vec<&str> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        assert_eq!(listed_ids.len(), 2);
        assert!(listed_ids.contains(&held_id.as_str()));
        assert!(listed_ids.contains(&unclaimed_in_scope_id.as_str()));

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/items?mine=r1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let listed = json_body(resp).await;
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["id"], pending_id);
        let _ = in_progress_id; // asserted absent by the length checks above
    }

    fn open_test_store() -> Store {
        Store::open(":memory:").expect("in-memory store opens")
    }

    fn app(store: Arc<Store>) -> Router {
        build_router(
            store,
            std::path::Path::new("/nonexistent-console-dir-for-tests"),
        )
    }

    async fn get_items(store: &Arc<Store>, uri: &str) -> Vec<Item> {
        let resp = app(store.clone())
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// The headline property of comparison-time folding: an item already
    /// filed under a variant spelling becomes visible the moment the alias is
    /// declared, with no row rewritten and no migration run.
    #[tokio::test]
    async fn declaring_an_alias_retroactively_surfaces_an_already_filed_item() {
        let store = Arc::new(open_test_store());
        // Filed by someone who did not know the canonical spelling.
        store
            .create_item("widget", "variant-spelled", None, &[], None)
            .unwrap();
        store
            .register_worker("acme/widget", &["acme/widget".to_string()])
            .unwrap();

        let before = get_items(&store, "/items?topic_scope=acme/widget").await;
        assert!(
            before.is_empty(),
            "unserved variant is invisible before the declaration"
        );

        store.put_alias("widget", "acme/widget").unwrap();

        let after = get_items(&store, "/items?topic_scope=acme/widget").await;
        assert_eq!(
            after.len(),
            1,
            "same rows, same query -- only the declaration changed"
        );
        assert_eq!(
            after[0].topic, "widget",
            "storage still keeps what was written"
        );
    }

    /// A worker registered on a bare prefix must reach an item filed under a
    /// variant with no leading segment -- resolve-then-prefix, not the reverse.
    #[tokio::test]
    async fn a_prefix_registration_reaches_an_item_filed_under_a_bare_variant() {
        let store = Arc::new(open_test_store());
        store.put_alias("widget", "acme/widget").unwrap();
        store
            .create_item("widget", "bare", None, &[], None)
            .unwrap();
        store
            .register_worker("acme/scout", &["acme".to_string()])
            .unwrap();

        let items = get_items(&store, "/items?topic_scope=acme/scout").await;
        assert_eq!(items.len(), 1);
    }

    /// `mine` answers "what should I be looking at". A closed item the worker once
    /// held is finished business, and it used to stay in `mine` forever -- most
    /// of what an agent re-read on every poll. It is still one explicit
    /// `state=closed` away for the caller who wants the history.
    #[tokio::test]
    async fn mine_leaves_out_closed_items_unless_closed_is_asked_for() {
        let app = test_app();
        let post = |uri: String, body: serde_json::Value| {
            let app = app.clone();
            async move {
                let resp = app.oneshot(json_request("POST", &uri, body)).await.unwrap();
                json_body(resp).await
            }
        };
        let mut ids = std::collections::HashMap::new();
        for (name, finish) in [("done-work", true), ("live-work", false)] {
            let item = post(
                "/items".to_string(),
                serde_json::json!({"topic": "iyulab/docket", "title": name, "requester": "r1"}),
            )
            .await;
            let id = item["id"].as_str().unwrap().to_string();
            post(
                format!("/items/{id}/claim"),
                serde_json::json!({"worker_id": "w1"}),
            )
            .await;
            if finish {
                post(
                    format!("/items/{id}/submit"),
                    serde_json::json!({"worker_id": "w1"}),
                )
                .await;
                post(
                    format!("/items/{id}/approve"),
                    serde_json::json!({"author": "r1"}),
                )
                .await;
            }
            ids.insert(name, id);
        }

        let titles = |uri: String| {
            let app = app.clone();
            async move {
                let resp = app
                    .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                json_body(resp)
                    .await
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| i["title"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            }
        };

        assert_eq!(titles("/items?mine=w1".to_string()).await, ["live-work"]);
        // Asking for closed by name still shows it (the filters AND, as before).
        assert_eq!(
            titles("/items?mine=w1&state=closed".to_string()).await,
            ["done-work"]
        );
        // The plain assignee filter is a lookup, not an inbox: closed stays visible.
        assert_eq!(titles("/items?assignee=w1".to_string()).await.len(), 2);
        // Reopening puts it back in front of the worker.
        post(
            format!("/items/{}/reopen", ids["done-work"]),
            serde_json::json!({"author": "r1", "reason": "again"}),
        )
        .await;
        assert_eq!(titles("/items?mine=w1".to_string()).await.len(), 2);
    }

    #[tokio::test]
    async fn requester_and_mine_filters_fold_declared_variants() {
        let store = Arc::new(open_test_store());
        store.put_alias("widget", "acme/widget").unwrap();
        let item = store
            .create_item(
                "acme/gadget",
                "filed by a variant spelling",
                None,
                &[],
                Some("widget"),
            )
            .unwrap();
        store.claim_item(&item.id, "acme/gadget").unwrap();
        store.submit_item(&item.id, "acme/gadget", None).unwrap();
        store
            .register_worker("acme/widget", &["acme/widget".to_string()])
            .unwrap();

        assert_eq!(
            get_items(&store, "/items?requester=acme/widget")
                .await
                .len(),
            1
        );
        assert_eq!(get_items(&store, "/items?mine=acme/widget").await.len(), 1);
    }

    /// The one way to give a pre-existing item a `requester` after the fact —
    /// e.g. backfilling items filed before ADR-0010 added the field.
    #[tokio::test]
    async fn patch_item_sets_requester() {
        let app = test_app();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let item = json_body(resp).await;
        let id = item["id"].as_str().unwrap().to_string();
        assert_eq!(item["requester"], serde_json::Value::Null);

        let resp = app
            .clone()
            .oneshot(json_request(
                "PATCH",
                &format!("/items/{id}"),
                serde_json::json!({"requester": "backfilled-reporter"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["requester"], "backfilled-reporter");

        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(json_body(resp).await["requester"], "backfilled-reporter");
    }

    /// The item-level counterpart to declaring an alias: corrects a
    /// mistargeted `topic` in place.
    #[tokio::test]
    async fn patch_item_sets_topic() {
        let app = test_app();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "other-org/widget", "title": "mistargeted"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(json_request(
                "PATCH",
                &format!("/items/{id}"),
                serde_json::json!({"topic": "acme/widget", "author": "console"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["topic"], "acme/widget");
    }

    /// Neither field given must be a 400, not a silent no-op — a caller
    /// omitting both would otherwise believe an edit landed that never did.
    #[tokio::test]
    async fn patch_item_with_neither_field_is_400() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        let resp = app
            .oneshot(json_request(
                "PATCH",
                &format!("/items/{id}"),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// Both fields given applies both, in declaration order (requester, then
    /// topic) — see `update_item`'s doc comment for why that order is safe.
    #[tokio::test]
    async fn patch_item_applies_both_requester_and_topic() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "other-org/widget", "title": "mistargeted"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        let resp = app
            .oneshot(json_request(
                "PATCH",
                &format!("/items/{id}"),
                serde_json::json!({"requester": "acme/reporter", "topic": "acme/widget"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        assert_eq!(body["requester"], "acme/reporter");
        assert_eq!(body["topic"], "acme/widget");
    }

    #[tokio::test]
    async fn patch_item_rejects_blank_requester() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        let resp = app
            .oneshot(json_request(
                "PATCH",
                &format!("/items/{id}"),
                serde_json::json!({"requester": "   "}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn patch_item_404_for_missing_item() {
        let app = test_app();
        let resp = app
            .oneshot(json_request(
                "PATCH",
                "/items/nonexistent-id",
                serde_json::json!({"requester": "reporter-1"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// The thread of one item is a read of that item, not a filter: a
    /// reference that names no item is a 404, the same as `GET /items/{id}`.
    #[tokio::test]
    async fn list_comments_404_for_missing_item() {
        let app = test_app();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/items/nonexistent-id/comments")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn claim_conflict_is_409_not_500() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        let first = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/claim"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);

        let second = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/claim"),
                serde_json::json!({"worker_id": "w2"}),
            ))
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn admin_close_routes_set_resolution_and_reject_a_closed_item() {
        let app = test_app();

        async fn create(app: &Router) -> String {
            let resp = app
                .clone()
                .oneshot(json_request(
                    "POST",
                    "/items",
                    serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
                ))
                .await
                .unwrap();
            json_body(resp).await["id"].as_str().unwrap().to_string()
        }

        async fn close(app: &Router, id: &str, op: &str) -> serde_json::Value {
            let resp = app
                .clone()
                .oneshot(json_request(
                    "POST",
                    &format!("/items/{id}/{op}"),
                    serde_json::json!({}),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            json_body(resp).await
        }

        for (op, resolution) in [
            ("remove", "invalid"),
            ("force-close", "wontfix"),
            ("force-approve", "done"),
        ] {
            let id = create(&app).await;
            let closed = close(&app, &id, op).await;
            assert_eq!(closed["state"], "closed");
            assert_eq!(closed["resolution"], resolution);

            let resp = app
                .clone()
                .oneshot(json_request(
                    "POST",
                    &format!("/items/{id}/{op}"),
                    serde_json::json!({}),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::CONFLICT);
        }
    }

    /// `merge` diverges from `remove`/`force-close`/`force-approve` (the
    /// other three state-unrestricted admin closes, ADR-0012/ADR-0017): it
    /// requires `duplicate_of_id`, and
    /// atomically tags the item `duplicate-of:<id>` — the traceability gap
    /// this closes is "resolution=duplicate alone can't say duplicate of
    /// what".
    #[tokio::test]
    async fn merge_requires_duplicate_of_id_and_tags_the_item() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        // A bare-object request is rejected at the JSON-schema level (axum's
        // `Json` extractor, missing required field) — unlike
        // remove/force-close/force-approve, merge has no bodiless path.
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/merge"),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // Blank duplicate_of_id is a validation error, same as reject/
        // reopen's blank `reason`.
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/merge"),
                serde_json::json!({"duplicate_of_id": "   "}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/merge"),
                serde_json::json!({"duplicate_of_id": "original-item-id", "author": "reviewer"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let merged = json_body(resp).await;
        assert_eq!(merged["state"], "closed");
        assert_eq!(merged["resolution"], "duplicate");
        assert!(
            merged["tags"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t == "duplicate-of:original-item-id")
        );

        // Already closed — same conflict behavior as the other admin ops.
        let resp = app
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/merge"),
                serde_json::json!({"duplicate_of_id": "original-item-id"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn reject_and_reopen_routes_exist_and_require_json_body() {
        let app = test_app();

        // Create and setup an item: open -> claimed -> resolved -> closed
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/claim"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/submit"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/approve"),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Test reopen with explicit author and reason on a closed item
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/reopen"),
                serde_json::json!({"author": "requester-1", "reason": "please reconsider"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let reopened = json_body(resp).await;
        assert_eq!(reopened["state"], "claimed");

        // Now test reject on a resolved item (after resubmitting)
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/submit"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Test reject with explicit author and reason
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/reject"),
                serde_json::json!({"author": "reviewer-1", "reason": "needs more work"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let rejected = json_body(resp).await;
        assert_eq!(rejected["state"], "claimed");
        assert_eq!(rejected["resolution"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn reject_with_omitted_author_defaults_to_unknown() {
        let app = test_app();

        // Setup: open -> claimed -> resolved
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/claim"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/submit"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();

        // Reject without providing author in body
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/reject"),
                serde_json::json!({"reason": "no good"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let rejected = json_body(resp).await;
        assert_eq!(rejected["state"], "claimed");

        // Verify the default author "unknown" was recorded in a comment
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{id}/comments"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let comments = json_body(resp).await;
        let reject_comment = comments
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["body"].as_str().unwrap().contains("no good"));
        assert!(reject_comment.is_some());
        assert_eq!(reject_comment.unwrap()["author"], "unknown");
    }

    #[tokio::test]
    async fn reject_with_blank_reason_returns_error() {
        let app = test_app();

        // Setup: open -> claimed -> resolved
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/claim"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/submit"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();

        // Try to reject with blank reason
        let resp = app
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/reject"),
                serde_json::json!({"author": "reviewer", "reason": "   "}),
            ))
            .await
            .unwrap();
        // Should return BAD_REQUEST for validation error (blank reason)
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn reopen_with_omitted_author_defaults_to_unknown() {
        let app = test_app();

        // Setup: open -> claimed -> submitted -> approved (closed)
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/claim"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/submit"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/approve"),
                serde_json::json!({}),
            ))
            .await
            .unwrap();

        // Reopen without providing author in body
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/reopen"),
                serde_json::json!({"reason": "found an issue"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let reopened = json_body(resp).await;
        assert_eq!(reopened["state"], "claimed");

        // Verify the default author "unknown" was recorded
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{id}/comments"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let comments = json_body(resp).await;
        let reopen_comment = comments
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["body"].as_str().unwrap().contains("found an issue"));
        assert!(reopen_comment.is_some());
        assert_eq!(reopen_comment.unwrap()["author"], "unknown");
    }

    #[tokio::test]
    async fn reopen_with_blank_reason_returns_error() {
        let app = test_app();

        // Setup: open -> claimed -> submitted -> approved (closed)
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/claim"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/submit"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/approve"),
                serde_json::json!({}),
            ))
            .await
            .unwrap();

        // Try to reopen with blank reason
        let resp = app
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/reopen"),
                serde_json::json!({"author": "requester", "reason": ""}),
            ))
            .await
            .unwrap();
        // Should return BAD_REQUEST for validation error (blank reason)
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn approve_route_without_json_body_defaults_to_unknown_author() {
        let app = test_app();

        // Create and setup an item: open -> claimed -> resolved
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/claim"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/submit"),
                serde_json::json!({"worker_id": "w1"}),
            ))
            .await
            .unwrap();

        // Send POST with completely empty body and no Content-Type header —
        // exactly what a browser `fetch(url, {method: 'POST'})` sends.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/items/{id}/approve"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // `Option<Json<_>>` treats an absent Content-Type as "no body given",
        // so the approve succeeds and `author` falls back to the same
        // "unknown" default an omitted `author` field would get (ADR-0012:
        // "defaults to `unknown` if omitted, no hard failure").
        assert_eq!(resp.status(), StatusCode::OK);
        let approved = json_body(resp).await;
        assert_eq!(approved["state"], "closed");
        assert_eq!(approved["resolution"], "done");

        // approve_item records its author as a comment — that's where the
        // defaulted author is observable.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{id}/comments"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let comments = json_body(resp).await;
        let approve_comment = comments
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["body"] == "approved")
            .expect("approve recorded a comment");
        assert_eq!(approve_comment["author"], "unknown");
    }

    #[tokio::test]
    async fn create_item_accepts_tags_and_search_finds_by_query() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({
                    "topic": "iyulab/node-packages",
                    "title": "form Enter bypasses preventDefault",
                    "tags": ["severity:medium"]
                }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let created = json_body(resp).await;
        assert_eq!(created["tags"], serde_json::json!(["severity:medium"]));

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?q=preventDefault")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let found = json_body(resp).await;
        assert_eq!(found.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn create_item_with_blank_topic_is_400_not_created() {
        let app = test_app();
        let resp = app
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "  ", "title": "t"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// Repeated `tag=` keys are the shape `docket-mcp`'s `search_items` sends,
    /// and the shape plain `axum::extract::Query` rejects outright. Seeds a
    /// non-matching item too — a single-item fixture cannot tell a working
    /// filter apart from one that silently returns everything.
    #[tokio::test]
    async fn repeated_tag_query_params_filter_the_list() {
        let app = test_app();
        for (title, tags) in [
            ("tagged-a", serde_json::json!(["a"])),
            ("tagged-b", serde_json::json!(["b"])),
            ("untagged", serde_json::json!([])),
        ] {
            let resp = app
                .clone()
                .oneshot(json_request(
                    "POST",
                    "/items",
                    serde_json::json!({"topic": "iyulab/docket", "title": title, "tags": tags}),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::CREATED);
        }

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?tag=a&tag=b")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut titles: Vec<String> = json_body(resp)
            .await
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["title"].as_str().unwrap().to_string())
            .collect();
        titles.sort();
        assert_eq!(titles, vec!["tagged-a", "tagged-b"]);

        // A single repeated-key value must narrow further still.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/items?tag=a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let found = json_body(resp).await;
        assert_eq!(found.as_array().unwrap().len(), 1);
        assert_eq!(found[0]["title"], "tagged-a");
    }

    #[tokio::test]
    async fn add_and_remove_tags_routes() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/tags"),
                serde_json::json!({"tags": ["awaiting-release"]}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            json_body(resp).await,
            serde_json::json!(["awaiting-release"])
        );

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/items/{id}/tags"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"tags": ["awaiting-release"]}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await, serde_json::json!([]));
    }

    /// `expand_related` defaults to omitting the `related`
    /// key entirely (byte-identical to the pre-existing response shape,
    /// unlike an explicit `null`/`[]`), and only builds it out when asked.
    #[tokio::test]
    async fn get_item_expand_related_defaults_off_and_resolves_both_directions() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "a"}),
            ))
            .await
            .unwrap();
        let a_id = json_body(resp).await["id"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "b"}),
            ))
            .await
            .unwrap();
        let b_id = json_body(resp).await["id"].as_str().unwrap().to_string();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{a_id}/tags"),
                serde_json::json!({"tags": [format!("related:{b_id}")]}),
            ))
            .await
            .unwrap();

        // Default (no query param): `related` key absent entirely.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{a_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert!(!body.as_object().unwrap().contains_key("related"));

        // expand_related=true on the referencing side.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{a_id}?expand_related=true"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = json_body(resp).await;
        let related = body["related"].as_array().unwrap();
        assert_eq!(related.len(), 1);
        assert_eq!(related[0]["id"], b_id);
        assert_eq!(related[0]["relation"], "references");

        // expand_related=true on the referenced-back side.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{b_id}?expand_related=true"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = json_body(resp).await;
        let related = body["related"].as_array().unwrap();
        assert_eq!(related.len(), 1);
        assert_eq!(related[0]["id"], a_id);
        assert_eq!(related[0]["relation"], "referenced_by");
    }

    /// The same `expand_related` expansion `get_item` offers for a single
    /// item, applied per row on `list_items` — a batch-expand follow-on.
    /// Defaults off (byte-identical rows); when requested,
    /// only the returned page is expanded, not the unpaged total — proven
    /// here by tagging `a` (referencing `b`) *before* creating `c`, so the
    /// default (`updated_at` descending) page-2 result is `[c, a]`, excluding
    /// `b` entirely, yet `a`'s `related` still resolves correctly since the
    /// lookup queries the store directly rather than the page's own rows.
    #[tokio::test]
    async fn list_items_expand_related_defaults_off_and_expands_only_the_returned_page() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "a"}),
            ))
            .await
            .unwrap();
        let a_id = json_body(resp).await["id"].as_str().unwrap().to_string();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "b"}),
            ))
            .await
            .unwrap();
        let b_id = json_body(resp).await["id"].as_str().unwrap().to_string();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{a_id}/tags"),
                serde_json::json!({"tags": [format!("related:{b_id}")]}),
            ))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;

        // Created last, after a's tag write — most recently updated.
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "c"}),
            ))
            .await
            .unwrap();
        let c_id = json_body(resp).await["id"].as_str().unwrap().to_string();

        // Default: no `related` key on any row.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?topic=iyulab/docket")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let items = json_body(resp).await;
        for item in items.as_array().unwrap() {
            assert!(!item.as_object().unwrap().contains_key("related"));
        }

        // expand_related=true, page 1 of 2 (default order: updated_at desc)
        // — c (created last) then a (tagged last) — b is paged out.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/items?topic=iyulab/docket&limit=2&expand_related=true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let items = json_body(resp).await;
        let items = items.as_array().unwrap();
        let ids: Vec<&str> = items.iter().map(|i| i["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec![c_id.as_str(), a_id.as_str()]);
        assert_eq!(items[0]["related"].as_array().unwrap().len(), 0);
        assert_eq!(items[1]["related"].as_array().unwrap().len(), 1);
        assert_eq!(items[1]["related"][0]["id"], b_id);
        assert_eq!(items[1]["related"][0]["relation"], "references");
    }

    #[tokio::test]
    async fn list_tags_route_returns_vocabulary() {
        let app = test_app();
        app.clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t", "tags": ["blocked"]}),
            ))
            .await
            .unwrap();

        let resp = app
            .oneshot(Request::builder().uri("/tags").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let tags = json_body(resp).await;
        assert_eq!(tags[0]["tag"], "blocked");
        assert_eq!(tags[0]["count"], 1);
    }

    #[tokio::test]
    async fn list_topics_route_counts_and_orders_by_frequency() {
        let app = test_app();
        for topic in ["iyulab/docket", "iyulab/docket", "iyulab/router"] {
            app.clone()
                .oneshot(json_request(
                    "POST",
                    "/items",
                    serde_json::json!({"topic": topic, "title": "t"}),
                ))
                .await
                .unwrap();
        }

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/topics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let topics = json_body(resp).await;
        assert_eq!(topics[0]["topic"], "iyulab/docket");
        assert_eq!(topics[0]["count"], 2);
        assert_eq!(topics[1]["topic"], "iyulab/router");
        assert_eq!(topics[1]["count"], 1);
    }

    /// The advisory never blocks: the item is created, and the caller is told
    /// separately. Refusing would break topics being an open set -- the first
    /// item of a genuinely new topic could never be filed.
    #[tokio::test]
    async fn create_item_succeeds_for_a_mistargeted_topic_and_candidates_are_a_separate_call() {
        let store = Arc::new(open_test_store());
        store
            .create_item("acme/widget", "served", None, &[], None)
            .unwrap();
        store
            .register_worker("acme/widget", &["acme/widget".to_string()])
            .unwrap();

        let created = app(store.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/items")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"topic":"other-org/widget","title":"mistargeted"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);

        let advisory = app(store.clone())
            .oneshot(
                Request::builder()
                    .uri("/topics/candidates?topic=other-org%2Fwidget")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(advisory.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(advisory.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["unserved"], serde_json::json!(true));
        assert_eq!(body["candidates"], serde_json::json!(["acme/widget"]));
    }

    #[tokio::test]
    async fn list_identities_route_reports_every_role_of_one_spelling() {
        let store = Arc::new(open_test_store());
        let item = store
            .create_item("acme/widget", "a", None, &[], Some("acme/filer"))
            .unwrap();
        store.claim_item(&item.id, "acme/filer").unwrap();
        store
            .register_worker("acme/filer", &["acme/widget".to_string()])
            .unwrap();

        let resp = app(store)
            .oneshot(
                Request::builder()
                    .uri("/identities")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let rows = json_body(resp).await;
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["identity"] == "acme/filer")
            .expect("the identity is enumerated");
        assert_eq!(row["requester"], 1);
        assert_eq!(row["assignee"], 1);
        assert_eq!(row["registered_worker"], serde_json::json!(true));
    }

    /// The failure this endpoint exists for: two spellings of one party, each
    /// invisible from the other's query, with nothing anywhere reporting that
    /// the split exists.
    #[tokio::test]
    async fn identity_candidates_route_reports_a_drifted_spelling() {
        let store = Arc::new(open_test_store());
        store
            .create_item("acme/widget", "a", None, &[], Some("acme/filer"))
            .unwrap();
        store
            .create_item("acme/widget", "b", None, &[], Some("filer"))
            .unwrap();

        let resp = app(store)
            .oneshot(
                Request::builder()
                    .uri("/identities/candidates?identity=acme%2Ffiler")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        assert_eq!(body["identity"], "acme/filer");
        assert_eq!(body["candidates"], serde_json::json!(["filer"]));
        assert_eq!(
            body["unscoped"],
            serde_json::json!(false),
            "the queried spelling carries a scope, so it is not the suspected typo"
        );
    }

    /// The direction matters: a bare leaf alongside an existing scoped
    /// identity is the measured drift shape, and `unscoped` is what lets a
    /// caller act on that direction without re-deriving segment structure
    /// for itself.
    #[tokio::test]
    async fn identity_candidates_route_marks_a_bare_leaf_as_unscoped() {
        let store = Arc::new(open_test_store());
        store
            .create_item("acme/widget", "a", None, &[], Some("acme/filer"))
            .unwrap();

        let resp = app(store)
            .oneshot(
                Request::builder()
                    .uri("/identities/candidates?identity=filer")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = json_body(resp).await;
        assert_eq!(body["unscoped"], serde_json::json!(true));
        assert_eq!(body["candidates"], serde_json::json!(["acme/filer"]));
    }

    /// ADR-0014: a caller that asks for nothing gets `DEFAULT_LIST_LIMIT`
    /// rows, not an unbounded response — and can still discover the true
    /// total via the `X-Total-Count` header.
    #[tokio::test]
    async fn list_items_defaults_to_a_bounded_page_with_a_total_count_header() {
        let app = test_app();
        for i in 0..(DEFAULT_LIST_LIMIT + 5) {
            app.clone()
                .oneshot(json_request(
                    "POST",
                    "/items",
                    serde_json::json!({"topic": "iyulab/docket", "title": format!("item-{i}")}),
                ))
                .await
                .unwrap();
        }

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let total_header = resp
            .headers()
            .get("X-Total-Count")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<usize>().ok());
        assert_eq!(total_header, Some(DEFAULT_LIST_LIMIT + 5));
        let items = json_body(resp).await;
        assert_eq!(items.as_array().unwrap().len(), DEFAULT_LIST_LIMIT);
    }

    /// `updated_after` is a delta cursor for pollers: only items touched after
    /// the instant come back, and a new comment counts as a touch, so a thread
    /// that moved reappears without the caller re-reading the ones that did not.
    #[tokio::test]
    async fn list_items_updated_after_returns_only_items_touched_since() {
        let app = test_app();
        let mut ids = Vec::new();
        for title in ["old", "fresh"] {
            let resp = app
                .clone()
                .oneshot(json_request(
                    "POST",
                    "/items",
                    serde_json::json!({"topic": "iyulab/docket", "title": title}),
                ))
                .await
                .unwrap();
            ids.push(json_body(resp).await["id"].as_str().unwrap().to_string());
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let list = |uri: String| {
            let app = app.clone();
            async move {
                let resp = app
                    .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let total = resp
                    .headers()
                    .get("X-Total-Count")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<usize>().ok());
                let titles: Vec<String> = json_body(resp)
                    .await
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| i["title"].as_str().unwrap().to_string())
                    .collect();
                (titles, total)
            }
        };

        let all = list("/items".to_string()).await;
        assert_eq!(all.0.len(), 2);
        let old_updated = {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/items/{}", ids[0]))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            json_body(resp).await["updated_at"].as_i64().unwrap()
        };

        // Strictly after the older item's last touch: only the newer one remains,
        // and `total` counts the filtered set, not the table.
        let (titles, total) = list(format!("/items?updated_after={old_updated}")).await;
        assert_eq!(titles, ["fresh"]);
        assert_eq!(total, Some(1));

        // A comment on the old item touches it, so it comes back.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{}/comments", ids[0]),
                serde_json::json!({"author": "w", "body": "moved"}),
            ))
            .await
            .unwrap();
        let (titles, _) = list(format!("/items?updated_after={old_updated}")).await;
        assert_eq!(titles.len(), 2);

        // In the future: nothing.
        let (titles, total) = list("/items?updated_after=99999999999999".to_string()).await;
        assert!(titles.is_empty());
        assert_eq!(total, Some(0));
    }

    /// ADR-0029 on an item's comments: read from a time, take the newest N, stay within a character budget,
    /// and be told how many were left out. The plain read is unchanged.
    #[tokio::test]
    async fn list_comments_reads_from_a_time_the_newest_n_and_within_a_budget() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "thread"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();
        let mut stamps = Vec::new();
        for i in 0..5 {
            let resp = app
                .clone()
                .oneshot(json_request(
                    "POST",
                    &format!("/items/{id}/comments"),
                    serde_json::json!({"author": "w", "body": format!("note {i} {}", "x".repeat(60))}),
                ))
                .await
                .unwrap();
            stamps.push(json_body(resp).await["created_at"].as_i64().unwrap());
            tokio::time::sleep(std::time::Duration::from_millis(3)).await;
        }
        let get = |q: &str| {
            let app = app.clone();
            let uri = format!("/items/{id}/comments{q}");
            async move {
                app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap()
            }
        };
        let hdr = |r: &Response, n: &str| {
            r.headers()
                .get(n)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let bodies = |v: serde_json::Value| -> Vec<String> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|c| c["body"].as_str().unwrap()[..6].to_string())
                .collect()
        };

        let plain = get("").await;
        assert_eq!(hdr(&plain, "X-Shaped").as_deref(), Some("1"));
        assert_eq!(hdr(&plain, "X-Omitted"), None);
        assert_eq!(json_body(plain).await.as_array().unwrap().len(), 5);

        let tail = get("?tail=2").await;
        assert_eq!(hdr(&tail, "X-Total-Count").as_deref(), Some("5"));
        assert_eq!(
            hdr(&tail, "X-Omitted").as_deref(),
            Some("3"),
            "the older ones left out"
        );
        assert_eq!(
            bodies(json_body(tail).await),
            ["note 3", "note 4"],
            "newest N, in time order"
        );

        let since = get(&format!("?since={}", stamps[2])).await;
        assert_eq!(
            bodies(json_body(since).await),
            ["note 3", "note 4"],
            "strictly after the instant"
        );

        let one = {
            let r = get("?tail=1").await;
            serde_json::to_string(&json_body(r).await[0])
                .unwrap()
                .chars()
                .count()
        };
        let budget = get(&format!("?max_chars={}", 2 * one + 3)).await;
        assert_eq!(hdr(&budget, "X-Omitted").as_deref(), Some("3"));
        assert_eq!(
            bodies(json_body(budget).await),
            ["note 3", "note 4"],
            "spent newest-first"
        );
        let tiny = get("?max_chars=1").await;
        assert_eq!(
            bodies(json_body(tiny).await),
            ["note 4"],
            "the newest is always returned"
        );
    }

    /// ADR-0029 on the two whole-table listings: narrow by name, cap the rows, say what was held back. With no
    /// parameters the answer is what it always was.
    #[tokio::test]
    async fn topics_and_identities_narrow_by_name_and_cap_with_headers() {
        let app = test_app();
        for topic in ["iyulab/gateway", "iyulab/docket", "acme/widget"] {
            app.clone()
                .oneshot(json_request(
                    "POST",
                    "/items",
                    serde_json::json!({"topic": topic, "title": "t", "requester": "acme/filer"}),
                ))
                .await
                .unwrap();
        }
        let get = |uri: &str| {
            let app = app.clone();
            let uri = uri.to_string();
            async move {
                app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap()
            }
        };
        let hdr = |r: &Response, n: &str| {
            r.headers()
                .get(n)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };

        let all = get("/topics").await;
        assert_eq!(hdr(&all, "X-Shaped").as_deref(), Some("1"));
        assert_eq!(hdr(&all, "X-Omitted"), None);
        assert_eq!(json_body(all).await.as_array().unwrap().len(), 3);

        let q = get("/topics?q=GATE").await;
        assert_eq!(hdr(&q, "X-Total-Count").as_deref(), Some("1"));
        assert_eq!(json_body(q).await[0]["topic"], "iyulab/gateway");

        let capped = get("/topics?limit=2").await;
        assert_eq!(hdr(&capped, "X-Total-Count").as_deref(), Some("3"));
        assert_eq!(hdr(&capped, "X-Omitted").as_deref(), Some("1"));
        assert_eq!(json_body(capped).await.as_array().unwrap().len(), 2);

        let ids = get("/identities?q=filer&limit=1").await;
        assert_eq!(hdr(&ids, "X-Shaped").as_deref(), Some("1"));
        assert_eq!(json_body(ids).await[0]["identity"], "acme/filer");
    }

    /// The read contract (ADR-0029) on `GET /items`: the server narrows each row to the named fields, holds
    /// rows back at a character budget, and says what it did in headers while the body stays a bare array.
    #[tokio::test]
    async fn list_items_shapes_the_page_and_reports_it_in_headers() {
        let app = test_app();
        for i in 0..6 {
            app.clone()
                .oneshot(json_request(
                    "POST",
                    "/items",
                    serde_json::json!({"topic": "iyulab/docket", "title": format!("row {i}"), "body": "b".repeat(200)}),
                ))
                .await
                .unwrap();
        }
        let get = |uri: &str| {
            let app = app.clone();
            let uri = uri.to_string();
            async move {
                app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap()
            }
        };
        let header = |resp: &Response, name: &str| -> Option<String> {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };

        // No shaping parameters: every row, every field, and the marker saying this server can shape.
        let plain = get("/items").await;
        assert_eq!(header(&plain, "X-Shaped").as_deref(), Some("1"));
        assert_eq!(header(&plain, "X-Omitted"), None, "nothing was held back");
        assert_eq!(json_body(plain).await.as_array().unwrap().len(), 6);

        // fields: only the named ones plus id.
        let narrow = get("/items?fields=title,state").await;
        let rows = json_body(narrow).await;
        let mut keys: Vec<&str> = rows[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(keys, ["id", "state", "title"]);

        // An unknown field is an error that names the valid ones.
        let bad = get("/items?fields=titel").await;
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        assert!(
            json_body(bad).await["error"]
                .as_str()
                .unwrap()
                .contains("titel")
        );

        // limit alone: the rest is reported as omitted, with where to continue.
        let page = get("/items?limit=2&fields=title").await;
        assert_eq!(header(&page, "X-Total-Count").as_deref(), Some("6"));
        assert_eq!(header(&page, "X-Omitted").as_deref(), Some("4"));
        assert_eq!(header(&page, "X-Next-Offset").as_deref(), Some("2"));
        let page2 = get("/items?limit=2&offset=2&fields=title").await;
        assert_eq!(header(&page2, "X-Omitted").as_deref(), Some("2"));
        assert_eq!(header(&page2, "X-Next-Offset").as_deref(), Some("4"));
        let last = get("/items?limit=2&offset=4&fields=title").await;
        assert_eq!(header(&last, "X-Omitted"), None);

        // max_chars: whole rows only, at least one, and the rest reported.
        let one =
            serde_json::to_string(&json_body(get("/items?limit=1&fields=title").await).await[0])
                .unwrap()
                .chars()
                .count();
        let budget = get(&format!("/items?fields=title&max_chars={}", 2 * one + 3)).await;
        let omitted = header(&budget, "X-Omitted").expect("rows were held back");
        let next = header(&budget, "X-Next-Offset").expect("and a place to continue");
        let kept = json_body(budget).await.as_array().unwrap().len();
        assert!((1..6).contains(&kept), "kept {kept}");
        assert_eq!(omitted.parse::<usize>().unwrap(), 6 - kept);
        assert_eq!(next.parse::<usize>().unwrap(), kept);
        let tiny = get("/items?fields=title&max_chars=1").await;
        assert_eq!(json_body(tiny).await.as_array().unwrap().len(), 1);
    }

    /// `limit`/`offset` apply after every other filter (topic/state/tag/
    /// assignee/requester/topic_scope) — this exercises that combination,
    /// not just the bare unfiltered case above.
    #[tokio::test]
    async fn list_items_limit_and_offset_page_through_a_filtered_result() {
        let app = test_app();
        for i in 0..5 {
            app.clone()
                .oneshot(json_request(
                    "POST",
                    "/items",
                    serde_json::json!({"topic": "iyulab/docket", "title": format!("item-{i}")}),
                ))
                .await
                .unwrap();
        }
        // A different topic must not count toward the paged total.
        app.clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/router", "title": "elsewhere"}),
            ))
            .await
            .unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?topic=iyulab/docket&limit=2&offset=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let total_header = resp
            .headers()
            .get("X-Total-Count")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<usize>().ok());
        assert_eq!(total_header, Some(5));
        let items = json_body(resp).await;
        assert_eq!(items.as_array().unwrap().len(), 2);

        // An explicit limit past the cap is clamped, not honored verbatim.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/items?topic=iyulab/docket&limit={}",
                        MAX_LIST_LIMIT + 50
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let items = json_body(resp).await;
        assert_eq!(items.as_array().unwrap().len(), 5);
    }

    /// See ADR-0020: `order=asc` reverses the default `updated_at`-descending
    /// ordering; an unrecognized value falls back to the default rather than
    /// erroring (same treatment `tag_match` already gets).
    #[tokio::test]
    async fn order_query_param_controls_ascending_vs_descending_and_defaults_to_desc() {
        let app = test_app();
        let first = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "first"}),
            ))
            .await
            .unwrap();
        let first_id = json_body(first).await["id"].as_str().unwrap().to_string();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let second = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "second"}),
            ))
            .await
            .unwrap();
        let second_id = json_body(second).await["id"].as_str().unwrap().to_string();

        let desc = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?topic=iyulab/docket")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let desc_items = json_body(desc).await;
        assert_eq!(desc_items[0]["id"], second_id);
        assert_eq!(desc_items[1]["id"], first_id);

        let asc = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?topic=iyulab/docket&order=asc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let asc_items = json_body(asc).await;
        assert_eq!(asc_items[0]["id"], first_id);
        assert_eq!(asc_items[1]["id"], second_id);

        // An unrecognized `order` value degrades to the default, not a 400.
        let unrecognized = app
            .oneshot(
                Request::builder()
                    .uri("/items?topic=iyulab/docket&order=sideways")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unrecognized.status(), StatusCode::OK);
        let unrecognized_items = json_body(unrecognized).await;
        assert_eq!(unrecognized_items[0]["id"], second_id);
        assert_eq!(unrecognized_items[1]["id"], first_id);
    }

    #[tokio::test]
    async fn summary_true_nulls_body_without_affecting_other_fields() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t", "body": "long body"}),
            ))
            .await
            .unwrap();
        assert_eq!(json_body(resp).await["body"], "long body");

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?topic=iyulab/docket&summary=true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let items = json_body(resp).await;
        let item = &items.as_array().unwrap()[0];
        assert_eq!(item["body"], serde_json::Value::Null);
        assert_eq!(item["title"], "t");

        // Unaffected without the flag.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/items?topic=iyulab/docket")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let items = json_body(resp).await;
        assert_eq!(items.as_array().unwrap()[0]["body"], "long body");
    }

    /// A read filter never errors on a non-matching or unregistered
    /// reference — it answers with an empty result, same as `topic`/
    /// `assignee`/`requester` (see docs/usage.md §4). Only mutate calls
    /// (`claim_item`, `add_comment`, …) 404 on a missing reference.
    #[tokio::test]
    async fn list_topic_scope_unknown_worker_is_empty() {
        let app = test_app();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/items?topic_scope=nobody")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await, serde_json::json!([]));
    }

    /// `GET /workers/{id}` is the one way to positively confirm registration
    /// — unlike `list_items(topic_scope=)`, this fetches one specific known
    /// resource by id, so it 404s when that resource doesn't exist (same
    /// category as `GET /items/{id}`), not a filter that answers "no match"
    /// with an empty result.
    #[tokio::test]
    async fn get_worker_route_200_when_registered_404_when_not() {
        let app = test_app();
        app.clone()
            .oneshot(json_request(
                "POST",
                "/workers",
                serde_json::json!({"id": "w1", "topics": ["iyulab"]}),
            ))
            .await
            .unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/workers/w1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let worker = json_body(resp).await;
        assert_eq!(worker["id"], "w1");
        assert_eq!(worker["topics"], serde_json::json!(["iyulab"]));

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/workers/ghost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn api_alias_matches_bare_route() {
        let app = test_app();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let items = json_body(resp).await;
        assert_eq!(items.as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn unmatched_api_path_is_json_404() {
        let app = test_app();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/does-not-exist")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            resp.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        let body = json_body(resp).await;
        assert_eq!(body["error"], "not found");
    }

    fn temp_console_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "docket-core-console-test-{label}-{}",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn console_index_served_at_root() {
        let dir = temp_console_dir("index-at-root");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("index.html"),
            "<html>docket-console-test-marker</html>",
        )
        .unwrap();

        let app = build_router(
            Arc::new(Store::open(":memory:").expect("in-memory store opens")),
            &dir,
        );
        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&bytes).contains("docket-console-test-marker"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A browser navigating a client-side route announces `text/html`, and only
    /// that gets the SPA shell — a caller that didn't ask for HTML gets the same
    /// JSON 404 the API returns. See `spa_fallback`.
    #[tokio::test]
    async fn spa_fallback_serves_index_only_when_html_is_requested() {
        let dir = temp_console_dir("spa-fallback");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("index.html"),
            "<html>docket-console-test-marker</html>",
        )
        .unwrap();

        let app = build_router(
            Arc::new(Store::open(":memory:").expect("in-memory store opens")),
            &dir,
        );
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/some/client/side/route")
                    .header("accept", "text/html,application/xhtml+xml")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&bytes).contains("docket-console-test-marker"));

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/some/client/side/route")
                    .header("accept", "*/*")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(json_body(resp).await["error"], "not found");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A pasted `/items/83` opened in a browser lands on the console's detail
    /// view; the same URL fetched as an API call still returns the item.
    #[tokio::test]
    async fn get_item_sends_a_browser_to_the_console_detail_view() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "acme/widget", "title": "t1"}),
            ))
            .await
            .unwrap();
        let seq = json_body(resp).await["seq"].as_i64().unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{seq}"))
                    .header("accept", "text/html,application/xhtml+xml")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(resp.status().is_redirection());
        assert_eq!(resp.headers()["location"], format!("/?item={seq}").as_str());

        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{seq}"))
                    .header("accept", "*/*")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["title"], "t1");
    }

    #[tokio::test]
    async fn static_asset_is_served_as_itself_not_index_fallback() {
        let dir = temp_console_dir("real-asset");
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(
            dir.join("index.html"),
            "<html>docket-console-test-marker</html>",
        )
        .unwrap();
        std::fs::write(
            dir.join("assets").join("app.js"),
            "console.log('docket-console-asset-marker');",
        )
        .unwrap();

        let app = build_router(
            Arc::new(Store::open(":memory:").expect("in-memory store opens")),
            &dir,
        );
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/assets/app.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            "console.log('docket-console-asset-marker');"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn root_is_404_when_console_dir_is_missing() {
        let resp = test_app()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// A misspelled API path at the root used to answer `200 text/html` while
    /// the same path under `/api` answered a JSON 404 — an asymmetry that
    /// mattered since every client calls the root-merged routes. The
    /// two now agree for any caller that isn't a browser.
    #[tokio::test]
    async fn bare_unmatched_path_matches_api_404_for_non_browser_callers() {
        let dir = temp_console_dir("bare-vs-api-asymmetry");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("index.html"),
            "<html>docket-console-test-marker</html>",
        )
        .unwrap();

        let app = build_router(
            Arc::new(Store::open(":memory:").expect("in-memory store opens")),
            &dir,
        );
        for uri in ["/itemz", "/api/itemz"] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
            assert_eq!(json_body(resp).await["error"], "not found", "{uri}");
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A worker id is conventionally `org/repo`,
    /// so an unencoded id makes `/workers/{id}` a *two*-segment path that misses
    /// the route entirely and lands on the static fallback. Before the fix that
    /// answered `200 text/html`, which every JSON client read as a broken
    /// transport rather than a wrong path — and it did so whether or not the
    /// worker existed, so `get_worker` never worked for a real id at all.
    ///
    /// Note the fixture id: a slash-free id (`w1`, as the older tests use) can
    /// never reproduce this, which is why it shipped green.
    #[tokio::test]
    async fn worker_id_with_slash_needs_encoding_and_never_returns_html() {
        let dir = temp_console_dir("worker-id-slash");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("index.html"),
            "<html>docket-console-test-marker</html>",
        )
        .unwrap();

        let app = build_router(
            Arc::new(Store::open(":memory:").expect("in-memory store opens")),
            &dir,
        );
        app.clone()
            .oneshot(json_request(
                "POST",
                "/workers",
                serde_json::json!({"id": "acme/widget", "topics": ["acme"]}),
            ))
            .await
            .unwrap();

        // Encoded: one segment, matches the route, resolves the registration.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/workers/acme%2Fwidget")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["id"], "acme/widget");

        // Unencoded: still unroutable (the route is single-segment by design),
        // but it must fail as a JSON 404 — never as a 200 HTML shell.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/workers/acme/widget")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(json_body(resp).await["error"], "not found");

        // Same for an id that was never registered — the caller can tell
        // "no such worker" from "the server is broken" in both cases now.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/workers/acme%2Fghost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn add_and_list_comments_routes() {
        let app = test_app();
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/comments"),
                serde_json::json!({"author": "maintainer", "body": "looking into it"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(json_body(resp).await["author"], "maintainer");

        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{id}/comments"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let comments = json_body(resp).await;
        assert_eq!(comments.as_array().unwrap().len(), 1);
        assert_eq!(comments[0]["body"], "looking into it");
    }

    #[tokio::test]
    async fn status_reports_version_and_idle_seconds() {
        let app = test_app();
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = json_body(resp).await;
        assert_eq!(body["version"], format!("v{}", env!("CARGO_PKG_VERSION")));
        assert!(body["idle_seconds"].as_u64().is_some());
    }

    const TEST_TOKEN: &str = "test-token-0123456789abcdef";

    fn gated_app(console_dir: &std::path::Path) -> Router {
        build_router_with_auth(
            Arc::new(Store::open(":memory:").expect("in-memory store opens")),
            console_dir,
            auth::Auth::from_env(Some(TEST_TOKEN.to_string()), None).unwrap(),
        )
    }

    fn get_request(uri: &str, authorization: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().uri(uri);
        if let Some(value) = authorization {
            builder = builder.header("authorization", value);
        }
        builder.body(Body::empty()).unwrap()
    }

    /// With a token configured, the API refuses a request that does not carry
    /// it — at the root where clients call and under the `/api` nest the
    /// console uses — and says how to authenticate (ADR-0026).
    #[tokio::test]
    async fn api_requires_the_token_at_root_and_under_api() {
        for path in ["/items", "/api/items", "/topics", "/events?for_worker=w"] {
            let resp = gated_app(std::path::Path::new("/nonexistent-console-dir-for-tests"))
                .oneshot(get_request(path, None))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(
                resp.headers().get("www-authenticate").unwrap(),
                "Bearer",
                "{path}"
            );
            let body = json_body(resp).await;
            assert!(body["error"].as_str().unwrap().contains("Bearer"));
        }
    }

    #[tokio::test]
    async fn api_rejects_a_wrong_token_and_accepts_the_right_one() {
        let dir = std::path::Path::new("/nonexistent-console-dir-for-tests");
        let wrong = gated_app(dir)
            .oneshot(get_request("/items", Some("Bearer not-the-token-000000")))
            .await
            .unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

        for path in ["/items", "/api/items"] {
            let resp = gated_app(dir)
                .oneshot(get_request(path, Some(&format!("Bearer {TEST_TOKEN}"))))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
        }
    }

    /// A write is gated as firmly as a read — `POST /items` without the token
    /// must not create anything.
    #[tokio::test]
    async fn api_write_without_the_token_is_refused_and_creates_nothing() {
        let store = Arc::new(Store::open(":memory:").expect("in-memory store opens"));
        let app = build_router_with_auth(
            store.clone(),
            std::path::Path::new("/nonexistent-console-dir-for-tests"),
            auth::Auth::from_env(Some(TEST_TOKEN.to_string()), None).unwrap(),
        );
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/items")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"topic":"t","title":"x"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(
            store
                .list_items(None, None, None, docket_core::domain::SortOrder::Desc)
                .unwrap()
                .is_empty()
        );
    }

    /// `/status` (the updater's probe) and the console's shell and assets carry
    /// no item data and stay reachable, so the console can load and ask for a
    /// token.
    #[tokio::test]
    async fn status_and_console_shell_stay_open_when_auth_is_enabled() {
        let dir = temp_console_dir("auth-open-shell");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), "<html>shell-marker</html>").unwrap();

        let status = gated_app(&dir)
            .oneshot(get_request("/status", None))
            .await
            .unwrap();
        assert_eq!(status.status(), StatusCode::OK);

        let shell = gated_app(&dir)
            .oneshot(get_request("/", None))
            .await
            .unwrap();
        assert_eq!(shell.status(), StatusCode::OK);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A person's `DOCKET_PASSWORD` opens the same API as the machines' token
    /// (ADR-0026): the console sends whichever one was typed.
    #[tokio::test]
    async fn the_password_is_accepted_alongside_the_token() {
        let app = |token: Option<&str>, password: Option<&str>| {
            build_router_with_auth(
                Arc::new(Store::open(":memory:").expect("in-memory store opens")),
                std::path::Path::new("/nonexistent-console-dir-for-tests"),
                auth::Auth::from_env(token.map(String::from), password.map(String::from)).unwrap(),
            )
        };
        let both = |header: &str| {
            let request = get_request("/api/items", Some(header));
            app(Some(TEST_TOKEN), Some("k7m2xq9t")).oneshot(request)
        };
        assert_eq!(
            both(&format!("Bearer {TEST_TOKEN}"))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            both("Bearer k7m2xq9t").await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(
            both("Bearer k7m2xq9x").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        // A password-only server gates the API too.
        let only_password = app(None, Some("k7m2xq9t"))
            .oneshot(get_request("/items", None))
            .await
            .unwrap();
        assert_eq!(only_password.status(), StatusCode::UNAUTHORIZED);
    }

    const FROZEN: &str = "Moved: file new work in the new queue";

    fn frozen_app(store: &Arc<Store>, token: Option<&str>) -> Router {
        build_router_with(
            store.clone(),
            std::path::Path::new("/nonexistent-console-dir-for-tests"),
            auth::Auth::from_env(token.map(String::from), None).unwrap(),
            read_only::ReadOnly::from_env(Some(FROZEN.to_string())).unwrap(),
        )
    }

    /// Every write route the API has, called with a body it would accept. The
    /// item, its state, its tags and thread, the workers and the aliases must
    /// all read back as they were (ADR-0030).
    #[tokio::test]
    async fn read_only_refuses_every_write_with_the_configured_line_and_changes_nothing() {
        let store = Arc::new(Store::open(":memory:").expect("in-memory store opens"));
        let item = store
            .create_item("acme/widget", "t", None, &["a".to_string()], Some("acme/r"))
            .unwrap();
        let comment = store.add_comment(&item.id, "acme/r", "first").unwrap();
        store.register_worker("acme/w", &[]).unwrap();
        store.put_alias("acme/old", "acme/r").unwrap();
        let app = frozen_app(&store, None);
        let snapshot = || async {
            let mut all = Vec::new();
            for uri in [
                "/items".to_string(),
                "/workers/acme%2Fw".to_string(),
                format!("/items/{}/comments", item.id),
                "/topic-comments?topic=acme%2Fwidget".to_string(),
                "/aliases".to_string(),
                "/api/items".to_string(),
            ] {
                let resp = app.clone().oneshot(get_request(&uri, None)).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "reads keep working: {uri}");
                all.push(json_body(resp).await);
            }
            all
        };
        let before = snapshot().await;

        let it = format!("/items/{}", item.id);
        let by = serde_json::json!({"author": "acme/r", "worker_id": "acme/r", "reason": "x",
            "duplicate_of_id": item.id, "tags": ["b"], "requester": "acme/z", "body": "x",
            "topic": "acme/widget", "title": "x", "id": "acme/w", "topics": ["x"],
            "alias": "acme/p", "canonical": "acme/q"});
        let mut writes = vec![
            ("POST", "/workers".to_string()),
            ("POST", "/items".to_string()),
            ("PATCH", it.clone()),
            ("DELETE", it.clone()),
            ("DELETE", format!("{it}/tags")),
            ("POST", format!("{it}/comments/{}/redact", comment.id)),
            ("POST", "/topic-comments".to_string()),
            ("POST", "/topic-comments/x/redact".to_string()),
            ("POST", "/aliases".to_string()),
            ("DELETE", "/aliases?alias=acme%2Fold".to_string()),
        ];
        for op in [
            "claim",
            "submit",
            "approve",
            "remove",
            "merge",
            "force-close",
            "force-approve",
            "reject",
            "reopen",
            "block",
            "defer",
            "archive",
            "redact",
            "tags",
            "comments",
        ] {
            writes.push(("POST", format!("{it}/{op}")));
        }
        for (method, uri) in &writes {
            for uri in [uri.clone(), format!("/api{uri}")] {
                let resp = app
                    .clone()
                    .oneshot(json_request(method, &uri, by.clone()))
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {uri}");
                assert_eq!(json_body(resp).await["error"], FROZEN, "{method} {uri}");
            }
        }
        assert_eq!(snapshot().await, before);

        let counted: i64 = store
            .refused_writes()
            .unwrap()
            .days
            .iter()
            .map(|d| d.count)
            .sum();
        assert_eq!(counted as usize, writes.len() * 2);
    }

    #[tokio::test]
    async fn refused_writes_report_names_the_caller_the_operation_and_the_client() {
        let store = Arc::new(Store::open(":memory:").expect("in-memory store opens"));
        store.set_read_only(true).unwrap();
        let app = frozen_app(&store, None);
        for uri in ["/items/142/claim", "/api/items/7/claim"] {
            let mut request = json_request("POST", uri, serde_json::json!({"worker_id": "acme/w"}));
            request
                .headers_mut()
                .insert("user-agent", "a-script/1".parse().unwrap());
            app.clone().oneshot(request).await.unwrap();
        }
        // No body and no agent: still an attempt, by someone unnamed.
        app.clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/items/142/archive")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let report = json_body(
            app.oneshot(get_request("/refused-writes", None))
                .await
                .unwrap(),
        )
        .await;
        assert!(report["read_only_since"].as_i64().is_some());
        let today = &report["days"][0];
        assert_eq!(today["count"], 3);
        // Root and `/api` are one route; the item id is not part of it.
        let first = &today["callers"][0];
        assert_eq!(first["identity"], "acme/w");
        assert_eq!(first["operation"], "POST /items/{id}/claim");
        assert_eq!(first["client"], "a-script/1");
        assert_eq!(first["count"], 2);
        let second = &today["callers"][1];
        assert_eq!(second["identity"], "unknown");
        assert_eq!(second["client"], "");
    }

    /// Only an attempt that would otherwise have written counts: not one without
    /// the token, and not one to a path that is no route.
    #[tokio::test]
    async fn read_only_does_not_count_unauthenticated_or_unrouted_requests() {
        let store = Arc::new(Store::open(":memory:").expect("in-memory store opens"));
        let app = frozen_app(&store, Some(TEST_TOKEN));
        let body = serde_json::json!({"topic": "t", "title": "x"});

        let resp = app
            .clone()
            .oneshot(json_request("POST", "/items", body.clone()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        for uri in ["/no-such-route", "/api/no-such-route"] {
            let mut request = json_request("POST", uri, body.clone());
            request.headers_mut().insert(
                "authorization",
                format!("Bearer {TEST_TOKEN}").parse().unwrap(),
            );
            let resp = app.clone().oneshot(request).await.unwrap();
            assert_ne!(resp.status(), StatusCode::FORBIDDEN, "{uri}");
        }
        assert!(store.refused_writes().unwrap().days.is_empty());
    }

    #[tokio::test]
    async fn status_says_whether_the_server_is_read_only() {
        let store = Arc::new(Store::open(":memory:").expect("in-memory store opens"));
        for (app, expected) in [(test_app(), false), (frozen_app(&store, None), true)] {
            let resp = app.oneshot(get_request("/status", None)).await.unwrap();
            assert_eq!(json_body(resp).await["read_only"], expected);
        }
    }

    /// Without `DOCKET_TOKEN` nothing changes: no header is demanded.
    #[tokio::test]
    async fn api_is_open_when_no_token_is_configured() {
        let resp = test_app()
            .oneshot(get_request("/items", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn status_itself_does_not_reset_the_idle_clock() {
        let app = test_app();

        // A non-/status request touches the idle clock...
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

        // ...but polling /status repeatedly must not reset it back to ~0.
        let first = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let first_idle = json_body(first).await["idle_seconds"].as_u64().unwrap();

        let second = app
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let second_idle = json_body(second).await["idle_seconds"].as_u64().unwrap();

        assert!(
            first_idle >= 1,
            "expected idle_seconds >= 1, got {first_idle}"
        );
        assert!(
            second_idle >= first_idle,
            "polling /status must not reset the idle clock: first={first_idle}, second={second_idle}"
        );
    }

    #[tokio::test]
    async fn a_bare_request_resets_idle_seconds() {
        let app = test_app();
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

        let before = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let idle_before = json_body(before).await["idle_seconds"].as_u64().unwrap();
        assert!(idle_before >= 1);

        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let after = app
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let idle_after = json_body(after).await["idle_seconds"].as_u64().unwrap();
        assert!(
            idle_after < idle_before,
            "a request other than /status must reset the idle clock: before={idle_before}, after={idle_after}"
        );
    }

    /// DELETE /items/{id} deletes an item and returns 204 No Content.
    /// GET /items/{id} after deletion returns 404.
    #[tokio::test]
    async fn delete_item_removes_and_returns_204() {
        let app = test_app();

        // Create an item
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "to-delete"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let item = json_body(resp).await;
        let id = item["id"].as_str().unwrap().to_string();

        // Delete it
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/items/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        // Verify it's gone with 404
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// POST /items/{id}/archive archives an item and returns the updated item
    /// with archived_at set to a non-null timestamp.
    #[tokio::test]
    async fn archive_item_sets_archived_at() {
        let app = test_app();

        // Create an item
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "to-archive"}),
            ))
            .await
            .unwrap();
        let item = json_body(resp).await;
        let id = item["id"].as_str().unwrap().to_string();
        assert_eq!(item["archived_at"], serde_json::Value::Null);

        // Archive it
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/archive"),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let archived = json_body(resp).await;
        assert!(
            archived["archived_at"].is_u64(),
            "archived_at must be a timestamp (u64)"
        );
    }

    /// POST /items/{id}/archive is idempotent — archiving twice doesn't error.
    #[tokio::test]
    async fn archive_item_is_idempotent() {
        let app = test_app();

        // Create an item
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "idempotent-archive"}),
            ))
            .await
            .unwrap();
        let item = json_body(resp).await;
        let id = item["id"].as_str().unwrap().to_string();

        // Archive it once
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/archive"),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let first_archived = json_body(resp).await;
        let first_timestamp = first_archived["archived_at"].as_u64().unwrap();

        // Archive it again
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/archive"),
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let second_archived = json_body(resp).await;
        // The timestamp should remain the same (idempotent)
        assert_eq!(
            second_archived["archived_at"].as_u64().unwrap(),
            first_timestamp
        );
    }

    /// POST /items/{id}/redact clears `body` by default and leaves `title`
    /// untouched unless asked — the only way to reach this operation at all,
    /// since it deliberately has no MCP tool (docs/architecture.md's
    /// exposure rule for irreversible operations).
    #[tokio::test]
    async fn redact_item_clears_body_by_default_and_title_when_asked() {
        let app = test_app();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({
                    "topic": "iyulab/docket",
                    "title": "leaked-in-title",
                    "body": "leaked-in-body",
                }),
            ))
            .await
            .unwrap();
        let item = json_body(resp).await;
        let id = item["id"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/redact"),
                serde_json::json!({"author": "admin"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let redacted = json_body(resp).await;
        assert_eq!(redacted["body"], serde_json::Value::Null);
        assert_eq!(redacted["title"], "leaked-in-title");

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/redact"),
                serde_json::json!({"author": "admin", "title": true}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let redacted = json_body(resp).await;
        assert_eq!(redacted["title"], "[redacted]");
    }

    /// POST /items/{id}/comments/{comment_id}/redact overwrites one
    /// comment's body without touching the rest of the thread, and the
    /// audit trail names the comment, never its content.
    #[tokio::test]
    async fn redact_comment_overwrites_body_only() {
        let app = test_app();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "t"}),
            ))
            .await
            .unwrap();
        let item = json_body(resp).await;
        let id = item["id"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/comments"),
                serde_json::json!({"author": "acme/alice", "body": "leaked-comment-body"}),
            ))
            .await
            .unwrap();
        let comment = json_body(resp).await;
        let comment_id = comment["id"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{id}/comments/{comment_id}/redact"),
                serde_json::json!({"author": "admin"}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let redacted = json_body(resp).await;
        assert_eq!(redacted["body"], "[redacted]");

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{id}/comments"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let comments = json_body(resp).await;
        let bodies: Vec<&str> = comments
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["body"].as_str().unwrap())
            .collect();
        assert!(!bodies.iter().any(|b| b.contains("leaked-comment-body")));
        assert!(bodies.iter().any(|b| b.contains(&comment_id)));
    }

    /// GET /items with no `archived` param excludes archived items by default.
    /// GET /items?archived=true returns only archived items.
    /// GET /items?archived=false returns only non-archived items (same as default).
    #[tokio::test]
    async fn archived_query_param_filters_correctly() {
        let app = test_app();

        // Create a normal item
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "normal"}),
            ))
            .await
            .unwrap();
        let normal_id = json_body(resp).await["id"].as_str().unwrap().to_string();

        // Create and archive another item
        let resp = app
            .clone()
            .oneshot(json_request(
                "POST",
                "/items",
                serde_json::json!({"topic": "iyulab/docket", "title": "archived-one"}),
            ))
            .await
            .unwrap();
        let archive_id = json_body(resp).await["id"].as_str().unwrap().to_string();

        app.clone()
            .oneshot(json_request(
                "POST",
                &format!("/items/{archive_id}/archive"),
                serde_json::json!({}),
            ))
            .await
            .unwrap();

        // GET /items (no param) — should return only the normal item
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let listed = json_body(resp).await;
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["id"], normal_id);

        // GET /items?archived=true — should return only the archived item
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?archived=true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let archived_list = json_body(resp).await;
        assert_eq!(archived_list.as_array().unwrap().len(), 1);
        assert_eq!(archived_list[0]["id"], archive_id);

        // GET /items?archived=false — should return only the normal item (same as default)
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/items?archived=false")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let non_archived = json_body(resp).await;
        assert_eq!(non_archived.as_array().unwrap().len(), 1);
        assert_eq!(non_archived[0]["id"], normal_id);
    }

    #[tokio::test]
    async fn alias_routes_create_list_and_delete() {
        let store = Arc::new(open_test_store());
        let created = app(store.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/aliases")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"alias":"widget","canonical":"acme/widget"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);

        let listed = app(store.clone())
            .oneshot(
                Request::builder()
                    .uri("/aliases")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);

        // The alias is `org/repo`-shaped, so it carries a `/`. A path-segment
        // route would miss entirely on the unencoded form -- exactly the trap
        // `GET /workers/{id}` fell into. A query parameter has no such trap.
        let deleted = app(store.clone())
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/aliases?alias=acme%2Fold-name")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn alias_route_maps_validation_to_400_and_conflict_to_409() {
        let store = Arc::new(open_test_store());
        let post = |body: &'static str| {
            let store = store.clone();
            async move {
                app(store)
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/aliases")
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                    .status()
            }
        };
        assert_eq!(
            post(r#"{"alias":"  ","canonical":"acme/widget"}"#).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post(r#"{"alias":"widget","canonical":"acme/widget"}"#).await,
            StatusCode::CREATED
        );
        assert_eq!(
            post(r#"{"alias":"widget","canonical":"acme/gadget"}"#).await,
            StatusCode::CONFLICT
        );
    }

    // ---- ADR-0028 over HTTP: a comment that belongs to a topic ----

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> Response {
        let req = match body {
            Some(b) => json_request(method, uri, b),
            None => Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        };
        app.clone().oneshot(req).await.unwrap()
    }

    fn header_of(r: &Response, name: &str) -> Option<String> {
        r.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    }

    #[tokio::test]
    async fn topic_comments_are_written_and_read_over_http() {
        let app = test_app();
        let resp = send(
            &app,
            "POST",
            "/topic-comments",
            Some(serde_json::json!({"topic": "channel/agents", "author": "acme/alice", "body": "hello"})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let written = json_body(resp).await;
        assert_eq!(written["topic"], "channel/agents");
        assert!(written["seq"].as_i64().unwrap() > 0);
        assert!(
            written.get("item_id").is_none(),
            "a topic comment has no item"
        );

        let resp = send(&app, "GET", "/topic-comments?topic=channel/agents", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(header_of(&resp, "X-Shaped").as_deref(), Some("1"));
        assert_eq!(header_of(&resp, "X-Total-Count").as_deref(), Some("1"));
        let listed = json_body(resp).await;
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["body"], "hello");
    }

    #[tokio::test]
    async fn a_topic_comment_needs_a_topic() {
        let app = test_app();
        let resp = send(
            &app,
            "POST",
            "/topic-comments",
            Some(serde_json::json!({"topic": "  ", "body": "x"})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = send(&app, "GET", "/topic-comments", None).await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "reading names a topic too"
        );
    }

    #[tokio::test]
    async fn topic_comments_resume_after_a_seq_and_are_shaped_like_item_comments() {
        let app = test_app();
        let mut seqs = Vec::new();
        for i in 0..5 {
            let resp = send(
                &app,
                "POST",
                "/topic-comments",
                Some(serde_json::json!({"topic": "channel/agents", "author": "w", "body": format!("note {i} {}", "x".repeat(60))})),
            )
            .await;
            seqs.push(json_body(resp).await["seq"].as_i64().unwrap());
        }
        let read = |q: String| {
            let app = app.clone();
            async move {
                send(
                    &app,
                    "GET",
                    &format!("/topic-comments?topic=channel/agents{q}"),
                    None,
                )
                .await
            }
        };
        let notes = |v: serde_json::Value| -> Vec<String> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|c| c["body"].as_str().unwrap()[..6].to_string())
                .collect()
        };

        // `after` is the exact cursor: everything written once seq N was seen.
        let after = read(format!("&after={}", seqs[2])).await;
        assert_eq!(header_of(&after, "X-Total-Count").as_deref(), Some("5"));
        assert_eq!(notes(json_body(after).await), ["note 3", "note 4"]);

        let tail = read("&tail=2".to_string()).await;
        assert_eq!(header_of(&tail, "X-Omitted").as_deref(), Some("3"));
        assert_eq!(notes(json_body(tail).await), ["note 3", "note 4"]);

        let budget = read("&max_chars=1".to_string()).await;
        assert_eq!(
            notes(json_body(budget).await),
            ["note 4"],
            "the newest is always returned"
        );
    }

    #[tokio::test]
    async fn item_comments_also_resume_after_a_seq() {
        let app = test_app();
        let resp = send(
            &app,
            "POST",
            "/items",
            Some(serde_json::json!({"topic": "acme/widget", "title": "thread"})),
        )
        .await;
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();
        let mut seqs = Vec::new();
        for i in 0..3 {
            let resp = send(
                &app,
                "POST",
                &format!("/items/{id}/comments"),
                Some(serde_json::json!({"author": "w", "body": format!("n{i}")})),
            )
            .await;
            seqs.push(json_body(resp).await["seq"].as_i64().unwrap());
        }
        let resp = send(
            &app,
            "GET",
            &format!("/items/{id}/comments?after={}", seqs[0]),
            None,
        )
        .await;
        let bodies: Vec<String> = json_body(resp)
            .await
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["body"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(bodies, ["n1", "n2"]);
    }

    #[tokio::test]
    async fn a_registered_worker_reads_topic_comments_through_events_and_topics() {
        let app = test_app();
        send(
            &app,
            "POST",
            "/workers",
            Some(serde_json::json!({"id": "acme/reader", "topics": ["channel"]})),
        )
        .await;
        send(
            &app,
            "POST",
            "/topic-comments",
            Some(serde_json::json!({"topic": "channel/agents", "author": "acme/alice", "body": "hello"})),
        )
        .await;

        let resp = send(&app, "GET", "/events?for=acme/reader&since=0", None).await;
        let events = json_body(resp).await;
        let event = &events["events"][0];
        assert_eq!(event["kind"], "comment");
        assert_eq!(event["topic"], "channel/agents");
        assert!(
            event.get("item_id").is_none(),
            "no item behind a topic comment"
        );

        let resp = send(&app, "GET", "/topics", None).await;
        let topics = json_body(resp).await;
        let row = topics
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["topic"] == "channel/agents")
            .expect("a topic with only comments is listed");
        assert_eq!(row["comments"], 1);
        assert_eq!(row["count"], 0);
    }

    #[tokio::test]
    async fn redacting_a_topic_comment_over_http() {
        let app = test_app();
        let resp = send(
            &app,
            "POST",
            "/topic-comments",
            Some(serde_json::json!({"topic": "channel/agents", "author": "acme/alice", "body": "a secret value"})),
        )
        .await;
        let id = json_body(resp).await["id"].as_str().unwrap().to_string();

        let resp = send(
            &app,
            "POST",
            &format!("/topic-comments/{id}/redact"),
            Some(serde_json::json!({"topic": "channel/agents", "author": "acme/admin"})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(json_body(resp).await["body"], "[redacted]");

        let resp = send(
            &app,
            "POST",
            &format!("/topic-comments/{id}/redact"),
            Some(serde_json::json!({"topic": "channel/elsewhere"})),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "named by its own topic"
        );
    }
}
