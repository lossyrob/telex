//! Forward only the agent-facing verbs to the verified installation.

use crate::cli::Ctx;
use crate::output::{self, Format};
use crate::watcher_installation::Installation;
use anyhow::Result;
use clap::{Args, Subcommand};
use serde_json::json;
use std::path::PathBuf;
use tokio::process::Command;

#[derive(Args)]
pub struct WatcherArgs {
    /// Absolute installation record; defaults to <Telex home>/watcher/installation.json.
    #[arg(long, global = true)]
    record: Option<PathBuf>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Compare the selected and running builds without starting an owner.
    Inspect,
    /// Check a complete installed successor without switching or stopping the owner.
    Preflight {
        #[arg(long)]
        version: String,
    },
    /// Reconcile an interrupted managed switch to the already selected version.
    Recover,
    /// Reuse a ready managed owner or start it if authorized.
    Ensure,
    /// Register a watch. Managed installations start on demand and accept exact retries.
    Register { file: PathBuf },
    /// List watches. Use --all to include retired watches.
    List {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        active: bool,
        #[arg(long)]
        paused: bool,
    },
    /// Show one watch and its route.
    Show { id: String },
    /// Inspect the owner or one watch.
    Status { id: Option<String> },
    /// Show runtime or per-watch readiness.
    Health { id: Option<String> },
    /// Replace the registration while preserving committed detector state by default.
    Update {
        id: String,
        file: PathBuf,
        #[arg(long)]
        state_file: Option<PathBuf>,
    },
    /// Suspend one watch without forgetting its state.
    Pause { id: String },
    /// Resume a paused watch.
    Resume { id: String },
    /// Retire a single watch without stopping the shared owner.
    Remove { id: String },
    /// Inspect detector attempts and failure diagnostics.
    Attempts {
        id: String,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Inspect event sequences and delivery evidence.
    Events {
        id: String,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Show an unresolved send, if any.
    Pending { id: String },
}

impl Action {
    fn verb(&self) -> &'static str {
        match self {
            Self::Inspect => "inspect",
            Self::Preflight { .. } => "preflight",
            Self::Recover => "recover",
            Self::Ensure => "ensure",
            Self::Register { .. } => "register",
            Self::List { .. } => "list",
            Self::Show { .. } => "show",
            Self::Status { .. } => "status",
            Self::Health { .. } => "health",
            Self::Update { .. } => "update",
            Self::Pause { .. } => "pause",
            Self::Resume { .. } => "resume",
            Self::Remove { .. } => "remove",
            Self::Attempts { .. } => "attempts",
            Self::Events { .. } => "events",
            Self::Pending { .. } => "pending",
        }
    }

    fn forward(&self, command: &mut Command, installation: &Installation) {
        command.arg(self.verb());
        match self {
            Self::Inspect | Self::Preflight { .. } | Self::Recover => {}
            Self::Ensure => {
                command.arg("--record").arg(&installation.path);
            }
            Self::Register { file } => {
                command.arg("--").arg(file);
            }
            Self::List {
                all,
                active,
                paused,
            } => {
                for (set, flag) in [
                    (*all, "--all"),
                    (*active, "--active"),
                    (*paused, "--paused"),
                ] {
                    if set {
                        command.arg(flag);
                    }
                }
            }
            Self::Status { id } | Self::Health { id } => {
                if let Some(id) = id {
                    command.arg("--").arg(id);
                }
            }
            Self::Show { id }
            | Self::Pause { id }
            | Self::Resume { id }
            | Self::Remove { id }
            | Self::Pending { id } => {
                command.arg("--").arg(id);
            }
            Self::Update {
                id,
                file,
                state_file,
            } => {
                if let Some(path) = state_file {
                    command.arg("--state-file").arg(path);
                }
                command.arg("--").arg(id).arg(file);
            }
            Self::Attempts { id, limit } | Self::Events { id, limit } => {
                if let Some(limit) = limit {
                    command.arg("--limit").arg(limit.to_string());
                }
                command.arg("--").arg(id);
            }
        }
    }
}

pub async fn run(ctx: &Ctx, args: WatcherArgs) -> Result<i32> {
    let fail = |code: &str, message: &str| {
        let command = args.action.verb();
        output::emit(
            ctx.fmt,
            &json!({
                "schemaVersion":1,"command":command,"ok":false,
                "error":{"code":code,"message":message}
            }),
            || eprintln!("{command}: {code}: {message}"),
        );
        Ok(1)
    };
    let path = Installation::path(args.record.as_deref())?;
    if !path.is_absolute() {
        return fail("invalid-record-path", "use an absolute Watcher record path");
    }
    if std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return fail(
            "installation-absent",
            "no Watcher record here; check --record or ask the operator to bootstrap Watcher",
        );
    }
    if matches!(args.action, Action::Recover) {
        let Ok(result) = super::watcher_handoff::recover(&path).await else {
            return fail("recovery-unconfirmed", "verify the original record, handoff evidence, selected bundle and registry; do not create a replacement");
        };
        output::emit(
            ctx.fmt,
            &json!({
                "schemaVersion":1,"command":"recover","ok":true,
                "result":{"type":"recovery","value":result}
            }),
            || println!("verified Watcher handoff: {result}"),
        );
        return Ok(0);
    }
    let installation = match args.action {
        Action::Inspect => Installation::for_inspection(Some(&path)),
        _ => Installation::read(Some(&path)),
    };
    let Ok(installation) = installation else {
        return fail("installation-invalid", "verify the installation record, build selection and program pins; do not substitute another registry");
    };
    let record = &installation.record;
    if let Action::Preflight { version } = &args.action {
        if record.managed.is_none() {
            return fail(
                "externally-managed",
                "external installations require operator coordination",
            );
        }
        let plan = match super::watcher_handoff::preflight(&installation, version).await {
            Ok(plan) => plan,
            Err(error) => return fail("handoff-incompatible", &error.to_string()),
        };
        output::emit(
            ctx.fmt,
            &json!({
                "schemaVersion":1,"command":"preflight","ok":true,
                "result":{"type":"preflight","value":plan}
            }),
            || {
                println!(
                    "compatible candidate {} for registry {} revision {}; no changes made",
                    version, plan.state.summary.registry_id, plan.state.summary.registry_revision
                )
            },
        );
        return Ok(0);
    }
    let mut command = Command::new(&record.watcher_executable);
    command
        .arg("--registry")
        .arg(&record.watcher_registry)
        .arg("--install-root")
        .arg(&record.install_root);
    if ctx.fmt == Format::Json {
        command.arg("--json");
    }
    if matches!(args.action, Action::Ensure) && record.managed.is_none() {
        return fail(
            "externally-managed",
            "use the existing owner or ask its operator to start it",
        );
    }
    if record.managed.is_some() && !matches!(args.action, Action::Ensure | Action::Inspect) {
        command
            .arg("--managed-record")
            .arg(&installation.path)
            .arg("--expected-installation")
            .arg(&installation.fingerprint);
    }
    args.action.forward(&mut command, &installation);
    if matches!(args.action, Action::Inspect) {
        let management = if record.managed.is_some() {
            "managed"
        } else {
            "external"
        };
        let matches = record.check_selection().is_ok();
        if ctx.fmt == Format::Json {
            let Ok(result) = command.output().await else {
                return fail(
                    "watcher-launch-failed",
                    "cannot execute the verified Watcher; check its installation",
                );
            };
            let Ok(mut reply) = serde_json::from_slice::<serde_json::Value>(&result.stdout) else {
                return fail("inspection-unavailable", "the recorded Watcher did not return an inspection; check its version and installation");
            };
            if reply["result"]["type"] != "inspection" || !reply["result"]["value"].is_object() {
                return fail("inspection-unavailable", "use the recorded owner's status command or upgrade the installation to support inspection");
            }
            reply["result"]["value"]["installation"] = json!({
                "management":management,"selectionMatches":matches,
            });
            output::print_json(&reply);
            return Ok(result.status.code().unwrap_or(1));
        }
        println!("installation: {management} selectionMatches={matches}");
    }
    match command.spawn() {
        Ok(mut child) => match child.wait().await.ok().and_then(|status| status.code()) {
            Some(code) => Ok(code),
            None => fail(
                "outcome-unknown",
                "Watcher stopped without a result; inspect before retrying a mutation",
            ),
        },
        Err(_) => fail(
            "watcher-launch-failed",
            "cannot execute the verified Watcher; check its installation",
        ),
    }
}
