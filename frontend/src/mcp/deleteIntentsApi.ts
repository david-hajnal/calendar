import type { ApiClient } from "../auth/api";

export interface DeleteIntentEvent {
  title: string;
  start_utc: number | null;
  end_utc: number | null;
  start_date: string | null;
  end_date: string | null;
  timezone: string | null;
  is_series: boolean;
}

export interface DeleteIntentView {
  intent_id: string;
  calendar_id: number;
  event_id: number;
  oauth_client_id: string;
  state: string;
  expires_at: number;
  event_changed: boolean;
  event: DeleteIntentEvent | null;
}

export type DeleteDecision = "confirm" | "reject";

export interface DeleteDecisionResult {
  intent_id: string;
  outcome: string;
}

export class DeleteIntentsApiError extends Error {
  constructor(readonly status: number) {
    super(`Delete intent request failed (${status})`);
  }
}

async function json<T>(response: Response): Promise<T> {
  if (!response.ok) throw new DeleteIntentsApiError(response.status);
  return response.json() as Promise<T>;
}

export function getDeleteIntent(api: ApiClient, intentId: string): Promise<DeleteIntentView> {
  return api.request(`/api/v1/mcp-delete-intents/${encodeURIComponent(intentId)}`).then(json<DeleteIntentView>);
}

export function listPendingDeleteIntents(api: ApiClient): Promise<DeleteIntentView[]> {
  return api
    .request("/api/v1/mcp-delete-intents")
    .then(json<{ intents: DeleteIntentView[] }>)
    .then((body) => body.intents);
}

export function decideDeleteIntents(
  api: ApiClient,
  decision: DeleteDecision,
  intentIds: string[],
): Promise<DeleteDecisionResult[]> {
  return api
    .request("/api/v1/mcp-delete-intents/decisions", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ decision, intent_ids: intentIds }),
    })
    .then(json<{ results: DeleteDecisionResult[] }>)
    .then((body) => body.results);
}
