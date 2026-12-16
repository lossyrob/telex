# Telex Station for Windows

Station attends Telex addresses on your behalf. A session sends an ordinary
question; you see who is waiting, reply in the same thread, and decide whether
to handle that recipient's obligation. Neither the session nor Station needs an
operator agent, plugin, custom metadata or CLI adapter.

## Install and configure

Use 64-bit Windows with the Microsoft Edge WebView2 Evergreen Runtime and a
versioned Telex install that supports Application Client daemon admission
(tested with `0.3.0-rc.10`). `telex --version` identifies your binary.
The usual trusted root is `%LOCALAPPDATA%\telex`, with a `current` selector
and `versions` directory. A standalone `telex.exe` on PATH is not enough.
Station does not replace Telex, change its default backend, or claim an address
until configured.

1. Download a signed Station preview from the repository's GitHub Releases
   (tags `station-v*`, marked pre-release; Telex CLI releases are separate).
   Check the asset against the release's `SHA256SUMS.txt`
   (`Get-FileHash <file> -Algorithm SHA256`). Then either run
   `Telex-Station-<version>-x64-setup.exe`, or extract the portable
   `Telex-Station-<version>-windows-x64.zip` to a directory you control.
   Before first launch, confirm the publisher: `Get-AuthenticodeSignature
   .\telex-station.exe` must report `Valid`. The portable `telex-station.exe`
   contains the UI; there is no Node, Rust, or local HTTP server to run.
2. Pick the **same store as the sending sessions**. Use an existing named
   Telex backend profile (`telex backend list`) or the absolute SQLite path.
   Pick an unused, explicitly human-attended address, not your agent's address.
3. From PowerShell 7 in the extracted ZIP or this source directory, run **one**
   of the following. Substitute the actual addresses and backend; the helper
   writes a new config only and refuses to overwrite an existing one.

```powershell
# Standard local SQLite store (use your actual path if it differs):
.\Initialize-Station.ps1 -Address 'desk:operator' -Database "$HOME\.telex\telex.db"

# OR: a named Telex backend; address selection is explicit even with two:
.\Initialize-Station.ps1 -Address 'desk:operator','desk:review' -Backend 'team'
```

4. Start **Telex Station** from Start, or run `.\telex-station.exe` in the
   portable directory. Open **Settings** (gear) → **Connection**. Wait for every configured address to
   report a successful receive check. If another session holds one, Station
   identifies the collision and can still attend the others. Release the
   address from its actual owner or choose a free one; Station never takes it
   over. Retry attendance after the conflict is resolved.

For manual configuration, create `%LOCALAPPDATA%\TelexStation\station.toml`:

```toml
install_root = 'C:\Users\YOURNAME\AppData\Local\telex'
responsibility = 'operator-station'
addresses = ['desk:operator']
database = 'C:\Users\YOURNAME\.telex\telex.db'
# Instead of database, use: backend = 'team'
history_limit = 200
notifications = true
```

`TELEX_STATION_CONFIG` may name a different **absolute** config path. Give each
store/responsibility its own private directory. For named profiles Station
uses ordinary Telex profile/auth configuration; start it from a shell with
the same `TELEX_CONFIG`, credential variables and runtime scope as needed.
Do not put passwords in `station.toml`. Changing files or environment requires
quitting from the tray and relaunching. Never point `database` at the
Station projection. A backend profile selecting Postgres and a SQLite path
are not interchangeable.

## Finding your way

- **Top bar**: attendance status, a red *N blocked* shortcut, your operator
  address with **Copy**, and **New chat**.
- **Activity** (left rail): what needs you, across every agent. **Needs you**
  lists requests waiting on your decision, most urgent first (anything you
  put off with **Later** sorts last). **Updates** are messages that asked
  nothing of you, including copies (CC). **Sent** shows your messages and
  their receipts; **All** is everything, newest first. Selecting an item opens
  its chat scrolled to that message.
- **Chats**: one conversation per agent address, oldest at the top. A divider
  marks each new topic (Telex thread). Decision cards sit on the messages that
  asked for one, and your replies appear on the right.
- **Projects**: group agent addresses in **Settings → Projects**, or with a
  chat's **⋯** menu or **Details**. A project's optional auto-file rule files
  every address containing its text. Projects, display names, icons and notes
  live only on this Station; Telex and agents always see exact addresses.
- **Explorer**: read-only, backend-wide browsing (see below).
- **Settings** (rail, bottom): **Notifications**, **Alert history**,
  **Projects**, **Connection** (per-address receive health, retry, detach) and
  **About** (backend, store, and the Telex core version and build compiled
  into this Station). Press Esc or **Back** to return.

### What each status means

| Status | Meaning |
|---|---|
| **Needs you** | The agent asked for your decision and you haven't replied or decided. Red when it is blocking them. |
| **Replied · still open** | You answered but didn't resolve their request; they may still be waiting on a decision. |
| **Later** | You deferred it. Still yours. |
| **Done · Handled / Closed / Declined** | Settled. |
| **Update** | Nothing was asked of you. |
## Explore the backend

**Explorer** is the second top-bar tab, separate from your **Inbox**.
It reads the same named backend or SQLite store as Station, using your configured
identity and backend permissions, so it includes other addresses' traffic.

- **Threads** (default) lists conversations by most recent activity, with
  the root's sender and destination, message count, open obligations and the
  latest sender. Click a thread to expand its reply tree; replies nest under
  their parent and each branch can be collapsed. **Expand all** /
  **Collapse all** act on the current page; **Older threads** pages back.
- **All messages** is the flat feed: follow the newest page or pause to read,
  and use **Older messages** / **Newer messages** for history.
- **Address directory** shows active addresses, observed lease occupancy and
  queued primary counts; choose one for its primary and copied deliveries.

Filter by sender or primary destination. Select a message for its full body,
metadata, exact recipient delivery records and dispositions; **View thread**
opens its whole conversation as a tree. Times can be local or UTC. A
consumed delivery is not proof someone read it.

Explorer uses a separate, lazily opened read-only connection and requests
bounded pages of summaries; bodies are fetched only in the reader. It does
not claim an address, mark messages read, acknowledge, send, or handle.
Returning to your personal view keeps an unsent draft. Backend access errors
are shown in Explorer, not as empty history.

## Try one real conversation

At the top of Station, **Your operator address** shows the exact destination
to give a session. Click **Copy** beside it. With several configured
addresses each has its own button; the confirmation names the address copied.

From an **already attached Telex session on the same store**, ask it to send
the following, using its own attached address in place of `session:agent`:

```powershell
telex send --from 'session:agent' --to 'desk:operator' --kind question --attention interrupt --requires-disposition --subject 'Station trial' --body 'May I continue the test?'
```

Open the Windows notification while Station is running, or open **Activity →
Needs you**. Select **Station trial**: its chat opens on that message with a
decision card. **Details** (chat header) shows the exact address with Copy,
lets you set a display name, icon, project and a private note about how to
reach that session, and shows the recorded delivery and disposition history.
An address or opaque metadata is not authenticated authorship.

Type directly in the composer. **Replying to** shows the message and the
address you'll reply from. For an open request, **Send & mark done** replies
and then marks only that recipient's delivery handled, in that order. Turn
off **Also mark this request done** to **Send reply** and keep the request open
(**Replied · still open**). **Enter** inserts a new line. **Ctrl+Enter** in
the message box performs the primary send action shown beside it.

Once you start editing, a new arrival or **Show** won't redirect your draft.
Use **Reply** on a different message or **New topic** to switch drafts.
Return to the same message to resume its text and options in this window.
While sending, that draft stays locked even if you switch chats. If the request
closes while you're drafting, select **Reply** on the original message to
confirm a follow-up. Opening **Sent** doesn't confirm it. Unsent edits aren't
saved across restarts.

**Options** sets how soon they should see it
(interrupt, next checkpoint, whenever, FYI) and whether to ask them to confirm
when they've acted on it (off by default for replies, on for new topics).

The decision card also offers **Mark done without replying**, **Later** (keeps it
open) and, under **⋯**, **Decline** and **Close** (terminal). Mark
read/unread and mute (per topic) are in each message's **⋯** menu and affect
only Station. Opening a chat marks what it shows as read. **New chat** (top
bar) messages any address. When more than one sender is ready, choose
**From** above the subject.

Each incoming list row shows its received time at the top right, in your local time. Today’s rows
include seconds; older rows show their date. Hover the time or open the thread
for the exact local date, time and UTC offset. This is the delivery time Telex
recorded for that recipient, not the sender’s clock, a read receipt, or when
Station backfilled a row. If an older local record cannot be refreshed,
Station shows “time unavailable.” Inbox priority and ordering are unchanged.

To try restart: close the window and send another question; Station keeps
attending in the tray. Choose **Quit Station** from the tray to actually stop.
Send while it is stopped, then launch it again. Offline work should appear
once; startup backfill does not replay a storm of toasts. **Activity → Sent** and each reply in its chat
separates durable acceptance, occupancy at acceptance, delivery consumption
and target disposition. Refresh a receipt for current evidence. If a reply
was accepted but Handle failed, **Reconcile / finish pending step** verifies
the existing send and attempts only the missing disposition. Do not compose a
replacement for an unknown acceptance. In chat, expand **Receipt details**
for the full evidence. Rejections and unfinished operations show their details
without a success popup over the composer.

The composer shows pending feedback immediately, but only reports completion
after durable Telex evidence. Thread details refresh separately from authoring:
Station coalesces duplicate reads, refreshes on a changed address fence and
periodically rechecks an unchanged open view. It still checks the exact source
and recipient again at send and handle time. Receipt **pickup** is a separate
fact; the recipient may not have acknowledged a reply when it is first shown.

## Recovery, privacy and limits

- Station keeps one bounded receive (about 12 seconds) open per attended
  address, beside the window rather than blocking it, then stores each
  delivery locally before acknowledging it and re-arming. That is what lets
  remote backends hand over messages promptly, marks them picked up in Telex,
  and raises popups and sounds. Settings → Connection shows the last receive.
  If an address drops because the daemon restarted or stopped, a wait ended,
  or the backend or transport failed transiently (for example a stale
  credential after sleep), Station reattaches it on its own, never taking it
  over: first after 10 seconds, then backing off to every 2 minutes while the
  failure lasts. Reattaching starts the daemon again if it is not running.
  The address shows **Reconnecting automatically** with the next attempt
  time; **Retry attendance** tries immediately. A collision, takeover by
  another owner or deliberate detach is left for you.
- **Settings → Connection** shows the runtime, owner/lease, last wait, resync fence, backlog
  and client evidence per address. The tray tooltip counts open obligations.
  Stale or failed membership is not human availability. Use Retry after
  fixing the cause, not daemon reset or deleting state.
- **Detach if no unresolved work** refuses open obligations and unfinished
  operations. A confirmed deliberate detach survives restart; explicitly
  reattach in Settings → Connection. Only remove an address from config after this detach.
  Ordinary process exit, including a crash, does not abandon work. After a
  crash, allow the daemon to observe the old PID's death before retrying.
- Station keeps its own `station.sqlite3`, associated WAL and lock alongside
  the config. The projection is bound to the logical store and responsibility.
  Keep the directory private; it contains message bodies and drafts/receipts,
  not just preferences. For a backup, quit Station and copy the **whole
  directory**. Upgrading the binary does not require deleting it. No automatic
  pruning or destructive cleanup. Never use a fresh projection just to retry
  an uncertain send.
- History is the newest `history_limit` (1–500) per address, plus **all**
  unresolved primary deliveries. Threads show bounded incoming records and
  Station's own journaled replies. Other applications' sent-only history and
  complete live CC are not promised by the client. A terminal delivery is
  not proof the human read it. Sender principal is unknown unless separately
  evidenced; backend membership evidence is not the sender's identity.
- **Settings → Notifications** lets you set Windows popups and sounds independently for
  new direct messages. Defaults: Blocked uses Reminder, Needs reply uses
  Instant message, Routine uses Windows default, and FYI uses New mail.
  Add an exact message-kind override (e.g. `question`) for a different rule.
  Choose **No sound** for a silent popup, or disable both channels for feed
  only. **Choose WAV** imports local 8-/16-bit mono/stereo PCM audio (8-96 kHz,
  at most 2 MiB and 10 seconds); **Test alert** previews the rule without a
  Telex message. Preferences and WAV samples stay in the local projection.
- Muted threads, CC, non-primary roles, Explorer reads and restart backfill
  don't alert. `notifications = false` is a deployment-wide off switch.
  Native toast sounds follow Windows notification settings. Sound-only and
  custom WAV playback use the Windows system-sounds channel; Station skips
  separate audio if notification permission or Do Not Disturb posture is
  unknown/restricted. **Alert history** distinguishes suppression, OS
  requests and failures; submission is not proof of display or audibility.
  If you hear nothing, use **Open Windows notification settings**, enable
  **Allow notifications to play sounds**, and check banners and sound for
  **Telex Station**. **Recheck sound settings** rereads the Windows sound
  preference. Station never changes your system-wide settings.
  Click-to-thread activation is **while Station is running**, not cold start.
- Full incoming messages and Station-authored messages render Markdown headings,
  lists, tables, quotes, emphasis and code. Checklists are read-only; links
  show the destination as text, images show their description and URL without
  loading, and raw HTML is displayed literally. A body that is entirely JSON
  (tool calls, result files) is shown pretty-printed with a one-line summary
  (for example `JSON · tool lookup · ok`), collapsed when long; list previews
  show that summary. Inbox previews drop common
  Markdown markers so they read as prose; subjects, notifications and opaque
  metadata stay plain text. Formatting never changes
  the stored or sent body. Very large messages remain readable as plain text.
  No external URL, terminal
  command, session launcher, inferred priority or mandatory agent card.
  Previews are signed but not production releases; there is no autostart,
  auto-update, multi-device synchronization, or remote-backend operational
  sign-off. Signing does not establish a Defender verdict; report a flagged
  build instead of overriding it.

## Upgrade

Quit Station from the tray, then install the new setup over the old one or
extract the new portable ZIP to a new directory and launch it. Station keeps
its configuration and local data in `%LOCALAPPDATA%\TelexStation`
(`station.toml`, projects, names, notes, read state and alerts), not in the
install directory, so do not delete or re-initialize it. After launch, check
**Settings → About** for the version and **Settings → Connection** for each
address.

## Releases

[`station-release.yml`](../.github/workflows/station-release.yml) builds this
directory on a GitHub-hosted Windows runner. It runs the unit and live SQLite
suites, then signs `telex-station.exe` through the protected `windows-signing`
environment before packaging the NSIS setup around that exact signed program
and signing the setup separately. Pull requests and `signing=none` runs only
build and test. A run with `publish` creates a GitHub pre-release
`station-v<version>` that is never marked Latest, so the Telex CLI installer
and `telex upgrade` never select it. See
[release signing](../docs/developing/release-signing.md#operator-station).

## Build and verification

From this directory, with Rust stable/MSVC, Visual Studio C++ Build Tools,
Node/npm, WebView2 and the Windows SDK installed:

```powershell
npm ci
npm test  # receipt labels, Node 22.13+
npm run build
cargo build --locked --release
.\target\release\telex-station.exe
# Optional NSIS installer (Tauri may download packaging tools on first use):
npm run package
```

Station is a separate Rust workspace and does not add a GUI dependency to the
Telex CLI. To run the live regression from the **repository root**:

```powershell
cargo build --locked -p telex --bin telex --no-default-features --features sqlite,postgres,entra
$env:CARGO_BIN_EXE_telex = (Resolve-Path .\target\debug\telex.exe).Path
Push-Location telex-station
npm ci
npm run build
cargo test --locked --test station_live station_live_sqlite
cargo test --locked --test station_live station_desktop_roundtrip -- --ignored --nocapture
# Optional Windows notification API probe: suppress popup and remove test notification.
cargo test --locked --bin telex-station windows_submission_without_banner -- --ignored
# Optional: directory containing initdb.exe, pg_ctl.exe, postgres.exe and
# the distribution's matching libraries. No existing server or URL is used.
$env:STATION_TEST_PG_BIN = 'C:\path\to\postgresql\bin'
cargo test --locked --test station_live station_live_disposable_postgres -- --ignored --nocapture
# Same disposable cluster behind ~30 ms of injected round trip: a background
# note must be delivered, consumed and alerted by the long receive.
cargo test --locked --test station_live station_remote_postgres_receive -- --ignored --nocapture
# Optional comparable desktop runs: creates a new cluster, injects 30 ms of
# nominal round-trip delay, and times three real Reply & Handle clicks while a
# thread refresh overlaps each click. STATION_TEST_DESKTOP_EXE can point at an
# older instrumented Station executable to compare against the same fixture.
cargo test --locked --test station_live station_reply_latency -- --ignored --nocapture
Pop-Location
```

The desktop test uses Node 22.13+ (`node:sqlite` for the isolated timestamp
fixture), a real WebView2 window and a real CLI sender in a private
Telex installation with OS toasts disabled. The backend battery includes
two agents/two addresses, CC, collision, queued replies, separate pickup and
disposition, projection write failures and recovery across an interrupted
Reply & Handle. No fixture opens the user's live state. The Postgres leg
initializes a new loopback-only SCRAM cluster with ephemeral credentials. It is
not a test of Entra, TLS, a remote sender, or the user's deployed Postgres.
Human usability, actual Windows banner/click/Focus behavior and remote fleet
acceptance are separate trials, not implied by automated coverage.

**Observed on Windows x64:** the real desktop trial used the setup helper,
accepted a CLI session's question, sent its reply, and recorded Handle.
After a real window close, Station consumed another arrival in the tray.
After a process kill and relaunch, new offline work appeared and the original
reply was still present exactly once. The same backend battery passed against
SQLite and a newly initialized local PostgreSQL 18.7 server using SCRAM
password authentication. The native notification probe submitted a silent
toast to Windows under its own disposable app ID. No one was asked to see or
click that toast; first-use human acceptance is still outstanding.

The retained three-pane layout, attention glyphs, chips, thread cards and
Where strip adapt [prototype #262](https://github.com/lossyrob/telex/pull/262)
at `da25146176bd7aef38c842558f3e1da084d0af8f`. The live fixtures reuse its
CI and plan-review conversations. Its CLI transport, routing assumptions and
metadata conventions are not used.
