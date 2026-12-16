import { useEffect, useRef, useState, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  type Operation,
  type Row,
  type Snapshot,
  type Status,
  type Who,
  doneDetail,
  receivedTime,
  statusLabel,
  text,
  tier,
} from "./model";

export const call = <T,>(action: string, args: Record<string, unknown> = {}) =>
  invoke<T>("station", { command: { action, ...args } });
export type Run = (fn: () => Promise<void>, refresh?: boolean) => Promise<void>;
export type LocalSnapshot = Omit<Snapshot, "navigation" | "warning">;
export type Authored = { operation: Operation; snapshot: LocalSnapshot };
export type Done = (op: Operation, snapshot: LocalSnapshot) => void;

export function Button({
  children,
  onClick,
  disabled = false,
  primary = false,
  title,
  label,
}: {
  children: ReactNode;
  onClick: () => void;
  disabled?: boolean;
  primary?: boolean;
  title?: string;
  label?: string;
}) {
  return (
    <button
      className={`btn ${primary ? "btn-primary" : ""}`}
      disabled={disabled}
      onClick={onClick}
      title={title}
      aria-label={label}
    >
      {children}
    </button>
  );
}
export function Details({ label, value }: { label: string; value: unknown }) {
  return (
    <details>
      <summary>{label}</summary>
      <pre>{text(JSON.stringify(value, null, 2))}</pre>
    </details>
  );
}
export function Mark({ attention }: { attention: string }) {
  const t = tier(attention);
  return (
    <span aria-label={t.name} className={`tier tier-${t.cls}`}>
      <span className="tier-glyph">{t.glyph}</span>
    </span>
  );
}
// A lightweight overflow menu. Items close it after activation.
export function Menu({
  label,
  summary = "⋯",
  children,
}: {
  label: string;
  summary?: ReactNode;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDetailsElement>(null);
  useEffect(() => {
    const close = (e: Event) => {
      const el = ref.current;
      if (!el?.open) return;
      if (
        e instanceof KeyboardEvent
          ? e.key === "Escape"
          : !el.contains(e.target as Node)
      )
        el.open = false;
    };
    document.addEventListener("mousedown", close);
    document.addEventListener("keydown", close);
    return () => {
      document.removeEventListener("mousedown", close);
      document.removeEventListener("keydown", close);
    };
  }, []);
  return (
    <details className="overflow-menu" ref={ref}>
      <summary className="btn btn-ghost" aria-label={label} title={label}>
        {summary}
      </summary>
      <div
        className="menu-pop"
        onClick={(e) => {
          if ((e.target as HTMLElement).closest("button"))
            ref.current!.open = false;
        }}
      >
        {children}
      </div>
    </details>
  );
}
export function Received({
  row,
  compact = false,
}: {
  row: Row;
  compact?: boolean;
}) {
  const time = receivedTime(row.received);
  if (!time)
    return <span className="received-time">Received: time unavailable</span>;
  const label = `Received by Telex for ${text(row.key.recipient)}: ${time.exact}`;
  return (
    <time
      className="received-time"
      dateTime={time.iso}
      aria-label={label}
      title={`${label}. This is the recipient delivery time, not when Station opened or read it.`}
    >
      {compact ? time.compact : time.exact}
    </time>
  );
}
export function Avatar({
  w,
  size = "md",
}: {
  w: Who;
  size?: "sm" | "md" | "lg";
}) {
  return (
    <span
      className={`avatar avatar-${size} ${w.initials ? "initials" : ""}`}
      style={w.initials ? { background: w.color } : undefined}
      aria-hidden="true"
    >
      {text(w.icon)}
    </span>
  );
}
const glyph: Record<Status, string> = {
  needs: "●",
  replied: "↩",
  later: "◷",
  done: "✓",
  update: "",
};
export function StatusChip({ st, row }: { st: Status; row: Row }) {
  const hot = st === "needs" && row.attention === "interrupt";
  return (
    <span
      className={`st st-${st} ${hot ? "st-hot" : ""}`}
      title={
        st === "done"
          ? `${doneDetail(row)} (${text(row.disposition)})`
          : undefined
      }
    >
      {glyph[st] && <span aria-hidden="true">{glyph[st]} </span>}
      {st === "done" ? `Done · ${doneDetail(row)}` : statusLabel[st]}
    </span>
  );
}
export function CopyButton({ value, label }: { value: string; label: string }) {
  const [state, setState] = useState("");
  return (
    <>
      <button
        type="button"
        className="copy-btn copy-inline"
        aria-label={label}
        title={label}
        onClick={() =>
          void navigator.clipboard.writeText(value).then(
            () => setState(`Copied ${text(value)}`),
            () => setState(`Could not copy ${text(value)}`),
          )
        }
      >
        ⧉ Copy
      </button>
      <span className="copy-result" role="status">
        {state}
      </span>
    </>
  );
}
