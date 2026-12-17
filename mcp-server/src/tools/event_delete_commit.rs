// event_delete_commit tool handler.
//
// Commits a deletion after the calendar owner has confirmed it in the web app.
// Requires:
// - Valid OAuth token
// - McpGrant with allow_delete=true
// - Delete intent owned by the caller, confirmed, unexpired and uncommitted

use axum::http::{Response, StatusCode};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::error::ToolError;
use crate::mcp_grant::check_calendar_access;
use crate::output_schema::{ContentBlock, DeleteCommitOutput, ToolOutput};
use crate::tools::AuthorizedToolContext;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EventDeleteCommitParams {
    /// The deletion intent ID returned by event_delete_prepare.
    pub intent_id: String,
}

/// Handle the event_delete_commit tool call.
///
/// Authorization pipeline:
/// 1. Gateway validates the OAuth token and resolves the authoritative grant.
/// 2. Check the grant's delete permission.
/// 3. Get the delete intent from CommonCal core.
/// 4. Verify the intent belongs to the caller and its calendar is in the grant.
/// 5. Core checks confirmation, expiry and event version, then deletes the event.
/// 6. Return the result.
pub async fn handle(
    context: &AuthorizedToolContext<'_>,
    params: EventDeleteCommitParams,
) -> Result<Response<axum::body::Body>, ToolError> {
    let grant = context.grant;

    // Check the grant's delete permission.
    if !crate::mcp_grant::check_tool_permission(grant, "event_delete_commit") {
        return Err(ToolError::Forbidden(
            "event_delete_commit requires delete permission".to_string(),
        ));
    }

    let intent_id = uuid::Uuid::parse_str(&params.intent_id)
        .map_err(|_| ToolError::BadRequest("intent_id must be a UUID".to_string()))?
        .to_string();

    let delete_intent = context
        .internal_client
        .get_delete_intent(&intent_id)
        .await
        .map_err(|e| match e {
            crate::internal_client::InternalError::Http(404, _) => ToolError::Intent {
                status: 404,
                code: "intent_not_found".to_string(),
                message: "delete intent not found".to_string(),
            },
            _ => ToolError::Internal(format!("delete intent fetch failed: {}", e)),
        })?;

    if delete_intent.user_id != context.token.user_id
        || delete_intent.oauth_client_id != context.token.oauth_client_id
    {
        return Err(ToolError::Intent {
            status: 403,
            code: "intent_not_owned".to_string(),
            message: "delete intent belongs to a different user or client".to_string(),
        });
    }

    if !check_calendar_access(grant, delete_intent.calendar_id) {
        return Err(ToolError::Forbidden("calendar not in grant".to_string()));
    }

    context
        .internal_client
        .commit_delete_intent(
            &intent_id,
            context.token.user_id,
            &context.token.oauth_client_id,
        )
        .await
        .map_err(|e| match e {
            crate::internal_client::InternalError::Api {
                status,
                code,
                message,
            } => ToolError::Intent {
                status,
                code,
                message,
            },
            other => ToolError::Internal(format!("delete commit failed: {}", other)),
        })?;

    let output = DeleteCommitOutput { deleted: true };

    let tool_output = ToolOutput {
        content: vec![ContentBlock::Text {
            text: serde_json::to_string_pretty(&output).unwrap_or_else(|_| "{}".to_string()),
        }],
    };

    let body = serde_json::to_string_pretty(&tool_output)
        .unwrap_or_else(|_| r#"{"content":[{"text":"{}"}]}"#.to_string());

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body))
        .unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_delete_commit_params_deserializes() {
        let json = r#"{"intent_id": "intent-abc-123"}"#;
        let params: EventDeleteCommitParams = serde_json::from_str(json).unwrap();
        assert_eq!(params.intent_id, "intent-abc-123");
    }

    #[test]
    fn delete_commit_output_serializes() {
        let output = DeleteCommitOutput { deleted: true };
        let json = serde_json::to_string_pretty(&output).unwrap();
        assert!(json.contains("\"deleted\""));
        assert!(json.contains("true"));
    }

    #[test]
    fn delete_commit_output_serializes_false() {
        let output = DeleteCommitOutput { deleted: false };
        let json = serde_json::to_string_pretty(&output).unwrap();
        assert!(json.contains("\"deleted\""));
        assert!(json.contains("false"));
    }
}
