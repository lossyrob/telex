//! Application state, input handling, and the async run loop.
//!
//! Navigation (`on_key`) is pure and UI-free so it can be unit-tested; anything that
//! touches the backend is an async `Cmd` executed by the run loop. Rendering reads state
//! read-only (see [`crate::ui`]).

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind};

use crate::data::{AddressEntry, Store};
use crate::watches::{AttemptInfo, Discovery, RuntimeState, WatchInfo, WatcherSnapshot};
use crate::{filter, terminal, ui, watches};
use telex::model::{DeliveryRow, DispositionRow, InboxItem, MessageRow};

/// Maximum messages retained in the in-memory feed ring.
const FEED_CAP: usize = 2000;
/// How often the address directory / occupancy is refreshed (slower than the feed).
const DIRECTORY_TICK_SECS: u64 = 4;
/// How often local Watcher runtimes are re-discovered and re-queried while the Watches
/// view is open.
const WATCHES_TICK_SECS: u64 = 5;

/// Which top-level view is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Feed,
    Addresses,
    /// Local Telex Watcher installations and their watches.
    Watches,
    Thread,
    /// Full-screen, scrollable reader for a single message.
    Reader,
}

/// One row of the flattened Watches list: an installation header or one of its watches,
/// as indices into [`AppState::watches`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchRow {
    Source(usize),
    Watch(usize, usize),
}

/// Stable identity of a Watches row, so selection survives refreshes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchRowKey {
    pub source: String,
    pub watch: Option<String>,
}

/// Which recent attempts to load: keyed by the watch's latest attempt so a new attempt
/// triggers a reload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptsKey {
    pub registry: PathBuf,
    pub id: String,
    pub last_attempt: Option<String>,
}

/// Within the Addresses view, which column has focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddrFocus {
    List,
    Messages,
}

/// Input mode: normal navigation, or editing the address filter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Filter(String),
}

/// Startup feed backfill policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backfill {
    TailOnly,
    Recent(i64),
    All,
}

impl Backfill {
    pub fn parse(s: &str) -> Result<Self> {
        let t = s.trim();
        if t.eq_ignore_ascii_case("all") {
            return Ok(Backfill::All);
        }
        let n: i64 = t
            .parse()
            .map_err(|_| anyhow::anyhow!("--backfill must be a number, 0, or 'all' (got '{s}')"))?;
        Ok(if n <= 0 {
            Backfill::TailOnly
        } else {
            Backfill::Recent(n)
        })
    }

    /// Initial feed cursor given the current global max id.
    fn initial_cursor(self, max_id: i64) -> i64 {
        match self {
            Backfill::All => 0,
            Backfill::TailOnly => max_id,
            Backfill::Recent(n) => (max_id - n).max(0),
        }
    }
}

/// Async work requested by `on_key` and run by the loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    LoadThread(i64),
    LoadAddressMessages(String),
    /// Re-discover Watcher installations and query their runtimes (spawned, never inline).
    RefreshWatches,
}

/// All application state.
pub struct AppState {
    pub backend_name: String,
    pub backend_kind: String,
    pub backfill: Backfill,

    pub view: View,
    pub prev_view: View,
    pub should_quit: bool,
    pub tailing: bool,
    pub mode: Mode,
    pub status: Option<String>,

    // Feed
    pub feed: Vec<MessageRow>,
    pub feed_cursor: i64,
    pub feed_sel: usize,
    /// True once the backfill cursor has been seeded from the global max id. Until then
    /// we must not poll, to avoid an unbounded `export` from cursor 0 on a transient error.
    pub feed_seeded: bool,

    // Addresses
    pub addresses: Vec<AddressEntry>,
    pub addr_sel: usize,
    pub addr_focus: AddrFocus,
    pub addr_msgs: Vec<InboxItem>,
    pub addr_msg_sel: usize,
    /// The address `addr_msgs` was loaded for, so we can detect staleness.
    pub addr_msgs_for: Option<String>,

    // Thread
    pub thread: Vec<MessageRow>,
    pub thread_sel: usize,
    pub thread_root: Option<i64>,
    /// Dispositions per message in the open thread (loaded when the thread is opened).
    pub thread_disp: HashMap<i64, Vec<DispositionRow>>,

    // Detail (dispositions for the currently selected message, loaded lazily)
    pub detail_disp: Option<(i64, Vec<DispositionRow>)>,
    /// Delivery records for the currently selected message, loaded lazily.
    pub detail_deliv: Option<(i64, Vec<DeliveryRow>)>,

    // Reader (full-screen single-message view)
    /// The message currently open in the reader (snapshot taken when opened).
    pub reader_msg: Option<MessageRow>,
    /// The view to return to when the reader is closed.
    pub reader_from: View,
    /// Reader vertical scroll offset, in rendered rows.
    pub reader_scroll: u16,
    /// Maximum scroll offset, computed during render and read back when scrolling.
    pub reader_max_scroll: Cell<u16>,
    /// Reader viewport height (page size), computed during render.
    pub reader_page: Cell<u16>,

    // Watches (local Watcher runtimes, read through their management transport)
    pub watches: Vec<WatcherSnapshot>,
    /// False until the first Watcher refresh completes.
    pub watches_loaded: bool,
    /// Wall-clock time (epoch ms) of the latest Watcher refresh; ages are relative to it.
    pub watches_at_ms: i64,
    /// A Watcher refresh is in flight (the shown snapshot may be about to change).
    pub watches_refreshing: bool,
    pub watch_sel: usize,
    pub watch_sel_key: Option<WatchRowKey>,
    /// Show removed watches (unresolved tombstones are always shown).
    pub watch_show_removed: bool,
    /// Detail pane takes the whole body.
    pub watch_zoom: bool,
    /// Recent attempts for the selected watch.
    pub watch_attempts: Option<(AttemptsKey, Result<Vec<AttemptInfo>, String>)>,

    pub filter: Option<String>,
}

impl AppState {
    pub fn new(
        backend_name: String,
        backend_kind: String,
        focus_address: Option<String>,
        backfill: Backfill,
    ) -> Self {
        let mut s = Self {
            backend_name,
            backend_kind,
            backfill,
            view: View::Feed,
            prev_view: View::Feed,
            should_quit: false,
            tailing: true,
            mode: Mode::Normal,
            status: None,
            feed: Vec::new(),
            feed_cursor: 0,
            feed_sel: 0,
            feed_seeded: false,
            addresses: Vec::new(),
            addr_sel: 0,
            addr_focus: AddrFocus::List,
            addr_msgs: Vec::new(),
            addr_msg_sel: 0,
            addr_msgs_for: None,
            thread: Vec::new(),
            thread_sel: 0,
            thread_root: None,
            thread_disp: HashMap::new(),
            detail_disp: None,
            detail_deliv: None,
            reader_msg: None,
            reader_from: View::Feed,
            reader_scroll: 0,
            reader_max_scroll: Cell::new(0),
            reader_page: Cell::new(0),
            watches: Vec::new(),
            watches_loaded: false,
            watches_at_ms: 0,
            watches_refreshing: false,
            watch_sel: 0,
            watch_sel_key: None,
            watch_show_removed: false,
            watch_zoom: false,
            watch_attempts: None,
            filter: None,
        };
        if let Some(a) = focus_address {
            if !a.trim().is_empty() {
                s.filter = Some(a);
            }
        }
        s
    }

    // ---- derived views ----

    /// Feed rows passing the active filter, oldest first.
    pub fn visible_feed(&self) -> Vec<&MessageRow> {
        match &self.filter {
            Some(f) => self
                .feed
                .iter()
                .filter(|m| filter::message_matches(f, m))
                .collect(),
            None => self.feed.iter().collect(),
        }
    }

    /// Address entries passing the active filter.
    pub fn visible_addresses(&self) -> Vec<&AddressEntry> {
        match &self.filter {
            Some(f) => self
                .addresses
                .iter()
                .filter(|a| filter::address_matches(f, &a.address.address))
                .collect(),
            None => self.addresses.iter().collect(),
        }
    }

    /// The message id currently selected (depends on view/focus), if any.
    pub fn selected_message_id(&self) -> Option<i64> {
        match self.view {
            View::Feed => self.visible_feed().get(self.feed_sel).map(|m| m.id),
            View::Addresses => self.addr_msgs.get(self.addr_msg_sel).map(|i| i.message.id),
            View::Watches => None,
            View::Thread => self.thread.get(self.thread_sel).map(|m| m.id),
            View::Reader => self.reader_msg.as_ref().map(|m| m.id),
        }
    }

    /// Whether a watch is listed under the removed-watch toggle and active filter.
    fn watch_visible(&self, source_matches: bool, watch: &WatchInfo) -> bool {
        if !self.watch_show_removed && watch.hidden_when_removed_filtered() {
            return false;
        }
        match &self.filter {
            Some(f) => source_matches || filter::watch_matches(f, watch),
            None => true,
        }
    }

    /// The flattened Watches list: each installation header followed by its visible
    /// watches. With a filter, an installation is listed when its label/sender matches
    /// (all its watches) or when any of its watches match (only those).
    pub fn visible_watch_rows(&self) -> Vec<WatchRow> {
        let mut rows = Vec::new();
        for (si, snap) in self.watches.iter().enumerate() {
            let source_matches = match &self.filter {
                Some(f) => {
                    filter::address_matches(f, &snap.source.label())
                        || snap
                            .source
                            .sender
                            .as_deref()
                            .is_some_and(|s| filter::address_matches(f, s))
                }
                None => true,
            };
            let watches: Vec<usize> = snap
                .watches
                .iter()
                .enumerate()
                .filter(|(_, w)| self.watch_visible(source_matches, w))
                .map(|(wi, _)| wi)
                .collect();
            if source_matches || !watches.is_empty() {
                rows.push(WatchRow::Source(si));
                rows.extend(watches.into_iter().map(|wi| WatchRow::Watch(si, wi)));
            }
        }
        rows
    }

    pub fn selected_watch_row(&self) -> Option<WatchRow> {
        self.visible_watch_rows().get(self.watch_sel).copied()
    }

    /// The selected watch and its source snapshot, when a watch row is selected.
    pub fn selected_watch(&self) -> Option<(&WatcherSnapshot, &WatchInfo)> {
        match self.selected_watch_row()? {
            WatchRow::Watch(si, wi) => {
                let snap = self.watches.get(si)?;
                Some((snap, snap.watches.get(wi)?))
            }
            WatchRow::Source(_) => None,
        }
    }

    fn row_key(&self, row: WatchRow) -> Option<WatchRowKey> {
        match row {
            WatchRow::Source(si) => Some(WatchRowKey {
                source: self.watches.get(si)?.source.key(),
                watch: None,
            }),
            WatchRow::Watch(si, wi) => {
                let snap = self.watches.get(si)?;
                Some(WatchRowKey {
                    source: snap.source.key(),
                    watch: Some(snap.watches.get(wi)?.id.clone()),
                })
            }
        }
    }

    fn remember_watch_sel(&mut self) {
        self.watch_sel_key = self.selected_watch_row().and_then(|r| self.row_key(r));
    }

    /// Recent attempts the detail pane wants for the selected watch, when they are not
    /// already loaded. Only a running owner can answer.
    pub fn wanted_attempts(&self) -> Option<AttemptsKey> {
        if self.view != View::Watches {
            return None;
        }
        let (snap, watch) = self.selected_watch()?;
        if !matches!(snap.runtime, RuntimeState::Running(_)) {
            return None;
        }
        let key = AttemptsKey {
            registry: snap.source.registry.clone()?,
            id: watch.id.clone(),
            last_attempt: watch.last_attempt_id.clone(),
        };
        match &self.watch_attempts {
            Some((loaded, _)) if *loaded == key => None,
            _ => Some(key),
        }
    }

    /// Total watches listed under the removed-watch toggle (for the header).
    pub fn watch_count(&self) -> usize {
        self.watches
            .iter()
            .flat_map(|s| s.watches.iter())
            .filter(|w| self.watch_show_removed || !w.hidden_when_removed_filtered())
            .count()
    }

    fn selected_feed_thread(&self) -> Option<i64> {
        self.visible_feed().get(self.feed_sel).map(|m| m.thread_id)
    }

    fn selected_addr_thread(&self) -> Option<i64> {
        self.addr_msgs
            .get(self.addr_msg_sel)
            .map(|i| i.message.thread_id)
    }

    fn selected_address(&self) -> Option<String> {
        self.visible_addresses()
            .get(self.addr_sel)
            .map(|a| a.address.address.clone())
    }

    // ---- key handling (pure) ----

    /// Handle a key press. Mutates navigation state and returns async commands to run.
    pub fn on_key(&mut self, key: KeyEvent) -> Vec<Cmd> {
        self.status = None;
        if let Mode::Filter(_) = self.mode {
            return self.on_key_filter(key);
        }
        if self.view == View::Reader {
            return self.on_key_reader(key);
        }
        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Tab => return self.cycle_view(),
            KeyCode::Char('t') => {
                self.tailing = !self.tailing;
                if self.tailing {
                    self.feed_sel = self.visible_feed().len().saturating_sub(1);
                }
            }
            KeyCode::Char('f') => self.mode = Mode::Filter(self.filter.clone().unwrap_or_default()),
            KeyCode::Char('o') => self.open_reader(),
            KeyCode::Char('j') | KeyCode::Down => return self.move_down(),
            KeyCode::Char('k') | KeyCode::Up => return self.move_up(),
            KeyCode::Char('g') | KeyCode::Home => self.go_top(),
            KeyCode::Char('G') | KeyCode::End => self.go_bottom(),
            KeyCode::Right | KeyCode::Char('l') => {
                if self.view == View::Addresses {
                    self.addr_focus = AddrFocus::Messages;
                    self.addr_msg_sel = 0;
                }
            }
            KeyCode::Left | KeyCode::Char('h') => {
                if self.view == View::Addresses {
                    self.addr_focus = AddrFocus::List;
                }
            }
            KeyCode::Enter => return self.on_enter(),
            KeyCode::Char('r') if self.view == View::Watches => {
                self.watch_attempts = None;
                return vec![Cmd::RefreshWatches];
            }
            KeyCode::Char('a') if self.view == View::Watches => {
                self.watch_show_removed = !self.watch_show_removed;
                self.relocate_watch_sel();
            }
            KeyCode::Esc if self.view == View::Watches && self.watch_zoom => {
                self.watch_zoom = false;
            }
            KeyCode::Esc => {
                if self.view == View::Thread {
                    self.view = self.prev_view;
                } else if self.filter.is_some() {
                    self.filter = None;
                    self.clamp_selection();
                    // The selected address may have changed; reconcile its message pane.
                    if self.view == View::Addresses {
                        match self.selected_address() {
                            Some(addr) => return vec![Cmd::LoadAddressMessages(addr)],
                            None => self.clear_addr_pane(),
                        }
                    }
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn on_key_filter(&mut self, key: KeyEvent) -> Vec<Cmd> {
        let Mode::Filter(buf) = &mut self.mode else {
            return Vec::new();
        };
        match key.code {
            KeyCode::Enter => {
                let f = buf.trim().to_string();
                self.filter = if f.is_empty() { None } else { Some(f) };
                self.mode = Mode::Normal;
                self.clamp_selection();
                if self.view == View::Addresses {
                    match self.selected_address() {
                        Some(addr) => return vec![Cmd::LoadAddressMessages(addr)],
                        None => self.clear_addr_pane(),
                    }
                }
            }
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char(c) => buf.push(c),
            _ => {}
        }
        Vec::new()
    }

    fn cycle_view(&mut self) -> Vec<Cmd> {
        self.view = match self.view {
            View::Feed => View::Addresses,
            View::Addresses => View::Watches,
            View::Watches => View::Feed,
            // From Thread, Tab returns to where you came from.
            View::Thread => self.prev_view,
            View::Reader => self.reader_from,
        };
        if self.view == View::Watches {
            // Entering the view asks for a fresh look rather than waiting a tick.
            return vec![Cmd::RefreshWatches];
        }
        self.enter_addresses_reload()
    }

    /// When the Addresses view becomes active, load messages for the selected address if
    /// the message pane is stale (or unloaded).
    fn enter_addresses_reload(&mut self) -> Vec<Cmd> {
        if self.view == View::Addresses {
            if let Some(addr) = self.selected_address() {
                if self.addr_msgs_for.as_deref() != Some(addr.as_str()) {
                    return vec![Cmd::LoadAddressMessages(addr)];
                }
            }
        }
        Vec::new()
    }

    fn move_down(&mut self) -> Vec<Cmd> {
        match self.view {
            View::Feed => {
                let len = self.visible_feed().len();
                if len > 0 && self.feed_sel + 1 < len {
                    self.feed_sel += 1;
                }
                if self.feed_sel + 1 < len {
                    // moved off the bottom: stop auto-following
                    self.tailing = false;
                }
            }
            View::Addresses => match self.addr_focus {
                AddrFocus::List => {
                    let len = self.visible_addresses().len();
                    if len > 0 && self.addr_sel + 1 < len {
                        self.addr_sel += 1;
                        if let Some(addr) = self.selected_address() {
                            return vec![Cmd::LoadAddressMessages(addr)];
                        }
                    }
                }
                AddrFocus::Messages => {
                    if self.addr_msg_sel + 1 < self.addr_msgs.len() {
                        self.addr_msg_sel += 1;
                    }
                }
            },
            View::Thread => {
                if self.thread_sel + 1 < self.thread.len() {
                    self.thread_sel += 1;
                }
            }
            View::Watches => {
                if self.watch_sel + 1 < self.visible_watch_rows().len() {
                    self.watch_sel += 1;
                    self.remember_watch_sel();
                }
            }
            View::Reader => {}
        }
        Vec::new()
    }

    fn move_up(&mut self) -> Vec<Cmd> {
        match self.view {
            View::Feed => {
                if self.feed_sel > 0 {
                    self.feed_sel -= 1;
                    self.tailing = false;
                }
            }
            View::Addresses => match self.addr_focus {
                AddrFocus::List => {
                    if self.addr_sel > 0 {
                        self.addr_sel -= 1;
                        if let Some(addr) = self.selected_address() {
                            return vec![Cmd::LoadAddressMessages(addr)];
                        }
                    }
                }
                AddrFocus::Messages => {
                    self.addr_msg_sel = self.addr_msg_sel.saturating_sub(1);
                }
            },
            View::Thread => {
                self.thread_sel = self.thread_sel.saturating_sub(1);
            }
            View::Watches => {
                self.watch_sel = self.watch_sel.saturating_sub(1);
                self.remember_watch_sel();
            }
            View::Reader => {}
        }
        Vec::new()
    }

    fn go_top(&mut self) {
        match self.view {
            View::Feed => {
                self.feed_sel = 0;
                self.tailing = false;
            }
            View::Addresses => match self.addr_focus {
                AddrFocus::List => self.addr_sel = 0,
                AddrFocus::Messages => self.addr_msg_sel = 0,
            },
            View::Thread => self.thread_sel = 0,
            View::Watches => {
                self.watch_sel = 0;
                self.remember_watch_sel();
            }
            View::Reader => {}
        }
    }

    fn go_bottom(&mut self) {
        match self.view {
            View::Feed => {
                self.feed_sel = self.visible_feed().len().saturating_sub(1);
                self.tailing = true;
            }
            View::Addresses => match self.addr_focus {
                AddrFocus::List => self.addr_sel = self.visible_addresses().len().saturating_sub(1),
                AddrFocus::Messages => self.addr_msg_sel = self.addr_msgs.len().saturating_sub(1),
            },
            View::Thread => self.thread_sel = self.thread.len().saturating_sub(1),
            View::Watches => {
                self.watch_sel = self.visible_watch_rows().len().saturating_sub(1);
                self.remember_watch_sel();
            }
            View::Reader => {}
        }
    }

    fn on_enter(&mut self) -> Vec<Cmd> {
        match self.view {
            View::Feed => {
                if let Some(tid) = self.selected_feed_thread() {
                    self.prev_view = View::Feed;
                    return vec![Cmd::LoadThread(tid)];
                }
            }
            View::Addresses => {
                if self.addr_focus == AddrFocus::List {
                    self.addr_focus = AddrFocus::Messages;
                    self.addr_msg_sel = 0;
                } else if let Some(tid) = self.selected_addr_thread() {
                    self.prev_view = View::Addresses;
                    return vec![Cmd::LoadThread(tid)];
                }
            }
            // In a thread, Enter opens the selected message in the full-screen reader.
            View::Thread => self.open_reader(),
            // In Watches, Enter toggles a full-width detail pane.
            View::Watches => self.watch_zoom = !self.watch_zoom,
            View::Reader => {}
        }
        Vec::new()
    }

    /// Open the full-screen reader on the message selected in the current view.
    fn open_reader(&mut self) {
        let msg = match self.view {
            View::Feed => self.visible_feed().get(self.feed_sel).map(|m| (*m).clone()),
            View::Addresses => self
                .addr_msgs
                .get(self.addr_msg_sel)
                .map(|i| i.message.clone()),
            View::Thread => self.thread.get(self.thread_sel).cloned(),
            View::Watches => None,
            View::Reader => self.reader_msg.clone(),
        };
        if let Some(m) = msg {
            self.reader_from = self.view;
            self.reader_msg = Some(m);
            self.reader_scroll = 0;
            self.view = View::Reader;
        }
    }

    /// Key handling while the full-screen reader is open: scroll and close.
    fn on_key_reader(&mut self, key: KeyEvent) -> Vec<Cmd> {
        let max = self.reader_max_scroll.get();
        let page = self.reader_page.get().max(1);
        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => self.view = self.reader_from,
            KeyCode::Char('j') | KeyCode::Down => {
                self.reader_scroll = (self.reader_scroll + 1).min(max);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.reader_scroll = self.reader_scroll.saturating_sub(1);
            }
            KeyCode::Char(' ') | KeyCode::PageDown => {
                self.reader_scroll = (self.reader_scroll + page).min(max);
            }
            KeyCode::Char('b') | KeyCode::PageUp => {
                self.reader_scroll = self.reader_scroll.saturating_sub(page);
            }
            KeyCode::Char('g') | KeyCode::Home => self.reader_scroll = 0,
            KeyCode::Char('G') | KeyCode::End => self.reader_scroll = max,
            _ => {}
        }
        Vec::new()
    }

    /// Keep selection indices within bounds after data/filter changes.
    fn clamp_selection(&mut self) {
        let fl = self.visible_feed().len();
        if self.feed_sel >= fl {
            self.feed_sel = fl.saturating_sub(1);
        }
        let al = self.visible_addresses().len();
        if self.addr_sel >= al {
            self.addr_sel = al.saturating_sub(1);
        }
        if self.addr_msg_sel >= self.addr_msgs.len() {
            self.addr_msg_sel = self.addr_msgs.len().saturating_sub(1);
        }
        self.relocate_watch_sel();
    }

    /// Re-find the remembered Watches row after data, filter or toggle changes; fall back
    /// to clamping the index when it is gone.
    fn relocate_watch_sel(&mut self) {
        let rows = self.visible_watch_rows();
        if let Some(key) = self.watch_sel_key.clone() {
            if let Some(pos) = rows
                .iter()
                .position(|r| self.row_key(*r).as_ref() == Some(&key))
            {
                self.watch_sel = pos;
                return;
            }
        }
        if self.watch_sel >= rows.len() {
            self.watch_sel = rows.len().saturating_sub(1);
        }
        self.remember_watch_sel();
    }

    /// Apply a fresh Watcher snapshot (computed off the main loop).
    pub fn apply_watches(&mut self, snapshots: Vec<WatcherSnapshot>, at_ms: i64) {
        self.watches = snapshots;
        self.watches_loaded = true;
        self.watches_at_ms = at_ms;
        self.relocate_watch_sel();
    }

    /// Store recent attempts for a watch (the detail pane shows them only while the key
    /// still matches the selected watch).
    pub fn apply_attempts(&mut self, key: AttemptsKey, result: Result<Vec<AttemptInfo>, String>) {
        self.watch_attempts = Some((key, result));
    }

    // ---- data application (pure given inputs) ----

    /// Merge newly fetched feed rows (id-ordered) and advance the cursor. Auto-scrolls
    /// to the newest row while tailing.
    pub fn apply_feed(&mut self, rows: Vec<MessageRow>) {
        if rows.is_empty() {
            return;
        }
        if let Some(last) = rows.last() {
            self.feed_cursor = self.feed_cursor.max(last.id);
        }
        self.feed.extend(rows);
        if self.feed.len() > FEED_CAP {
            let drop = self.feed.len() - FEED_CAP;
            self.feed.drain(0..drop);
        }
        if self.tailing {
            self.feed_sel = self.visible_feed().len().saturating_sub(1);
        } else {
            self.clamp_selection();
        }
    }

    // ---- async execution ----

    async fn exec(&mut self, cmd: Cmd, store: &Store) {
        match cmd {
            Cmd::LoadThread(tid) => match store.thread(tid).await {
                Ok(msgs) => {
                    let mut disp = HashMap::new();
                    for m in &msgs {
                        if let Ok(d) = store.dispositions(m.id).await {
                            if !d.is_empty() {
                                disp.insert(m.id, d);
                            }
                        }
                    }
                    self.thread = msgs;
                    self.thread_disp = disp;
                    self.thread_sel = self.thread.len().saturating_sub(1);
                    self.thread_root = Some(tid);
                    self.view = View::Thread;
                }
                Err(e) => self.status = Some(format!("thread load failed: {e}")),
            },
            Cmd::LoadAddressMessages(addr) => match store.address_inbox(&addr, 200).await {
                Ok(items) => {
                    self.addr_msgs = items;
                    self.addr_msg_sel = 0;
                    self.addr_msgs_for = Some(addr);
                }
                Err(e) => self.status = Some(format!("inbox load failed: {e}")),
            },
            // Spawned by the run loop (see `WatchTasks`); never awaited inline.
            Cmd::RefreshWatches => {}
        }
    }

    /// Seed the feed cursor from the global max id (bounded backfill) and do the first poll.
    async fn init_feed(&mut self, store: &Store) {
        self.seed_cursor(store).await;
        self.poll_feed(store).await;
    }

    async fn seed_cursor(&mut self, store: &Store) {
        match store.max_message_id().await {
            Ok(max) => {
                self.feed_cursor = self.backfill.initial_cursor(max);
                self.feed_seeded = true;
            }
            Err(e) => self.status = Some(format!("backend error: {e}")),
        }
    }

    async fn poll_feed(&mut self, store: &Store) {
        if !self.feed_seeded {
            // Never export from the default cursor 0 (an unbounded full-table load): retry
            // seeding first and skip this tick if the max id still can't be read.
            self.seed_cursor(store).await;
            if !self.feed_seeded {
                return;
            }
        }
        // Drain new messages in bounded pages so a large backlog (e.g. `--backfill all`) is never
        // materialized as one unbounded result. Each `apply_feed` advances the cursor; cap total
        // ingest per tick (the ring trims to FEED_CAP anyway) — the rest arrives next tick.
        const PAGE: i64 = 1000;
        const MAX_PER_TICK: usize = 5000;
        let mut ingested = 0usize;
        loop {
            match store.feed_page(self.feed_cursor, PAGE).await {
                Ok(rows) => {
                    let n = rows.len();
                    if n == 0 {
                        break;
                    }
                    self.apply_feed(rows);
                    ingested += n;
                    if (n as i64) < PAGE || ingested >= MAX_PER_TICK {
                        break;
                    }
                }
                Err(e) => {
                    self.status = Some(format!("feed poll failed: {e}"));
                    break;
                }
            }
        }
    }

    /// Apply a fresh address-directory snapshot (computed off the main loop). Returns a
    /// reload command when the message pane is stale relative to the selected address.
    pub fn apply_addresses(&mut self, addrs: Vec<AddressEntry>) -> Option<Cmd> {
        self.addresses = addrs;
        self.clamp_selection();
        if let Some(addr) = self.selected_address() {
            if self.view == View::Addresses && self.addr_msgs_for.as_deref() != Some(addr.as_str())
            {
                return Some(Cmd::LoadAddressMessages(addr));
            }
        } else {
            // No address is currently selectable (empty directory or zero-match filter): drop the
            // stale inbox so old messages don't stay selectable while the address pane shows none.
            self.clear_addr_pane();
        }
        None
    }

    /// Drop the address message pane (used when no address is selectable).
    fn clear_addr_pane(&mut self) {
        self.addr_msgs.clear();
        self.addr_msgs_for = None;
        self.addr_msg_sel = 0;
    }

    /// Lazily load dispositions for the currently selected message (only when changed).
    async fn ensure_detail(&mut self, store: &Store) {
        let Some(id) = self.selected_message_id() else {
            return;
        };
        if self.detail_disp.as_ref().map(|(i, _)| *i) == Some(id) {
            return;
        }
        let disps = store.dispositions(id).await.unwrap_or_default();
        self.detail_disp = Some((id, disps));
        let dels = store.deliveries(id).await.unwrap_or_default();
        self.detail_deliv = Some((id, dels));
    }
}

type DirResult = Result<Vec<AddressEntry>, String>;
type AttemptsResult = (AttemptsKey, Result<Vec<AttemptInfo>, String>);

/// Background Watcher queries. Each local management round-trip can take up to the
/// transport's response timeout, so they run in spawned tasks and report over channels;
/// `*_inflight` coalesces requests made while one is still running.
struct WatchTasks {
    discovery: Discovery,
    snap_tx: tokio::sync::mpsc::UnboundedSender<Vec<WatcherSnapshot>>,
    snap_inflight: bool,
    attempts_tx: tokio::sync::mpsc::UnboundedSender<AttemptsResult>,
    attempts_inflight: Option<AttemptsKey>,
}

impl WatchTasks {
    fn refresh(&mut self) {
        if self.snap_inflight {
            return;
        }
        self.snap_inflight = true;
        let discovery = self.discovery.clone();
        let tx = self.snap_tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(watches::refresh(discovery).await);
        });
    }

    fn load_attempts(&mut self, key: AttemptsKey) {
        if self.attempts_inflight.is_some() {
            // Re-checked when the in-flight load lands.
            return;
        }
        self.attempts_inflight = Some(key.clone());
        let tx = self.attempts_tx.clone();
        tokio::spawn(async move {
            let result = watches::recent_attempts(key.registry.clone(), key.id.clone()).await;
            let _ = tx.send((key, result));
        });
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Run the interactive console until the user quits.
pub async fn run(
    mut state: AppState,
    store: Store,
    poll_secs: u64,
    discovery: Discovery,
) -> Result<()> {
    let mut term = terminal::init()?;
    let _guard = terminal::Guard;

    let mut input = crate::event::input_events();
    let mut feed_tick = tokio::time::interval(Duration::from_secs(poll_secs.max(1)));
    let mut dir_tick = tokio::time::interval(Duration::from_secs(DIRECTORY_TICK_SECS));
    let mut watch_tick = tokio::time::interval(Duration::from_secs(WATCHES_TICK_SECS));

    // The address-directory refresh (an occupancy fan-out across all addresses) runs in a
    // spawned task so it never stalls input or rendering. `dir_inflight` coalesces ticks
    // that arrive while a refresh is still running.
    let (dir_tx, mut dir_rx) = tokio::sync::mpsc::unbounded_channel::<DirResult>();
    let mut dir_inflight = false;

    let (snap_tx, mut snap_rx) = tokio::sync::mpsc::unbounded_channel();
    let (attempts_tx, mut attempts_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut watch_tasks = WatchTasks {
        discovery,
        snap_tx,
        snap_inflight: false,
        attempts_tx,
        attempts_inflight: None,
    };

    state.init_feed(&store).await;
    spawn_directory_refresh(&store, &dir_tx, &mut dir_inflight);
    // One initial look so the header count is populated; later refreshes run only while
    // the Watches view is open.
    watch_tasks.refresh();
    state.ensure_detail(&store).await;

    loop {
        state.watches_refreshing = watch_tasks.snap_inflight;
        term.draw(|f| ui::render(f, &state))?;
        // Render computed the reader's content height; clamp the scroll offset so a
        // shrunk message (or a resize) can't leave us parked past the end.
        state.reader_scroll = state.reader_scroll.min(state.reader_max_scroll.get());

        tokio::select! {
            maybe = input.recv() => match maybe {
                Some(Event::Key(k)) if k.kind == KeyEventKind::Press => {
                    for cmd in state.on_key(k) {
                        match cmd {
                            Cmd::RefreshWatches => watch_tasks.refresh(),
                            other => state.exec(other, &store).await,
                        }
                    }
                }
                Some(_) => {}
                None => state.should_quit = true,
            },
            _ = feed_tick.tick() => state.poll_feed(&store).await,
            _ = dir_tick.tick() => {
                if !dir_inflight {
                    spawn_directory_refresh(&store, &dir_tx, &mut dir_inflight);
                }
            }
            _ = watch_tick.tick() => {
                if state.view == View::Watches {
                    watch_tasks.refresh();
                }
            }
            Some(result) = dir_rx.recv() => {
                dir_inflight = false;
                match result {
                    Ok(addrs) => {
                        if let Some(cmd) = state.apply_addresses(addrs) {
                            state.exec(cmd, &store).await;
                        }
                    }
                    Err(e) => state.status = Some(format!("directory refresh failed: {e}")),
                }
            }
            Some(snapshots) = snap_rx.recv() => {
                watch_tasks.snap_inflight = false;
                state.apply_watches(snapshots, now_ms());
            }
            Some((key, result)) = attempts_rx.recv() => {
                watch_tasks.attempts_inflight = None;
                state.apply_attempts(key, result);
            }
        }

        state.ensure_detail(&store).await;
        if let Some(key) = state.wanted_attempts() {
            watch_tasks.load_attempts(key);
        }
        if state.should_quit {
            break;
        }
    }

    drop(_guard);
    let _ = terminal::restore();
    Ok(())
}

fn spawn_directory_refresh(
    store: &Store,
    tx: &tokio::sync::mpsc::UnboundedSender<DirResult>,
    inflight: &mut bool,
) {
    *inflight = true;
    let store = store.clone();
    let tx = tx.clone();
    tokio::spawn(async move {
        let _ = tx.send(store.addresses().await.map_err(|e| e.to_string()));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(
            KeyCode::Char(c),
            ratatui::crossterm::event::KeyModifiers::NONE,
        )
    }

    fn msg(id: i64, from: &str, to: &str) -> MessageRow {
        MessageRow {
            id,
            thread_id: id,
            parent_id: None,
            from_addr: Some(from.into()),
            to_addr: to.into(),
            cc: None,
            kind: "note".into(),
            attention: "background".into(),
            requires_disposition: false,
            subject: Some(format!("subj {id}")),
            body: "body".into(),
            metadata: None,
            sent_at_ms: 0,
            created_at_ms: 0,
        }
    }

    fn state() -> AppState {
        AppState::new(
            "default".into(),
            "sqlite".into(),
            None,
            Backfill::Recent(200),
        )
    }

    #[test]
    fn backfill_parse() {
        assert_eq!(Backfill::parse("all").unwrap(), Backfill::All);
        assert_eq!(Backfill::parse("0").unwrap(), Backfill::TailOnly);
        assert_eq!(Backfill::parse("50").unwrap(), Backfill::Recent(50));
        assert!(Backfill::parse("nope").is_err());
    }

    #[test]
    fn backfill_initial_cursor() {
        assert_eq!(Backfill::All.initial_cursor(100), 0);
        assert_eq!(Backfill::TailOnly.initial_cursor(100), 100);
        assert_eq!(Backfill::Recent(30).initial_cursor(100), 70);
        assert_eq!(Backfill::Recent(500).initial_cursor(100), 0);
    }

    #[test]
    fn apply_feed_advances_cursor_and_tails() {
        let mut s = state();
        s.apply_feed(vec![msg(1, "a", "b"), msg(2, "a", "b"), msg(3, "a", "b")]);
        assert_eq!(s.feed_cursor, 3);
        assert_eq!(s.feed.len(), 3);
        // tailing => selection at newest
        assert_eq!(s.feed_sel, 2);
    }

    fn addr_entry(a: &str) -> AddressEntry {
        AddressEntry {
            address: telex::model::AddressRow {
                address: a.into(),
                description: None,
                scope: None,
                tags: None,
                status: "active".into(),
                created_at_ms: 0,
            },
            occupancy: crate::data::Occ::Idle,
            undelivered: None,
        }
    }

    #[test]
    fn apply_addresses_reloads_when_stale() {
        let mut s = state();
        s.view = View::Addresses;
        // No messages loaded yet => stale => request load for the selected address.
        let cmd = s.apply_addresses(vec![addr_entry("node:a"), addr_entry("node:b")]);
        assert_eq!(cmd, Some(Cmd::LoadAddressMessages("node:a".into())));
        // Once loaded for node:a, a refresh that keeps node:a selected is not stale.
        s.addr_msgs_for = Some("node:a".into());
        assert_eq!(s.apply_addresses(vec![addr_entry("node:a")]), None);
    }

    #[test]
    fn entering_addresses_requests_message_load() {
        let mut s = state();
        s.addresses = vec![addr_entry("node:a")];
        let cmds = s.on_key(KeyEvent::new(
            KeyCode::Tab,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(s.view, View::Addresses);
        assert_eq!(cmds, vec![Cmd::LoadAddressMessages("node:a".into())]);
    }

    #[test]
    fn o_opens_reader_and_esc_returns() {
        let mut s = state();
        s.apply_feed(vec![msg(9, "a", "b")]);
        s.on_key(key('o'));
        assert_eq!(s.view, View::Reader);
        assert_eq!(s.reader_from, View::Feed);
        assert_eq!(s.reader_msg.as_ref().map(|m| m.id), Some(9));
        assert_eq!(s.selected_message_id(), Some(9));
        s.on_key(KeyEvent::new(
            KeyCode::Esc,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(s.view, View::Feed);
    }

    #[test]
    fn enter_in_thread_opens_reader_not_thread_reload() {
        let mut s = state();
        s.view = View::Thread;
        s.prev_view = View::Feed;
        s.thread = vec![msg(3, "a", "b"), msg(4, "a", "b")];
        s.thread_sel = 1;
        let cmds = s.on_key(KeyEvent::new(
            KeyCode::Enter,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert!(cmds.is_empty());
        assert_eq!(s.view, View::Reader);
        assert_eq!(s.reader_from, View::Thread);
        assert_eq!(s.reader_msg.as_ref().map(|m| m.id), Some(4));
        // returning from the reader must not clobber the thread's own back-target
        assert_eq!(s.prev_view, View::Feed);
    }

    #[test]
    fn reader_scroll_clamps_to_bounds() {
        let mut s = state();
        s.apply_feed(vec![msg(1, "a", "b")]);
        s.on_key(key('o'));
        s.reader_max_scroll.set(5);
        s.reader_page.set(3);
        // scrolling up at the top stays at 0
        s.on_key(key('k'));
        assert_eq!(s.reader_scroll, 0);
        // line down, then page down clamps at max
        s.on_key(key('j'));
        assert_eq!(s.reader_scroll, 1);
        s.on_key(key(' '));
        assert_eq!(s.reader_scroll, 4);
        s.on_key(KeyEvent::new(
            KeyCode::Char('G'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(s.reader_scroll, 5);
        // never exceeds max
        s.on_key(key('j'));
        assert_eq!(s.reader_scroll, 5);
    }

    #[test]
    fn moving_up_stops_tailing() {
        let mut s = state();
        s.apply_feed(vec![msg(1, "a", "b"), msg(2, "a", "b"), msg(3, "a", "b")]);
        assert!(s.tailing);
        s.on_key(key('k'));
        assert!(!s.tailing);
        assert_eq!(s.feed_sel, 1);
        // new data arrives but we should not jump to bottom
        s.apply_feed(vec![msg(4, "a", "b")]);
        assert_eq!(s.feed_sel, 1);
    }

    #[test]
    fn filter_narrows_feed_and_clamps() {
        let mut s = state();
        s.apply_feed(vec![
            msg(1, "impl-215", "orch"),
            msg(2, "node:ci", "orch"),
            msg(3, "impl-215", "orch"),
        ]);
        s.filter = Some("impl".into());
        assert_eq!(s.visible_feed().len(), 2);
        s.clamp_selection();
        assert!(s.feed_sel < 2);
    }

    #[test]
    fn tab_cycles_feed_addresses_and_watches() {
        let mut s = state();
        assert_eq!(s.view, View::Feed);
        s.on_key(KeyEvent::new(
            KeyCode::Tab,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(s.view, View::Addresses);
        let cmds = s.on_key(KeyEvent::new(
            KeyCode::Tab,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(s.view, View::Watches);
        assert_eq!(cmds, vec![Cmd::RefreshWatches]);
        s.on_key(KeyEvent::new(
            KeyCode::Tab,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(s.view, View::Feed);
    }

    fn watch(id: &str, target: &str, lifecycle: &str) -> WatchInfo {
        WatchInfo {
            id: id.into(),
            lifecycle: lifecycle.into(),
            health: "ready".into(),
            target: Some(target.into()),
            last_attempt_id: Some(format!("{id}-attempt")),
            ..WatchInfo::default()
        }
    }

    fn snapshot(label: &str, running: bool, watches: Vec<WatchInfo>) -> WatcherSnapshot {
        WatcherSnapshot {
            source: watches::WatcherSource {
                labels: vec![label.into()],
                registry: Some(PathBuf::from(format!("/reg/{label}.sqlite"))),
                records: Vec::new(),
                backend_profile: None,
                sender: Some(format!("watcher:{label}")),
                record_error: None,
            },
            runtime: if running {
                RuntimeState::Running(watches::RuntimeInfo::default())
            } else {
                RuntimeState::NotRunning
            },
            watches,
            list_error: None,
        }
    }

    fn watches_state() -> AppState {
        let mut s = state();
        s.view = View::Watches;
        s.apply_watches(
            vec![
                snapshot(
                    "alpha",
                    true,
                    vec![
                        watch("pr-1", "agent:impl", "active"),
                        watch("old", "agent:impl", "removed"),
                        WatchInfo {
                            pending_operation_id: Some("op".into()),
                            ..watch("tomb", "agent:other", "removed")
                        },
                    ],
                ),
                snapshot("beta", false, Vec::new()),
            ],
            1_000,
        );
        s
    }

    #[test]
    fn watch_rows_hide_resolved_removed_watches_until_toggled() {
        let mut s = watches_state();
        assert_eq!(
            s.visible_watch_rows(),
            vec![
                WatchRow::Source(0),
                WatchRow::Watch(0, 0),
                WatchRow::Watch(0, 2),
                WatchRow::Source(1)
            ]
        );
        assert_eq!(s.watch_count(), 2);
        s.on_key(key('a'));
        assert_eq!(s.visible_watch_rows().len(), 5);
        assert_eq!(s.watch_count(), 3);
    }

    #[test]
    fn watch_filter_matches_target_or_installation() {
        let mut s = watches_state();
        s.filter = Some("OTHER".into());
        assert_eq!(
            s.visible_watch_rows(),
            vec![WatchRow::Source(0), WatchRow::Watch(0, 2)]
        );
        s.filter = Some("beta".into());
        assert_eq!(s.visible_watch_rows(), vec![WatchRow::Source(1)]);
    }

    #[test]
    fn watch_selection_survives_refresh_and_requests_attempts() {
        let mut s = watches_state();
        s.on_key(key('j'));
        s.on_key(key('j'));
        assert_eq!(s.selected_watch().map(|(_, w)| w.id.as_str()), Some("tomb"));
        let key_wanted = s
            .wanted_attempts()
            .expect("running owner can list attempts");
        assert_eq!(key_wanted.id, "tomb");
        s.apply_attempts(key_wanted, Ok(Vec::new()));
        assert_eq!(s.wanted_attempts(), None);

        // A refresh that inserts a new watch ahead keeps the same watch selected; a new
        // attempt makes the loaded attempts stale.
        let mut alpha = vec![watch("new", "agent:x", "active")];
        alpha.extend(s.watches[0].watches.clone());
        alpha[3].last_attempt_id = Some("tomb-attempt-2".into());
        let beta = s.watches[1].clone();
        s.apply_watches(vec![snapshot("alpha", true, alpha), beta], 2_000);
        assert_eq!(s.selected_watch().map(|(_, w)| w.id.as_str()), Some("tomb"));
        assert_eq!(
            s.wanted_attempts().map(|k| k.last_attempt),
            Some(Some("tomb-attempt-2".into()))
        );

        // Not-running installations never request attempts.
        s.on_key(key('G'));
        assert_eq!(s.selected_watch_row(), Some(WatchRow::Source(1)));
        assert_eq!(s.wanted_attempts(), None);
    }

    #[test]
    fn watches_keys_refresh_and_zoom() {
        let mut s = watches_state();
        assert_eq!(s.on_key(key('r')), vec![Cmd::RefreshWatches]);
        s.on_key(KeyEvent::new(
            KeyCode::Enter,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert!(s.watch_zoom);
        s.on_key(KeyEvent::new(
            KeyCode::Esc,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert!(!s.watch_zoom);
        assert_eq!(s.view, View::Watches);
    }

    #[test]
    fn enter_on_feed_requests_thread_load() {
        let mut s = state();
        s.apply_feed(vec![msg(7, "a", "b")]);
        let cmds = s.on_key(KeyEvent::new(
            KeyCode::Enter,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(cmds, vec![Cmd::LoadThread(7)]);
        assert_eq!(s.prev_view, View::Feed);
    }

    #[test]
    fn filter_entry_mode_edits_buffer() {
        let mut s = state();
        s.on_key(key('f'));
        assert!(matches!(s.mode, Mode::Filter(_)));
        s.on_key(key('a'));
        s.on_key(key('b'));
        s.on_key(KeyEvent::new(
            KeyCode::Enter,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        assert_eq!(s.filter.as_deref(), Some("ab"));
        assert_eq!(s.mode, Mode::Normal);
    }
}
