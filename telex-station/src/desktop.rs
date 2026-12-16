use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    AppHandle, Manager, WindowEvent,
};
use telex_station::{
    config::Config,
    projection::{
        agents::{AgentProfile, Project},
        alerts::{RuleKey, Sound},
    },
    station::{Draft, ReceiveOutcome, ReceiveTicket, Station},
};
use tokio::sync::{mpsc, oneshot};

mod explorer;
mod sound;
mod toast;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Snapshot {
        selected: Option<i64>,
    },
    Reload,
    RetryAddress {
        address: String,
    },
    Detach {
        address: String,
    },
    Thread {
        id: i64,
    },
    Read {
        id: i64,
        unread: bool,
    },
    Mute {
        id: i64,
        muted: bool,
    },
    Note {
        id: i64,
        note: String,
    },
    Disposition {
        id: i64,
        state: String,
    },
    Author {
        draft: Draft,
    },
    Reconcile {
        id: String,
        retry: bool,
    },
    Receipt {
        id: String,
    },
    AlertSettings,
    OpenWindowsNotificationSettings,
    AlertMaster {
        enabled: bool,
    },
    SaveAlert {
        key: RuleKey,
        popup: bool,
        sound: Sound,
    },
    RemoveAlert {
        kind: String,
    },
    ImportWave {
        key: RuleKey,
        name: String,
        bytes: Vec<u8>,
    },
    TestAlert {
        key: RuleKey,
    },
    SaveAgent {
        profile: AgentProfile,
        note: String,
    },
    SaveProject {
        project: Project,
    },
    DeleteProject {
        id: String,
    },
}
struct Call {
    command: Action,
    response: oneshot::Sender<Result<Value, String>>,
    queued: Instant,
}
struct Bridge(mpsc::Sender<Call>);

#[tauri::command]
async fn station(bridge: tauri::State<'_, Bridge>, command: Action) -> Result<Value, String> {
    let (tx, rx) = oneshot::channel();
    bridge
        .0
        .send(Call {
            command,
            response: tx,
            queued: Instant::now(),
        })
        .await
        .map_err(|_| "Station worker stopped")?;
    rx.await.map_err(|_| {
        "Station worker stopped before returning a result; check operations before retry"
    })?
}

fn show(app: &AppHandle) -> Result<()> {
    let w = app
        .get_webview_window("main")
        .context("Station window unavailable")?;
    w.show()?;
    w.unminimize()?;
    w.set_focus()?;
    Ok(())
}
async fn load() -> Result<Station> {
    let path = Config::location()?;
    let text = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "Read {}. Run the setup command in the Station guide, then Retry.",
            path.display()
        )
    })?;
    let cfg = toml::from_str(&text)
        .with_context(|| format!("Invalid Station configuration in {}", path.display()))?;
    Station::connect(cfg, path.parent().context("config directory unavailable")?).await
}
async fn command(s: &mut Station, c: Action) -> Result<Value> {
    match c {
        Action::Snapshot { selected } => {
            return Ok(serde_json::to_value(s.snapshot_with_focus(selected)?)?)
        }
        Action::Thread { id } => return s.thread(id).await,
        Action::Read { id, unread } => s.db.read(id, unread)?,
        Action::Mute { id, muted } => s.db.mute(id, muted)?,
        Action::Note { id, note } => s.db.note(id, &note)?,
        Action::SaveAgent { profile, note } => {
            s.db.save_agent(&profile)?;
            s.db.address_note(&profile.address, &note)?;
        }
        Action::SaveProject { project } => s.db.save_project(&project)?,
        Action::DeleteProject { id } => s.db.delete_project(&id)?,
        Action::AlertSettings => {
            let mut v = serde_json::to_value(s.db.alert_settings(s.config.notifications)?)?;
            v["windows_sound_warning"] = json!(sound::check_sound_settings(toast::AUMID)
                .err()
                .map(|e| format!("{e:#}")));
            return Ok(v);
        }
        Action::OpenWindowsNotificationSettings => {
            use windows::{
                core::w,
                Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
            };
            let result = unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    w!("ms-settings:notifications"),
                    None,
                    None,
                    SW_SHOWNORMAL,
                )
            };
            anyhow::ensure!(
                (result.0 as isize) > 32,
                "Could not open Windows notification settings (code {})",
                result.0 as isize
            );
        }
        Action::AlertMaster { enabled } => s.db.set_alerts_enabled(enabled)?,
        Action::SaveAlert { key, popup, sound } => s.db.save_alert(key, popup, sound)?,
        Action::RemoveAlert { kind } => s.db.remove_alert_override(kind)?,
        Action::ImportWave { key, name, bytes } => s.db.import_wave(key, name, bytes)?,
        Action::TestAlert { .. } => {
            return Err(anyhow!(
                "Test alerts require the desktop notification adapter"
            ))
        }
        Action::RetryAddress { address } => s.attach(&address).await?,
        Action::Detach { address } => s.detach(&address).await?,
        Action::Receipt { id } => return Ok(serde_json::to_value(s.refresh_receipt(&id).await?)?),
        Action::Disposition { id, state } => s.disposition(id, &state).await?,
        Action::Author { draft } => {
            let selected = draft.source;
            let op = s.author(draft).await?;
            return Ok(json!({"operation":op,"snapshot":s.snapshot_with_focus(selected)?}));
        }
        Action::Reconcile { id, retry } => {
            return Ok(serde_json::to_value(s.resume(&id, retry).await?)?)
        }
        Action::Reload => {
            return Err(anyhow!(
                "Quit from the tray before changing a connected configuration"
            ))
        }
    }
    Ok(Value::Null)
}

struct Desktop {
    app: AppHandle,
    open: MenuItem<tauri::Wry>,
    nav: Arc<Mutex<Option<i64>>>,
    toasts: toast::Toasts,
    tray_text: String,
    warning: Option<String>,
}

impl Desktop {
    async fn tick(&mut self, s: &mut Station, refresh: bool) -> Result<()> {
        for address in s.config.addresses.clone() {
            // poll retains a failed ingest and exposes the error on its address.
            let _per_address = s.poll(&address, refresh).await;
            self.notify(s)?;
        }
        if refresh {
            s.repair().await;
            s.health().await.context("current health unavailable")?;
        }
        let count = s.db.backlog()?;
        let ready = s.addresses.values().filter(|a| a.ready).count();
        let text = format!(
            "Telex Station: {count} need you | {ready}/{} attending",
            s.addresses.len()
        );
        if text != self.tray_text {
            self.app
                .tray_by_id("station")
                .context("tray unavailable")?
                .set_tooltip(Some(&text))?;
            self.open
                .set_text(format!("Open Station ({count} need you)"))?;
            self.tray_text = text;
        }
        Ok(())
    }

    fn notify(&mut self, s: &mut Station) -> Result<()> {
        while let Some(notice) = s.db.claim_notice(s.config.notifications)? {
            let row = notice.row;
            let rule = notice.rule;
            let result = (|| {
                let wave = if rule.sound == Sound::Wave {
                    Some(s.db.wave(&rule.key)?)
                } else {
                    None
                };
                self.toasts.alert(
                    &rule,
                    wave,
                    toast::ToastText {
                        title: row.subject.as_deref().unwrap_or("New Telex message"),
                        body: &row.body,
                        source: row.from.as_deref().unwrap_or("Source unavailable"),
                    },
                    self.app.clone(),
                    self.nav.clone(),
                    Some(row.key.delivery_id),
                )
            })()
            .unwrap_or_else(|e| format!("Windows submission failed: {e:#}"));
            s.db.notification_result(row.key.delivery_id, &format!("{:?}: {result}", rule.key))?;
        }
        Ok(())
    }

    async fn dispatch(&mut self, engine: &mut Result<Station>, action: Action) -> Result<Value> {
        if matches!(action, Action::Reload) && engine.is_err() {
            *engine = load().await;
        }
        let s = engine.as_mut().map_err(|e| anyhow!("{e:#}"))?;
        match action {
            Action::TestAlert { key } => {
                anyhow::ensure!(
                    s.config.notifications && s.db.alerts_enabled()?,
                    "Notifications are disabled; no test submitted"
                );
                let rule = s.db.alert_rule(key)?;
                let wave = if rule.sound == Sound::Wave {
                    Some(s.db.wave(&rule.key)?)
                } else {
                    None
                };
                let evidence = self.toasts.alert(
                    &rule,
                    wave,
                    toast::ToastText {
                        title: "Telex Station · Test alert",
                        body: "This is a local notification preview, not a Telex message.",
                        source: "Notification settings",
                    },
                    self.app.clone(),
                    self.nav.clone(),
                    None,
                )?;
                Ok(json!(evidence))
            }
            Action::Snapshot { selected } => {
                let navigation = self.nav.lock().unwrap().take();
                let mut v = command(
                    s,
                    Action::Snapshot {
                        selected: navigation.or(selected),
                    },
                )
                .await?;
                v["navigation"] = json!(navigation);
                v["warning"] = json!(self.warning);
                Ok(v)
            }
            Action::Reload => Ok(Value::Null),
            other => command(s, other).await,
        }
    }
}

async fn worker(
    app: AppHandle,
    open: MenuItem<tauri::Wry>,
    mut requests: mpsc::Receiver<Call>,
    observer: explorer::Slot,
) {
    let mut engine = load().await;
    let reads = Arc::new(tokio::sync::Semaphore::new(2));
    let mut next_health = Instant::now();
    let mut interval = tokio::time::interval(Duration::from_millis(450));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut desktop = Desktop {
        app,
        open,
        nav: Arc::default(),
        toasts: Default::default(),
        tray_text: String::new(),
        warning: None,
    };
    let (received_tx, mut received) = mpsc::unbounded_channel::<(ReceiveTicket, ReceiveOutcome)>();
    loop {
        if let Ok(s) = &mut engine {
            observer.get_or_init(|| explorer::Access::from_station(s));
            // Long receives run beside authoring; the worker only ingests.
            for address in s.config.addresses.clone() {
                if let Some((ticket, wait)) = s.start_receive(&address) {
                    let tx = received_tx.clone();
                    tokio::spawn(async move {
                        let _ = tx.send((ticket, wait.await));
                    });
                }
            }
        }
        tokio::select! {
            Some((ticket,outcome))=received.recv()=>{
                let Ok(s)=&mut engine else {continue;};
                // Errors are recorded on the address; health shows them.
                let _=s.complete_receive(ticket,outcome).await;
                if let Err(e)=desktop.notify(s) {desktop.warning=Some(format!("{e:#}"));}
            }
            call=requests.recv()=>{
                let Some(call)=call else {return;};
                if let (Ok(s),Action::Thread{id})=(&engine,&call.command) {
                    let query=reads.clone().try_acquire_owned().context("Thread refresh busy; try again")
                        .and_then(|permit|Ok((permit,s.thread_query(*id)?)));
                    match query {
                        Ok((permit,fetch))=>{tokio::spawn(async move {
                            let _permit=permit;
                            let _=call.response.send(fetch.await.map_err(|e|format!("{e:#}")));
                        });}
                        Err(e)=>{let _=call.response.send(Err(format!("{e:#}")));}
                    }
                    continue;
                }
                if matches!(call.command,Action::Author{..}) && std::env::var_os("TELEX_STATION_TIMINGS").is_some() {
                    eprintln!("Station author queue: {} ms",call.queued.elapsed().as_millis());
                }
                let result=desktop.dispatch(&mut engine,call.command).await;
                let _=call.response.send(result.map_err(|e|format!("{e:#}")));
            }
            _=interval.tick()=>{
                let Ok(s)=&mut engine else {continue;};
                let refresh=Instant::now() >= next_health;
                if refresh {next_health=Instant::now()+Duration::from_secs(8);}
                match desktop.tick(s,refresh).await {
                    Ok(()) if refresh=>desktop.warning=None,
                    Ok(())=>{},
                    Err(e)=>desktop.warning=Some(format!("{e:#}")),
                }
            }
        }
    }
}

pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![station, explorer::explore])
        .setup(|app| {
            let open = MenuItem::with_id(app, "open", "Open Station", true, None::<&str>)?;
            let quit = MenuItem::with_id(
                app,
                "quit",
                "Quit Station (stop attending)",
                true,
                None::<&str>,
            )?;
            let menu = Menu::with_items(app, &[&open, &quit])?;
            TrayIconBuilder::with_id("station")
                .icon(
                    app.default_window_icon()
                        .context("missing Station icon")?
                        .clone(),
                )
                .tooltip("Telex Station: starting")
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "open" => {
                        if let Err(e) = show(app) {
                            eprintln!("Opening Station failed: {e}");
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .build(app)?;
            let (tx, rx) = mpsc::channel(24);
            app.manage(Bridge(tx));
            let observer = explorer::Slot::default();
            app.manage(observer.clone());
            let handle = app.handle().clone();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?;
            std::thread::Builder::new()
                .name("station-worker".into())
                .spawn(move || runtime.block_on(worker(handle, open, rx, observer)))?;
            Ok(())
        })
        .on_window_event(|w, e| {
            if let WindowEvent::CloseRequested { api, .. } = e {
                match w.hide() {
                    Ok(()) => api.prevent_close(),
                    Err(err) => eprintln!("Could not hide Station: {err}"),
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("run Telex Station");
}
