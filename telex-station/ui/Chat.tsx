import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { MessageBody } from "./MessageBody";
import {
  type Chat,
  type ChatItem,
  type Draft,
  type Feed,
  type Operation,
  type Snapshot,
  type Thread,
  isDecision,
  outcome,
  receipt,
  stamp,
  status,
  text,
  tiers,
  urgency,
  who,
} from "./model";
import {
  type Authored,
  type Done,
  type Run,
  Avatar,
  Button,
  CopyButton,
  Details,
  Menu,
  Received,
  StatusChip,
  call,
} from "./parts";

const terminal = (d: string | null) =>
  !!d && ["handled", "closed", "rejected"].includes(d);
const dayLabel = (ms: number) => {
  const d = new Date(ms),
    today = new Date();
  if (d.toDateString() === today.toDateString()) return "Today";
  const y = new Date(today);
  y.setDate(today.getDate() - 1);
  if (d.toDateString() === y.toDateString()) return "Yesterday";
  return d.toLocaleDateString(undefined, { month: "short", day: "numeric" });
};
const clock = (ms: number) =>
  new Date(ms).toLocaleTimeString(undefined, {
    hour: "numeric",
    minute: "2-digit",
  });

function RequestCard({
  row,
  s,
  busy,
  run,
  reply,
  replying,
}: {
  row: Feed;
  s: Snapshot;
  busy: boolean;
  run: Run;
  reply: () => void;
  replying: boolean;
}) {
  const st = status(row, s.operations);
  const id = row.key.delivery_id;
  const ready = !!s.addresses[row.key.recipient]?.ready;
  const dispose = (state: string) =>
    void run(async () => {
      await call("disposition", { id, state });
    });
  if (st === "done")
    return (
      <div className="dcard dcard-done" role="group" aria-label="Request">
        <span className="dcard-k">
          ✓ Done · {terminal(row.disposition) ? text(row.disposition) : ""}
        </span>
      </div>
    );
  const hot = st === "needs" && row.attention === "interrupt";
  return (
    <div
      className={`dcard dcard-${st} ${hot ? "dcard-hot" : ""}`}
      role="group"
      aria-label="Request"
    >
      <div className="dcard-k">
        {st === "needs"
          ? `● Needs your decision · ${urgency(row.attention)}`
          : st === "replied"
            ? "↩ You replied · their request is still open"
            : "◷ Later · still yours to decide"}
      </div>
      <div className="dcard-actions">
        {replying ? (
          <span className="small">Reply below</span>
        ) : (
          <Button primary={st === "needs"} onClick={reply}>
            Reply…
          </Button>
        )}
        <Button
          disabled={!ready || busy}
          onClick={() => dispose("handled")}
          title="Record that you've dealt with it, without replying"
        >
          ✓ Mark done without replying
        </Button>
        {st !== "later" && (
          <Button
            disabled={!ready || busy}
            onClick={() => dispose("deferred")}
            title="Keep it open; tell them you'll come back to it"
          >
            ◷ Later
          </Button>
        )}
        <Menu label="More decisions">
          <button
            className="menu-item danger"
            disabled={!ready || busy}
            onClick={() => dispose("rejected")}
          >
            Decline<small>Terminal · you won't do it</small>
          </button>
          <button
            className="menu-item"
            disabled={!ready || busy}
            onClick={() => dispose("closed")}
          >
            Close<small>Terminal · no longer relevant</small>
          </button>
        </Menu>
      </div>
    </div>
  );
}

function Incoming({
  row,
  s,
  focused,
  busy,
  run,
  reply,
  replying,
  multiple,
}: {
  row: Feed;
  s: Snapshot;
  focused: boolean;
  busy: boolean;
  run: Run;
  reply: () => void;
  replying: boolean;
  multiple: boolean;
}) {
  const w = who(s, row.from ?? "Unknown source");
  const id = row.key.delivery_id;
  const st = status(row, s.operations);
  return (
    <article
      id={`d${id}`}
      className={`cm cm-in ${focused ? "cm-focus" : ""} ${row.unread ? "cm-unread" : ""}`}
      aria-label={`${w.name}: ${text(row.subject ?? "(no subject)")}`}
    >
      <Avatar w={w} />
      <div className="cm-main">
        <div className="cm-head">
          <b>{text(w.name)}</b>
          <Received row={row} compact />
          {(row.role !== "to" || multiple) && (
            <span className="cm-route">
              {row.role === "to"
                ? `to ${text(row.key.recipient)}`
                : `${text(row.role).toUpperCase()} ${text(row.key.recipient)}`}
            </span>
          )}
          {st === "update" && <span className="st st-update">Update</span>}
          <span className="spacer" />
          <span className="cm-tools">
            {row.role === "to" && row.from && !row.open && !replying && (
              <button className="link" onClick={reply}>
                Reply
              </button>
            )}
            <Menu label="Message actions">
              <button
                className="menu-item"
                onClick={() =>
                  void run(async () => {
                    await call("read", { id, unread: !row.unread });
                  })
                }
              >
                Mark {row.unread ? "read" : "unread"}
              </button>
              <button
                className="menu-item"
                onClick={() =>
                  void run(async () => {
                    await call("mute", { id, muted: !row.muted });
                  })
                }
              >
                {row.muted ? "Unmute" : "Mute"} topic
                <small>
                  {row.muted
                    ? "Alerts resume for this topic"
                    : "No popups or sounds for this topic"}
                </small>
              </button>
            </Menu>
          </span>
        </div>
        <MessageBody body={row.body} />
        {isDecision(row) && (
          <RequestCard
            row={row}
            s={s}
            busy={busy}
            run={run}
            reply={reply}
            replying={replying}
          />
        )}
        <details className="msg-meta">
          <summary>
            #{row.key.message_id} · {text(row.kind)}
            {row.muted ? " · muted" : ""}
          </summary>
          <div>
            Sent by source: {stamp(row.sent)} · {text(row.key.recipient)} (
            {text(row.role)}) ·{" "}
            {row.consumed ? "Delivery consumed" : "Consumption pending"} ·{" "}
            {text(
              row.disposition ??
                (row.required ? "Disposition required" : "No obligation"),
            )}
          </div>
          {row.metadata && (
            <Details
              label="Opaque metadata (not interpreted)"
              value={row.metadata}
            />
          )}
        </details>
      </div>
    </article>
  );
}

function Outgoing({
  op,
  s,
  focused,
  busy,
  run,
}: {
  op: Operation;
  s: Snapshot;
  focused: boolean;
  busy: boolean;
  run: Run;
}) {
  const source = s.feed.find((r) => r.key.delivery_id === op.draft.source);
  const retry = op.state.startsWith("Authoritatively not recorded");
  const result = outcome(op, s.feed);
  return (
    <article
      id={`o${op.draft.id}`}
      className={`cm cm-out msg-mine ${focused ? "cm-focus" : ""}`}
      aria-label={`You: ${text(op.draft.subject ?? source?.subject ?? "message")}`}
    >
      <div className="cm-main">
        <div className="cm-head">
          <span className="spacer" />
          {source && (
            <span className="cm-route">
              ↩ {text(source.subject ?? `#${source.key.message_id}`)}
            </span>
          )}
          {Object.keys(s.addresses).length > 1 && (
            <span className="cm-route">as {text(op.draft.sender)}</span>
          )}
          <span className="received-time">{clock(op.at)}</span>
        </div>
        <MessageBody body={op.draft.body} />
        <details className="receipt" open={!op.finished || !op.receipt}>
          <summary>
            <span className={`st st-${result.tone}`} role="status">
              {result.label}
            </span>{" "}
            Receipt details
          </summary>
          {receipt(op)}
        </details>
        {(op.receipt || !op.finished) && (
          <div className="cm-ops">
            {op.receipt && (
              <button
                className="link"
                disabled={busy}
                onClick={() =>
                  void run(async () => {
                    await call("receipt", { id: op.draft.id });
                  })
                }
              >
                Refresh delivery receipt
              </button>
            )}
            {!op.finished && (
              <Button
                primary
                disabled={busy}
                onClick={() =>
                  void run(async () => {
                    await call<Operation>("reconcile", {
                      id: op.draft.id,
                      retry,
                    });
                  })
                }
              >
                {retry
                  ? "Retry original request"
                  : "Reconcile / finish pending step"}
              </Button>
            )}
          </div>
        )}
      </div>
    </article>
  );
}

type ComposerDraft = {
  peer: string | null;
  target: Feed | null;
  id: string;
  pending: boolean;
  from: string;
  subject: string;
  body: string;
  attention: string;
  confirm: boolean;
  metadata: string;
  resolves: boolean;
};

// Authoring can finish after the originating composer unmounts. Keep a single
// snapshot per draft, and notify the editor currently displaying it.
export class ComposerDrafts {
  private entries = new Map<string, ComposerDraft>();
  private listeners = new Set<() => void>();

  subscribe = (notify: () => void) => {
    this.listeners.add(notify);
    return () => this.listeners.delete(notify);
  };

  get(key: string) {
    return this.entries.get(key);
  }

  lastFor(peer: string) {
    return Array.from(this.entries.values())
      .reverse()
      .find((d) => d.peer === peer);
  }

  update(key: string, draft: ComposerDraft | null) {
    this.entries.delete(key);
    if (draft) this.entries.set(key, draft);
    for (const notify of this.listeners) notify();
  }
}

export function Composer({
  s,
  peer,
  setPeer,
  target,
  drafts,
  draftKey,
  setPinned,
  sourceCurrent = true,
  allowed,
  busy,
  run,
  done,
}: {
  s: Snapshot;
  peer: string;
  setPeer?: (p: string) => void;
  target: Feed | null;
  drafts: ComposerDrafts;
  draftKey: string;
  setPinned?: (target: Feed | null) => void;
  sourceCurrent?: boolean;
  allowed: boolean;
  busy: boolean;
  run: Run;
  done: Done;
}) {
  const senders = Object.entries(s.addresses)
    .filter(([, v]) => v.ready)
    .map(([k]) => k);
  const fields = useSyncExternalStore(drafts.subscribe, () =>
    drafts.get(draftKey),
  ) ?? {
    peer: setPeer ? null : peer,
    target,
    id: crypto.randomUUID(),
    pending: false,
    from: target?.key.recipient ?? (senders.length === 1 ? senders[0] : ""),
    subject: "",
    body: "",
    attention: "next-checkpoint",
    confirm: !target,
    metadata: "",
    resolves: true,
  };
  const edit = (change: Partial<ComposerDraft>) => {
    if (fields.pending) return;
    drafts.update(draftKey, {
      ...fields,
      ...change,
      target: sourceCurrent ? target : fields.target,
    });
    if (sourceCurrent) setPinned?.(target);
  };
  const {
    pending,
    from: sender,
    body,
    subject,
    metadata,
    attention,
    confirm: required,
    resolves,
  } = fields;
  const targetId = target?.key.delivery_id ?? null;
  const canResolve = !!target?.open;
  const name = peer ? who(s, peer).name : "";
  const senderReady = senders.includes(sender);
  function guidance() {
    if (pending) return "Sending; checking acceptance. Do not resend.";
    if (!sourceCurrent)
      return "This request changed. Select Reply again to confirm the target.";
    if (!senders.length) return "No sender is ready. Check Connection.";
    if (!senderReady)
      return target
        ? "The reply address is not ready. Check Connection."
        : "Choose a sender above.";
    if (target && !allowed)
      return "Checking this conversation before you can reply…";
    return canResolve && !resolves
      ? "Their request stays open after you reply."
      : "";
  }
  const active =
    !!peer.trim() &&
    senderReady &&
    sourceCurrent &&
    !!body.trim() &&
    !busy &&
    !pending &&
    (!target || allowed);
  const submit = () =>
    run(async () => {
      const draft: Draft = {
        id: fields.id,
        source: targetId,
        sender,
        to: peer.trim(),
        subject: target ? null : subject || null,
        body,
        attention,
        required,
        metadata: metadata || null,
        handle: canResolve && resolves,
        follow_up: !!target && terminal(target.disposition),
      };
      const finish = ({ operation, snapshot }: Authored) => {
        if (drafts.get(draftKey)?.id === draft.id) drafts.update(draftKey, null);
        done(operation, snapshot);
      };
      drafts.update(draftKey, { ...fields, pending: true });
      try {
        finish(await call<Authored>("author", { draft }));
      } catch (e) {
        // The response may have been lost after the durable write. A fresh
        // operation id must not silently replace this submission.
        const latest = await call<Authored["snapshot"]>("snapshot");
        const saved = latest.operations.find((o) => o.draft.id === draft.id);
        if (saved) finish({ operation: saved, snapshot: latest });
        else if (drafts.get(draftKey)?.id === draft.id)
          drafts.update(draftKey, fields);
        throw e;
      }
    }, false);
  const known = [
    ...new Set([
      ...s.feed.flatMap((r) => (r.from ? [r.from] : [])),
      ...s.operations.map((o) => o.draft.to),
      ...s.agents.map((a) => a.address),
    ]),
  ];
  return (
    <section className="composer chat-composer" aria-label="Composer">
      {setPeer && (
        <label className="compose-to">
          <span>To</span>
          <input
            autoFocus
            readOnly={pending}
            value={peer}
            list="known-agents"
            onChange={(e) => setPeer(e.target.value)}
            placeholder="Exact Telex address, e.g. session:name"
            aria-label="To"
          />
          <datalist id="known-agents">
            {known.map((a) => (
              <option key={a} value={a}>
                {text(who(s, a).name)}
              </option>
            ))}
          </datalist>
        </label>
      )}
      {!target && (Object.keys(s.addresses).length > 1 || !senderReady) && (
        <label className="compose-to">
          <span>From</span>
          <select
            aria-label="Send as"
            disabled={pending}
            value={sender}
            onChange={(e) => edit({ from: e.target.value })}
          >
            <option value="">Choose a sender</option>
            {sender && !senderReady && (
              <option disabled value={sender}>
                {text(sender)} (not ready)
              </option>
            )}
            {senders.map((a) => (
              <option key={a} value={a}>
                {text(a)}
              </option>
            ))}
          </select>
        </label>
      )}
      <div className="compose-context">
        {target ? (
          <>
            <span>
              Replying to{" "}
              <b>{text(target.subject ?? `#${target.key.message_id}`)}</b> as{" "}
              <code>{text(sender)}</code>
              {sourceCurrent && terminal(target.disposition) &&
                " · done, so this starts a follow-up"}
            </span>
            <button
              className="link"
              aria-label="Start a new topic instead"
              onClick={() => setPinned?.(null)}
            >
              New topic ✕
            </button>
          </>
        ) : (
          <input
            className="compose-subject"
            readOnly={pending}
            value={subject}
            onChange={(e) => edit({ subject: e.target.value })}
            placeholder="New topic subject (optional)"
            aria-label="Subject"
          />
        )}
      </div>
      <textarea
        value={body}
        readOnly={pending}
        onChange={(e) => edit({ body: e.target.value })}
        onKeyDown={(e) => {
          if (
            e.key !== "Enter" ||
            !e.ctrlKey ||
            e.altKey ||
            e.shiftKey ||
            e.metaKey ||
            e.nativeEvent.isComposing
          )
            return;
          e.preventDefault();
          if (active && !e.repeat) void submit();
        }}
        aria-label={
          target
            ? `Reply to ${text(name)} as ${text(sender)}`
            : `Message ${text(name || "recipient")}`
        }
        placeholder={
          target ? "Write a reply…" : `Message ${text(name || "…")}`
        }
      />
      <details className="composer-options">
        <summary>
          Options{" "}
          <span className="muted">
            · {attention === "next-checkpoint" ? "next checkpoint" : attention} ·{" "}
            {required ? "asks them to confirm" : "no confirmation asked"}
          </span>
        </summary>
        <div className="composer-bar">
          <label>
            How soon should they see it?{" "}
            <select
              aria-label="Attention"
              disabled={pending}
              value={attention}
              onChange={(e) => edit({ attention: e.target.value })}
            >
              {tiers.map((t) => (
                <option key={t.attention} value={t.attention}>
                  {t.attention === "interrupt"
                    ? "Interrupt them now"
                    : t.attention === "next-checkpoint"
                      ? "At their next checkpoint"
                      : t.attention === "background"
                        ? "Whenever convenient"
                        : "Just FYI"}
                </option>
              ))}
            </select>
          </label>
          <label>
            <input
              type="checkbox"
              checked={required}
              disabled={pending}
              onChange={(e) => edit({ confirm: e.target.checked })}
            />{" "}
            Ask them to confirm when they've acted on it
          </label>
        </div>
        <label className="composer-label">
          <span>Opaque metadata (optional JSON)</span>
          <textarea
            className="metadata-input"
            readOnly={pending}
            value={metadata}
            onChange={(e) => edit({ metadata: e.target.value })}
            aria-label="Opaque metadata"
          />
        </label>
      </details>
      <div className="composer-bar">
        {canResolve && (
          <label
            className={`resolve-toggle ${resolves ? "on" : ""}`}
            title="Also mark their request done when this reply is accepted"
          >
            <input
              type="checkbox"
              checked={resolves}
              disabled={pending}
              onChange={(e) => edit({ resolves: e.target.checked })}
            />
            Also mark this request done
          </label>
        )}
        <span className="muted small" role="status">
          {guidance()}
        </span>
        <span className="spacer" />
        <span className="muted small">Ctrl+Enter</span>
        <Button primary disabled={!active} onClick={() => void submit()}>
          {!target
            ? "Send"
            : canResolve && resolves
              ? "Send & mark done"
              : "Send reply"}
        </Button>
      </div>
    </section>
  );
}

export function AgentDetails({
  s,
  peer,
  detail,
  focusRow,
  busy,
  run,
  close,
}: {
  s: Snapshot;
  peer: string;
  detail: Thread | null;
  focusRow: Feed | null;
  busy: boolean;
  run: Run;
  close: () => void;
}) {
  const w = who(s, peer);
  const saved = s.agents.find((a) => a.address === peer);
  const [name, setName] = useState(saved?.name ?? ""),
    [icon, setIcon] = useState(saved?.icon ?? ""),
    [project, setProject] = useState(saved?.project ?? ""),
    [note, setNote] = useState(s.notes.find(([a]) => a === peer)?.[1] ?? "");
  const picks = [
    "🪐",
    "🛰️",
    "🤖",
    "🧪",
    "🔧",
    "📈",
    "🚀",
    "🐙",
    "🦉",
    "🧭",
    "📦",
    "🛠️",
  ];
  return (
    <aside className="agent-details" aria-label="Agent details">
      <div className="ad-head">
        <Avatar w={{ ...w, icon: icon || w.icon, initials: !icon }} size="lg" />
        <div>
          <div className="ad-name">{text(name || w.name)}</div>
          <code className="ad-addr">{text(peer)}</code>
          <div>
            <CopyButton value={peer} label={`Copy address ${text(peer)}`} />
          </div>
        </div>
        <span className="spacer" />
        <button className="link" onClick={close} aria-label="Close details">
          ✕
        </button>
      </div>
      <label className="fld">
        <span>Display name</span>
        <input
          value={name}
          maxLength={200}
          placeholder={w.name}
          onChange={(e) => setName(e.target.value)}
        />
      </label>
      <div className="fld">
        <span>Icon</span>
        <div className="emoji-picks">
          {picks.map((p) => (
            <button
              key={p}
              className={icon === p ? "on" : ""}
              aria-pressed={icon === p}
              onClick={() => setIcon(icon === p ? "" : p)}
            >
              {p}
            </button>
          ))}
        </div>
        <input
          value={icon}
          maxLength={8}
          aria-label="Icon"
          placeholder="Any emoji or two letters"
          onChange={(e) => setIcon(e.target.value)}
        />
      </div>
      <label className="fld">
        <span>Project</span>
        <select value={project} onChange={(e) => setProject(e.target.value)}>
          <option value="">
            {w.project && !w.explicitProject
              ? `Automatic: ${text(w.project.name)}`
              : "Not in a project"}
          </option>
          {s.projects.map((p) => (
            <option key={p.id} value={p.id}>
              {text(p.name)}
            </option>
          ))}
        </select>
      </label>
      <label className="fld">
        <span>How I get to this session (only on this Station)</span>
        <input
          value={note}
          maxLength={1024}
          placeholder="e.g. devbox-2 · tmux main:3.1"
          onChange={(e) => setNote(e.target.value)}
        />
      </label>
      <Button
        primary
        disabled={busy}
        onClick={() =>
          void run(async () => {
            await call("save_agent", {
              profile: {
                address: peer,
                name,
                icon,
                project: project || null,
              },
              note,
            });
          })
        }
      >
        Save
      </Button>
      <p className="muted small">
        Names, icons and projects stay on this Station. Telex and agents still
        use the exact address.
      </p>
      {focusRow && (
        <div className="ad-evidence">
          <div className="card-heading">Recorded by Telex</div>
          <div>
            {text(focusRow.from)} → {text(focusRow.key.recipient)} · role{" "}
            {text(focusRow.role)} · thread #{focusRow.thread}
          </div>
          <div>
            Source: {text(detail?.resolution ?? "checking")} · Sender principal:
            unavailable (address is not authentication)
          </div>
          <Details
            label="Exact delivery identity and envelope"
            value={focusRow}
          />
          <Details
            label="Disposition history for this recipient (newest 100)"
            value={
              detail?.disposition_error ?? detail?.dispositions ?? "Checking"
            }
          />
        </div>
      )}
    </aside>
  );
}

export function ChatView({
  s,
  chat,
  peer,
  focus,
  target,
  sourceCurrent,
  drafts,
  setFocus,
  setPinned,
  detail,
  details,
  setDetails,
  busy,
  run,
  done,
}: {
  s: Snapshot;
  chat: Chat | null;
  peer: string;
  focus: string | null;
  target: Feed | null;
  sourceCurrent: boolean;
  drafts: ComposerDrafts;
  setFocus: (f: string | null) => void;
  setPinned: (target: Feed | null) => void;
  detail: Thread | null;
  details: boolean;
  setDetails: (v: boolean) => void;
  busy: boolean;
  run: Run;
  done: Done;
}) {
  const w = who(s, peer);
  const scroller = useRef<HTMLDivElement>(null);
  const items: ChatItem[] = chat?.items ?? [];
  const open = chat?.open ?? [];
  const multiple = Object.keys(s.addresses).length > 1;
  const draftKey = target ? `d${target.key.delivery_id}` : `topic:${peer}`;
  const note = s.notes.find(([a]) => a === peer)?.[1];
  useEffect(() => {
    const el = scroller.current;
    if (!el) return;
    const node = focus ? el.querySelector(`#${CSS.escape(focus)}`) : null;
    if (node) node.scrollIntoView({ block: "center" });
    else el.scrollTop = el.scrollHeight;
  }, [peer, focus]);
  const canAct =
    !!target &&
    !!s.addresses[target.key.recipient]?.ready &&
    detail?.resolution === "authoritative" &&
    !s.operations.some(
      (op) => !op.finished && op.draft.source === target.key.delivery_id,
    );
  const reply = (row: Feed) => {
    const key = `d${row.key.delivery_id}`;
    const draft = drafts.get(key);
    if (draft && !draft.pending) drafts.update(key, { ...draft, target: row });
    setPinned(row);
    setFocus(key);
    requestAnimationFrame(() =>
      document
        .querySelector<HTMLTextAreaElement>(".chat-composer textarea")
        ?.focus(),
    );
  };
  let lastThread: number | null | undefined = undefined;
  let lastDay = "";
  return (
    <section className="chat-pane" aria-label={`Chat with ${text(w.name)}`}>
      <header className="chat-head">
        <Avatar w={w} />
        <div className="chat-title">
          <h1>{text(w.name)}</h1>
          <div className="muted small">
            {w.project && (
              <span className="proj-tag">
                <i style={{ background: w.project.color }} />
                {text(w.project.name)} ·{" "}
              </span>
            )}
            <code>{text(peer)}</code>
            {note && <> · {text(note)}</>}
          </div>
        </div>
        <span className="spacer" />
        <button
          className={`btn ${details ? "active" : ""}`}
          aria-pressed={details}
          onClick={() => setDetails(!details)}
        >
          Details
        </button>
      </header>
      {open.length > 0 && (
        <div className={`chat-banner ${chat?.urgent ? "hot" : ""}`}>
          ● {open.length}{" "}
          {open.length === 1 ? "request needs" : "requests need"} your decision
          <span className="spacer" />
          <button
            className="link"
            onClick={() => setFocus(`d${open[0].key.delivery_id}`)}
          >
            Show
          </button>
        </div>
      )}
      <div className="chat-body">
        <div className="chat-stream conversation-scroll" ref={scroller}>
          {detail?.error && (
            <p className="strip strip-trouble">{text(detail.error)}</p>
          )}
          {!items.length && (
            <div className="empty">
              <h2 className="empty-title">No messages yet</h2>
              Write below to start a topic with {text(w.name)}.
            </div>
          )}
          {items.map((i) => {
            const day = dayLabel(i.at);
            const thread = i.thread;
            const newTopicHere = thread === null || thread !== lastThread;
            const subject =
              i.kind === "in"
                ? i.row.subject
                : (i.op.draft.subject ??
                  s.feed.find((r) => r.key.delivery_id === i.op.draft.source)
                    ?.subject ??
                  null);
            const divider =
              newTopicHere || day !== lastDay ? (
                <div
                  className="topic"
                  key={`t${i.kind}${i.kind === "in" ? i.row.key.delivery_id : i.op.draft.id}`}
                >
                  {day}
                  {newTopicHere && subject ? ` · ${text(subject)}` : ""}
                </div>
              ) : null;
            lastThread = thread;
            lastDay = day;
            return (
              <div
                key={
                  i.kind === "in"
                    ? `d${i.row.key.delivery_id}`
                    : `o${i.op.draft.id}`
                }
              >
                {divider}
                {i.kind === "in" ? (
                  <Incoming
                    row={i.row}
                    s={s}
                    focused={focus === `d${i.row.key.delivery_id}`}
                    busy={busy}
                    run={run}
                    multiple={multiple}
                    replying={
                      sourceCurrent &&
                      target?.key.delivery_id === i.row.key.delivery_id
                    }
                    reply={() => reply(i.row)}
                  />
                ) : (
                  <Outgoing
                    op={i.op}
                    s={s}
                    focused={focus === `o${i.op.draft.id}`}
                    busy={busy}
                    run={run}
                  />
                )}
              </div>
            );
          })}
        </div>
        {details && (
          <AgentDetails
            key={peer}
            s={s}
            peer={peer}
            detail={detail}
            focusRow={target}
            busy={busy}
            run={run}
            close={() => setDetails(false)}
          />
        )}
      </div>
      {peer !== "Unknown source" && (
        <Composer
          key={draftKey}
          draftKey={draftKey}
          drafts={drafts}
          s={s}
          peer={peer}
          target={target}
          sourceCurrent={sourceCurrent}
          setPinned={setPinned}
          allowed={canAct}
          busy={busy}
          run={run}
          done={done}
        />
      )}
    </section>
  );
}
