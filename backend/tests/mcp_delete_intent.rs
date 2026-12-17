use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode, header::COOKIE},
};
use commoncal_backend::{
    admin::AdminService,
    authorization::CalendarRole,
    calendar::{CalendarRepository, CalendarService, NewCalendar},
    config::{AppConfig, Environment},
    database::connect_and_migrate,
    email::DevelopmentEmailSender,
    event::EventService,
    http::{Readiness, build_router_with_auth_flows_sessions_admin_and_calendars},
    invitations::InvitationConsumer,
    login::{AllowAllLoginRateLimiter, LoginService},
    mcp_delete_intent::build_delete_intent_router_with_clock,
    mcp_internal::{McpApiKeyAuth, build_mcp_internal_router_with_clock},
    security::{SecretKey, TokenDomain},
    sessions::{SessionManager, SessionSecurityConfig},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

const NOW: i64 = 1_750_000_000;
const ORIGIN: &str = "https://commoncal.test";
const API_KEY: &str = "internal-test-key";
const CLIENT: &str = "client-alpha";
const OTHER_CLIENT: &str = "client-beta";
const EVENT: &str = r#"{
    "title":"Synthetic planning sync",
    "description":"Synthetic private notes with dial-in PIN 000000",
    "location":"Synthetic room 7",
    "status":"confirmed",
    "start_utc":1750000100,
    "end_utc":1750003700,
    "timezone":"UTC"
}"#;

struct TestApplication {
    _temp_dir: TempDir,
    pool: SqlitePool,
    key: SecretKey,
    owner: i64,
    viewer: i64,
    stranger: i64,
    calendar_id: i64,
}

impl TestApplication {
    async fn new() -> Self {
        let temp_dir = TempDir::new().unwrap();
        let config = AppConfig::with_database_path(
            Environment::Development,
            "127.0.0.1:3000",
            None,
            temp_dir.path().join("commoncal.sqlite"),
        )
        .unwrap();
        let pool = connect_and_migrate(&config, Readiness::new())
            .await
            .unwrap();
        let owner = insert_user(&pool, "owner@example.com").await;
        let viewer = insert_user(&pool, "viewer@example.com").await;
        let stranger = insert_user(&pool, "stranger@example.com").await;
        let repository = CalendarRepository::new(pool.clone());
        let calendar = repository
            .create_calendar(
                owner,
                NewCalendar {
                    name: "Team".to_owned(),
                    description: None,
                    color: "#3367d6".to_owned(),
                    default_timezone: "UTC".to_owned(),
                    default_event_visibility: "private".to_owned(),
                    default_notification_rules_json: None,
                    created_at: NOW - 50,
                },
            )
            .await
            .unwrap();
        repository
            .add_acl(calendar.id, viewer, CalendarRole::Viewer, NOW - 10)
            .await
            .unwrap();
        Self {
            _temp_dir: temp_dir,
            pool,
            key: SecretKey::new([73; 32]),
            owner,
            viewer,
            stranger,
            calendar_id: calendar.id,
        }
    }

    fn session_manager(&self) -> SessionManager {
        SessionManager::new_at(
            self.pool.clone(),
            self.key.clone(),
            SessionSecurityConfig::new(300, 60, ORIGIN).unwrap(),
            NOW,
        )
    }

    fn router(&self) -> Router {
        let base = build_router_with_auth_flows_sessions_admin_and_calendars(
            Readiness::new(),
            InvitationConsumer::new_at(self.pool.clone(), self.key.clone(), NOW),
            LoginService::new_at(
                self.pool.clone(),
                self.key.clone(),
                300,
                300,
                "/login",
                Arc::new(DevelopmentEmailSender::new()),
                Arc::new(AllowAllLoginRateLimiter),
                NOW,
                false,
            ),
            self.session_manager(),
            AdminService::new_at(self.pool.clone(), self.key.clone(), 300, NOW),
            CalendarService::new_at(self.pool.clone(), NOW),
            EventService::new_at(self.pool.clone(), NOW),
            None,
            None,
            None,
        );
        let clock: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(|| NOW);
        base.merge(build_mcp_internal_router_with_clock(
            self.pool.clone(),
            McpApiKeyAuth::new(API_KEY),
            EventService::new_at(self.pool.clone(), NOW),
            ORIGIN.to_owned(),
            clock.clone(),
        ))
        .merge(build_delete_intent_router_with_clock(
            self.pool.clone(),
            self.session_manager(),
            clock,
        ))
    }

    async fn session_request(
        &self,
        method: Method,
        path: &str,
        user_id: i64,
        body: &str,
        with_csrf: bool,
    ) -> (StatusCode, Value) {
        let token = self.key.generate_token();
        let hash = self.key.hash_token(TokenDomain::Session, &token);
        sqlx::query(
            "INSERT INTO sessions (
                user_id, session_hash, expires_at, revoked_at, created_at, last_seen_at
             ) VALUES (?, ?, ?, NULL, ?, ?)",
        )
        .bind(user_id)
        .bind(hash.as_bytes().as_slice())
        .bind(NOW + 1_000)
        .bind(NOW - 10)
        .bind(NOW - 10)
        .execute(&self.pool)
        .await
        .unwrap();
        let csrf = self.key.generate_csrf_token(&token);
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(
                COOKIE,
                format!("__Host-commoncal_session={}", token.expose()),
            )
            .header("content-type", "application/json")
            .header("origin", ORIGIN)
            .header("sec-fetch-site", "same-origin");
        if with_csrf {
            builder = builder.header("x-csrf-token", csrf.expose());
        }
        let response = self
            .router()
            .oneshot(builder.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap();
        read_json(response).await
    }

    async fn internal_request(
        &self,
        method: Method,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let response = self
            .router()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("x-mcp-api-key", API_KEY)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        read_json(response).await
    }

    async fn create_event(&self) -> (i64, i64) {
        let (status, body) = self
            .session_request(
                Method::POST,
                &format!("/api/v1/calendars/{}/events", self.calendar_id),
                self.owner,
                EVENT,
                true,
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        (
            body["id"].as_i64().unwrap(),
            body["version"].as_i64().unwrap(),
        )
    }

    async fn prepare(&self, event_id: i64, version: i64, user_id: i64, client: &str) -> Value {
        let (status, body) = self
            .internal_request(
                Method::POST,
                "/internal/mcp/delete-intents",
                json!({
                    "user_id": user_id,
                    "oauth_client_id": client,
                    "event_id": event_id,
                    "calendar_id": self.calendar_id,
                    "event_version": version,
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn decide(
        &self,
        user_id: i64,
        decision: &str,
        intent_ids: &[&str],
    ) -> (StatusCode, Value) {
        self.session_request(
            Method::POST,
            "/api/v1/mcp-delete-intents/decisions",
            user_id,
            &json!({ "decision": decision, "intent_ids": intent_ids }).to_string(),
            true,
        )
        .await
    }

    async fn commit(&self, intent_id: &str, user_id: i64, client: &str) -> (StatusCode, Value) {
        self.internal_request(
            Method::POST,
            &format!("/internal/mcp/delete-intents/{intent_id}/commit"),
            json!({ "user_id": user_id, "oauth_client_id": client }),
        )
        .await
    }

    async fn event_exists(&self, event_id: i64) -> bool {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM events WHERE id = ?")
            .bind(event_id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
            == 1
    }

    async fn set_intent_state(&self, intent_id: &str, state: &str) {
        sqlx::query("UPDATE delete_intent SET confirmation_state = ? WHERE id = ?")
            .bind(state)
            .bind(intent_id)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn set_intent_expiry(&self, intent_id: &str, expires_at: i64) {
        sqlx::query("UPDATE delete_intent SET expires_at = ? WHERE id = ?")
            .bind(expires_at)
            .bind(intent_id)
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

async fn read_json(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn insert_user(pool: &SqlitePool, email: &str) -> i64 {
    sqlx::query(
        "INSERT INTO users (
            normalized_email, display_name, status, is_superadmin, created_at
         ) VALUES (?, NULL, 'registered', 0, ?)",
    )
    .bind(email)
    .bind(NOW - 100)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

fn error_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn created_intent_returns_confirmation_url_on_the_app_origin_without_double_slash() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;

    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;

    let intent_id = intent["intent_id"].as_str().unwrap();
    assert_eq!(
        intent["confirmation_url"],
        format!("{ORIGIN}/confirm-delete/{intent_id}")
    );
    assert_eq!(intent["confirmation_state"], "pending");
}

#[tokio::test]
async fn created_intent_expires_a_day_after_creation_not_after_token_auth_time() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;

    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;

    assert_eq!(intent["expires_at"], NOW + 86_400);
}

#[tokio::test]
async fn unconfirmed_intent_cannot_be_committed_and_keeps_the_event() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();

    let (status, body) = app.commit(intent_id, app.owner, CLIENT).await;

    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error_code(&body), "intent_not_confirmed");
    assert!(app.event_exists(event_id).await);
}

#[tokio::test]
async fn confirmed_intent_commit_deletes_the_event_through_the_event_service() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();
    let (status, body) = app.decide(app.owner, "confirm", &[intent_id]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["outcome"], "confirmed");

    let (status, body) = app.commit(intent_id, app.owner, CLIENT).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"], true);
    assert!(!app.event_exists(event_id).await);
    let audit: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE action = 'event.delete' AND actor_user_id = ?",
    )
    .bind(app.owner)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(audit, 1);
    let change_log: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM caldav_event_changes WHERE calendar_id = ? AND change_type = 'deleted'",
    )
    .bind(app.calendar_id)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(change_log, 1);
    let state: String =
        sqlx::query_scalar("SELECT confirmation_state FROM delete_intent WHERE id = ?")
            .bind(intent_id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(state, "committed");
}

#[tokio::test]
async fn committed_intent_cannot_be_committed_twice() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();
    app.decide(app.owner, "confirm", &[intent_id]).await;
    app.commit(intent_id, app.owner, CLIENT).await;

    let (status, body) = app.commit(intent_id, app.owner, CLIENT).await;

    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error_code(&body), "intent_already_committed");
}

#[tokio::test]
async fn rejected_intent_cannot_be_committed() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();
    let (_, body) = app.decide(app.owner, "reject", &[intent_id]).await;
    assert_eq!(body["results"][0]["outcome"], "rejected");

    let (status, body) = app.commit(intent_id, app.owner, CLIENT).await;

    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error_code(&body), "intent_rejected");
    assert!(app.event_exists(event_id).await);
}

#[tokio::test]
async fn expired_confirmed_intent_cannot_be_committed() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();
    app.decide(app.owner, "confirm", &[intent_id]).await;
    app.set_intent_expiry(intent_id, NOW - 1).await;

    let (status, body) = app.commit(intent_id, app.owner, CLIENT).await;

    assert_eq!(status, StatusCode::GONE);
    assert_eq!(error_code(&body), "intent_expired");
    assert!(app.event_exists(event_id).await);
}

#[tokio::test]
async fn commit_fails_when_event_version_changed_after_prepare() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();
    app.decide(app.owner, "confirm", &[intent_id]).await;
    sqlx::query("UPDATE events SET version = version + 1 WHERE id = ?")
        .bind(event_id)
        .execute(&app.pool)
        .await
        .unwrap();

    let (status, body) = app.commit(intent_id, app.owner, CLIENT).await;

    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error_code(&body), "event_version_mismatch");
    assert!(app.event_exists(event_id).await);
}

#[tokio::test]
async fn commit_requires_the_owning_user_and_oauth_client() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();
    app.decide(app.owner, "confirm", &[intent_id]).await;

    let (status, body) = app.commit(intent_id, app.stranger, CLIENT).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&body), "intent_not_owned");

    let (status, body) = app.commit(intent_id, app.owner, OTHER_CLIENT).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&body), "intent_not_owned");
    assert!(app.event_exists(event_id).await);
}

#[tokio::test]
async fn commit_respects_calendar_authorization_of_the_intent_owner() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.viewer, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();
    app.set_intent_state(intent_id, "confirmed").await;

    let (status, body) = app.commit(intent_id, app.viewer, CLIENT).await;

    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
        "{status} {body}"
    );
    assert!(app.event_exists(event_id).await);
}

#[tokio::test]
async fn commit_of_unknown_intent_is_not_found() {
    let app = TestApplication::new().await;

    let (status, body) = app.commit("missing", app.owner, CLIENT).await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error_code(&body), "intent_not_found");
}

#[tokio::test]
async fn owner_view_shows_title_and_time_only() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();

    let (status, body) = app
        .session_request(
            Method::GET,
            &format!("/api/v1/mcp-delete-intents/{intent_id}"),
            app.owner,
            "",
            true,
        )
        .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["event"]["title"], "Synthetic planning sync");
    assert_eq!(body["event"]["start_utc"], 1_750_000_100);
    assert_eq!(body["event"]["end_utc"], 1_750_003_700);
    assert_eq!(body["state"], "pending");
    let text = body.to_string();
    for forbidden in [
        "description",
        "location",
        "dial-in",
        "Synthetic room",
        "attendee",
    ] {
        assert!(!text.contains(forbidden), "{forbidden} leaked in {text}");
    }
}

#[tokio::test]
async fn other_users_cannot_view_or_decide_an_intent() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();

    let (status, _) = app
        .session_request(
            Method::GET,
            &format!("/api/v1/mcp-delete-intents/{intent_id}"),
            app.stranger,
            "",
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = app.decide(app.stranger, "confirm", &[intent_id]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["results"][0]["outcome"], "intent_not_found");
    let state: String =
        sqlx::query_scalar("SELECT confirmation_state FROM delete_intent WHERE id = ?")
            .bind(intent_id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(state, "pending");
}

#[tokio::test]
async fn decision_requires_csrf_and_a_session() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();
    let body = json!({ "decision": "confirm", "intent_ids": [intent_id] }).to_string();

    let (status, _) = app
        .session_request(
            Method::POST,
            "/api/v1/mcp-delete-intents/decisions",
            app.owner,
            &body,
            false,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let response = app
        .router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/mcp-delete-intents/decisions")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let state: String =
        sqlx::query_scalar("SELECT confirmation_state FROM delete_intent WHERE id = ?")
            .bind(intent_id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(state, "pending");
}

#[tokio::test]
async fn confirming_after_the_event_changed_is_refused() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();
    sqlx::query("UPDATE events SET version = version + 1 WHERE id = ?")
        .bind(event_id)
        .execute(&app.pool)
        .await
        .unwrap();

    let (_, body) = app.decide(app.owner, "confirm", &[intent_id]).await;

    assert_eq!(body["results"][0]["outcome"], "event_changed");
}

#[tokio::test]
async fn expired_intent_cannot_be_confirmed() {
    let app = TestApplication::new().await;
    let (event_id, version) = app.create_event().await;
    let intent = app.prepare(event_id, version, app.owner, CLIENT).await;
    let intent_id = intent["intent_id"].as_str().unwrap();
    app.set_intent_expiry(intent_id, NOW - 1).await;

    let (_, body) = app.decide(app.owner, "confirm", &[intent_id]).await;

    assert_eq!(body["results"][0]["outcome"], "intent_expired");
}

#[tokio::test]
async fn pending_list_returns_only_the_callers_live_pending_intents() {
    let app = TestApplication::new().await;
    let (first, first_version) = app.create_event().await;
    let (second, second_version) = app.create_event().await;
    let (third, third_version) = app.create_event().await;
    let live = app.prepare(first, first_version, app.owner, CLIENT).await;
    let decided = app.prepare(second, second_version, app.owner, CLIENT).await;
    app.prepare(third, third_version, app.stranger, CLIENT)
        .await;
    app.decide(
        app.owner,
        "reject",
        &[decided["intent_id"].as_str().unwrap()],
    )
    .await;

    let (status, body) = app
        .session_request(
            Method::GET,
            "/api/v1/mcp-delete-intents",
            app.owner,
            "",
            true,
        )
        .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let ids: Vec<&str> = body["intents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|intent| intent["intent_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![live["intent_id"].as_str().unwrap()]);
}

#[tokio::test]
async fn batch_decision_confirms_every_listed_intent_and_reports_each_outcome() {
    let app = TestApplication::new().await;
    let (first, first_version) = app.create_event().await;
    let (second, second_version) = app.create_event().await;
    let a = app.prepare(first, first_version, app.owner, CLIENT).await;
    let b = app.prepare(second, second_version, app.owner, CLIENT).await;
    let ids = [
        a["intent_id"].as_str().unwrap(),
        b["intent_id"].as_str().unwrap(),
        "missing",
    ];

    let (status, body) = app.decide(app.owner, "confirm", &ids).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let outcomes: Vec<&str> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| result["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, vec!["confirmed", "confirmed", "intent_not_found"]);
    let (status, _) = app.commit(ids[0], app.owner, CLIENT).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = app.commit(ids[1], app.owner, CLIENT).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!app.event_exists(first).await);
    assert!(!app.event_exists(second).await);
}

#[tokio::test]
async fn batch_decision_rejects_empty_and_oversized_requests() {
    let app = TestApplication::new().await;
    let many: Vec<String> = (0..51).map(|index| format!("id-{index}")).collect();
    let many_refs: Vec<&str> = many.iter().map(String::as_str).collect();

    let (status, _) = app.decide(app.owner, "confirm", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = app.decide(app.owner, "confirm", &many_refs).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = app.decide(app.owner, "delete-everything", &["x"]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
