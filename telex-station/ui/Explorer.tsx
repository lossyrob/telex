import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { MessageBody } from "./MessageBody";
import { receivedTime, text } from "./model";

type Summary = {
  id: number;
  thread_id: number;
  parent_id: number | null;
  from_addr: string | null;
  to_addr: string;
  kind: string;
  attention: string;
  requires_disposition: boolean;
  subject: string | null;
  created_at_ms: number;
  latest_disposition: string | null;
};
type Entry = {
  address: string;
  description: string | null;
  scope: string | null;
  tags: string | null;
  occupied: boolean;
  queued: number;
};
type Detail = {
  message: Omit<Summary, "latest_disposition"> & {
    body: string;
    metadata: string | null;
    cc: string | null;
    sent_at_ms: number;
  };
  deliveries: {
    id: number;
    recipient: string;
    delivered_at_ms: number;
    consumed_at_ms: number | null;
    occupant: string | null;
  }[];
  dispositions: {
    id: number;
    recipient: string;
    state: string;
    note: string | null;
    by_principal: string | null;
    at_ms: number;
  }[];
};
const PAGE = 40;
const THREAD_PAGE = 25;
// Explorer admits a few concurrent reads and rejects the rest as busy.
async function inspect<T>(store: string, query: object): Promise<T> {
  for (let attempt = 0; ; attempt++) {
    try {
      return await invoke<T>("explore", { store, query });
    } catch (e) {
      if (attempt < 6 && String(e).includes("busy")) {
        await new Promise((r) => setTimeout(r, 200 * (attempt + 1)));
        continue;
      }
      throw e;
    }
  }
}
// Expand all loads many trees; keep one read free for the list and reader.
let active = 0;
const waiting: (() => void)[] = [];
async function limited<T>(fn: () => Promise<T>): Promise<T> {
  while (active >= 2) await new Promise<void>((r) => waiting.push(r));
  active++;
  try {
    return await fn();
  } finally {
    active--;
    waiting.shift()?.();
  }
}
type Cursor = { direction: "older" | "newer"; cursor: number | null };
const latest: Cursor = { direction: "older", cursor: null };
const date = (ms: number, utc: boolean) =>
  utc ? new Date(ms).toISOString() : new Date(ms).toLocaleString();
function Filter({
  initial,
  onApply,
}: {
  initial: string;
  onApply: (s: string) => void;
}) {
  const [value, setValue] = useState(initial);
  useEffect(() => setValue(initial), [initial]);
  return (
    <form
      className="explorer-controls"
      onSubmit={(e) => {
        e.preventDefault();
        onApply(value.trim());
      }}
    >
      <label>
        <span className="sr-only">Address filter</span>
        <input
          type="search"
          value={value}
          onChange={(e) => setValue(e.target.value)}
          placeholder="Filter by address…"
        />
      </label>
      <button className="btn">Apply</button>
      {initial && (
        <button
          className="btn"
          type="button"
          onClick={() => {
            setValue("");
            onApply("");
          }}
        >
          Clear
        </button>
      )}
    </form>
  );
}

function Reader({
  store,
  id,
  utc,
  openThread,
  close,
}: {
  store: string;
  id: number;
  utc: boolean;
  openThread: (id: number) => void;
  close: () => void;
}) {
  const [data, setData] = useState<Detail | null>(null),
    [error, setError] = useState(""),
    [retry, setRetry] = useState(0);
  const [expanded, setExpanded] = useState(false);
  useEffect(() => {
    let active = true;
    setError("");
    setData(null);
    inspect<Detail>(store, { action: "detail", id })
      .then((v) => {
        if (active) setData(v);
      })
      .catch((e) => {
        if (active) setError(text(e));
      });
    return () => {
      active = false;
    };
  }, [store, id, retry]);
  const m = data?.message;
  return (
    <section
      className={
        expanded ? "explorer-reader expanded-reader" : "explorer-reader"
      }
      aria-label="Read-only message reader"
    >
      <div className="reader-bar">
        <span className="muted">Message #{id}</span>
        <span className="spacer" />
        <button
          className="btn btn-mini"
          aria-pressed={expanded}
          onClick={() => setExpanded((v) => !v)}
        >
          {expanded ? "Split view" : "Expand reader"}
        </button>
        <button className="btn btn-mini" onClick={() => setRetry((r) => r + 1)}>
          Refresh evidence
        </button>
        <button className="btn btn-mini" onClick={close}>
          Close reader
        </button>
      </div>
      {error && <p role="alert">{error}</p>}
      {!error && !m && <p role="status">Loading message…</p>}
      {data && m && (
        <>
          <h2 className="reader-subject">
            {text(m.subject ?? "(no subject)")}
          </h2>
          <dl className="facts">
            <dt>From</dt>
            <dd>{text(m.from_addr ?? "Source unknown")}</dd>
            <dt>To</dt>
            <dd>{text(m.to_addr)}</dd>
            {m.cc && (
              <>
                <dt>CC</dt>
                <dd>{text(m.cc)}</dd>
              </>
            )}
            <dt>Kind</dt>
            <dd>
              {text(m.kind)} · {text(m.attention)} ·{" "}
              {m.requires_disposition
                ? "Primary disposition required"
                : "No primary obligation"}
            </dd>
            <dt>Stored</dt>
            <dd>{date(m.created_at_ms, utc)}</dd>
            <dt>Sent by source</dt>
            <dd>{date(m.sent_at_ms, utc)}</dd>
            <dt>Thread</dt>
            <dd>
              <button className="link" onClick={() => openThread(m.thread_id)}>
                View thread #{m.thread_id}
              </button>
              {m.parent_id !== null && <span> · Reply to #{m.parent_id}</span>}
            </dd>
          </dl>
          <article className="msg">
            <MessageBody body={m.body} />
          </article>
          {m.metadata !== null && (
            <details>
              <summary>Opaque metadata</summary>
              <pre>{text(m.metadata)}</pre>
            </details>
          )}
          <h3 className="sub-head">Recipient deliveries</h3>
          {!data.deliveries.length && <p>No recorded deliveries.</p>}
          <ul className="evidence-list">
            {data.deliveries.map((d) => (
              <li key={d.id}>
                <strong>{text(d.recipient)}</strong> (
                {d.recipient === m.to_addr
                  ? "primary"
                  : m.cc?.split(",").some((a) => a.trim() === d.recipient)
                    ? "CC"
                    : "other"}
                ) · recorded {date(d.delivered_at_ms, utc)} ·{" "}
                {d.consumed_at_ms === null
                  ? "Not consumed"
                  : `Consumed ${date(d.consumed_at_ms, utc)}`}
                {d.occupant && <> · holder {text(d.occupant)}</>}
              </li>
            ))}
          </ul>
          <h3 className="sub-head">Disposition history</h3>
          {!data.dispositions.length && <p>No dispositions recorded.</p>}
          <ul className="evidence-list">
            {data.dispositions.map((d) => (
              <li key={d.id}>
                <strong>{text(d.recipient)}</strong> · {text(d.state)} ·{" "}
                {date(d.at_ms, utc)}
                {d.by_principal && <> · {text(d.by_principal)}</>}
                {d.note && <> · {text(d.note)}</>}
              </li>
            ))}
          </ul>
        </>
      )}
    </section>
  );
}

function Messages({
  store,
  filter,
  recipient,
  thread,
  utc,
  openThread,
  addresses,
}: {
  store: string;
  filter: string;
  recipient: string | null;
  thread: number | null;
  utc: boolean;
  openThread: (id: number) => void;
  addresses: string[];
}) {
  const [cursor, page] = useState<Cursor>(
    thread === null ? latest : { direction: "newer", cursor: 0 },
  );
  const [rows, setRows] = useState<Summary[]>([]),
    [more, setMore] = useState(false),
    [newer, setNewer] = useState(false);
  const [selected, select] = useState<number | null>(null),
    [live, setLive] = useState(thread === null),
    [retry, reload] = useState(0);
  const [busy, setBusy] = useState(true),
    [error, setError] = useState("");
  const follow = useRef(live);
  follow.current = live;
  const newest = useRef(0);
  const listElement = useRef<HTMLOListElement>(null);
  useEffect(() => {
    let active = true,
      timer: ReturnType<typeof setTimeout>;
    setBusy(true);
    setError("");
    setRows([]);
    setMore(false);
    setNewer(false);
    const load = async (first: boolean) => {
      try {
        const probe = !first && !follow.current;
        const q = probe
          ? { direction: "newer", cursor: newest.current }
          : cursor;
        const result = await inspect<Summary[]>(store, {
          action: "messages",
          page: {
            ...q,
            address_filter: filter || null,
            recipient,
            thread_id: thread,
            limit: probe ? 1 : PAGE + 1,
          },
        });
        if (!active) return;
        if (probe) {
          setNewer(result.length > 0);
        } else {
          const current = result.slice(0, PAGE).sort((a, b) => b.id - a.id);
          if (!first && !follow.current) {
            setNewer((current[0]?.id ?? 0) > newest.current);
          } else {
            setRows(current);
            setMore(result.length > PAGE);
            newest.current = current[0]?.id ?? 0;
            setNewer(false);
          }
        }
        setError("");
      } catch (e) {
        if (active) setError(text(e));
      } finally {
        if (active) {
          setBusy(false);
          if (thread === null) timer = setTimeout(() => void load(false), 4000);
        }
      }
    };
    void load(true);
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [store, filter, recipient, thread, cursor, retry]);
  const step = (direction: Cursor["direction"], id: number) => {
    setLive(false);
    select(null);
    page({ direction, cursor: id });
  };
  const resume = () => {
    if (listElement.current) listElement.current.scrollTop = 0;
    setLive(true);
    page({ ...latest });
    select(null);
  };
  const hasOlder = cursor.direction === "older" ? more : !!cursor.cursor;
  const hasNewer = cursor.direction === "newer" ? more : !!cursor.cursor;
  const displayed = thread === null ? rows : [...rows].reverse();
  const levels = new Map<number, number>();
  if (thread !== null)
    for (const r of displayed)
      levels.set(
        r.id,
        r.parent_id === null
          ? 0
          : Math.min(3, 1 + (levels.get(r.parent_id) ?? 0)),
      );
  return (
    <div className="explorer-split">
      <section aria-label="Explorer message list" className="explorer-list">
        <div className="explorer-controls">
          {thread === null && live && (
            <span
              className="live-badge"
              title="New messages appear automatically"
            >
              Live
            </span>
          )}
          {thread === null && (
            <button
              className="btn btn-mini"
              onClick={() => (live ? setLive(false) : resume())}
            >
              {live ? "Pause live feed" : "Follow latest"}
            </button>
          )}
          <button
            className="btn btn-mini"
            disabled={busy}
            onClick={() => reload((v) => v + 1)}
          >
            Refresh page
          </button>
          {newer && (
            <button className="link" onClick={resume}>
              Newer messages · show latest
            </button>
          )}
          <span className="spacer" />
          <span className="muted small">
            {thread !== null
              ? `Thread #${thread} · conversation order`
              : recipient
                ? `Received by ${text(recipient)} (primary or copy)`
                : "Everything this backend account can see · newest first"}
          </span>
        </div>
        {error && <p role="alert">Explorer read failed: {error}</p>}
        {busy && <p role="status">Loading messages…</p>}
        {!busy && !error && !rows.length && <p>No matching messages.</p>}
        <ol
          className="explorer-rows"
          ref={listElement}
          onScroll={(e) => {
            if (e.currentTarget.scrollTop > 10) setLive(false);
          }}
        >
          {displayed.map((r) => (
            <li
              key={r.id}
              className={
                thread === null ? undefined : `thread-depth-${levels.get(r.id)}`
              }
            >
              <button
                className="explorer-row"
                aria-pressed={selected === r.id}
                onClick={() => {
                  select(r.id);
                  setLive(false);
                }}
              >
                <span className="explorer-line">
                  <strong>{text(r.subject ?? "(no subject)")}</strong>
                  <time>{date(r.created_at_ms, utc)}</time>
                </span>
                <span>
                  {text(r.from_addr ?? "Unknown source")} → {text(r.to_addr)}
                </span>
                <small>
                  #{r.id} · {text(r.kind)} · {text(r.attention)}
                  {r.requires_disposition ? " · disposition required" : ""}
                  {r.latest_disposition
                    ? ` · ${text(recipient ?? r.to_addr)}: ${text(r.latest_disposition)}`
                    : ""}
                  {!addresses.includes(r.to_addr)
                    ? " · Other primary destination"
                    : ""}
                </small>
                {thread !== null && (
                  <small>
                    {r.parent_id === null
                      ? "Thread root"
                      : `↳ Reply to #${r.parent_id}`}
                  </small>
                )}
              </button>
            </li>
          ))}
        </ol>
        <div className="explorer-controls pager">
          <button
            className="btn btn-mini"
            disabled={busy || !rows.length || !hasOlder}
            onClick={() => step("older", rows[rows.length - 1].id)}
          >
            Older messages
          </button>
          <button
            className="btn btn-mini"
            disabled={busy || !rows.length || !hasNewer}
            onClick={() => step("newer", rows[0].id)}
          >
            Newer messages
          </button>
        </div>
      </section>
      {selected !== null ? (
        <Reader
          key={selected}
          store={store}
          utc={utc}
          id={selected}
          openThread={openThread}
          close={() => select(null)}
        />
      ) : (
        <p className="explorer-reader explorer-placeholder muted">
          Select a message to read its body, deliveries, and dispositions.
          Browsing does not mark anything read.
        </p>
      )}
    </div>
  );
}

function Directory({
  store,
  filter,
  choose,
}: {
  store: string;
  filter: string;
  choose: (a: string) => void;
}) {
  const [trail, setTrail] = useState<(string | null)[]>([null]),
    [rows, setRows] = useState<Entry[]>([]),
    [more, setMore] = useState(false),
    [error, setError] = useState(""),
    [busy, setBusy] = useState(true),
    [refresh, setRefresh] = useState(0);
  const after = trail[trail.length - 1];
  useEffect(() => {
    let active = true,
      timer: ReturnType<typeof setTimeout>;
    setBusy(true);
    setRows([]);
    setError("");
    const load = async () => {
      try {
        const result = await inspect<Entry[]>(store, {
          action: "directory",
          after,
          filter: filter || null,
          limit: PAGE + 1,
        });
        if (active) {
          setRows(result.slice(0, PAGE));
          setMore(result.length > PAGE);
          setError("");
        }
      } catch (e) {
        if (active) setError(text(e));
      } finally {
        if (active) {
          setBusy(false);
          timer = setTimeout(load, 15000);
        }
      }
    };
    void load();
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [store, after, filter, refresh]);
  return (
    <section
      aria-label="Explorer directory"
      className="explorer-list explorer-directory"
    >
      <div className="explorer-controls">
        <button
          className="btn"
          disabled={busy}
          onClick={() => setRefresh((x) => x + 1)}
        >
          Refresh directory
        </button>
      </div>
      {error && <p role="alert">Directory unavailable: {error}</p>}
      {busy && <p>Loading directory…</p>}
      {!error && !busy && !rows.length && <p>No matching active addresses.</p>}
      <ul className="explorer-rows">
        {rows.map((r) => (
          <li key={r.address}>
            <button className="explorer-row" onClick={() => choose(r.address)}>
              <strong>{text(r.address)}</strong>
              <span>
                {r.occupied ? "Occupied" : "Unoccupied"} · {r.queued} queued
              </span>
              <small>
                {[r.description, r.scope, r.tags]
                  .filter(Boolean)
                  .map(text)
                  .join(" · ")}
              </small>
            </button>
          </li>
        ))}
      </ul>
      <div className="explorer-controls">
        <button
          className="btn"
          disabled={busy || trail.length === 1}
          onClick={() => setTrail((p) => p.slice(0, -1))}
        >
          Previous addresses
        </button>
        <button
          className="btn"
          disabled={busy || !more || !rows.length}
          onClick={() => setTrail((p) => [...p, rows[rows.length - 1].address])}
        >
          Next addresses
        </button>
      </div>
    </section>
  );
}

type ThreadInfo = {
  thread_id: number;
  subject: string | null;
  root_from: string | null;
  root_to: string | null;
  root_attention: string | null;
  messages: number;
  open: number;
  first_ms: number;
  last_id: number;
  last_ms: number;
  last_from: string | null;
};
const when = (ms: number, utc: boolean) =>
  utc ? new Date(ms).toISOString() : (receivedTime(ms)?.compact ?? "");
const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;
const sameSubject = (s: string | null, root: string | null) => {
  const strip = (v: string | null) =>
    (v ?? "")
      .replace(/^(re:\s*)+/i, "")
      .trim()
      .toLowerCase();
  return !s || strip(s) === strip(root);
};

function TreeNode({
  row,
  kids,
  depth,
  rootSubject,
  utc,
  selected,
  select,
}: {
  row: Summary;
  kids: Map<number | null, Summary[]>;
  depth: number;
  rootSubject: string | null;
  utc: boolean;
  selected: number | null;
  select: (id: number) => void;
}) {
  const [open, setOpen] = useState(true);
  const children = kids.get(row.id) ?? [];
  return (
    <li
      role="treeitem"
      aria-level={depth + 1}
      aria-expanded={children.length ? open : undefined}
      aria-selected={selected === row.id}
    >
      <div className="tree-row">
        {children.length ? (
          <button
            className="twisty"
            aria-label={`${open ? "Collapse" : "Expand"} ${plural(children.length, "reply")} to #${row.id}`}
            onClick={() => setOpen(!open)}
          >
            {open ? "▾" : "▸"}
          </button>
        ) : (
          <span className="twisty" aria-hidden="true" />
        )}
        <button
          className={`tree-node ${selected === row.id ? "selected" : ""}`}
          onClick={() => select(row.id)}
        >
          <span className="tree-line">
            <span
              className={`attn-dot attn-${row.attention}`}
              title={row.attention}
            />
            <strong>{text(row.from_addr ?? "Unknown source")}</strong>
            <span className="muted">→ {text(row.to_addr)}</span>
            <span className="spacer" />
            <time>{when(row.created_at_ms, utc)}</time>
          </span>
          {(depth === 0 || !sameSubject(row.subject, rootSubject)) && (
            <span className="tree-subject">
              {text(row.subject ?? "(no subject)")}
            </span>
          )}
          <small>
            #{row.id} · {text(row.kind)}
            {row.requires_disposition
              ? ` · ${text(row.latest_disposition ?? "awaiting disposition")}`
              : row.latest_disposition
                ? ` · ${text(row.latest_disposition)}`
                : ""}
            {!children.length ? "" : ` · ${plural(children.length, "reply")}`}
          </small>
        </button>
      </div>
      {open && children.length > 0 && (
        <ul role="group">
          {children.map((c) => (
            <TreeNode
              key={c.id}
              row={c}
              kids={kids}
              depth={depth + 1}
              rootSubject={rootSubject}
              utc={utc}
              selected={selected}
              select={select}
            />
          ))}
        </ul>
      )}
    </li>
  );
}

function ThreadTree({
  store,
  thread,
  version,
  utc,
  selected,
  select,
}: {
  store: string;
  thread: number;
  version: number;
  utc: boolean;
  selected: number | null;
  select: (id: number) => void;
}) {
  const [rows, setRows] = useState<Summary[] | null>(null),
    [more, setMore] = useState(false),
    [error, setError] = useState(""),
    [busy, setBusy] = useState(false);
  const page = (after: number) =>
    limited(() =>
      inspect<Summary[]>(store, {
        action: "messages",
        page: {
          direction: "newer",
          cursor: after,
          address_filter: null,
          recipient: null,
          thread_id: thread,
          limit: 100,
        },
      }),
    );
  useEffect(() => {
    let live = true;
    setError("");
    page(0)
      .then((r) => {
        if (!live) return;
        setRows(r);
        setMore(r.length === 100);
      })
      .catch((e) => live && setError(text(e)));
    return () => {
      live = false;
    };
  }, [store, thread, version]);
  if (error)
    return (
      <p role="alert" className="tree-status">
        Thread read failed: {error}
      </p>
    );
  if (!rows)
    return (
      <p role="status" className="tree-status muted">
        Loading thread…
      </p>
    );
  const ids = new Set(rows.map((r) => r.id));
  const kids = new Map<number | null, Summary[]>();
  for (const r of rows) {
    const parent =
      r.parent_id !== null && ids.has(r.parent_id) ? r.parent_id : null;
    kids.set(parent, [...(kids.get(parent) ?? []), r]);
  }
  const root = rows.find((r) => r.id === thread) ?? rows[0];
  return (
    <>
      <ul
        role="tree"
        aria-label={`Thread #${thread} messages`}
        className="thread-tree"
      >
        {(kids.get(null) ?? []).map((r) => (
          <TreeNode
            key={r.id}
            row={r}
            kids={kids}
            depth={0}
            rootSubject={root?.subject ?? null}
            utc={utc}
            selected={selected}
            select={select}
          />
        ))}
      </ul>
      {more && (
        <button
          className="link tree-status"
          disabled={busy}
          onClick={() => {
            setBusy(true);
            page(rows[rows.length - 1].id)
              .then((r) => {
                setRows([...rows, ...r]);
                setMore(r.length === 100);
              })
              .catch((e) => setError(text(e)))
              .finally(() => setBusy(false));
          }}
        >
          Load more of this thread
        </button>
      )}
    </>
  );
}

function Threads({
  store,
  filter,
  utc,
  focus,
  selected,
  select,
}: {
  store: string;
  filter: string;
  utc: boolean;
  focus: number | null;
  selected: number | null;
  select: (id: number) => void;
}) {
  const [trail, setTrail] = useState<(number | null)[]>([null]),
    [rows, setRows] = useState<ThreadInfo[]>([]),
    [more, setMore] = useState(false),
    [expanded, setExpanded] = useState<Set<number>>(new Set()),
    [busy, setBusy] = useState(true),
    [error, setError] = useState(""),
    [retry, reload] = useState(0);
  const before = trail[trail.length - 1];
  useEffect(() => {
    if (focus !== null) return;
    let live = true,
      timer: ReturnType<typeof setTimeout>;
    setBusy(true);
    const load = async () => {
      try {
        const r = await inspect<ThreadInfo[]>(store, {
          action: "threads",
          before,
          filter: filter || null,
          limit: THREAD_PAGE + 1,
        });
        if (!live) return;
        setRows(r.slice(0, THREAD_PAGE));
        setMore(r.length > THREAD_PAGE);
        setError("");
      } catch (e) {
        if (live) setError(text(e));
      } finally {
        if (live) {
          setBusy(false);
          // Only the newest page follows live activity.
          if (before === null) timer = setTimeout(() => void load(), 8000);
        }
      }
    };
    void load();
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [store, filter, before, focus, retry]);
  if (focus !== null)
    return (
      <section className="explorer-list" aria-label="Explorer thread list">
        <div className="explorer-controls">
          <strong>Thread #{focus}</strong>
          <span className="spacer" />
          <span className="muted small">Replies nest under their parent</span>
        </div>
        <div className="thread-scroll">
          <ThreadTree
            store={store}
            thread={focus}
            version={retry}
            utc={utc}
            selected={selected}
            select={select}
          />
        </div>
      </section>
    );
  const allOpen =
    rows.length > 0 && rows.every((t) => expanded.has(t.thread_id));
  return (
    <section className="explorer-list" aria-label="Explorer thread list">
      <div className="explorer-controls">
        <button
          className="btn btn-mini"
          disabled={!rows.length || allOpen}
          onClick={() => setExpanded(new Set(rows.map((t) => t.thread_id)))}
        >
          Expand all
        </button>
        <button
          className="btn btn-mini"
          disabled={!expanded.size}
          onClick={() => setExpanded(new Set())}
        >
          Collapse all
        </button>
        <button
          className="btn btn-mini"
          disabled={busy}
          onClick={() => reload((v) => v + 1)}
        >
          Refresh
        </button>
        <span className="spacer" />
        <span className="muted small">
          {before === null
            ? "Most recent activity first · live"
            : "Older activity"}
        </span>
      </div>
      {error && (
        <p role="alert" className="tree-status">
          Explorer read failed: {error}
        </p>
      )}
      {busy && !rows.length && (
        <p role="status" className="tree-status">
          Loading threads…
        </p>
      )}
      {!busy && !error && !rows.length && (
        <p className="tree-status">No matching threads.</p>
      )}
      <ol className="thread-scroll thread-cards">
        {rows.map((t) => {
          const isOpen = expanded.has(t.thread_id);
          const toggle = () =>
            setExpanded((prev) => {
              const next = new Set(prev);
              if (isOpen) next.delete(t.thread_id);
              else next.add(t.thread_id);
              return next;
            });
          return (
            <li
              key={t.thread_id}
              className={`thread-card ${isOpen ? "open" : ""}`}
            >
              <button
                className="thread-head"
                aria-expanded={isOpen}
                onClick={toggle}
              >
                <span className="twisty" aria-hidden="true">
                  {isOpen ? "▾" : "▸"}
                </span>
                <span className="thread-head-main">
                  <span className="tree-line">
                    <strong className="thread-head-subject">
                      {text(t.subject ?? "(no subject)")}
                    </strong>
                    <time title={`Last activity ${date(t.last_ms, utc)}`}>
                      {when(t.last_ms, utc)}
                    </time>
                  </span>
                  <span className="muted">
                    {text(t.root_from ?? "Unknown source")} →{" "}
                    {text(t.root_to ?? "unknown")}
                  </span>
                  <span className="thread-chips">
                    <span className="chip">
                      {plural(t.messages, "message")}
                    </span>
                    {t.open > 0 && (
                      <span className="chip chip-obligation">
                        {t.open} open
                      </span>
                    )}
                    {t.messages > 1 && t.last_from && (
                      <span className="muted small">
                        latest from {text(t.last_from)}
                      </span>
                    )}
                  </span>
                </span>
              </button>
              {isOpen && (
                <ThreadTree
                  store={store}
                  thread={t.thread_id}
                  version={t.last_id}
                  utc={utc}
                  selected={selected}
                  select={select}
                />
              )}
            </li>
          );
        })}
      </ol>
      <div className="explorer-controls pager">
        <button
          className="btn btn-mini"
          disabled={busy || trail.length === 1}
          onClick={() => setTrail((p) => p.slice(0, -1))}
        >
          Newer threads
        </button>
        <button
          className="btn btn-mini"
          disabled={busy || !more || !rows.length}
          onClick={() => setTrail((p) => [...p, rows[rows.length - 1].last_id])}
        >
          Older threads
        </button>
      </div>
    </section>
  );
}

type Tab = "threads" | "feed" | "directory";
const tabNames: Record<Tab, string> = {
  threads: "Threads",
  feed: "All messages",
  directory: "Address directory",
};

export function Explorer({
  store,
  backend,
  addresses,
}: {
  store: string;
  backend: string;
  addresses: string[];
}) {
  const [tab, setTab] = useState<Tab>("threads"),
    [filter, setFilter] = useState(""),
    [recipient, setRecipient] = useState<string | null>(null),
    [focus, setFocus] = useState<number | null>(null),
    [picked, pick] = useState<number | null>(null),
    [utc, setUtc] = useState(false);
  const root = (next: Tab) => {
    setTab(next);
    setRecipient(null);
    setFocus(null);
    pick(null);
    setFilter("");
  };
  const openThread = (id: number) => {
    setTab("threads");
    setRecipient(null);
    setFocus(id);
  };
  const filterable = focus === null && !recipient;
  return (
    <div className="explorer">
      <header className="explorer-toolbar">
        <h1>Explorer</h1>
        <span
          className="readonly-badge"
          title={`Logical store ${text(store)}. Browsing never marks anything read, acknowledges, or handles.`}
        >
          Read-only · {text(backend)}
        </span>
        <div className="seg-group" role="group" aria-label="Explorer view">
          {(Object.keys(tabNames) as Tab[]).map((t) => (
            <button
              key={t}
              className="seg"
              aria-pressed={tab === t}
              onClick={() => root(t)}
            >
              {tabNames[t]}
            </button>
          ))}
        </div>
        {filterable && (
          <Filter key={tab} initial={filter} onApply={setFilter} />
        )}
        <span className="spacer" />
        <label
          className="muted"
          title="Show times in UTC instead of local time"
        >
          <input
            type="checkbox"
            checked={utc}
            onChange={(e) => setUtc(e.target.checked)}
          />{" "}
          UTC
        </label>
      </header>
      {!filterable && (
        <nav className="breadcrumb" aria-label="Explorer location">
          <button className="link" onClick={() => root(tab)}>
            {tabNames[tab]}
          </button>
          <span aria-hidden="true">›</span>
          <strong>
            {focus !== null ? `Thread #${focus}` : text(recipient)}
          </strong>
        </nav>
      )}
      {tab === "threads" ? (
        <div className="explorer-split">
          <Threads
            key={filter}
            store={store}
            filter={filter}
            utc={utc}
            focus={focus}
            selected={picked}
            select={pick}
          />
          {picked !== null ? (
            <Reader
              key={picked}
              store={store}
              utc={utc}
              id={picked}
              openThread={openThread}
              close={() => pick(null)}
            />
          ) : (
            <p className="explorer-reader explorer-placeholder muted">
              Expand a thread and select a message to read it. Browsing does not
              mark anything read.
            </p>
          )}
        </div>
      ) : tab === "directory" && !recipient ? (
        <Directory
          key={filter}
          store={store}
          filter={filter}
          choose={setRecipient}
        />
      ) : (
        <Messages
          key={JSON.stringify([tab, filter, recipient])}
          store={store}
          addresses={addresses}
          utc={utc}
          filter={recipient ? "" : filter}
          recipient={recipient}
          thread={null}
          openThread={openThread}
        />
      )}
    </div>
  );
}
