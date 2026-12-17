import { expect, test as base, type APIRequestContext, type Page } from "@playwright/test";

import { isolatedBackend, mcpInternalApiKey } from "../support/isolatedBackend";

type Backend = Awaited<ReturnType<typeof isolatedBackend>>;
const test = base.extend<{ backend: Backend }>({
  backend: [async ({}, use) => {
    const backend = await isolatedBackend();
    try { await use(backend); } finally { await backend.stop(); }
  }, { auto: true }],
  baseURL: async ({ backend }, use) => { await use(backend.origin); },
});

const oauthClient = "e2e-assistant";

interface Owner { csrf: string; userId: number; calendarId: number; origin: string; request: APIRequestContext }
interface Intent { intent_id: string; confirmation_url: string; confirmation_state: string }

async function signIn(page: Page, origin: string): Promise<Owner> {
  const request = page.context().request;
  const login = await request.post("/api/v1/auth/password-login", {
    data: { email: "admin@localhost", password: "admin-default-password-2026" },
  });
  await expect(login).toBeOK();
  const { csrf_token: csrf } = await login.json() as { csrf_token: string };
  const session = await (await request.get("/api/v1/auth/session")).json() as { user: { id: number } };
  const created = await request.post("/api/v1/calendars", {
    headers: { "x-csrf-token": csrf, origin, "sec-fetch-site": "same-origin" },
    data: { name: "E2E Delete Team", description: null, color: "#2563eb", default_timezone: "UTC", default_event_visibility: "private", default_notification_rules_json: null },
  });
  await expect(created).toBeOK();
  const calendar = await created.json() as { id: number };
  return { csrf, userId: session.user.id, calendarId: calendar.id, origin, request };
}

async function createEvent(owner: Owner, title: string, startUtc: number) {
  const response = await owner.request.post(`/api/v1/calendars/${owner.calendarId}/events`, {
    headers: { "x-csrf-token": owner.csrf, origin: owner.origin, "sec-fetch-site": "same-origin" },
    data: {
      title,
      description: "Synthetic private notes",
      location: "Synthetic room",
      status: "confirmed",
      start_utc: startUtc,
      end_utc: startUtc + 3600,
      timezone: "UTC",
    },
  });
  await expect(response).toBeOK();
  return await response.json() as { id: number; version: number };
}

function internal(owner: Owner, path: string, data: unknown) {
  return owner.request.post(`${owner.origin}${path}`, {
    headers: { "x-mcp-api-key": mcpInternalApiKey },
    data,
  });
}

async function prepare(owner: Owner, event: { id: number; version: number }): Promise<Intent> {
  const response = await internal(owner, "/internal/mcp/delete-intents", {
    user_id: owner.userId,
    oauth_client_id: oauthClient,
    event_id: event.id,
    calendar_id: owner.calendarId,
    event_version: event.version,
  });
  await expect(response).toBeOK();
  return await response.json() as Intent;
}

function commit(owner: Owner, intent: Intent) {
  return internal(owner, `/internal/mcp/delete-intents/${intent.intent_id}/commit`, {
    user_id: owner.userId,
    oauth_client_id: oauthClient,
  });
}

async function eventStatus(owner: Owner, event: { id: number }) {
  return (await owner.request.get(`/api/v1/calendars/${owner.calendarId}/events/${event.id}`)).status();
}

test("owner confirms a prepared deletion in the web app and commit deletes the event", async ({ page, backend }) => {
  const owner = await signIn(page, backend.origin);
  const event = await createEvent(owner, "Synthetic quarterly review", 1_900_000_000);
  const intent = await prepare(owner, event);

  expect(intent.confirmation_url).toBe(`${backend.origin}/confirm-delete/${intent.intent_id}`);

  const early = await commit(owner, intent);
  expect(early.status()).toBe(409);
  expect((await early.json()).error.code).toBe("intent_not_confirmed");
  expect(await eventStatus(owner, event)).toBe(200);

  await page.goto(intent.confirmation_url);
  await expect(page.getByRole("heading", { name: "Confirm deletion" })).toBeVisible();
  await expect(page.getByRole("checkbox", { name: /Synthetic quarterly review/ })).toBeChecked();
  await expect(page.getByText("Synthetic private notes")).toHaveCount(0);
  await expect(page.getByText("Synthetic room")).toHaveCount(0);
  await page.getByRole("button", { name: "Delete event" }).click();
  await expect(page.getByRole("status")).toContainText("Confirmed");

  const committed = await commit(owner, intent);
  expect(committed.status()).toBe(200);
  expect(await committed.json()).toEqual({ deleted: true });
  expect(await eventStatus(owner, event)).toBe(404);

  const again = await commit(owner, intent);
  expect(again.status()).toBe(409);
  expect((await again.json()).error.code).toBe("intent_already_committed");
});

test("rejecting a prepared deletion keeps the event and blocks commit", async ({ page, backend }) => {
  const owner = await signIn(page, backend.origin);
  const event = await createEvent(owner, "Synthetic planning sync", 1_900_100_000);
  const intent = await prepare(owner, event);

  await page.goto(intent.confirmation_url);
  await page.getByRole("button", { name: "Keep event" }).click();
  await expect(page.getByRole("status")).toContainText("Kept");

  const response = await commit(owner, intent);
  expect(response.status()).toBe(409);
  expect((await response.json()).error.code).toBe("intent_rejected");
  expect(await eventStatus(owner, event)).toBe(200);
});

test("several prepared deletions are confirmed together from one page", async ({ page, backend }) => {
  const owner = await signIn(page, backend.origin);
  const first = await createEvent(owner, "Synthetic standup one", 1_900_200_000);
  const second = await createEvent(owner, "Synthetic standup two", 1_900_300_000);
  const firstIntent = await prepare(owner, first);
  const secondIntent = await prepare(owner, second);

  await page.goto(firstIntent.confirmation_url);
  await expect(page.getByRole("checkbox", { name: /Synthetic standup one/ })).toBeChecked();
  await expect(page.getByRole("checkbox", { name: /Synthetic standup two/ })).not.toBeChecked();
  await page.getByRole("checkbox", { name: /Synthetic standup two/ }).check();
  await page.getByRole("button", { name: "Delete 2 events" }).click();
  await expect(page.getByRole("status")).toContainText("Confirmed");

  expect((await commit(owner, firstIntent)).status()).toBe(200);
  expect((await commit(owner, secondIntent)).status()).toBe(200);
  expect(await eventStatus(owner, first)).toBe(404);
  expect(await eventStatus(owner, second)).toBe(404);
});

test("a signed-out visitor signs in and lands back on the confirmation page", async ({ page, backend }) => {
  const owner = await signIn(page, backend.origin);
  const event = await createEvent(owner, "Synthetic retro", 1_900_400_000);
  const intent = await prepare(owner, event);

  await page.context().clearCookies();
  await page.goto(intent.confirmation_url);

  await expect(page).toHaveURL(/\/login\?redirect=%2Fconfirm-delete%2F/);
  expect(await eventStatus(owner, event)).toBe(401);
});
