//! Watches view: local Telex Watcher installations (headers) and their watches (left),
//! with the selected installation's runtime or the selected watch's evidence (right).
//! Everything shown comes from the Watcher's safe management projection; detector
//! argument values, environment values and detector state are never exposed by it.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

use crate::app::{AppState, WatchRow};
use crate::ui::addresses::{highlight, title};
use crate::ui::detail::sanitize;
use crate::ui::theme;
use crate::watches::{parse_ts_ms, RuntimeState, WatchInfo, WatcherSnapshot};

/// Lines of a stderr excerpt shown inline.
const STDERR_LINES: usize = 8;

pub fn render(f: &mut Frame, area: Rect, st: &AppState) {
    if st.watch_zoom {
        render_detail(f, area, st);
        return;
    }
    let cols =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).split(area);
    render_list(f, cols[0], st);
    render_detail(f, cols[1], st);
}

fn runtime_badge(snap: &WatcherSnapshot) -> (char, Color, String) {
    match &snap.runtime {
        RuntimeState::Running(info) if info.heartbeat_stale => {
            ('◌', Color::Yellow, "running · heartbeat stale".into())
        }
        RuntimeState::Running(info) => {
            let pid = info.pid.map(|p| format!(" pid {p}")).unwrap_or_default();
            ('●', Color::Green, format!("running{pid}"))
        }
        RuntimeState::NotRunning => ('○', Color::DarkGray, "not running".into()),
        RuntimeState::Unavailable { code, .. } => ('!', Color::Red, code.clone()),
    }
}

fn render_list(f: &mut Frame, area: Rect, st: &AppState) {
    let removed = if st.watch_show_removed {
        " +removed"
    } else {
        ""
    };
    // Ages in the detail pane are relative to this snapshot time, so show it.
    let mut freshness = String::new();
    if st.watches_loaded {
        freshness.push_str(&format!(" · as of {}", theme::hms(st.watches_at_ms)));
    }
    if st.watches_refreshing {
        freshness.push_str(" · refreshing…");
    }
    let block = Block::default().borders(Borders::ALL).title(title(
        &format!(" watcher installations{removed}{freshness} "),
        true,
    ));
    let rows = st.visible_watch_rows();
    if rows.is_empty() {
        let text = if !st.watches_loaded {
            "(looking for local Watcher installations…)"
        } else if st.watches.is_empty() {
            "(no Watcher installations found — see --watcher-record)"
        } else {
            "(no watches match the filter)"
        };
        f.render_widget(
            Paragraph::new(text)
                .style(Style::default().fg(Color::DarkGray))
                .wrap(Wrap { trim: false })
                .block(block),
            area,
        );
        return;
    }
    let items: Vec<ListItem> = rows
        .iter()
        .map(|row| match *row {
            WatchRow::Source(si) => {
                let snap = &st.watches[si];
                let (sym, color, state) = runtime_badge(snap);
                let count = match &snap.runtime {
                    RuntimeState::Running(_) => {
                        let n = snap.watches.iter().filter(|w| !w.is_removed()).count();
                        format!(" · {n} watch{}", if n == 1 { "" } else { "es" })
                    }
                    _ => String::new(),
                };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{sym} "), Style::default().fg(color)),
                    Span::styled(
                        sanitize(&snap.source.label()),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("  {state}{count}"),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]))
            }
            WatchRow::Watch(si, wi) => {
                let w = &st.watches[si].watches[wi];
                let mut spans = vec![
                    Span::raw("  "),
                    Span::styled(
                        theme::watch_symbol(&w.lifecycle, &w.health).to_string(),
                        Style::default().fg(theme::watch_color(&w.lifecycle, &w.health)),
                    ),
                    Span::raw(format!(" {}", sanitize(&w.id))),
                    Span::styled(
                        format!(" → {}", sanitize(w.target.as_deref().unwrap_or("?"))),
                        Style::default().fg(Color::Cyan),
                    ),
                ];
                if w.lifecycle != "active" {
                    spans.push(Span::styled(
                        format!("  {}", w.lifecycle),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                if w.consecutive_failures > 0 {
                    spans.push(Span::styled(
                        format!("  ✖{}", w.consecutive_failures),
                        Style::default().fg(Color::Red),
                    ));
                }
                ListItem::new(Line::from(spans))
            }
        })
        .collect();
    let mut state = ListState::default();
    state.select(Some(st.watch_sel.min(rows.len().saturating_sub(1))));
    f.render_stateful_widget(
        List::new(items)
            .block(block)
            .highlight_style(highlight(true)),
        area,
        &mut state,
    );
}

fn render_detail(f: &mut Frame, area: Rect, st: &AppState) {
    let block = Block::default().borders(Borders::ALL).title(" detail ");
    let lines = match st.selected_watch_row() {
        Some(WatchRow::Source(si)) => source_lines(&st.watches[si], st.watches_at_ms),
        Some(WatchRow::Watch(si, wi)) => {
            watch_lines(st, &st.watches[si], &st.watches[si].watches[wi])
        }
        None => vec![Line::from(Span::styled(
            "(nothing selected)",
            Style::default().fg(Color::DarkGray),
        ))],
    };
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        area,
    );
}

fn kv(key: &str, value: impl Into<String>) -> Line<'static> {
    kv_styled(key, value, Style::default())
}

fn kv_styled(key: &str, value: impl Into<String>, style: Style) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{key:<13}"), Style::default().fg(Color::DarkGray)),
        Span::styled(sanitize(&value.into()), style),
    ])
}

fn heading(text: &str) -> Line<'static> {
    Line::from(Span::styled(
        text.to_string(),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ))
}

/// `HH:MM:SS (3h ago)` for an RFC 3339 timestamp, or the raw text when unparseable.
fn when(text: &str, now_ms: i64) -> String {
    match parse_ts_ms(text) {
        Some(ms) => format!("{} ({})", theme::hms(ms), theme::age(ms, now_ms)),
        None => text.to_string(),
    }
}

fn source_lines(snap: &WatcherSnapshot, now_ms: i64) -> Vec<Line<'static>> {
    let src = &snap.source;
    let mut lines = vec![heading(&src.label()), Line::raw("")];
    if let Some(registry) = &src.registry {
        lines.push(kv(
            "registry",
            display_path(&registry.display().to_string()),
        ));
    }
    for record in &src.records {
        lines.push(kv("record", display_path(&record.display().to_string())));
    }
    if let Some(sender) = &src.sender {
        lines.push(kv("sender", sender.clone()));
    }
    if let Some(profile) = &src.backend_profile {
        lines.push(kv("backend", profile.clone()));
    }
    lines.push(Line::raw(""));
    let (sym, color, state) = runtime_badge(snap);
    lines.push(kv_styled(
        "runtime",
        format!("{sym} {state}"),
        Style::default().fg(color),
    ));
    match &snap.runtime {
        RuntimeState::Running(info) => {
            if let Some(id) = &info.runtime_id {
                lines.push(kv("runtime id", id.clone()));
            }
            if let Some(status) = &info.status {
                lines.push(kv("status", status.clone()));
            }
            if let Some(started) = &info.started_at {
                lines.push(kv("started", when(started, now_ms)));
            }
            if let Some(age) = info.heartbeat_age_ms {
                let stale = if info.heartbeat_stale { " (stale)" } else { "" };
                lines.push(kv(
                    "heartbeat",
                    format!("{}{stale}", theme::duration(age.max(0) as u64)),
                ));
            }
            lines.push(kv(
                "prod ready",
                if info.production_ready { "yes" } else { "no" },
            ));
            if let Some(rev) = info.registry_revision {
                lines.push(kv("registry rev", rev.to_string()));
            }
            for sender in &info.senders {
                let (mark, color) = if sender.ready {
                    ("ready", Color::Green)
                } else {
                    ("not ready", Color::Yellow)
                };
                let error = sender
                    .error
                    .as_deref()
                    .map(|e| format!(" · {e}"))
                    .unwrap_or_default();
                lines.push(kv_styled(
                    "sender",
                    format!(
                        "{} [{}] {mark}{error}",
                        sender.backend_profile,
                        sender.required_senders.join(", ")
                    ),
                    Style::default().fg(color),
                ));
            }
            for diagnostic in &info.diagnostics {
                lines.push(kv_styled(
                    "diagnostic",
                    diagnostic.clone(),
                    Style::default().fg(Color::Yellow),
                ));
            }
            let total = snap.watches.len();
            let removed = snap.watches.iter().filter(|w| w.is_removed()).count();
            lines.push(kv(
                "watches",
                format!("{} ({removed} removed)", total - removed),
            ));
            if let Some(error) = &snap.list_error {
                lines.push(kv_styled(
                    "list error",
                    error.clone(),
                    Style::default().fg(Color::Red),
                ));
            }
        }
        RuntimeState::NotRunning => {
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "No owning runtime answered on this registry's local management endpoint, so its watches cannot be listed. The console never opens the registry database itself.",
                Style::default().fg(Color::DarkGray),
            )));
        }
        RuntimeState::Unavailable { message, .. } => {
            lines.push(kv_styled(
                "error",
                message.clone(),
                Style::default().fg(Color::Red),
            ));
        }
    }
    lines
}

fn watch_lines(st: &AppState, snap: &WatcherSnapshot, w: &WatchInfo) -> Vec<Line<'static>> {
    let now = st.watches_at_ms;
    let mut lines = vec![
        heading(&w.id),
        kv("installation", snap.source.label()),
        Line::raw(""),
    ];
    let state_style = Style::default().fg(theme::watch_color(&w.lifecycle, &w.health));
    let mut state = format!("{} · health {}", w.lifecycle, w.health);
    if let Some(eligibility) = &w.eligibility {
        state.push_str(&format!(" · eligibility {eligibility}"));
    }
    lines.push(kv_styled("state", state, state_style));
    if let Some(reason) = &w.blocked_reason {
        lines.push(kv_styled(
            "blocked",
            reason.clone(),
            Style::default().fg(Color::Red),
        ));
    }
    if let Some(category) = &w.diagnostic_category {
        lines.push(kv_styled(
            "diagnostic",
            category.clone(),
            Style::default().fg(Color::Yellow),
        ));
    }
    if w.consecutive_failures > 0 {
        lines.push(kv_styled(
            "failures",
            format!("{} consecutive", w.consecutive_failures),
            Style::default().fg(Color::Red),
        ));
    }
    if w.restore_review_required {
        lines.push(kv_styled(
            "restore",
            "review required",
            Style::default().fg(Color::Red),
        ));
    }
    if let Some(op) = &w.pending_operation_id {
        lines.push(kv_styled(
            "pending op",
            op.clone(),
            Style::default().fg(Color::Yellow),
        ));
    }

    lines.push(Line::raw(""));
    match &w.target {
        Some(target) => {
            let mut notify = target.clone();
            if let Some(attention) = &w.attention {
                notify.push_str(&format!("  ({attention}"));
                if w.requires_disposition == Some(true) {
                    notify.push_str(", requires disposition");
                }
                notify.push(')');
            }
            lines.push(kv_styled(
                "notifies",
                notify,
                Style::default().fg(Color::Cyan),
            ));
        }
        None => lines.push(kv_styled(
            "notifies",
            "(registration not readable by this Watcher version)",
            Style::default().fg(Color::DarkGray),
        )),
    }
    if let Some(sender) = &w.sender {
        let profile = w
            .backend_profile
            .as_deref()
            .map(|p| format!(" @ {p}"))
            .unwrap_or_default();
        lines.push(kv("from", format!("{sender}{profile}")));
    }
    if let Some(exe) = &w.executable {
        let args = w
            .argv_length
            .map(|n| format!("  (+{n} args, values hidden)"))
            .unwrap_or_default();
        lines.push(kv("runs", format!("{}{args}", display_path(exe))));
    }
    if let Some(dir) = &w.working_directory {
        lines.push(kv("in", display_path(dir)));
    }
    if let Some(interval) = w.interval_seconds {
        let timeout = w
            .timeout_seconds
            .map(|t| format!(", timeout {t}s"))
            .unwrap_or_default();
        lines.push(kv("every", format!("{interval}s{timeout}")));
    }

    lines.push(Line::raw(""));
    if let Some(at) = &w.activated_at {
        lines.push(kv("activated", when(at, now)));
    }
    lines.push(kv(
        "last success",
        w.last_success_at
            .as_deref()
            .map(|t| when(t, now))
            .unwrap_or_else(|| "never".into()),
    ));
    if let Some(at) = &w.last_event_at {
        let seq = w
            .last_committed_event_sequence
            .map(|s| format!("  (seq {s})"))
            .unwrap_or_default();
        lines.push(kv("last event", format!("{}{seq}", when(at, now))));
    }
    if let Some(id) = &w.last_attempt_id {
        let took = w
            .latest_attempt_duration_ms
            .map(|ms| format!("  ({})", theme::duration(ms)))
            .unwrap_or_default();
        lines.push(kv("last attempt", format!("{id}{took}")));
    }
    if let Some(id) = &w.running_attempt_id {
        lines.push(kv_styled(
            "running",
            id.clone(),
            Style::default().fg(Color::Green),
        ));
    }
    if let Some(due) = w.next_due_ms {
        if w.lifecycle == "active" {
            lines.push(kv("next due", theme::age(due, now)));
        }
    }

    if let Some(failure) = &w.latest_failure {
        lines.push(Line::raw(""));
        lines.push(kv_styled(
            "last failure",
            format!(
                "{}  ({})",
                failure.diagnostic_category.as_deref().unwrap_or("?"),
                failure.attempt_id.as_deref().unwrap_or("?")
            ),
            Style::default().fg(Color::Red),
        ));
        push_excerpt(&mut lines, failure.stderr_excerpt.as_deref(), st.watch_zoom);
    }

    lines.push(Line::raw(""));
    lines.push(heading("recent attempts"));
    match (&snap.runtime, &st.watch_attempts) {
        (RuntimeState::Running(_), Some((key, result)))
            if key.id == w.id && snap.source.registry.as_ref() == Some(&key.registry) =>
        {
            match result {
                Ok(attempts) if attempts.is_empty() => lines.push(dim("(none recorded)")),
                Ok(attempts) => {
                    for a in attempts {
                        let at = a
                            .started_at_ms
                            .map(theme::hms)
                            .unwrap_or_else(|| "--:--:--".into());
                        let took = match (a.started_at_ms, a.finished_at_ms) {
                            (Some(s), Some(e)) if e >= s => theme::duration((e - s) as u64),
                            _ => "…".into(),
                        };
                        let outcome = sanitize(a.outcome.as_deref().unwrap_or("?"));
                        let color = match outcome.as_str() {
                            "failed" | "interrupted" => Color::Red,
                            "accepted" | "idle" => Color::Green,
                            "running" | "pending" => Color::Yellow,
                            _ => Color::Gray,
                        };
                        let category = a
                            .diagnostic_category
                            .as_deref()
                            .map(|c| format!("  {}", sanitize(c)))
                            .unwrap_or_default();
                        lines.push(Line::from(vec![
                            Span::styled(format!("{at} "), Style::default().fg(Color::DarkGray)),
                            Span::styled(format!("{outcome:<11}"), Style::default().fg(color)),
                            Span::raw(format!(" {took:>7}")),
                            Span::styled(category, Style::default().fg(Color::Yellow)),
                        ]));
                    }
                }
                Err(error) => lines.push(Line::from(Span::styled(
                    sanitize(error),
                    Style::default().fg(Color::Red),
                ))),
            }
        }
        (RuntimeState::Running(_), _) => lines.push(dim("(loading…)")),
        _ => lines.push(dim("(runtime not running)")),
    }
    lines
}

/// Paths without the Windows verbatim (`\\?\`) prefix, which only adds noise here.
fn display_path(path: &str) -> String {
    path.strip_prefix(r"\\?\").unwrap_or(path).to_string()
}

fn dim(text: &str) -> Line<'static> {
    Line::from(Span::styled(
        text.to_string(),
        Style::default().fg(Color::DarkGray),
    ))
}

/// The Watcher keeps the *tail* of stderr (where the real error usually is), so show the
/// last lines; zoom shows the whole (already size-capped) excerpt.
fn push_excerpt(lines: &mut Vec<Line<'static>>, excerpt: Option<&str>, full: bool) {
    let Some(text) = excerpt.filter(|t| !t.trim().is_empty()) else {
        return;
    };
    let all: Vec<&str> = text.lines().collect();
    let skip = if full {
        0
    } else {
        all.len().saturating_sub(STDERR_LINES)
    };
    if skip > 0 {
        lines.push(dim(&format!(
            "  │ … {skip} earlier line{} (Enter to zoom)",
            if skip == 1 { "" } else { "s" }
        )));
    }
    for line in &all[skip..] {
        lines.push(Line::from(Span::styled(
            format!("  │ {}", sanitize(line)),
            Style::default().fg(Color::Gray),
        )));
    }
}
