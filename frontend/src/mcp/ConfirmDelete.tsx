import { useEffect, useMemo, useState } from "react";

import type { ApiClient } from "../auth/api";
import {
  DeleteIntentsApiError,
  decideDeleteIntents,
  getDeleteIntent,
  listPendingDeleteIntents,
  type DeleteDecision,
  type DeleteDecisionResult,
  type DeleteIntentEvent,
  type DeleteIntentView,
} from "./deleteIntentsApi";
import "./ConfirmDelete.css";

const outcomeMessages: Record<string, string> = {
  confirmed: "Confirmed. The assistant can now finish the deletion.",
  rejected: "Kept. The event stays on your calendar.",
  event_changed: "This event changed since the assistant asked to delete it. Nothing was confirmed.",
  intent_expired: "This request expired. Ask the assistant to prepare the deletion again.",
  intent_not_found: "This request was not found.",
  intent_already_committed: "This event was already deleted.",
  intent_already_decided: "This request was already decided.",
};

const stateMessages: Record<string, string> = {
  confirmed: "You already confirmed this deletion.",
  rejected: "You already rejected this deletion. The event stays on your calendar.",
  committed: "This event was already deleted.",
  expired: "This request expired. Ask the assistant to prepare the deletion again.",
};

function formatInstant(seconds: number, timeZone: string | null): string {
  return new Intl.DateTimeFormat(undefined, {
    dateStyle: "medium",
    timeStyle: "short",
    timeZone: timeZone ?? undefined,
  }).format(new Date(seconds * 1000));
}

export function describeEventTime(event: DeleteIntentEvent): string {
  if (event.start_utc !== null && event.end_utc !== null) {
    return `${formatInstant(event.start_utc, event.timezone)} to ${formatInstant(event.end_utc, event.timezone)}`;
  }
  if (event.start_date !== null) {
    return event.end_date !== null && event.end_date !== event.start_date
      ? `All day, ${event.start_date} to ${event.end_date}`
      : `All day, ${event.start_date}`;
  }
  return "Time unavailable";
}

function plural(count: number, noun: string): string {
  return count > 1 ? `${count} ${noun}s` : noun;
}

interface LoadedIntents {
  linked: DeleteIntentView | null;
  rows: DeleteIntentView[];
}

export function ConfirmDeletePage({ api, intentId }: { api: ApiClient; intentId: string | null }) {
  const [loaded, setLoaded] = useState<LoadedIntents | null>(null);
  const [loadError, setLoadError] = useState<"not-found" | "failed" | null>(null);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [busy, setBusy] = useState(false);
  const [submitError, setSubmitError] = useState(false);
  const [results, setResults] = useState<DeleteDecisionResult[] | null>(null);

  useEffect(() => {
    let active = true;
    setLoaded(null);
    setLoadError(null);
    setResults(null);
    void (async () => {
      try {
        const [linked, pending] = await Promise.all([
          intentId === null ? Promise.resolve(null) : getDeleteIntent(api, intentId),
          listPendingDeleteIntents(api),
        ]);
        if (!active) return;
        const client = linked?.oauth_client_id ?? null;
        const others = pending.filter(
          (intent) => intent.intent_id !== linked?.intent_id && (client === null || intent.oauth_client_id === client),
        );
        const linkedRow = linked !== null && linked.state === "pending" ? [linked] : [];
        const rows = [...linkedRow, ...others];
        setLoaded({ linked, rows });
        setSelected(new Set(linkedRow.filter((row) => !row.event_changed).map((row) => row.intent_id)));
      } catch (error) {
        if (!active) return;
        setLoadError(error instanceof DeleteIntentsApiError && error.status === 404 ? "not-found" : "failed");
      }
    })();
    return () => {
      active = false;
    };
  }, [api, intentId]);

  const titles = useMemo(
    () => new Map((loaded?.rows ?? []).map((row) => [row.intent_id, row.event?.title ?? "Deleted event"])),
    [loaded],
  );

  async function submit(decision: DeleteDecision) {
    setBusy(true);
    setSubmitError(false);
    try {
      setResults(await decideDeleteIntents(api, decision, [...selected]));
    } catch {
      setSubmitError(true);
    } finally {
      setBusy(false);
    }
  }

  function toggle(id: string) {
    setSelected((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  let body;
  if (loadError === "not-found") {
    body = <p className="app-message app-message--error" role="alert">Delete request not found. It may belong to another account or no longer exist.</p>;
  } else if (loadError === "failed") {
    body = <p className="app-message app-message--error" role="alert">We could not load this delete request. Reload the page to try again.</p>;
  } else if (loaded === null) {
    body = <p className="app-message app-message--status" role="status">Loading delete request…</p>;
  } else if (results !== null) {
    body = <>
      <ul className="confirm-delete__results" role="status" aria-label="Decision results">
        {results.map((result) => <li key={result.intent_id}>
          <strong>{titles.get(result.intent_id) ?? "Event"}</strong>
          <span>{outcomeMessages[result.outcome] ?? `Not applied (${result.outcome}).`}</span>
        </li>)}
      </ul>
      <a className="app-button" href="/">Back to calendar</a>
    </>;
  } else {
    const { linked, rows } = loaded;
    const count = selected.size;
    const linkedMessage = linked !== null && linked.state !== "pending" ? stateMessages[linked.state] ?? "This request is no longer open." : null;
    body = <>
      {linkedMessage !== null && <p className="app-message app-message--status">{linkedMessage}</p>}
      {rows.length === 0 && linkedMessage === null && <p className="app-message app-message--status">No deletions are waiting for your confirmation.</p>}
      {rows.length > 0 && <>
        <p className="confirm-delete__intro">An assistant asked to delete {plural(rows.length, "event")} from your calendar. Nothing is deleted until you confirm.</p>
        <ul className="confirm-delete__list">
          {rows.map((row) => <li key={row.intent_id} className="confirm-delete__row">
            <label>
              <input
                type="checkbox"
                name="intent"
                checked={selected.has(row.intent_id)}
                disabled={busy || row.event_changed}
                onChange={() => toggle(row.intent_id)}
              />
              <span className="confirm-delete__title">{row.event?.title ?? "Deleted event"}</span>
              {row.event !== null && <span className="confirm-delete__time">{describeEventTime(row.event)}</span>}
              {row.event?.is_series === true && <span className="confirm-delete__series">This is a recurring event. Deleting it removes every occurrence.</span>}
              <span className="confirm-delete__client">Requested by {row.oauth_client_id}</span>
            </label>
            {row.event_changed && <p className="app-message app-message--error">This event changed since the assistant asked to delete it. Ask the assistant to prepare the deletion again.</p>}
          </li>)}
        </ul>
        {submitError && <p className="app-message app-message--error" role="alert">We could not record your decision. Try again.</p>}
        <div className="confirm-delete__actions">
          <button type="button" className="app-button app-button--primary" disabled={busy || count === 0} onClick={() => void submit("confirm")}>Delete {plural(count, "event")}</button>
          <button type="button" className="app-button" disabled={busy || count === 0} onClick={() => void submit("reject")}>Keep {plural(count, "event")}</button>
        </div>
      </>}
    </>;
  }

  return <section className="confirm-delete" aria-labelledby="confirm-delete-heading">
    <h2 id="confirm-delete-heading" className="typography-headline-lg">Confirm deletion</h2>
    {body}
  </section>;
}
