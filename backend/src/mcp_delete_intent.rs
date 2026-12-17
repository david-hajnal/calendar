use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Extension, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};

use crate::{
    authorization::{
        AuthorizationDecision, CalendarAction, CalendarRole, PlatformRole,
        authorize_calendar_action,
    },
    event::{EventService, EventServiceError},
    identity::UserStatus,
    sessions::{AuthenticatedSession, SessionManager},
};

pub const DELETE_INTENT_TTL_SECONDS: i64 = 86_400;
pub const MAX_DECISION_BATCH: usize = 50;
const MAX_PENDING_LISTED: i64 = 100;
pub const MAX_PENDING_PER_CLIENT: i64 = 50;

pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| chrono::Utc::now().timestamp())
}

#[derive(Debug, Deserialize)]
pub struct NewDeleteIntent {
    pub user_id: i64,
    pub oauth_client_id: String,
    pub event_id: i64,
    pub calendar_id: i64,
    pub event_version: i64,
}

#[derive(Debug, Serialize)]
pub struct DeleteIntentRecord {
    pub intent_id: String,
    pub user_id: i64,
    pub oauth_client_id: String,
    pub event_id: i64,
    pub calendar_id: i64,
    pub event_version: i64,
    pub expires_at: i64,
    pub confirmation_state: String,
    pub confirmation_url: String,
}

#[derive(Debug, Deserialize)]
pub struct CommitDeleteIntent {
    pub user_id: i64,
    pub oauth_client_id: String,
}

#[derive(Debug, Serialize)]
pub struct CommitOutcome {
    pub deleted: bool,
}

#[derive(Debug)]
pub enum DeleteIntentError {
    NotFound,
    NotOwned,
    NotConfirmed,
    Rejected,
    Expired,
    AlreadyCommitted,
    EventVersionMismatch,
    EventNotFound,
    EventReadOnly,
    TooManyPending,
    InvalidRequest(&'static str),
    Internal,
}

impl DeleteIntentError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound => "intent_not_found",
            Self::NotOwned => "intent_not_owned",
            Self::NotConfirmed => "intent_not_confirmed",
            Self::Rejected => "intent_rejected",
            Self::Expired => "intent_expired",
            Self::AlreadyCommitted => "intent_already_committed",
            Self::EventVersionMismatch => "event_version_mismatch",
            Self::EventNotFound => "event_not_found",
            Self::EventReadOnly => "event_read_only",
            Self::TooManyPending => "too_many_pending_intents",
            Self::InvalidRequest(_) => "invalid_request",
            Self::Internal => "internal_error",
        }
    }

    pub fn status(&self) -> StatusCode {
        match self {
            Self::NotFound | Self::EventNotFound => StatusCode::NOT_FOUND,
            Self::NotOwned => StatusCode::FORBIDDEN,
            Self::Expired => StatusCode::GONE,
            Self::NotConfirmed
            | Self::Rejected
            | Self::AlreadyCommitted
            | Self::EventVersionMismatch
            | Self::EventReadOnly => StatusCode::CONFLICT,
            Self::TooManyPending => StatusCode::TOO_MANY_REQUESTS,
            Self::InvalidRequest(_) => StatusCode::BAD_REQUEST,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn message(&self) -> &'static str {
        match self {
            Self::NotFound => "delete intent not found",
            Self::NotOwned => "delete intent belongs to a different user or client",
            Self::NotConfirmed => "delete intent has not been confirmed by the calendar owner",
            Self::Rejected => "delete intent was rejected by the calendar owner",
            Self::Expired => "delete intent has expired",
            Self::AlreadyCommitted => "delete intent was already committed",
            Self::EventVersionMismatch => "event changed after the delete intent was prepared",
            Self::EventNotFound => "event not found or not deletable by the intent owner",
            Self::EventReadOnly => "event is read-only and cannot be deleted",
            Self::TooManyPending => "too many pending delete intents for this client",
            Self::InvalidRequest(message) => message,
            Self::Internal => "internal error",
        }
    }
}

impl IntoResponse for DeleteIntentError {
    fn into_response(self) -> Response {
        let body = serde_json::json!({
            "error": { "code": self.code(), "message": self.message() }
        });
        (self.status(), Json(body)).into_response()
    }
}

impl From<sqlx::Error> for DeleteIntentError {
    fn from(_: sqlx::Error) -> Self {
        tracing::error!(error_code = "delete_intent_database_error");
        Self::Internal
    }
}

#[derive(Debug, FromRow)]
struct IntentRow {
    id: String,
    user_id: i64,
    oauth_client_id: String,
    event_id: i64,
    calendar_id: i64,
    event_version: i64,
    confirmation_state: String,
    expires_at: i64,
}

impl IntentRow {
    fn into_record(self, app_origin: &str) -> DeleteIntentRecord {
        let confirmation_url = confirmation_url(app_origin, &self.id);
        DeleteIntentRecord {
            intent_id: self.id,
            user_id: self.user_id,
            oauth_client_id: self.oauth_client_id,
            event_id: self.event_id,
            calendar_id: self.calendar_id,
            event_version: self.event_version,
            expires_at: self.expires_at,
            confirmation_state: self.confirmation_state,
            confirmation_url,
        }
    }
}

pub fn confirmation_url(app_origin: &str, intent_id: &str) -> String {
    format!(
        "{}/confirm-delete/{}",
        app_origin.trim_end_matches('/'),
        intent_id
    )
}

const INTENT_COLUMNS: &str = "id, user_id, oauth_client_id, event_id, calendar_id, event_version, confirmation_state, expires_at";

async fn fetch_intent(
    pool: &SqlitePool,
    intent_id: &str,
) -> Result<Option<IntentRow>, sqlx::Error> {
    sqlx::query_as::<_, IntentRow>(&format!(
        "SELECT {INTENT_COLUMNS} FROM delete_intent WHERE id = ?"
    ))
    .bind(intent_id)
    .fetch_optional(pool)
    .await
}

async fn ensure_user_can_delete_event(
    pool: &SqlitePool,
    request: &NewDeleteIntent,
) -> Result<(), DeleteIntentError> {
    let role: Option<String> =
        sqlx::query_scalar("SELECT role FROM calendar_acl WHERE calendar_id = ? AND user_id = ?")
            .bind(request.calendar_id)
            .bind(request.user_id)
            .fetch_optional(pool)
            .await?;
    let allowed = role
        .as_deref()
        .and_then(|role| role.parse::<CalendarRole>().ok())
        .map(|role| {
            authorize_calendar_action(
                UserStatus::Registered,
                Some(PlatformRole::User),
                Some(role),
                CalendarAction::EditAnyEvent,
            ) == AuthorizationDecision::Allow
        })
        .unwrap_or(false);
    if !allowed {
        return Err(DeleteIntentError::EventNotFound);
    }
    let version: Option<i64> =
        sqlx::query_scalar("SELECT version FROM events WHERE calendar_id = ? AND id = ?")
            .bind(request.calendar_id)
            .bind(request.event_id)
            .fetch_optional(pool)
            .await?;
    match version {
        None => Err(DeleteIntentError::EventNotFound),
        Some(version) if version != request.event_version => {
            Err(DeleteIntentError::EventVersionMismatch)
        }
        Some(_) => Ok(()),
    }
}

pub async fn create_intent(
    pool: &SqlitePool,
    clock: &Clock,
    app_origin: &str,
    request: NewDeleteIntent,
) -> Result<DeleteIntentRecord, DeleteIntentError> {
    let now = clock();
    ensure_user_can_delete_event(pool, &request).await?;
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delete_intent
         WHERE user_id = ? AND oauth_client_id = ? AND confirmation_state = 'pending' AND expires_at > ?",
    )
    .bind(request.user_id)
    .bind(&request.oauth_client_id)
    .bind(now)
    .fetch_one(pool)
    .await?;
    if pending >= MAX_PENDING_PER_CLIENT {
        return Err(DeleteIntentError::TooManyPending);
    }
    let intent_id = uuid::Uuid::new_v4().to_string();
    let expires_at = now + DELETE_INTENT_TTL_SECONDS;
    sqlx::query(
        "INSERT INTO delete_intent (id, user_id, oauth_client_id, event_id, calendar_id, event_version, confirmation_state, expires_at)
         VALUES (?, ?, ?, ?, ?, ?, 'pending', ?)",
    )
    .bind(&intent_id)
    .bind(request.user_id)
    .bind(&request.oauth_client_id)
    .bind(request.event_id)
    .bind(request.calendar_id)
    .bind(request.event_version)
    .bind(expires_at)
    .execute(pool)
    .await?;
    Ok(DeleteIntentRecord {
        confirmation_url: confirmation_url(app_origin, &intent_id),
        intent_id,
        user_id: request.user_id,
        oauth_client_id: request.oauth_client_id,
        event_id: request.event_id,
        calendar_id: request.calendar_id,
        event_version: request.event_version,
        expires_at,
        confirmation_state: "pending".to_owned(),
    })
}

pub async fn get_intent(
    pool: &SqlitePool,
    app_origin: &str,
    intent_id: &str,
) -> Result<DeleteIntentRecord, DeleteIntentError> {
    fetch_intent(pool, intent_id)
        .await?
        .map(|row| row.into_record(app_origin))
        .ok_or(DeleteIntentError::NotFound)
}

pub async fn commit_intent(
    pool: &SqlitePool,
    event_service: &EventService,
    clock: &Clock,
    intent_id: &str,
    request: &CommitDeleteIntent,
) -> Result<CommitOutcome, DeleteIntentError> {
    let intent = fetch_intent(pool, intent_id)
        .await?
        .ok_or(DeleteIntentError::NotFound)?;
    if intent.user_id != request.user_id || intent.oauth_client_id != request.oauth_client_id {
        return Err(DeleteIntentError::NotOwned);
    }
    match intent.confirmation_state.as_str() {
        "committed" => return Err(DeleteIntentError::AlreadyCommitted),
        "rejected" => return Err(DeleteIntentError::Rejected),
        "confirmed" => {}
        _ => return Err(DeleteIntentError::NotConfirmed),
    }
    let now = clock();
    if intent.expires_at <= now {
        return Err(DeleteIntentError::Expired);
    }
    let claimed = sqlx::query(
        "UPDATE delete_intent SET confirmation_state = 'committed', decided_at = ?
         WHERE id = ? AND confirmation_state = 'confirmed' AND expires_at > ?",
    )
    .bind(now)
    .bind(intent_id)
    .bind(now)
    .execute(pool)
    .await?;
    if claimed.rows_affected() != 1 {
        return Err(DeleteIntentError::AlreadyCommitted);
    }
    let deletion = event_service
        .delete_if_version(
            intent.user_id,
            false,
            intent.calendar_id,
            intent.event_id,
            Some(intent.event_version),
        )
        .await;
    match deletion {
        Ok(()) => Ok(CommitOutcome { deleted: true }),
        Err(error) => {
            sqlx::query(
                "UPDATE delete_intent SET confirmation_state = 'confirmed' WHERE id = ? AND confirmation_state = 'committed'",
            )
            .bind(intent_id)
            .execute(pool)
            .await?;
            Err(match error {
                EventServiceError::Conflict { .. } => DeleteIntentError::EventVersionMismatch,
                EventServiceError::NotFound => DeleteIntentError::EventNotFound,
                EventServiceError::ReadOnly => DeleteIntentError::EventReadOnly,
                _ => DeleteIntentError::Internal,
            })
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Decision {
    Confirm,
    Reject,
}

impl Decision {
    fn parse(value: &str) -> Result<Self, DeleteIntentError> {
        match value {
            "confirm" => Ok(Self::Confirm),
            "reject" => Ok(Self::Reject),
            _ => Err(DeleteIntentError::InvalidRequest(
                "decision must be confirm or reject",
            )),
        }
    }

    fn target_state(self) -> &'static str {
        match self {
            Self::Confirm => "confirmed",
            Self::Reject => "rejected",
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct DecisionRequest {
    pub decision: String,
    pub intent_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct DecisionResult {
    pub intent_id: String,
    pub outcome: &'static str,
}

#[derive(Debug, Serialize)]
pub struct DecisionResponse {
    pub results: Vec<DecisionResult>,
}

async fn decide_one(
    pool: &SqlitePool,
    now: i64,
    user_id: i64,
    decision: Decision,
    intent_id: &str,
) -> Result<&'static str, sqlx::Error> {
    let Some(intent) = fetch_intent(pool, intent_id)
        .await?
        .filter(|intent| intent.user_id == user_id)
    else {
        return Ok("intent_not_found");
    };
    let target = decision.target_state();
    if intent.confirmation_state == "committed" {
        return Ok("intent_already_committed");
    }
    if intent.confirmation_state == target {
        return Ok(target);
    }
    let withdrawing = decision == Decision::Reject && intent.confirmation_state == "confirmed";
    if intent.confirmation_state != "pending" && !withdrawing {
        return Ok("intent_already_decided");
    }
    if intent.expires_at <= now {
        return Ok("intent_expired");
    }
    if decision == Decision::Confirm {
        let current: Option<i64> =
            sqlx::query_scalar("SELECT version FROM events WHERE calendar_id = ? AND id = ?")
                .bind(intent.calendar_id)
                .bind(intent.event_id)
                .fetch_optional(pool)
                .await?;
        if current != Some(intent.event_version) {
            return Ok("event_changed");
        }
    }
    let updated = sqlx::query(
        "UPDATE delete_intent SET confirmation_state = ?, decided_at = ?
         WHERE id = ? AND user_id = ? AND expires_at > ?
           AND (confirmation_state = 'pending' OR (? AND confirmation_state = 'confirmed'))",
    )
    .bind(target)
    .bind(now)
    .bind(intent_id)
    .bind(user_id)
    .bind(now)
    .bind(withdrawing)
    .execute(pool)
    .await?;
    Ok(if updated.rows_affected() == 1 {
        target
    } else {
        "intent_already_decided"
    })
}

pub async fn decide_intents(
    pool: &SqlitePool,
    clock: &Clock,
    user_id: i64,
    request: DecisionRequest,
) -> Result<DecisionResponse, DeleteIntentError> {
    let decision = Decision::parse(&request.decision)?;
    if request.intent_ids.is_empty() {
        return Err(DeleteIntentError::InvalidRequest(
            "intent_ids must not be empty",
        ));
    }
    if request.intent_ids.len() > MAX_DECISION_BATCH {
        return Err(DeleteIntentError::InvalidRequest(
            "too many intent_ids in one decision",
        ));
    }
    let now = clock();
    let mut results = Vec::with_capacity(request.intent_ids.len());
    for intent_id in request.intent_ids {
        let outcome = decide_one(pool, now, user_id, decision, &intent_id).await?;
        results.push(DecisionResult { intent_id, outcome });
    }
    Ok(DecisionResponse { results })
}

#[derive(Debug, Serialize)]
pub struct IntentEventView {
    pub title: String,
    pub start_utc: Option<i64>,
    pub end_utc: Option<i64>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub timezone: Option<String>,
    pub is_series: bool,
}

#[derive(Debug, Serialize)]
pub struct IntentView {
    pub intent_id: String,
    pub calendar_id: i64,
    pub event_id: i64,
    pub oauth_client_id: String,
    pub state: String,
    pub expires_at: i64,
    pub event_changed: bool,
    pub event: Option<IntentEventView>,
}

#[derive(Debug, Serialize)]
pub struct IntentListResponse {
    pub intents: Vec<IntentView>,
}

#[derive(Debug, FromRow)]
struct IntentViewRow {
    id: String,
    calendar_id: i64,
    event_id: i64,
    oauth_client_id: String,
    confirmation_state: String,
    expires_at: i64,
    event_version: i64,
    title: Option<String>,
    current_version: Option<i64>,
    timed_start_utc: Option<i64>,
    timed_end_utc: Option<i64>,
    event_timezone: Option<String>,
    all_day_start_date: Option<String>,
    all_day_end_date: Option<String>,
    is_series: Option<i64>,
}

impl IntentViewRow {
    fn into_view(self, now: i64) -> IntentView {
        let expired = self.expires_at <= now
            && matches!(self.confirmation_state.as_str(), "pending" | "confirmed");
        let event_changed = self.current_version != Some(self.event_version);
        let event = self.title.map(|title| IntentEventView {
            title,
            start_utc: self.timed_start_utc,
            end_utc: self.timed_end_utc,
            start_date: self.all_day_start_date,
            end_date: self.all_day_end_date,
            timezone: self.event_timezone,
            is_series: self.is_series == Some(1),
        });
        IntentView {
            intent_id: self.id,
            calendar_id: self.calendar_id,
            event_id: self.event_id,
            oauth_client_id: self.oauth_client_id,
            state: if expired {
                "expired".to_owned()
            } else {
                self.confirmation_state
            },
            expires_at: self.expires_at,
            event_changed,
            event,
        }
    }
}

const VIEW_SELECT: &str = "SELECT d.id, d.calendar_id, d.event_id, d.oauth_client_id, d.confirmation_state, d.expires_at, d.event_version,
        e.title, e.version AS current_version, e.timed_start_utc, e.timed_end_utc, e.event_timezone,
        e.all_day_start_date, e.all_day_end_date,
        CASE WHEN e.id IS NULL THEN NULL WHEN e.recurrence_rule IS NULL THEN 0 ELSE 1 END AS is_series
 FROM delete_intent d
 LEFT JOIN events e ON e.id = d.event_id AND e.calendar_id = d.calendar_id
   AND EXISTS (
     SELECT 1 FROM calendar_acl a
     WHERE a.calendar_id = d.calendar_id AND a.user_id = d.user_id
       AND a.role IN ('owner', 'manager', 'editor', 'viewer')
   )";

pub async fn view_intent(
    pool: &SqlitePool,
    clock: &Clock,
    user_id: i64,
    intent_id: &str,
) -> Result<IntentView, DeleteIntentError> {
    sqlx::query_as::<_, IntentViewRow>(&format!("{VIEW_SELECT} WHERE d.id = ? AND d.user_id = ?"))
        .bind(intent_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await?
        .map(|row| row.into_view(clock()))
        .ok_or(DeleteIntentError::NotFound)
}

pub async fn list_pending_intents(
    pool: &SqlitePool,
    clock: &Clock,
    user_id: i64,
) -> Result<IntentListResponse, DeleteIntentError> {
    let now = clock();
    let rows = sqlx::query_as::<_, IntentViewRow>(&format!(
        "{VIEW_SELECT} WHERE d.user_id = ? AND d.confirmation_state = 'pending' AND d.expires_at > ?
         ORDER BY d.expires_at, d.rowid LIMIT ?"
    ))
    .bind(user_id)
    .bind(now)
    .bind(MAX_PENDING_LISTED)
    .fetch_all(pool)
    .await?;
    Ok(IntentListResponse {
        intents: rows.into_iter().map(|row| row.into_view(now)).collect(),
    })
}

#[derive(Clone)]
struct DeleteIntentState {
    pool: SqlitePool,
    clock: Clock,
}

pub fn build_delete_intent_router(pool: SqlitePool, session_manager: SessionManager) -> Router {
    build_delete_intent_router_with_clock(pool, session_manager, system_clock())
}

pub fn build_delete_intent_router_with_clock(
    pool: SqlitePool,
    session_manager: SessionManager,
    clock: Clock,
) -> Router {
    Router::new()
        .route("/api/v1/mcp-delete-intents", get(list_pending))
        .route("/api/v1/mcp-delete-intents/decisions", post(decide))
        .route("/api/v1/mcp-delete-intents/:intent_id", get(read_intent))
        .layer(axum::middleware::from_fn_with_state(
            session_manager,
            crate::http::authenticated_session,
        ))
        .with_state(DeleteIntentState { pool, clock })
}

async fn list_pending(
    State(state): State<DeleteIntentState>,
    Extension(session): Extension<AuthenticatedSession>,
) -> Result<Json<IntentListResponse>, DeleteIntentError> {
    list_pending_intents(&state.pool, &state.clock, session.user.id)
        .await
        .map(Json)
}

async fn read_intent(
    State(state): State<DeleteIntentState>,
    Extension(session): Extension<AuthenticatedSession>,
    Path(intent_id): Path<String>,
) -> Result<Json<IntentView>, DeleteIntentError> {
    view_intent(&state.pool, &state.clock, session.user.id, &intent_id)
        .await
        .map(Json)
}

async fn decide(
    State(state): State<DeleteIntentState>,
    Extension(session): Extension<AuthenticatedSession>,
    Json(request): Json<DecisionRequest>,
) -> Result<Json<DecisionResponse>, DeleteIntentError> {
    decide_intents(&state.pool, &state.clock, session.user.id, request)
        .await
        .map(Json)
}
