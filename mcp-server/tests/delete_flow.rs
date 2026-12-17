use http_body_util::BodyExt;
use mcp_server::error::ToolError;
use mcp_server::internal_client::InternalClient;
use mcp_server::mcp_grant::McpGrant;
use mcp_server::oauth::{AuthStrength, TokenValidationResult};
use mcp_server::tools::AuthorizedToolContext;
use mcp_server::tools::event_delete_commit::{EventDeleteCommitParams, handle as delete_commit};
use mcp_server::tools::event_delete_prepare::{EventDeletePrepareParams, handle as delete_prepare};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

const USER_ID: i64 = 42;
const CLIENT_ID: &str = "client-alpha";
const APP_URL: &str = "https://app.commoncal.test";

struct JsonBodyLacksKey(&'static str);

impl Match for JsonBodyLacksKey {
    fn matches(&self, request: &Request) -> bool {
        serde_json::from_slice::<Value>(&request.body)
            .map(|body| body.get(self.0).is_none())
            .unwrap_or(false)
    }
}

fn token() -> TokenValidationResult {
    TokenValidationResult {
        user_id: USER_ID,
        oauth_client_id: CLIENT_ID.to_string(),
        scopes: vec![],
        auth_strength: AuthStrength::Passwordless,
        auth_time: 1_000,
        token_id: "token-1".to_string(),
        expires_at: i64::MAX,
    }
}

fn grant(allow_titles: bool, allow_delete: bool, calendars: Vec<i64>) -> McpGrant {
    McpGrant {
        grant_id: "grant-1".to_string(),
        user_id: USER_ID,
        oauth_client_id: CLIENT_ID.to_string(),
        allowed_calendar_ids: calendars,
        allow_availability: true,
        allow_event_titles: allow_titles,
        allow_event_details: false,
        allow_create: false,
        allow_update: false,
        allow_delete,
        created_at: 0,
        last_used_at: None,
        expires_at: None,
        revoked_at: None,
    }
}

fn client(server: &MockServer) -> InternalClient {
    InternalClient::new(server.uri(), "test-key".to_string()).unwrap()
}

async fn json_body(response: axum::http::Response<axum::body::Body>) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let outer: Value = serde_json::from_slice(&bytes).unwrap();
    let text = outer["content"][0]["Text"]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

fn event_json() -> Value {
    json!({
        "id": 7,
        "calendar_id": 1,
        "title": "Synthetic review",
        "description": "Synthetic secret notes",
        "location": "Synthetic room 9",
        "status": "confirmed",
        "event_kind": "timed",
        "start_utc": "1750000100",
        "end_utc": "1750003700",
        "version": 3
    })
}

fn intent_json(state: &str, user_id: i64, client_id: &str) -> Value {
    json!({
        "intent_id": "6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11",
        "user_id": user_id,
        "oauth_client_id": client_id,
        "event_id": 7,
        "calendar_id": 1,
        "event_version": 3,
        "expires_at": 4_000_000_000_i64,
        "confirmation_state": state,
        "confirmation_url": format!("{APP_URL}/confirm-delete/6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11")
    })
}

async fn mount_prepare_backend(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/internal/mcp/calendars/1/events/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(event_json()))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/internal/mcp/delete-intents"))
        .and(JsonBodyLacksKey("expires_at"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(intent_json("pending", USER_ID, CLIENT_ID)),
        )
        .mount(server)
        .await;
}

async fn prepare(server: &MockServer, grant: &McpGrant) -> Result<Value, ToolError> {
    let token = token();
    let internal = client(server);
    let context = AuthorizedToolContext {
        token: &token,
        grant,
        internal_client: &internal,
    };
    let response = delete_prepare(
        &context,
        EventDeletePrepareParams {
            calendar_id: 1,
            event_id: 7,
        },
    )
    .await?;
    Ok(json_body(response).await)
}

async fn commit(server: &MockServer, grant: &McpGrant) -> Result<Value, ToolError> {
    let token = token();
    let internal = client(server);
    let context = AuthorizedToolContext {
        token: &token,
        grant,
        internal_client: &internal,
    };
    let response = delete_commit(
        &context,
        EventDeleteCommitParams {
            intent_id: "6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11".to_string(),
        },
    )
    .await?;
    Ok(json_body(response).await)
}

fn intent_code(error: &ToolError) -> String {
    match error {
        ToolError::Intent { code, .. } => code.clone(),
        other => panic!("expected typed intent error, got {other}"),
    }
}

#[tokio::test]
async fn prepare_returns_the_backend_confirmation_url_not_the_internal_base() {
    let server = MockServer::start().await;
    mount_prepare_backend(&server).await;

    let output = prepare(&server, &grant(true, true, vec![1])).await.unwrap();

    assert_eq!(
        output["confirmation_url"],
        format!("{APP_URL}/confirm-delete/6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11")
    );
    assert!(
        !output["confirmation_url"]
            .as_str()
            .unwrap()
            .contains(&server.uri())
    );
}

#[tokio::test]
async fn prepare_does_not_send_an_expiry_derived_from_token_auth_time() {
    let server = MockServer::start().await;
    mount_prepare_backend(&server).await;

    let output = prepare(&server, &grant(true, true, vec![1])).await.unwrap();

    assert_eq!(output["expires_at"], 4_000_000_000_i64);
}

#[tokio::test]
async fn prepare_response_exposes_only_what_the_grant_allows() {
    let server = MockServer::start().await;
    mount_prepare_backend(&server).await;

    let with_titles = prepare(&server, &grant(true, true, vec![1])).await.unwrap();
    let without_titles = prepare(&server, &grant(false, true, vec![1]))
        .await
        .unwrap();

    assert_eq!(with_titles["event_summary"]["title"], "Synthetic review");
    assert!(without_titles["event_summary"].get("title").is_none());
    for output in [&with_titles, &without_titles] {
        let text = output.to_string();
        assert!(!text.contains("Synthetic secret notes"));
        assert!(!text.contains("Synthetic room 9"));
    }
}

#[tokio::test]
async fn prepare_requires_delete_permission_and_calendar_in_grant() {
    let server = MockServer::start().await;
    mount_prepare_backend(&server).await;

    let denied = prepare(&server, &grant(true, false, vec![1])).await;
    let outside = prepare(&server, &grant(true, true, vec![2])).await;

    assert!(matches!(denied, Err(ToolError::Forbidden(_))));
    assert!(matches!(outside, Err(ToolError::Forbidden(_))));
}

#[tokio::test]
async fn commit_reports_deleted_only_after_the_backend_confirms_deletion() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/internal/mcp/delete-intents/6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(intent_json(
            "confirmed",
            USER_ID,
            CLIENT_ID,
        )))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/internal/mcp/delete-intents/6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11/commit",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"deleted": true})))
        .expect(1)
        .mount(&server)
        .await;

    let output = commit(&server, &grant(true, true, vec![1])).await.unwrap();

    assert_eq!(output["deleted"], true);
}

#[tokio::test]
async fn commit_sends_the_caller_identity_so_the_backend_can_enforce_ownership() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/internal/mcp/delete-intents/6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(intent_json(
            "confirmed",
            USER_ID,
            CLIENT_ID,
        )))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/internal/mcp/delete-intents/6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11/commit",
        ))
        .and(wiremock::matchers::body_partial_json(
            json!({"user_id": USER_ID, "oauth_client_id": CLIENT_ID}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"deleted": true})))
        .expect(1)
        .mount(&server)
        .await;

    commit(&server, &grant(true, true, vec![1])).await.unwrap();
}

#[tokio::test]
async fn commit_rejects_an_intent_owned_by_another_user_or_client_without_calling_commit() {
    for (owner, client_id) in [(7, CLIENT_ID), (USER_ID, "client-beta")] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/internal/mcp/delete-intents/6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(intent_json(
                "confirmed",
                owner,
                client_id,
            )))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(
                "/internal/mcp/delete-intents/6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11/commit",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"deleted": true})))
            .expect(0)
            .mount(&server)
            .await;

        let error = commit(&server, &grant(true, true, vec![1]))
            .await
            .unwrap_err();

        assert_eq!(intent_code(&error), "intent_not_owned");
    }
}

#[tokio::test]
async fn commit_rejects_an_intent_for_a_calendar_outside_the_grant() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/internal/mcp/delete-intents/6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(intent_json(
            "confirmed",
            USER_ID,
            CLIENT_ID,
        )))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/internal/mcp/delete-intents/6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11/commit",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"deleted": true})))
        .expect(0)
        .mount(&server)
        .await;

    let error = commit(&server, &grant(true, true, vec![2]))
        .await
        .unwrap_err();

    assert!(matches!(error, ToolError::Forbidden(_)));
}

#[tokio::test]
async fn commit_maps_backend_refusals_to_typed_errors() {
    let cases = [
        (409, "intent_not_confirmed"),
        (409, "intent_rejected"),
        (410, "intent_expired"),
        (409, "intent_already_committed"),
        (409, "event_version_mismatch"),
        (404, "event_not_found"),
    ];
    for (status, code) in cases {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/internal/mcp/delete-intents/6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(intent_json(
                "confirmed",
                USER_ID,
                CLIENT_ID,
            )))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(
                "/internal/mcp/delete-intents/6f1c1b52-6d8a-4e2f-9a57-0d3a1c7e9b11/commit",
            ))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "error": {"code": code, "message": "refused"}
            })))
            .mount(&server)
            .await;

        let error = commit(&server, &grant(true, true, vec![1]))
            .await
            .unwrap_err();

        assert_eq!(intent_code(&error), code);
    }
}

#[tokio::test]
async fn commit_without_delete_permission_is_forbidden() {
    let server = MockServer::start().await;

    let error = commit(&server, &grant(true, false, vec![1]))
        .await
        .unwrap_err();

    assert!(matches!(error, ToolError::Forbidden(_)));
}

#[tokio::test]
async fn commit_rejects_an_intent_id_that_is_not_a_uuid_without_any_internal_request() {
    for bad in [
        "../calendars/1/role/42",
        "a/b",
        "id?x=1",
        "%2e%2e/users",
        "",
    ] {
        let server = MockServer::start().await;
        let token = token();
        let grant = grant(true, true, vec![1]);
        let internal = client(&server);
        let context = AuthorizedToolContext {
            token: &token,
            grant: &grant,
            internal_client: &internal,
        };

        let result = delete_commit(
            &context,
            EventDeleteCommitParams {
                intent_id: bad.to_string(),
            },
        )
        .await;

        assert!(matches!(result, Err(ToolError::BadRequest(_))), "{bad}");
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn prepare_refuses_an_event_without_a_version() {
    let server = MockServer::start().await;
    let mut event = event_json();
    event.as_object_mut().unwrap().remove("version");
    Mock::given(method("GET"))
        .and(path("/internal/mcp/calendars/1/events/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(event))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/internal/mcp/delete-intents"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(intent_json("pending", USER_ID, CLIENT_ID)),
        )
        .expect(0)
        .mount(&server)
        .await;

    let result = prepare(&server, &grant(true, true, vec![1])).await;

    assert!(matches!(result, Err(ToolError::Internal(_))));
}

#[tokio::test]
async fn prepare_hides_event_times_from_a_grant_with_no_read_permission() {
    let server = MockServer::start().await;
    mount_prepare_backend(&server).await;
    let mut delete_only = grant(false, true, vec![1]);
    delete_only.allow_availability = false;

    let output = prepare(&server, &delete_only).await.unwrap();

    assert!(output["event_summary"].get("start_utc").is_none());
    assert!(output["event_summary"].get("end_utc").is_none());
    assert!(output["event_summary"].get("title").is_none());
}
