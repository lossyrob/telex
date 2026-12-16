export type Key = {
  logical_store_id: string;
  message_id: number;
  recipient: string;
  delivery_id: number;
};
export type Row = {
  key: Key;
  thread: number;
  parent: number | null;
  from: string | null;
  to: string;
  cc: string | null;
  role: string;
  subject: string | null;
  body: string;
  metadata: string | null;
  kind: string;
  attention: string;
  required: boolean;
  sent: number;
  received: number | null;
  consumed: boolean;
  disposition: string | null;
};
export type Feed = Row & {
  open: boolean;
  unread: boolean;
  muted: boolean;
  note: string;
};
export type Address = {
  ready: boolean;
  detached: boolean;
  member: unknown;
  error: string | null;
  health: {
    registered: boolean;
    receive_ready: boolean;
    attended_but_deaf: boolean;
    recovering: boolean;
    pending_unconsumed: number;
    outstanding_ack_count: number;
    principal: { principal: string | null; verification: string };
  } | null;
  lifecycle: unknown;
  last_wait_ms: number | null;
  fence: number | null;
  auto_retry_at: number | null;
};
export function receiveState(a: Address) {
  if (a.detached) return "Deliberately detached";
  if (!a.ready && a.auto_retry_at) return "Reconnecting automatically";
  if (!a.member) return "Not attending";
  if (a.health?.attended_but_deaf) return "Attending but not receiving";
  if (a.health?.recovering) return "Recovering";
  if (a.error) return "Receive check failed";
  if (!a.last_wait_ms || Date.now() - a.last_wait_ms > 30000)
    return "Receive evidence stale or unavailable";
  if (a.health && (!a.health.registered || !a.health.receive_ready))
    return "Receive path degraded";
  return a.ready ? "Receiving" : "Not ready";
}
export type Draft = {
  id: string;
  source: number | null;
  sender: string;
  to: string;
  body: string;
  subject: string | null;
  required: boolean;
  attention: string;
  metadata: string | null;
  handle: boolean;
  follow_up: boolean;
};
type Axes = {
  occupied_at_acceptance: boolean | null;
  recipient_consumption: unknown;
  workflow_disposition: unknown;
};
export type Operation = {
  draft: Draft;
  state: string;
  finished: boolean;
  at: number;
  receipt: { message_id: number; thread_id: number; axes: Axes } | null;
};

function handlePending(op: Operation) {
  return op.state.startsWith(
    "Reply/message accepted; completion pending: reply sent / handle pending",
  );
}

// A finished operation can be a rejection. A receipt can precede verification
// and handling. Never infer either outcome from the requested action.
export function outcome(op: Operation, feed: Feed[]) {
  if (!op.finished) {
    if (op.state.startsWith("Authoritatively not recorded"))
      return { label: "Not sent · retry available", tone: "needs" };
    if (!op.receipt) return { label: "Acceptance unknown", tone: "needs" };
    return {
      label: handlePending(op)
        ? "Reply accepted · mark done pending"
        : "Receipt recorded · verification pending",
      tone: "needs",
    };
  }
  if (!op.receipt) return { label: "Not sent", tone: "failed" };
  if (op.state === "Reply sent / handled")
    return { label: "Reply sent / handled", tone: "done" };
  if (op.state.startsWith("Reply sent / source already terminal"))
    return { label: "Reply sent · request already settled", tone: "done" };
  if (feed.some((r) => r.key.delivery_id === op.draft.source && r.open))
    return { label: "Reply accepted · still open", tone: "replied" };
  return {
    label: op.draft.source == null ? "Accepted" : "Reply accepted",
    tone: "done",
  };
}

export type AgentProfile = {
  address: string;
  name: string;
  icon: string;
  project: string | null;
};
export type Project = { id: string; name: string; color: string; rule: string };
export type Snapshot = {
  store: string;
  backend_label: string;
  station_version: string;
  core_version: string;
  core_build: string;
  feed: Feed[];
  operations: Operation[];
  decisions: { delivery: number; at: number; reason: string }[];
  addresses: Record<string, Address>;
  history_limit: number;
  navigation: number | null;
  warning: string | null;
  agents: AgentProfile[];
  projects: Project[];
  notes: [string, string][];
};
export type Thread = {
  rows: Row[];
  operations: Operation[];
  resolution: string;
  error: string | null;
  dispositions: unknown[];
  disposition_error: string | null;
};

export const tiers = [
  { attention: "interrupt", name: "Blocked", cls: "blocked", glyph: "!" },
  {
    attention: "next-checkpoint",
    name: "Needs reply",
    cls: "needs-reply",
    glyph: "?",
  },
  { attention: "background", name: "Routine", cls: "routine", glyph: "\u2022" },
  { attention: "fyi", name: "FYI", cls: "fyi", glyph: "i" },
];
export function tier(a: string) {
  return (
    tiers.find((t) => t.attention === a) ?? {
      attention: a,
      name: "Unknown",
      cls: "fyi",
      glyph: "-",
    }
  );
}
// Keep raw values for exact address selection, never for rich rendering or links.
export function text(s: unknown): string {
  return String(s ?? "").replace(
    /[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g,
    (c) => `[U+${c.charCodeAt(0).toString(16).toUpperCase().padStart(4, "0")}]`,
  );
}
export const stamp = (ms: number) => new Date(ms).toLocaleString();
/** Parsed JSON when the whole body is a JSON object or array, else null. */
export function jsonBody(body: string): unknown {
  const t = body.trim();
  if (!/^[[{]/.test(t) || t.length > 512 * 1024) return null;
  try {
    return JSON.parse(t);
  } catch {
    return null;
  }
}
/** A one-line description of a JSON body: tool envelopes, keys or length. */
export function jsonSummary(v: unknown): string {
  if (Array.isArray(v)) return `JSON list · ${v.length} items`;
  if (!v || typeof v !== "object") return "JSON";
  const o = v as Record<string, unknown>;
  const parts = ["JSON"];
  if (typeof o.tool === "string") parts.push(`tool ${o.tool}`);
  if (typeof o.ok === "boolean") parts.push(o.ok ? "ok" : "error");
  if (typeof o.status === "string") parts.push(`status ${o.status}`);
  const keys = Object.keys(o);
  if (parts.length === 1)
    parts.push(
      keys.slice(0, 5).join(", ") +
        (keys.length > 5 ? ` +${keys.length - 5}` : ""),
    );
  return text(parts.join(" · "));
}
// List previews only: drop common Markdown markers so a glance reads as prose.
// The reading pane always shows the exact body.
export function preview(s: unknown): string {
  if (typeof s === "string") {
    const j = jsonBody(s);
    if (j !== null) return jsonSummary(j);
  }
  return text(s)
    .replace(/^\s{0,3}(#{1,6}\s+|>\s?|[-*+]\s+(\[[ xX]\]\s+)?|\d+\.\s+)/gm, "")
    .replace(/(\*\*|__|`{1,3})/g, "")
    .replace(/\s+/g, " ")
    .trim();
}
const clock = new Intl.DateTimeFormat(undefined, { timeStyle: "medium" });
const monthDay = new Intl.DateTimeFormat(undefined, {
  month: "short",
  day: "numeric",
});
const otherYear = new Intl.DateTimeFormat(undefined, { dateStyle: "medium" });
const exactLocal = new Intl.DateTimeFormat(undefined, {
  year: "numeric",
  month: "short",
  day: "numeric",
  hour: "numeric",
  minute: "2-digit",
  second: "2-digit",
  fractionalSecondDigits: 3,
  timeZoneName: "shortOffset",
});
export function receivedTime(ms: number | null) {
  if (ms == null) return null;
  const date = new Date(ms);
  if (!Number.isFinite(date.getTime())) return null;
  const today = new Date();
  const day =
    date.toDateString() === today.toDateString()
      ? "Today"
      : date.getFullYear() === today.getFullYear()
        ? monthDay.format(date)
        : otherYear.format(date);
  return {
    compact: `${day}, ${clock.format(date)}`,
    exact: exactLocal.format(date),
    iso: date.toISOString(),
  };
}
export function receipt(op: Operation) {
  if (!op.receipt) return text(op.state);
  const a = op.receipt.axes,
    consumed = a.recipient_consumption;
  const pickup =
    consumed === "Accepted"
      ? "Recipient delivery consumed (not proof of reading)"
      : consumed === "Pending"
        ? "Awaiting pickup"
        : `Consumption: ${text(JSON.stringify(consumed))}`;
  const disposition =
    typeof a.workflow_disposition === "object"
      ? JSON.stringify(a.workflow_disposition)
      : a.workflow_disposition;
  return `${text(op.state)} \u00b7 ${a.occupied_at_acceptance === false ? "Queued while unoccupied" : a.occupied_at_acceptance === true ? "Target occupied at acceptance" : "Occupancy unknown"} \u00b7 ${pickup} \u00b7 Target disposition: ${text(disposition)}`;
}

// ---- Chats, statuses and activity (presentation only) ----

export type Status = "needs" | "replied" | "later" | "done" | "update";
const terminal = ["handled", "closed", "rejected"];
/** A decision is a primary delivery that asked you for a disposition. */
export const isDecision = (r: Row) => r.required && r.role === "to";
export function status(r: Row, ops: Operation[]): Status {
  if (!isDecision(r)) return "update";
  if (r.disposition && terminal.includes(r.disposition)) return "done";
  if (r.disposition === "deferred") return "later";
  if (
    ops.some(
      (o) =>
        o.draft.source === r.key.delivery_id &&
        o.receipt &&
        (o.finished || handlePending(o)),
    )
  )
    return "replied";
  return "needs";
}
export const statusLabel: Record<Status, string> = {
  needs: "Needs you",
  replied: "Replied · still open",
  later: "Later",
  done: "Done",
  update: "Update",
};
export function doneDetail(r: Row) {
  return r.disposition === "rejected"
    ? "Declined"
    : r.disposition === "closed"
      ? "Closed"
      : "Handled";
}
export const urgency = (attention: string) =>
  attention === "interrupt"
    ? "blocking them"
    : attention === "next-checkpoint"
      ? "at their next checkpoint"
      : attention === "background"
        ? "when convenient"
        : "FYI";

export function shortAddress(a: string) {
  const tail = a.split("/").filter(Boolean).pop() ?? a;
  return tail || a;
}
export type Who = {
  address: string;
  name: string;
  icon: string;
  initials: boolean;
  color: string;
  project: Project | null;
  explicitProject: boolean;
};
const palette = [
  "#c0533a",
  "#6a45c2",
  "#1f7a6c",
  "#2f6fd0",
  "#b86a00",
  "#a8326e",
  "#4c6a92",
  "#5a7d2a",
];
function hue(s: string) {
  let h = 0;
  for (const c of s) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  return palette[h % palette.length];
}
export function who(s: Snapshot, address: string): Who {
  const p = s.agents.find((a) => a.address === address);
  const explicit = p?.project
    ? (s.projects.find((x) => x.id === p.project) ?? null)
    : null;
  const ruled =
    explicit ??
    s.projects.find(
      (x) => x.rule && address.toLowerCase().includes(x.rule.toLowerCase()),
    ) ??
    null;
  const name = p?.name || shortAddress(address);
  const letters = name
    .replace(/[^A-Za-z0-9]+/g, " ")
    .trim()
    .split(" ")
    .map((w) => w[0])
    .join("")
    .slice(0, 2)
    .toUpperCase();
  return {
    address,
    name,
    icon: p?.icon || letters || "?",
    initials: !p?.icon,
    color: hue(address),
    project: ruled,
    explicitProject: !!explicit,
  };
}

export type ChatItem =
  | { kind: "in"; at: number; thread: number; row: Feed }
  | { kind: "out"; at: number; thread: number | null; op: Operation };
export type Chat = {
  peer: string;
  items: ChatItem[];
  last: number;
  open: Feed[];
  unread: number;
  urgent: boolean;
};

/** One chat per counterpart address: what they sent you, and what you sent them. */
export function chats(s: Snapshot): Chat[] {
  const mine = new Set(Object.keys(s.addresses));
  const sent = new Set(
    s.operations.flatMap((o) => (o.receipt ? [o.receipt.message_id] : [])),
  );
  const byMessage = new Map<number, Feed>();
  for (const r of s.feed) {
    if (sent.has(r.key.message_id)) continue;
    const prev = byMessage.get(r.key.message_id);
    // One bubble per message; the primary delivery carries any obligation.
    if (!prev || (prev.role !== "to" && r.role === "to"))
      byMessage.set(r.key.message_id, r);
  }
  const map = new Map<string, Chat>();
  const chat = (peer: string) => {
    let c = map.get(peer);
    if (!c) {
      c = { peer, items: [], last: 0, open: [], unread: 0, urgent: false };
      map.set(peer, c);
    }
    return c;
  };
  for (const r of byMessage.values()) {
    const peer = r.from ?? "Unknown source";
    if (mine.has(peer) && r.role !== "to") continue;
    const c = chat(peer);
    c.items.push({
      kind: "in",
      at: r.received ?? r.sent,
      thread: r.thread,
      row: r,
    });
  }
  const threadOf = new Map(
    s.feed.map((r) => [r.key.delivery_id, r.thread] as const),
  );
  for (const op of s.operations) {
    const c = chat(op.draft.to);
    c.items.push({
      kind: "out",
      at: op.at,
      thread:
        op.receipt?.thread_id ??
        (op.draft.source != null
          ? (threadOf.get(op.draft.source) ?? null)
          : null),
      op,
    });
  }
  for (const c of map.values()) {
    c.items.sort((a, b) => a.at - b.at);
    c.last = c.items.length ? c.items[c.items.length - 1].at : 0;
    for (const i of c.items)
      if (i.kind === "in") {
        if (i.row.open) c.open.push(i.row);
        if (i.row.unread) c.unread++;
        if (i.row.open && i.row.attention === "interrupt") c.urgent = true;
      }
  }
  return [...map.values()].sort((a, b) => b.last - a.last);
}

/** Open decisions: most urgent tier first, oldest first within a tier. */
export function needsYou(s: Snapshot) {
  const order = (a: string) => {
    const i = tiers.findIndex((t) => t.attention === a);
    return i < 0 ? tiers.length : i;
  };
  return s.feed
    .filter((r) => r.open)
    .sort(
      (a, b) =>
        Number(a.disposition === "deferred") -
          Number(b.disposition === "deferred") ||
        order(a.attention) - order(b.attention) ||
        a.sent - b.sent ||
        a.key.message_id - b.key.message_id,
    );
}
