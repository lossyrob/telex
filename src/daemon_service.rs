//! Windows enrollment and operator commands. The install-root index lets the
//! scheduler recover the exact client scope without inheriting a shell profile.
use super::scheduler::{Operation, State, Task};
use super::{active, directory, enrolled, fs, lock, read, save, supervise, transition, Enrollment};
use crate::cli::{Ctx, ServiceCmd};
use crate::daemon::{canonical_current_exe, platform, random_token, DaemonPaths};
use crate::daemon_bootstrap::{self as bootstrap, SelectionToken, SelectorAdmission};
use crate::output::emit;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const INDEX: &str = "managed-entry.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    home: PathBuf,
    config: PathBuf,
    run_dir: PathBuf,
    sid: String,
    entry: SelectionToken,
    first_tick: String,
    confirmed: bool,
}

fn action_path(path: &Path) -> Result<String> {
    let text = path.to_str().context("invalid task path")?;
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    ensure!(
        Path::new(text).is_absolute()
            && !text.starts_with(r"\\")
            && !text.contains(['%', '"', '\0'])
            && !text.contains("$(")
            && text.encode_utf16().count() < 260,
        "scheduled action requires an absolute local path without substitutions"
    );
    Ok(text.to_owned())
}

impl Entry {
    fn task(&self) -> Result<Task> {
        ensure!(
            self.id.len() == 64 && self.id.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid enrollment ID"
        );
        Ok(Task {
            name: format!("Telex-{}", self.id),
            sid: self.sid.clone(),
            executable: action_path(&self.entry.target_exe)?,
            directory: action_path(&self.entry.trusted_root)?,
            arguments: format!("daemon activate {}", self.id),
            first_tick: self.first_tick.clone(),
        })
    }

    fn load(root: &Path) -> Result<Self> {
        let root = bootstrap::validate_install_root_for_switch(root)?;
        let entry: Self =
            serde_json::from_slice(&fs::read_owner_only_file(&root.join(INDEX), 64 * 1024)?)?;
        ensure!(
            entry.entry.trusted_root == root
                && entry.sid == platform::current_user_identity()?
                && entry.config.is_absolute()
                && entry.home.is_absolute()
                && entry.run_dir.is_absolute(),
            "conflicting managed installation"
        );
        bootstrap::validate_exact_executable_authority(&entry.entry.target_exe)?;
        ensure!(
            bootstrap::file_identity(&entry.entry.target_exe)? == entry.entry.file_identity,
            "registered image changed"
        );
        Ok(entry)
    }

    fn verify_scope(&self, paths: &DaemonPaths, state: &Enrollment) -> Result<()> {
        ensure!(
            state.registration.as_ref() == Some(&self.id)
                && self.home == paths.singleton.config_root
                && self.config == state.config
                && self.run_dir == state.run_dir
                && self.entry.trusted_root == state.selection.trusted_root,
            "registration does not own this scope"
        );
        Ok(())
    }
}

pub(crate) fn prepare_entry() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 3 || args[0] != "daemon" || args[1] != "activate" {
        return Ok(());
    }
    let exe = canonical_current_exe()?;
    let root =
        crate::install::infer_install_root_from_exe(&exe).context("not an installed entry")?;
    let entry = Entry::load(&root)?;
    ensure!(
        args[2].to_str() == Some(entry.id.as_str()) && exe == entry.entry.target_exe,
        "wrong scheduled entry"
    );
    platform::require_interactive_user()?;
    for (name, _) in std::env::vars_os() {
        let key = name.to_string_lossy().to_ascii_uppercase();
        if key.starts_with("TELEX_") || key.starts_with("COPILOT_") {
            std::env::remove_var(name);
        }
    }
    std::env::set_var("TELEX_HOME", entry.home);
    std::env::set_var("TELEX_CONFIG", entry.config);
    std::env::set_var("TELEX_RUN_DIR", entry.run_dir);
    std::env::set_var(crate::install::INSTALL_ROOT_ENV, root);
    Ok(())
}

pub(super) fn verify_activation(paths: &DaemonPaths, id: &str) -> Result<()> {
    let state = read(paths)?;
    let entry = Entry::load(&state.selection.trusted_root)?;
    entry.verify_scope(paths, &state)?;
    ensure!(
        entry.confirmed && entry.id == id && canonical_current_exe()? == entry.entry.target_exe,
        "entry no longer matches registration"
    );
    ensure!(
        entry.task()?.apply(Operation::Inspect)? == State::Enabled,
        "task is missing or disabled"
    );
    Ok(())
}

pub(crate) async fn activate(id: &str) -> Result<()> {
    preview_only()?;
    platform::require_interactive_user()?;
    let paths = DaemonPaths::current()?;
    let state = read(&paths)?;
    ensure!(
        state.registration.as_deref() == Some(id),
        "unknown activation"
    );
    if !state.running || !state.enabled || state.exhausted {
        return Ok(());
    }
    supervise(state.generation, "managed", Some(id)).await?;
    Ok(())
}

pub(crate) fn reject_managed_switch(root: &Path) -> Result<()> {
    match std::fs::symlink_metadata(root.join(INDEX)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => bail!("managed runtime: selector changes and cleanup require coordinated handoff"),
    }
}

fn proposed(paths: &DaemonPaths, root: &Path) -> Result<Entry> {
    let pin = bootstrap::resolve_installed_current(root)?;
    ensure!(
        canonical_current_exe()? == pin.target_exe,
        "run the installed selected CLI"
    );
    let config = crate::profiles::config_path()?;
    ensure!(
        config.is_absolute(),
        "managed configuration must be absolute"
    );
    Ok(Entry {
        id: random_token("task")?[5..].to_owned(),
        home: paths.singleton.config_root.clone(),
        run_dir: paths.run_dir.clone(),
        config,
        entry: pin,
        sid: paths.singleton.user_identity.clone(),
        first_tick: (chrono::Utc::now() + chrono::Duration::minutes(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        confirmed: false,
    })
}

fn preview_only() -> Result<()> {
    ensure!(
        cfg!(debug_assertions),
        "managed activation is unavailable until coordinated upgrades are supported"
    );
    Ok(())
}

async fn install(paths: &DaemonPaths, root: &Path) -> Result<()> {
    preview_only()?;
    platform::require_interactive_user()?;
    let _selector = SelectorAdmission::exclusive_async(root.to_owned()).await?;
    reject_managed_switch(root)?;
    ensure!(
        !enrolled(paths)?,
        "enrollment already exists; inspect service status"
    );
    let mut entry = proposed(paths, root)?;
    let task = entry.task()?;
    // Hold the existing endpoint exclusion across the portable-to-managed
    // boundary. A live owner is never implicitly adopted or drained.
    let _endpoint = platform::Listener::bind(&paths.endpoint)?;
    let dir = fs::open_or_create_owner_private_dir(&directory(paths))?;
    let _lock = transition(paths)?;
    let state = Enrollment {
        version: 1,
        generation: 1,
        host: fs::host_id()?,
        scope: paths.singleton.material(),
        run_dir: paths.run_dir.clone(),
        config: entry.config.clone(),
        selection: entry.entry.clone(),
        running: false,
        enabled: false,
        exhausted: false,
        starts: 0,
        child: None,
        supervisor: None,
        permit: None,
        registration: Some(entry.id.clone()),
    };
    fs::write_owner_only_file_exact(&root.join(INDEX), &serde_json::to_vec(&entry)?)?;
    fs::write_owner_only_file_exact(&dir.join(super::RECORD), &serde_json::to_vec(&state)?)?;
    drop(_lock);
    confirm_registration(task.apply(Operation::CreateDisabled))?;
    entry.confirmed = true;
    fs::replace_owner_only_file_atomic(&root.join(INDEX), &serde_json::to_vec(&entry)?)?;
    Ok(())
}

fn confirm_registration(observed: Result<State>) -> Result<()> {
    let observed = observed.context(
        "registration unconfirmed; inspect service status and remove the incomplete enrollment",
    )?;
    ensure!(
        observed == State::Disabled,
        "registration not confirmed disabled"
    );
    Ok(())
}

fn change_intent(paths: &DaemonPaths, entry: &Entry, expected: u64, enabled: bool) -> Result<u64> {
    let _lock = transition(paths)?;
    let mut state = read(paths)?;
    entry.verify_scope(paths, &state)?;
    ensure!(
        state.generation == expected,
        "newer service intent superseded this request"
    );
    state.generation = state
        .generation
        .checked_add(1)
        .context("generation overflow")?;
    state.enabled = enabled;
    state.running = enabled;
    state.permit = None;
    state.starts = 0;
    state.exhausted = false;
    save(paths, &state)?;
    Ok(state.generation)
}

async fn wait_ready(paths: &DaemonPaths, generation: u64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let state = read(paths)?;
        active(&state, generation)?;
        if let Some((pid, start)) = state.supervisor {
            if crate::session_watch::capture_process_start_time(pid) == Some(start) {
                let policy = bootstrap::BootstrapPolicy::installed_current(
                    state.selection.trusted_root.clone(),
                )?;
                match crate::daemon::connect_existing_with_bootstrap("managed", &policy).await {
                    Ok(_) => {
                        active(&read(paths)?, generation)?;
                        return Ok(());
                    }
                    Err(crate::daemon::DaemonError::NotRunning(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        ensure!(
            Instant::now() < deadline,
            "startup unconfirmed; inspect service status"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn start(paths: &DaemonPaths, entry: &Entry, state: &Enrollment, enable: bool) -> Result<()> {
    preview_only()?;
    ensure!(
        entry.confirmed,
        "remove the incomplete enrollment before trying again"
    );
    platform::require_interactive_user()?;
    let task = entry.task()?;
    let observed = task.apply(Operation::Inspect)?;
    if enable && observed == State::Disabled {
        task.apply(Operation::Enable)?;
    } else {
        ensure!(
            observed == State::Enabled && (enable || state.enabled),
            "use service enable for a disabled registration"
        );
    }
    let generation = if state.running && !state.exhausted {
        state.generation
    } else {
        change_intent(paths, entry, state.generation, true)?
    };
    if !state.supervisor.is_some_and(|(pid, start)| {
        crate::session_watch::capture_process_start_time(pid) == Some(start)
    }) {
        task.apply(Operation::Run)?;
    }
    wait_ready(paths, generation).await
}

async fn remove(paths: &DaemonPaths, entry: &Entry) -> Result<()> {
    let root = &entry.entry.trusted_root;
    let _selector = SelectorAdmission::exclusive_async(root.clone()).await?;
    let _owner = lock(paths, "owner.lock")?;
    let _lock = transition(paths)?;
    let state = read(paths)?;
    entry.verify_scope(paths, &state)?;
    ensure!(
        !state.enabled && !state.running,
        "disable the service before removal"
    );
    let _endpoint = platform::Listener::bind(&paths.endpoint)?;
    ensure!(
        state
            .child
            .as_ref()
            .is_none_or(|c| crate::session_watch::process_exited_with_start_time(c.pid, c.started)),
        "daemon exit unconfirmed"
    );
    entry.task()?.apply(Operation::Remove)?;
    let dir = directory(paths);
    std::fs::remove_file(dir.join(super::RECORD))?;
    drop(_lock);
    drop(_owner);
    for name in ["owner.lock", "transition.lock"] {
        std::fs::remove_file(dir.join(name))?;
    }
    std::fs::remove_dir(&dir)?;
    std::fs::remove_file(root.join(INDEX))?;
    Ok(())
}

pub(crate) async fn run(ctx: &Ctx, cmd: ServiceCmd) -> Result<i32> {
    let paths = DaemonPaths::current()?;
    let layout = crate::install::current_layout()?;
    let root = bootstrap::validate_install_root_for_switch(&layout.root)?;
    match cmd {
        ServiceCmd::Preview => {
            let task = proposed(&paths, &root)?.task()?;
            emit(
                ctx.fmt,
                &json!({"executable":task.executable,"interactive":true,"recovery_seconds":60}),
                || {
                    println!(
                        "Current user at logon and once per minute: {}",
                        task.executable
                    );
                },
            );
            return Ok(0);
        }
        ServiceCmd::Install => install(&paths, &root).await?,
        _ => {
            let state = read(&paths)?;
            let entry = Entry::load(&root)?;
            entry.verify_scope(&paths, &state)?;
            match cmd {
                ServiceCmd::Enable | ServiceCmd::Start => {
                    start(&paths, &entry, &state, matches!(cmd, ServiceCmd::Enable)).await?
                }
                ServiceCmd::Stop => return crate::commands::daemon::stop_drain(ctx, 10_000).await,
                ServiceCmd::Disable => {
                    change_intent(&paths, &entry, state.generation, false)?;
                    let disabled = entry.task()?.apply(Operation::Disable);
                    let result = crate::commands::daemon::stop_drain(ctx, 10_000).await;
                    disabled?;
                    return result;
                }
                ServiceCmd::Remove {
                    restore_portable: true,
                } => remove(&paths, &entry).await?,
                ServiceCmd::Remove {
                    restore_portable: false,
                } => bail!("explicit --restore-portable required"),
                ServiceCmd::Status => {
                    let native = entry.task()?.apply(Operation::Inspect)?;
                    let managed = super::status(&paths)?;
                    let ready = match crate::daemon::connect_existing("managed").await {
                        Ok(_) => true,
                        Err(crate::daemon::DaemonError::NotRunning(_)) => false,
                        Err(e) => return Err(e.into()),
                    };
                    emit(
                        ctx.fmt,
                        &json!({"task":format!("{native:?}"),"managed":managed,"authenticated":ready}),
                        || {
                            println!("Task: {native:?}, requested running: {}, authenticated: {ready}, exhausted: {}",state.running,state.exhausted);
                        },
                    );
                    return Ok(0);
                }
                ServiceCmd::Install | ServiceCmd::Preview => unreachable!(),
            }
        }
    }
    emit(ctx.fmt, &json!({"success":true}), || {
        println!("Service operation confirmed")
    });
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_rejects_task_expansion_and_remote_paths() {
        for path in [
            r"\\host\share\telex.exe",
            r"C:\%TEMP%\telex.exe",
            r"C:\$(Arg0)\telex.exe",
            "telex.exe",
        ] {
            assert!(action_path(Path::new(path)).is_err(), "{path}");
        }
        assert_eq!(
            action_path(Path::new(r"\\?\C:\Private Lab\telex.exe")).unwrap(),
            r"C:\Private Lab\telex.exe"
        );
    }

    #[test]
    fn service_denial_or_partial_creation_is_not_enrollment() {
        for value in [
            Err(anyhow::anyhow!("access denied")),
            Ok(State::Missing),
            Ok(State::Enabled),
        ] {
            assert!(confirm_registration(value).is_err());
        }
        confirm_registration(Ok(State::Disabled)).unwrap();
    }
}
