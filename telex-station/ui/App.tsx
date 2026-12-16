import { useState, useEffect, useRef } from "react";
import { createRoot } from "react-dom/client";
import { Explorer } from "./Explorer";
import { Notifications } from "./Notifications";
import { ChatView, Composer, ComposerDrafts } from "./Chat";
import {
  type Chat,
  type Feed,
  type Operation,
  type Project,
  type Snapshot,
  type Thread,
  chats,
  isDecision,
  needsYou,
  outcome,
  preview,
  receipt,
  receiveState,
  stamp,
  status,
  text,
  who,
} from "./model";
import {
  type LocalSnapshot,
  type Run,
  Avatar,
  Button,
  Details,
  Mark,
  Menu,
  Received,
  StatusChip,
  call,
} from "./parts";
import "./prototype.css";
import "./station.css";

type Workspace = "activity" | "chats" | "explorer" | "settings";
type Filter = "needs" | "updates" | "sent" | "all";
const settingsPages = [
  "Notifications",
  "Alert history",
  "Projects",
  "Connection",
  "About",
] as const;
type SettingsPage = (typeof settingsPages)[number];
function GearIcon() {
  return (
    <svg viewBox="0 0 20 20" width="17" height="17" aria-hidden="true">
      <path
        fill="currentColor"
        d="M11.3 1.5a1 1 0 0 0-1-.8H9.7a1 1 0 0 0-1 .8l-.3 1.7a7 7 0 0 0-1.6.9l-1.6-.6a1 1 0 0 0-1.2.4l-.3.5a1 1 0 0 0 .2 1.3l1.3 1.1a7 7 0 0 0 0 1.9L3.9 9.8a1 1 0 0 0-.2 1.3l.3.5a1 1 0 0 0 1.2.4l1.6-.6c.5.4 1 .7 1.6.9l.3 1.7a1 1 0 0 0 1 .8h.6a1 1 0 0 0 1-.8l.3-1.7a7 7 0 0 0 1.6-.9l1.6.6a1 1 0 0 0 1.2-.4l.3-.5a1 1 0 0 0-.2-1.3l-1.3-1.1a7 7 0 0 0 0-1.9l1.3-1.1a1 1 0 0 0 .2-1.3l-.3-.5a1 1 0 0 0-1.2-.4l-1.6.6a7 7 0 0 0-1.6-.9ZM10 10.8a2.8 2.8 0 1 1 0-5.6 2.8 2.8 0 0 1 0 5.6Z"
        transform="translate(0 2)"
      />
    </svg>
  );
}
function CopyIcon() {
  return (
    <svg viewBox="0 0 16 16" width="13" height="13" aria-hidden="true">
      <path
        fill="currentColor"
        d="M5 1.5A1.5 1.5 0 0 1 6.5 0h6A1.5 1.5 0 0 1 14 1.5v8a1.5 1.5 0 0 1-1.5 1.5h-6A1.5 1.5 0 0 1 5 9.5v-8Zm1.5-.25a.25.25 0 0 0-.25.25v8c0 .14.11.25.25.25h6a.25.25 0 0 0 .25-.25v-8a.25.25 0 0 0-.25-.25h-6ZM2 5.5A1.5 1.5 0 0 1 3.5 4H4v1.25h-.5a.25.25 0 0 0-.25.25v8c0 .14.11.25.25.25h6a.25.25 0 0 0 .25-.25V13h1.25v.5A1.5 1.5 0 0 1 9.5 15h-6A1.5 1.5 0 0 1 2 13.5v-8Z"
      />
    </svg>
  );
}
function OperatorAddresses({
  addresses,
}: {
  addresses: Snapshot["addresses"];
}) {
  const [copied, setCopied] = useState(""),
    [failed, setFailed] = useState("");
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  async function copy(address: string) {
    setCopied("");
    setFailed("");
    clearTimeout(timer.current);
    try {
      await navigator.clipboard.writeText(address);
      setCopied(`Copied ${text(address)}`);
      timer.current = setTimeout(() => setCopied(""), 4000);
    } catch {
      setFailed(
        `Could not copy ${text(address)}. Select the address and press Ctrl+C.`,
      );
      timer.current = setTimeout(() => setFailed(""), 10000);
    }
  }
  useEffect(() => () => clearTimeout(timer.current), []);
  const entries = Object.entries(addresses);
  return (
    <section
      className="operator-addresses"
      aria-labelledby="operator-address-title"
    >
      <h2 id="operator-address-title">
        Your operator {entries.length === 1 ? "address" : "addresses"}
      </h2>
      <ul>
        {entries.map(([address, state]) => (
          <li
            key={address}
            className={state.ready ? "" : "address-down"}
            title={state.ready ? "Attending" : receiveState(state)}
          >
            <code>{text(address)}</code>
            <button
              type="button"
              className="copy-btn"
              aria-label={`Copy address ${text(address)}`}
              title={`Copy ${text(address)}`}
              onClick={() => void copy(address)}
            >
              <CopyIcon />
              <span>Copy</span>
            </button>
            {!state.ready && (
              <small>{state.detached ? "Detached" : "Not ready"}</small>
            )}
          </li>
        ))}
      </ul>
      <span className="copy-result" role="status">
        {copied}
      </span>
      <span className="copy-error" role="alert">
        {failed}
      </span>
    </section>
  );
}

function Connection({
  s,
  open,
  busy,
  run,
}: {
  s: Snapshot;
  open: Feed[];
  busy: boolean;
  run: Run;
}) {
  return (
    <>
      <p className="settings-lead">
        Each configured address must be attended for Station to receive its
        messages. Human availability is unknown to Telex.
      </p>
      {Object.entries(s.addresses).map(([a, h]) => (
        <article className="msg settings-card" key={a}>
          <div className="msg-head">
            <span className={`health-dot ${h.ready ? "ok" : "bad"}`} />
            <b>{text(a)}</b>
            <span className="muted">{receiveState(h)}</span>
          </div>
          <dl className="facts">
            <dt>Unresolved</dt>
            <dd>{open.filter((r) => r.key.recipient === a).length}</dd>
            <dt>Pending pickup</dt>
            <dd>{h.health?.pending_unconsumed ?? "Unknown"}</dd>
            <dt>Awaiting ack</dt>
            <dd>{h.health?.outstanding_ack_count ?? "Unknown"}</dd>
            <dt>Last receive</dt>
            <dd>{h.last_wait_ms ? stamp(h.last_wait_ms) : "unknown"}</dd>
            <dt>Fence</dt>
            <dd>{h.fence ?? "unknown"}</dd>
            <dt>Backend principal</dt>
            <dd>
              {text(h.health?.principal.verification ?? "Unavailable")}{" "}
              {text(h.health?.principal.principal)}{" "}
              <span className="muted">(this connection, not the sender)</span>
            </dd>
            {h.error && (
              <>
                <dt>Error</dt>
                <dd className="error-text">{text(h.error)}</dd>
              </>
            )}
            {!h.ready && h.auto_retry_at && (
              <>
                <dt>Next automatic retry</dt>
                <dd>{stamp(h.auto_retry_at)} (no takeover)</dd>
              </>
            )}
          </dl>
          <Details
            label="Membership, compensation and backend evidence"
            value={h}
          />
          <div className="local-actions">
            {!h.ready && (
              <Button
                disabled={busy}
                onClick={() =>
                  void run(async () => {
                    await call("retry_address", { address: a });
                  })
                }
              >
                {h.detached
                  ? "Reattach this address"
                  : "Retry attendance (no takeover)"}
              </Button>
            )}
            {!!h.member && (
              <Button
                disabled={busy}
                onClick={() =>
                  void run(async () => {
                    await call("detach", { address: a });
                  })
                }
              >
                Detach if no unresolved work
              </Button>
            )}
          </div>
        </article>
      ))}
    </>
  );
}

function RailIcon({ name }: { name: Workspace }) {
  if (name === "settings") return <GearIcon />;
  const d = {
    activity:
      "M10 2a5 5 0 0 0-5 5v3.4L3.3 13a.7.7 0 0 0 .6 1.1h12.2a.7.7 0 0 0 .6-1.1L15 10.4V7a5 5 0 0 0-5-5Zm-2 13.5a2 2 0 0 0 4 0Z",
    chats:
      "M3 4.5A2.5 2.5 0 0 1 5.5 2h9A2.5 2.5 0 0 1 17 4.5v6a2.5 2.5 0 0 1-2.5 2.5H9l-4 3.5V13h.5A2.5 2.5 0 0 1 3 10.5Z",
    explorer:
      "M8.5 2a6.5 6.5 0 1 0 3.9 11.7l3.4 3.4a1 1 0 0 0 1.4-1.4l-3.4-3.4A6.5 6.5 0 0 0 8.5 2Zm0 2a4.5 4.5 0 1 1 0 9 4.5 4.5 0 0 1 0-9Z",
  }[name];
  return (
    <svg viewBox="0 0 20 20" width="20" height="20" aria-hidden="true">
      <path fill="currentColor" d={d} />
    </svg>
  );
}

function ActivityList({
  s,
  filter,
  setFilter,
  selected,
  open,
}: {
  s: Snapshot;
  filter: Filter;
  setFilter: (f: Filter) => void;
  selected: string | null;
  open: (peer: string, focus: string) => void;
}) {
  const byMessage = new Map<number, Feed>();
  for (const r of s.feed) {
    const prev = byMessage.get(r.key.message_id);
    if (!prev || (prev.role !== "to" && r.role === "to"))
      byMessage.set(r.key.message_id, r);
  }
  const all = [...byMessage.values()].sort(
    (a, b) => (b.received ?? b.sent) - (a.received ?? a.sent),
  );
  const needs = needsYou(s);
  const updates = all.filter((r) => !isDecision(r));
  const pending = s.operations.filter((o) => !o.finished);
  const rows =
    filter === "needs"
      ? needs
      : filter === "updates"
        ? updates
        : filter === "all"
          ? all
          : [];
  const seg = (f: Filter, label: string, n?: number) => (
    <button
      key={f}
      className="filter-chip"
      aria-pressed={filter === f}
      onClick={() => setFilter(f)}
    >
      {label}
      {!!n && <span className="chip-count">{n}</span>}
    </button>
  );
  const verb = (r: Feed) => {
    const st = status(r, s.operations);
    return st === "needs"
      ? "needs your decision"
      : st === "replied"
        ? "asked you · you replied"
        : st === "later"
          ? "asked you · later"
          : st === "done"
            ? "asked you · done"
            : r.role === "to"
              ? "sent an update"
              : `copied you (${text(r.role)})`;
  };
  return (
    <section className="list-pane activity-pane" aria-label="Activity">
      <header className="list-head">
        <h1>Activity</h1>
      </header>
      <div className="tier-filters" role="group" aria-label="Activity filter">
        {seg("needs", "Needs you", needs.length)}
        {seg("updates", "Updates", updates.filter((r) => r.unread).length)}
        {seg("sent", "Sent", pending.length)}
        {seg("all", "All")}
      </div>
      <div className="list-scroll">
        {filter === "sent" ? (
          <>
            {!s.operations.length && (
              <div className="empty">
                <h2 className="empty-title">Nothing sent yet</h2>
              </div>
            )}
            {s.operations.map((op) => {
              const w = who(s, op.draft.to);
              const key = `o${op.draft.id}`;
              const result = outcome(op, s.feed);
              return (
                <button
                  key={key}
                  className={`act-row op-row ${selected === key ? "selected" : ""}`}
                  onClick={() => open(op.draft.to, key)}
                >
                  <Avatar w={w} size="sm" />
                  <span className="act-line">
                    You → <b>{text(w.name)}</b>
                  </span>
                  <span className="received-time">{stamp(op.at)}</span>
                  <span className="act-snippet">{preview(op.draft.body)}</span>
                  <span className="act-meta">
                    <span className={`st st-${result.tone}`}>
                      {result.label}
                    </span>
                    <span className="muted small">{receipt(op)}</span>
                  </span>
                </button>
              );
            })}
          </>
        ) : (
          <>
            {!rows.length && (
              <div className="empty">
                <h2 className="empty-title">
                  {filter === "needs" ? "Nothing needs you" : "Nothing here"}
                </h2>
                <p>
                  {filter === "needs"
                    ? "Requests waiting on your decision appear here, most urgent first."
                    : "Updates and copies from agents appear here."}
                </p>
              </div>
            )}
            {rows.map((r) => {
              const peer = r.from ?? "Unknown source";
              const w = who(s, peer);
              const key = `d${r.key.delivery_id}`;
              const st = status(r, s.operations);
              return (
                <button
                  key={key}
                  className={`act-row thread-row ${r.unread ? "unread" : ""} ${selected === key ? "selected" : ""}`}
                  onClick={() => open(peer, key)}
                >
                  <Avatar w={w} size="sm" />
                  <span className="act-line">
                    <b>{text(w.name)}</b> {verb(r)}
                  </span>
                  <Received row={r} compact />
                  <span className="act-sub thread-subject">
                    {r.unread && (
                      <span className="unread-dot" aria-label="Unread" />
                    )}
                    {text(r.subject ?? "(no subject)")}
                  </span>
                  <span className="act-snippet thread-snippet">
                    {preview(r.body)}
                  </span>
                  <span className="act-meta">
                    <StatusChip st={st} row={r} />
                    {w.project && (
                      <span className="proj-tag">
                        <i style={{ background: w.project.color }} />
                        {text(w.project.name)}
                      </span>
                    )}
                    {Object.keys(s.addresses).length > 1 && (
                      <span className="chip">{text(r.key.recipient)}</span>
                    )}
                  </span>
                </button>
              );
            })}
          </>
        )}
      </div>
    </section>
  );
}

function ChatList({
  s,
  list,
  peer,
  select,
  run,
}: {
  s: Snapshot;
  list: Chat[];
  peer: string | null;
  select: (p: string) => void;
  run: Run;
}) {
  const [filter, setFilter] = useState("");
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  const needle = filter.toLowerCase();
  const shown = list.filter((c) => {
    const w = who(s, c.peer);
    return [w.name, c.peer, w.project?.name].some((v) =>
      (v ?? "").toLowerCase().includes(needle),
    );
  });
  const groups: { p: Project | null; chats: Chat[] }[] = [
    ...s.projects.map((p) => ({
      p: p as Project | null,
      chats: shown.filter((c) => who(s, c.peer).project?.id === p.id),
    })),
    { p: null, chats: shown.filter((c) => !who(s, c.peer).project) },
  ].filter((g) => g.chats.length || (g.p && !needle));
  const move = (address: string, project: string | null) =>
    void run(async () => {
      const a = s.agents.find((x) => x.address === address);
      await call("save_agent", {
        profile: {
          address,
          name: a?.name ?? "",
          icon: a?.icon ?? "",
          project,
        },
        note: s.notes.find(([x]) => x === address)?.[1] ?? "",
      });
    });
  return (
    <section className="list-pane chat-list" aria-label="Chats">
      <header className="list-head">
        <h1>Chats</h1>
      </header>
      <div className="list-filter">
        <input
          type="search"
          aria-label="Filter chats"
          placeholder="Search agents and projects…"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
        />
      </div>
      <div className="list-scroll">
        {!list.length && (
          <div className="empty">
            <h2 className="empty-title">No chats yet</h2>
            <p>Messages from agents to your address start chats here.</p>
          </div>
        )}
        {groups.map((g) => {
          const key = g.p?.id ?? "";
          const closed = collapsed.has(key);
          const open = g.chats.reduce((n, c) => n + c.open.length, 0);
          return (
            <div
              key={key || "none"}
              role="group"
              aria-label={g.p ? text(g.p.name) : "Not in a project"}
            >
              {s.projects.length > 0 && (
                <button
                  className="group-head proj-head"
                  aria-expanded={!closed}
                  onClick={() =>
                    setCollapsed((prev) => {
                      const next = new Set(prev);
                      if (closed) next.delete(key);
                      else next.add(key);
                      return next;
                    })
                  }
                >
                  <span aria-hidden="true">{closed ? "▸" : "▾"}</span>
                  {g.p && (
                    <i
                      className="proj-swatch"
                      style={{ background: g.p.color }}
                    />
                  )}
                  {g.p ? text(g.p.name) : "Not in a project"}
                  <span className="group-count">{g.chats.length}</span>
                  {closed && open > 0 && (
                    <span className="badge badge-amber">{open}</span>
                  )}
                </button>
              )}
              {!closed &&
                g.chats.map((c) => {
                  const w = who(s, c.peer);
                  const last = c.items[c.items.length - 1];
                  const pv = !last
                    ? ""
                    : last.kind === "in"
                      ? preview(last.row.body)
                      : `You: ${preview(last.op.draft.body)}`;
                  return (
                    <div
                      key={c.peer}
                      className={`chat-row ${peer === c.peer ? "selected" : ""} ${c.unread ? "unread" : ""}`}
                    >
                      <button
                        className="chat-row-main"
                        aria-label={`Chat with ${text(w.name)}`}
                        onClick={() => select(c.peer)}
                      >
                        <Avatar w={w} />
                        <span className="chat-name">{text(w.name)}</span>
                        <span className="received-time">
                          {c.last ? shortTime(c.last) : ""}
                        </span>
                        <span className="chat-preview">
                          {c.open.length > 0 && (
                            <span
                              className={`badge ${c.urgent ? "badge-red" : "badge-amber"}`}
                              aria-label={`${c.open.length} need you`}
                            >
                              {c.open.length}
                            </span>
                          )}
                          {!c.open.length && c.unread > 0 && (
                            <span className="unread-dot" aria-label="Unread" />
                          )}
                          {pv}
                        </span>
                      </button>
                      <Menu label={`Move ${text(w.name)} to a project`}>
                        {s.projects.map((p) => (
                          <button
                            key={p.id}
                            className="menu-item"
                            onClick={() => move(c.peer, p.id)}
                          >
                            Move to {text(p.name)}
                          </button>
                        ))}
                        {w.explicitProject && (
                          <button
                            className="menu-item"
                            onClick={() => move(c.peer, null)}
                          >
                            Remove from project
                          </button>
                        )}
                        {!s.projects.length && (
                          <span className="menu-note">
                            Create a project in Settings → Projects.
                          </span>
                        )}
                      </Menu>
                    </div>
                  );
                })}
            </div>
          );
        })}
      </div>
    </section>
  );
}
const shortTime = (ms: number) => {
  const d = new Date(ms);
  return d.toDateString() === new Date().toDateString()
    ? d.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" })
    : d.toLocaleDateString(undefined, { month: "short", day: "numeric" });
};

const colors = [
  "#c0533a",
  "#6a45c2",
  "#1f7a6c",
  "#2f6fd0",
  "#b86a00",
  "#a8326e",
];
function ProjectEditor({
  p,
  s,
  busy,
  run,
}: {
  p: Project | null;
  s: Snapshot;
  busy: boolean;
  run: Run;
}) {
  const [name, setName] = useState(p?.name ?? ""),
    [color, setColor] = useState(
      p?.color ?? colors[s.projects.length % colors.length],
    ),
    [rule, setRule] = useState(p?.rule ?? "");
  const members = p
    ? [
        ...new Set([
          ...s.agents.map((a) => a.address),
          ...chats(s).map((c) => c.peer),
        ]),
      ].filter((a) => who(s, a).project?.id === p.id)
    : [];
  return (
    <article
      className="msg settings-card project-card"
      aria-label={p ? `Project ${text(p.name)}` : "New project"}
    >
      <div className="project-fields">
        <input
          type="color"
          value={color}
          aria-label="Project color"
          onChange={(e) => setColor(e.target.value)}
        />
        <input
          value={name}
          aria-label="Project name"
          placeholder="Project name"
          onChange={(e) => setName(e.target.value)}
        />
        <input
          value={rule}
          aria-label="Auto-file rule"
          placeholder="Auto-file addresses containing… (optional)"
          onChange={(e) => setRule(e.target.value)}
        />
        <Button
          primary={!p}
          disabled={busy || !name.trim()}
          onClick={() =>
            void run(async () => {
              await call("save_project", {
                project: {
                  id: p?.id ?? crypto.randomUUID(),
                  name,
                  color,
                  rule,
                },
              });
            })
          }
        >
          {p ? "Save" : "Add project"}
        </Button>
        {p && (
          <Button
            disabled={busy}
            onClick={() =>
              void run(async () => {
                await call("delete_project", { id: p.id });
              })
            }
          >
            Delete
          </Button>
        )}
      </div>
      {p && (
        <div className="project-members">
          {members.length ? (
            members.map((a) => {
              const w = who(s, a);
              return (
                <span key={a} className="member-chip" title={a}>
                  <Avatar w={w} size="sm" />
                  {text(w.name)}
                  {!w.explicitProject && <small className="muted">auto</small>}
                </span>
              );
            })
          ) : (
            <span className="muted small">
              No agents yet. Use a chat's ⋯ menu, Details, or a rule.
            </span>
          )}
        </div>
      )}
    </article>
  );
}

function App() {
  const [s, setS] = useState<Snapshot | null>(null),
    [error, setError] = useState("");
  const [workspace, setWorkspaceState] = useState<Workspace>("activity"),
    [settingsPage, setSettingsPage] = useState<SettingsPage>("Notifications"),
    [filter, setFilter] = useState<Filter>("needs");
  const [peer, setPeer] = useState<string | null>(null),
    [focus, setFocus] = useState<string | null>(null),
    [pinned, setPinned] = useState<Feed | null | undefined>(undefined),
    [newChat, setNewChat] = useState(false),
    [newPeer, setNewPeer] = useState(""),
    [details, setDetails] = useState(false);
  const [drafts] = useState(() => new ComposerDrafts());
  const [id, setId] = useState<number | null>(null),
    [detail, setDetail] = useState<Thread | null>(null),
    [busy, setBusy] = useState(false);
  const current = useRef<Workspace>("activity"),
    previous = useRef<Workspace>("activity");
  const lock = useRef(false),
    selection = useRef<number | null>(null),
    reading = useRef(false),
    marked = useRef(new Set<number>());
  const latest = useRef<Snapshot | null>(null);
  const generation = useRef(0);
  const loading = useRef<{ generation: number; promise: Promise<void> } | null>(
    null,
  );
  const lastThread = useRef<{ stamp: string; at: number } | null>(null);
  const setWorkspace = (next: Workspace) => {
    if (current.current !== "settings") previous.current = current.current;
    current.current = next;
    setWorkspaceState(next);
  };
  const closeSettings = () => setWorkspace(previous.current);
  const openSettings = (page: SettingsPage) => {
    setSettingsPage(page);
    setWorkspace("settings");
  };
  const openChat = (p: string, f: string | null = null) => {
    setNewChat(false);
    setPeer(p);
    setFocus(f);
    const last = f ? drafts.get(f) : drafts.lastFor(p);
    setPinned(last?.target);
  };
  const invalidateThread = () => {
    generation.current++;
    lastThread.current = null;
  };
  const choose = (n: number | null) => {
    invalidateThread();
    selection.current = n;
    setId(n);
    setDetail(null);
  };
  async function snapshot() {
    const v = await call<Snapshot>("snapshot", { selected: selection.current });
    latest.current = v;
    setS(v);
    if (v.navigation != null) {
      const row = v.feed.find((r) => r.key.delivery_id === v.navigation);
      if (row) {
        setWorkspace("chats");
        openChat(row.from ?? "Unknown source", `d${row.key.delivery_id}`);
      }
    }
  }
  async function thread(force = false) {
    const n = selection.current;
    if (n === null) return;
    if (force) invalidateThread();
    const rev = generation.current;
    if (loading.current?.generation === rev) return loading.current.promise;
    const snap = latest.current;
    const recipient = snap?.feed.find((r) => r.key.delivery_id === n)?.key
      .recipient;
    const health = recipient ? snap?.addresses[recipient] : null;
    const stamp = `${n}:${health?.ready}:${health?.fence}`;
    // Presentation only. Authoring still resolves source, terminal state and
    // receipt at execution. The age bound also refreshes missed receipt deltas.
    if (
      lastThread.current?.stamp === stamp &&
      Date.now() - lastThread.current.at < 30000
    )
      return;
    const promise = call<Thread>("thread", { id: n })
      .then((t) => {
        if (generation.current !== rev) return;
        setDetail(t);
        if (
          !t.error &&
          !t.disposition_error &&
          t.resolution === "authoritative"
        )
          lastThread.current = { stamp, at: Date.now() };
      })
      .catch((e) => {
        if (generation.current === rev) throw e;
      })
      .finally(() => {
        if (loading.current?.generation === rev) loading.current = null;
      });
    loading.current = { generation: rev, promise };
    return promise;
  }
  useEffect(() => {
    let live = true,
      timer: ReturnType<typeof setTimeout>,
      i = 0;
    const poll = async () => {
      try {
        if (!lock.current) {
          await snapshot();
          if (i++ % 4 === 0 && reading.current) await thread();
        }
      } catch (e) {
        if (live) setError(text(e));
      }
      if (live) timer = setTimeout(() => void poll(), 1200);
    };
    void poll();
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, []);
  useEffect(() => {
    void thread().catch((e) => setError(text(e)));
  }, [id]);
  useEffect(() => {
    const key = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented) return;
      if (current.current === "settings") closeSettings();
    };
    document.addEventListener("keydown", key);
    return () => document.removeEventListener("keydown", key);
  }, []);
  const run: Run = async (fn, refresh = true) => {
    if (lock.current) return;
    lock.current = true;
    setBusy(true);
    setError("");
    try {
      await fn();
      if (refresh) await snapshot();
    } catch (e) {
      setError(text(e));
    } finally {
      lock.current = false;
      setBusy(false);
    }
  };
  const done = (op: Operation, result: LocalSnapshot) => {
    invalidateThread();
    const updated = {
      ...result,
      warning: latest.current?.warning ?? null,
      navigation: null,
    };
    setS(updated);
    latest.current = updated;
    if (current.current !== "activity") setWorkspace("chats");
    openChat(op.draft.to, `o${op.draft.id}`);
    if (op.draft.source === selection.current) {
      const source = updated.feed.find(
        (r) => r.key.delivery_id === op.draft.source,
      );
      setDetail(
        (prev) =>
          prev && {
            ...prev,
            rows: prev.rows.map((r) =>
              source && r.key.delivery_id === source.key.delivery_id
                ? source
                : r,
            ),
            operations: [
              op,
              ...prev.operations.filter((o) => o.draft.id !== op.draft.id),
            ],
          },
      );
    }
  };
  const list = s ? chats(s) : [];
  const chat = peer ? (list.find((c) => c.peer === peer) ?? null) : null;
  const focusRow =
    s && focus?.startsWith("d")
      ? s.feed.find((r) => `d${r.key.delivery_id}` === focus)
      : undefined;
  const incoming = (chat?.items ?? []).flatMap((i) =>
    i.kind === "in" && i.row.role === "to" && i.row.from ? [i.row] : [],
  );
  // Focus is for reading. Only an untouched composer follows the suggested reply.
  // A pinned null is a new topic, never an implicit reply to a later arrival.
  const target =
    pinned !== undefined
      ? pinned
      : focus?.startsWith("d")
        ? focusRow?.role === "to" && focusRow.from === peer
          ? focusRow
          : null
        : ((s && needsYou(s).find((r) => r.from === peer)) ??
          incoming[incoming.length - 1] ??
          null);
  const targetId = target?.key.delivery_id ?? null;
  const currentTarget = incoming.find((r) => r.key.delivery_id === targetId);
  // Sent focuses an outgoing message, but the suggested reply may restore an
  // older draft. Compare with the delivery the operator actually drafted against.
  const expected = target && (drafts.get(`d${targetId}`)?.target ?? target);
  const sourceCurrent =
    !expected ||
    (!!currentTarget &&
      currentTarget.key.logical_store_id === expected.key.logical_store_id &&
      currentTarget.key.message_id === expected.key.message_id &&
      currentTarget.key.recipient === expected.key.recipient &&
      currentTarget.open === expected.open);
  const viewing = workspace === "chats" || workspace === "activity";
  reading.current = viewing && !!peer && targetId !== null;
  useEffect(() => {
    if (targetId !== selection.current) choose(targetId);
  }, [targetId]);
  // Viewing a chat marks its messages seen; an explicit "Mark unread" sticks.
  const messages = new Set(
    (chat?.items ?? []).flatMap((i) =>
      i.kind === "in" ? [i.row.key.message_id] : [],
    ),
  );
  const unseen = (s?.feed ?? []).filter(
    (r) =>
      r.unread &&
      messages.has(r.key.message_id) &&
      !marked.current.has(r.key.delivery_id),
  );
  const unseenKey = unseen.map((r) => r.key.delivery_id).join(",");
  useEffect(() => {
    if (
      !viewing ||
      newChat ||
      !unseen.length ||
      document.visibilityState !== "visible"
    )
      return;
    const ids = unseen.map((r) => r.key.delivery_id);
    void run(async () => {
      for (const id of ids) {
        await call("read", { id, unread: false });
        marked.current.add(id);
      }
    });
  }, [peer, workspace, newChat, unseenKey]);
  if (!s)
    return (
      <main className="boot">
        <div className="setup">
          <h1>Telex Station</h1>
          <p>{error || "Connecting to your configured Telex addresses…"}</p>
          {error && (
            <Button
              onClick={() =>
                void run(async () => {
                  await call("reload");
                })
              }
            >
              Retry configuration
            </Button>
          )}
        </div>
      </main>
    );
  const ready = Object.entries(s.addresses).filter(([, a]) => a.ready).length,
    total = Object.keys(s.addresses).length;
  const open = s.feed.filter((r) => r.open),
    blocked = open.filter((r) => r.attention === "interrupt").length;
  const unreadChats = list.filter((c) => c.unread > 0).length;
  const startNewChat = () => {
    setWorkspace("chats");
    setNewChat(true);
  };
  const railButton = (
    w: Workspace,
    label: string,
    badge?: number,
    hot = false,
  ) => (
    <button
      key={w}
      className={`rail-btn ${workspace === w ? "on" : ""}`}
      aria-label={label}
      aria-current={workspace === w ? "page" : undefined}
      title={label}
      onClick={() =>
        w === "settings"
          ? workspace === "settings"
            ? closeSettings()
            : openSettings(settingsPage)
          : setWorkspace(w)
      }
    >
      <RailIcon name={w} />
      <span aria-hidden="true">{label}</span>
      {!!badge && (
        <span className={`rail-badge ${hot ? "hot" : ""}`} aria-hidden="true">
          {badge}
        </span>
      )}
    </button>
  );
  const chatPane = newChat ? (
    <section className="chat-pane" aria-label="New chat">
      <header className="chat-head">
        <div className="chat-title">
          <h1>New chat</h1>
          <div className="muted small">
            Pick an agent you know or paste an exact Telex address.
          </div>
        </div>
        <span className="spacer" />
        <Button
          disabled={busy || drafts.get("new-chat")?.pending}
          onClick={() => {
            drafts.update("new-chat", null);
            setNewPeer("");
            setNewChat(false);
          }}
        >
          Discard
        </Button>
      </header>
      <div className="chat-stream" />
      <Composer
        s={s}
        peer={newPeer}
        setPeer={setNewPeer}
        target={null}
        drafts={drafts}
        draftKey="new-chat"
        allowed
        busy={busy}
        run={run}
        done={(op, snap) => {
          setNewPeer("");
          done(op, snap);
        }}
      />
    </section>
  ) : peer ? (
    <ChatView
      s={s}
      chat={chat}
      peer={peer}
      focus={focus}
      target={currentTarget ?? target}
      sourceCurrent={sourceCurrent}
      drafts={drafts}
      setFocus={setFocus}
      setPinned={setPinned}
      detail={targetId === id ? detail : null}
      details={details}
      setDetails={setDetails}
      busy={busy}
      run={run}
      done={done}
    />
  ) : (
    <div className="empty">
      <h2 className="empty-title">
        {workspace === "activity" ? "Select an item" : "Select a chat"}
      </h2>
      It opens the conversation with that agent.
    </div>
  );
  return (
    <main className="app">
      <header className="topbar">
        <div
          className="brand-mark"
          title={`${ready}/${total} addresses attending`}
        >
          <span className={`health-dot ${ready === total ? "ok" : "bad"}`} />
          <span className="brand-name">Telex Station</span>
        </div>
        {!!blocked && (
          <button
            className="blocked-pill"
            onClick={() => {
              setWorkspace("activity");
              setFilter("needs");
            }}
          >
            <Mark attention="interrupt" />
            {blocked} blocked
          </button>
        )}
        <span className="spacer" />
        <OperatorAddresses addresses={s.addresses} />
        <button
          className={`status-pill ${ready === total ? "ok" : "bad"}`}
          onClick={() => openSettings("Connection")}
          title="Connection details"
        >
          <span className={`health-dot ${ready === total ? "ok" : "bad"}`} />
          {ready}/{total} addresses attending
        </button>
        <button className="btn btn-primary" onClick={startNewChat}>
          New chat
        </button>
      </header>
      {(ready !== total || s.warning) && (
        <div className="strip strip-trouble">
          {ready}/{total} addresses ready. {text(s.warning)}{" "}
          <button className="link" onClick={() => openSettings("Connection")}>
            Inspect connection
          </button>
        </div>
      )}
      <div className="shell">
        <nav className="rail" aria-label="Workspaces">
          {railButton("activity", "Activity", open.length, blocked > 0)}
          {railButton("chats", "Chats", unreadChats)}
          {railButton("explorer", "Explorer")}
          <span className="spacer" />
          {railButton("settings", "Settings")}
        </nav>
        <div className="workspace inbox" hidden={!viewing}>
          {workspace === "chats" ? (
            <ChatList
              s={s}
              list={list}
              peer={newChat ? null : peer}
              select={(p) => openChat(p)}
              run={run}
            />
          ) : (
            <ActivityList
              s={s}
              filter={filter}
              setFilter={setFilter}
              selected={focus}
              open={(p, f) => openChat(p, f)}
            />
          )}
          {chatPane}
        </div>
        {workspace === "explorer" && (
          <div className="workspace explorer-pane">
            <Explorer
              key={s.store}
              store={s.store}
              backend={s.backend_label}
              addresses={Object.keys(s.addresses)}
            />
          </div>
        )}
        {workspace === "settings" && (
          <div className="workspace settings">
            <nav className="settings-nav" aria-label="Settings sections">
              <div className="settings-title">
                <h1>Settings</h1>
                <button className="link" onClick={closeSettings}>
                  ← Back
                </button>
              </div>
              {settingsPages.map((p) => (
                <button
                  key={p}
                  className={`side-row ${settingsPage === p ? "active" : ""}`}
                  aria-current={settingsPage === p ? "page" : undefined}
                  onClick={() => setSettingsPage(p)}
                >
                  <span className="side-label">{p}</span>
                  {p === "Connection" && ready !== total && (
                    <span
                      className="side-count tier-blocked"
                      aria-hidden="true"
                      title="Not every address is attending"
                    >
                      !
                    </span>
                  )}
                </button>
              ))}
            </nav>
            <section className="settings-body">
              <h1>{settingsPage}</h1>
              {settingsPage === "Notifications" && (
                <Notifications
                  openLog={() => setSettingsPage("Alert history")}
                />
              )}
              {settingsPage === "Alert history" && (
                <>
                  <p className="settings-lead">
                    Last 100 local alert decisions. Submission is not proof
                    Windows displayed a popup or that anyone saw it.
                  </p>
                  {!s.decisions.length && (
                    <p className="muted">No alerts yet.</p>
                  )}
                  <ul className="decision-list">
                    {s.decisions.map((d) => (
                      <li key={d.delivery}>
                        <time className="received-time">{stamp(d.at)}</time>
                        <span>
                          Delivery #{d.delivery} · {text(d.reason)}
                        </span>
                      </li>
                    ))}
                  </ul>
                </>
              )}
              {settingsPage === "Projects" && (
                <>
                  <p className="settings-lead">
                    Group agent addresses into projects. Projects, names and
                    icons live only on this Station and never change who a
                    message goes to. An auto-file rule files every address
                    containing its text, unless you picked a project for that
                    address.
                  </p>
                  {s.projects.map((p) => (
                    <ProjectEditor
                      key={`${p.id}|${p.name}|${p.color}|${p.rule}`}
                      p={p}
                      s={s}
                      busy={busy}
                      run={run}
                    />
                  ))}
                  <ProjectEditor
                    key={`new${s.projects.length}`}
                    p={null}
                    s={s}
                    busy={busy}
                    run={run}
                  />
                </>
              )}
              {settingsPage === "Connection" && (
                <Connection s={s} open={open} busy={busy} run={run} />
              )}
              {settingsPage === "About" && (
                <dl className="facts">
                  <dt>Station</dt>
                  <dd>{text(s.station_version)}</dd>
                  <dt>Backend</dt>
                  <dd>{text(s.backend_label)}</dd>
                  <dt>Telex core</dt>
                  <dd>
                    {text(s.core_version)} · build{" "}
                    <code>{text(s.core_build)}</code>
                  </dd>
                  <dt>Logical store</dt>
                  <dd>
                    <code>{text(s.store)}</code>
                  </dd>
                  <dt>Addresses</dt>
                  <dd>{Object.keys(s.addresses).map(text).join(", ")}</dd>
                  <dt>History</dt>
                  <dd>
                    Newest {s.history_limit} deliveries per address on backfill;
                    all unresolved obligations are recovered. CC is bounded
                    history only, not a live subscription.
                  </dd>
                  <dt>Window</dt>
                  <dd>
                    Closing the window keeps Station receiving in the tray. Use
                    Quit from the tray menu to stop.
                  </dd>
                </dl>
              )}
            </section>
          </div>
        )}
      </div>
      {error && (
        <div role="alert" className="strip strip-trouble">
          <span>{error}</span>
          <button className="link" onClick={() => setError("")}>
            Dismiss
          </button>
        </div>
      )}
    </main>
  );
}
createRoot(document.getElementById("root")!).render(<App />);
