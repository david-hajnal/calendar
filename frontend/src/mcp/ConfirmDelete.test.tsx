import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { App } from "../App";
import { createApiClient, type Fetcher } from "../auth/api";
import { ConfirmDeletePage } from "./ConfirmDelete";
import type { DeleteIntentView } from "./deleteIntentsApi";

function intent(overrides: Partial<DeleteIntentView> = {}): DeleteIntentView {
  return {
    intent_id: "intent-1",
    calendar_id: 1,
    event_id: 11,
    oauth_client_id: "client-alpha",
    state: "pending",
    expires_at: 4_000_000_000,
    event_changed: false,
    event: {
      title: "Synthetic budget review",
      start_utc: 1_750_000_100,
      end_utc: 1_750_003_700,
      start_date: null,
      end_date: null,
      timezone: "UTC",
      is_series: false,
    },
    ...overrides,
  };
}

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

function route(handlers: {
  single?: DeleteIntentView | number;
  pending?: DeleteIntentView[];
  decision?: (body: { decision: string; intent_ids: string[] }) => Response;
}) {
  const calls: { url: string; init?: RequestInit }[] = [];
  const fetcher: Fetcher = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    calls.push({ url, init });
    if (url === "/api/v1/mcp-delete-intents/decisions") {
      const body = JSON.parse(String(init?.body));
      return handlers.decision?.(body) ?? json({ results: body.intent_ids.map((id: string) => ({ intent_id: id, outcome: body.decision === "confirm" ? "confirmed" : "rejected" })) });
    }
    if (url === "/api/v1/mcp-delete-intents") return json({ intents: handlers.pending ?? [] });
    if (url.startsWith("/api/v1/mcp-delete-intents/")) {
      if (typeof handlers.single === "number") return new Response("{}", { status: handlers.single });
      return json(handlers.single);
    }
    return new Response("{}", { status: 404 });
  });
  return { fetcher, calls };
}

function renderPage(fetcher: Fetcher, intentId: string | null = "intent-1") {
  const api = createApiClient(fetcher);
  api.setCsrfToken("test-csrf");
  return render(<ConfirmDeletePage api={api} intentId={intentId} />);
}

afterEach(() => {
  cleanup();
  window.history.replaceState({}, "", "/");
});

describe("ConfirmDeletePage", () => {
  it("shows the event title and time and preselects the linked intent", async () => {
    const { fetcher } = route({ single: intent(), pending: [intent()] });
    renderPage(fetcher);

    const row = await screen.findByRole("checkbox", { name: /Synthetic budget review/ });
    expect(row).toBeChecked();
    expect(screen.getByText(/Jun 15, 2025|15 Jun 2025|2025/)).toBeInTheDocument();
    expect(screen.getByText(/client-alpha/)).toBeInTheDocument();
  });

  it("lists other pending intents from the same client unchecked and hides other clients", async () => {
    const other = intent({ intent_id: "intent-2", event_id: 12, event: { ...intent().event!, title: "Synthetic standup" } });
    const foreign = intent({ intent_id: "intent-3", event_id: 13, oauth_client_id: "client-beta", event: { ...intent().event!, title: "Synthetic foreign event" } });
    const { fetcher } = route({ single: intent(), pending: [intent(), other, foreign] });
    renderPage(fetcher);

    expect(await screen.findByRole("checkbox", { name: /Synthetic standup/ })).not.toBeChecked();
    expect(screen.queryByText(/Synthetic foreign event/)).not.toBeInTheDocument();
    expect(screen.getAllByRole("checkbox").filter((box) => (box as HTMLInputElement).name === "intent")).toHaveLength(2);
  });

  it("confirms only the selected intents and sends the csrf token", async () => {
    const other = intent({ intent_id: "intent-2", event_id: 12, event: { ...intent().event!, title: "Synthetic standup" } });
    const { fetcher, calls } = route({ single: intent(), pending: [intent(), other] });
    renderPage(fetcher);

    fireEvent.click(await screen.findByRole("checkbox", { name: /Synthetic standup/ }));
    fireEvent.click(screen.getByRole("button", { name: "Delete 2 events" }));

    await screen.findByRole("status");
    const decision = calls.find((call) => call.url === "/api/v1/mcp-delete-intents/decisions")!;
    expect(JSON.parse(String(decision.init?.body))).toEqual({ decision: "confirm", intent_ids: ["intent-1", "intent-2"] });
    expect(new Headers(decision.init?.headers).get("x-csrf-token")).toBe("test-csrf");
    expect(screen.getAllByText(/Confirmed/).length).toBeGreaterThan(0);
  });

  it("rejects the selected intents when the owner keeps the events", async () => {
    const { fetcher, calls } = route({ single: intent(), pending: [intent()] });
    renderPage(fetcher);

    fireEvent.click(await screen.findByRole("button", { name: "Keep event" }));

    await screen.findByRole("status");
    const decision = calls.find((call) => call.url === "/api/v1/mcp-delete-intents/decisions")!;
    expect(JSON.parse(String(decision.init?.body))).toEqual({ decision: "reject", intent_ids: ["intent-1"] });
  });

  it("disables both actions when nothing is selected", async () => {
    const { fetcher } = route({ single: intent(), pending: [intent()] });
    renderPage(fetcher);

    fireEvent.click(await screen.findByRole("checkbox", { name: /Synthetic budget review/ }));

    expect(screen.getByRole("button", { name: "Delete event" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Keep event" })).toBeDisabled();
  });

  it("blocks confirmation for an event that changed after the assistant prepared the deletion", async () => {
    const changed = intent({ event_changed: true });
    const { fetcher } = route({ single: changed, pending: [changed] });
    renderPage(fetcher);

    const row = await screen.findByRole("checkbox", { name: /Synthetic budget review/ });
    expect(row).toBeDisabled();
    expect(screen.getByText(/changed since the assistant asked/i)).toBeInTheDocument();
  });

  it("explains an intent that was already decided and offers no actions", async () => {
    const done = intent({ state: "rejected" });
    const { fetcher } = route({ single: done, pending: [] });
    renderPage(fetcher);

    expect(await screen.findByText(/already rejected/i)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Delete/ })).not.toBeInTheDocument();
  });

  it("warns that deleting a recurring event removes every occurrence", async () => {
    const series = intent({ event: { ...intent().event!, is_series: true } });
    const { fetcher } = route({ single: series, pending: [series] });
    renderPage(fetcher);

    expect(await screen.findByText(/recurring event.*every occurrence/i)).toBeInTheDocument();
  });

  it("shows no recurring warning for a single event", async () => {
    const { fetcher } = route({ single: intent(), pending: [intent()] });
    renderPage(fetcher);

    await screen.findByRole("checkbox", { name: /Synthetic budget review/ });
    expect(screen.queryByText(/every occurrence/i)).not.toBeInTheDocument();
  });

  it("explains an expired intent", async () => {
    const { fetcher } = route({ single: intent({ state: "expired" }), pending: [] });
    renderPage(fetcher);

    expect(await screen.findByText(/expired/i)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Delete/ })).not.toBeInTheDocument();
  });

  it("shows a not found message when the intent belongs to someone else", async () => {
    const { fetcher } = route({ single: 404, pending: [] });
    renderPage(fetcher);

    expect(await within(await screen.findByRole("alert")).findByText(/not found|not yours|no longer/i)).toBeInTheDocument();
  });

  it("reports a per-intent failure from the server", async () => {
    const { fetcher } = route({
      single: intent(),
      pending: [intent()],
      decision: () => json({ results: [{ intent_id: "intent-1", outcome: "event_changed" }] }),
    });
    renderPage(fetcher);

    fireEvent.click(await screen.findByRole("button", { name: "Delete event" }));

    expect(await screen.findByText(/changed since the assistant asked/i)).toBeInTheDocument();
  });

  it("works without an intent id by listing every pending intent unselected", async () => {
    const { fetcher } = route({ pending: [intent(), intent({ intent_id: "intent-2", event: { ...intent().event!, title: "Synthetic standup" } })] });
    renderPage(fetcher, null);

    const boxes = await screen.findAllByRole("checkbox");
    expect(boxes.filter((box) => (box as HTMLInputElement).checked)).toHaveLength(0);
  });
});

describe("confirm-delete route", () => {
  it("sends a signed-out visitor to sign in and keeps the confirmation path as the continuation", async () => {
    window.history.replaceState({}, "", "/confirm-delete/intent-1");
    const fetcher = vi.fn().mockResolvedValue(new Response(null, { status: 401 }));

    render(<App fetcher={fetcher} />);

    await waitFor(() => expect(window.location.pathname).toBe("/login"));
    expect(new URLSearchParams(window.location.search).get("redirect")).toBe("/confirm-delete/intent-1");
  });

  it("renders the confirmation page for a signed-in owner", async () => {
    window.history.replaceState({}, "", "/confirm-delete/intent-1");
    const session = { user: { id: 7, email: "person@example.test", display_name: "Person", is_superadmin: false }, csrf_token: "test-csrf", created_at: 1, last_seen_at: 2, expires_at: 3 };
    const fetcher = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url === "/api/v1/auth/session") return json(session);
      if (url === "/api/v1/mcp-delete-intents/intent-1") return json(intent());
      if (url === "/api/v1/mcp-delete-intents") return json({ intents: [intent()] });
      return json([]);
    });

    render(<App fetcher={fetcher} />);

    expect(await screen.findByRole("checkbox", { name: /Synthetic budget review/ })).toBeChecked();
    expect(screen.getByRole("heading", { name: /Confirm deletion/ })).toBeInTheDocument();
  });
});
