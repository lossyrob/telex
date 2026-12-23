//! Demand-only LaunchAgent. The private plist is durable, the loaded job is
//! disposable across logout. No login scan path, overrides or terminal shell.
use super::registration::{Operation, State, Task};
use crate::platform_fs as fs;
use anyhow::{bail, ensure, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn domain() -> Result<String> {
    // SAFETY: no pointers, no preconditions.
    let (uid, real) = unsafe { (libc::geteuid(), libc::getuid()) };
    ensure!(uid != 0 && uid == real, "requires an unprivileged GUI user");
    Ok(format!("gui/{uid}"))
}

// Never include launchctl output in diagnostics. Even an unrelated inherited
// variable can contain credentials. Bound both time and captured output.
fn ctl(args: &[&str]) -> Result<Option<String>> {
    run_ctl(args).map_err(|error| {
        if error.is::<crate::daemon::DaemonError>() {
            error
        } else {
            super::refusal("task_inspection_failed", error).into()
        }
    })
}

fn command_failure(verb: &str, code: Option<i32>) -> crate::daemon::DaemonError {
    let reason = match (verb, code) {
        // launchctl's domain-not-found response, distinct from service-not-found (113).
        (_, Some(112)) => "activation_host_ineligible",
        (_, None) | ("bootstrap" | "kickstart", _) => "activation_unconfirmed",
        _ => "task_inspection_failed",
    };
    super::refusal(reason, format!("launchctl {verb} failed ({code:?})"))
}

fn run_ctl(args: &[&str]) -> Result<Option<String>> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let mut child = Command::new("/bin/launchctl")
        .env_clear()
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let result = (|| {
        let mut pipe = child.stdout.take().context("missing launchctl pipe")?;
        // SAFETY: the read end is uniquely held and remains open here.
        if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut bytes = Vec::new();
        let mut buf = [0; 8192];
        loop {
            if Instant::now() >= deadline {
                return Err(command_failure(args[0], None).into());
            }
            match pipe.read(&mut buf) {
                Ok(0) => {
                    if let Some(status) = child.try_wait()? {
                        // launchctl reports 113 for a missing service in an existing GUI domain.
                        if args[0] == "print" && status.code() == Some(113) {
                            return Ok(None);
                        }
                        if !status.success() {
                            return Err(command_failure(args[0], status.code()).into());
                        }
                        return Ok(Some(
                            String::from_utf8(bytes).context("invalid job description")?,
                        ));
                    }
                }
                Ok(n) => {
                    ensure!(bytes.len() + n <= 256 * 1024, "job description too large");
                    bytes.extend_from_slice(&buf[..n]);
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

pub(super) fn require_gui() -> Result<()> {
    ctl(&["print-disabled", &domain()?])?;
    Ok(())
}

impl Task {
    fn label(&self) -> String {
        format!("org.telex.{}", self.name)
    }
    fn path(&self) -> PathBuf {
        Path::new(&self.directory).join("managed-launchd.plist")
    }

    // Frozen bytes for launchd-gui-v1. An incompatible template must use a
    // different activation ID and explicit withdrawal and re-enrollment.
    fn definition(&self, enabled: bool) -> String {
        let label = self.label();
        let program = xml(&self.executable);
        let directory = xml(&self.directory);
        // Entry::task constructs these arguments from a checked hex ID.
        let args = self
            .arguments
            .split_ascii_whitespace()
            .map(|s| format!("<string>{}</string>", xml(s)))
            .collect::<String>();
        let disabled = if enabled { "false" } else { "true" };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>Disabled</key><{disabled}/>
<key>ProgramArguments</key><array><string>{program}</string>{args}</array>
<key>WorkingDirectory</key><string>{directory}</string>
<key>LimitLoadToSessionType</key><string>Aqua</string>
<key>ProcessType</key><string>Interactive</string>
<key>ThrottleInterval</key><integer>1</integer>
<key>AbandonProcessGroup</key><true/>
<key>EnvironmentVariables</key><dict><key>PATH</key><string>{PATH}</string></dict>
</dict></plist>
"#
        )
    }

    // The diagnostic format is not an API. Reject unrecognized shapes and
    // ambiguous fields, including a different job occupying the same label.
    fn verify_job(&self, job: &str, gui: &str, op: Operation) -> Result<Option<u32>> {
        let field = |key: &str| -> Result<Option<&str>> {
            let prefix = format!("\t{key} = ");
            let mut lines = job.lines().filter_map(|l| l.strip_prefix(&prefix));
            let value = lines.next();
            ensure!(lines.next().is_none(), "ambiguous launchd field");
            Ok(value)
        };
        let args = std::iter::once(self.executable.as_str())
            .chain(self.arguments.split_ascii_whitespace())
            .map(|s| format!("\t\t{s}\n"))
            .collect::<String>();
        ensure!(
            job.starts_with(&format!("{gui}/{} = {{\n", self.label()))
                && field("type")? == Some("LaunchAgent")
                && field("path")? == self.path().to_str()
                && field("program")? == Some(&self.executable)
                && field("working directory")? == Some(&self.directory)
                && field("arguments")? == Some("{")
                && job.contains(&format!("\targuments = {{\n{args}\t}}\n"))
                && field("domain")?.is_some_and(|s| s.starts_with(&format!("{gui} ["))),
            "loaded LaunchAgent identity differs from enrollment"
        );
        // After durable withdrawal, policy/reporting changes must not strand
        // a verified job. A label alone never authorizes bootout.
        if op == Operation::Disable {
            return Ok(None);
        }
        ensure!(
            field("minimum runtime")? == Some("1")
                && field("spawn type")? == Some("interactive (4)")
                && field("properties")? == Some("abandon process group | inferred program")
                && field("stdout path")?.is_none()
                && field("stderr path")?.is_none()
                && job
                    .split_once("\n\tenvironment = {\n")
                    .and_then(|(_, v)| v.split_once("\n\t}"))
                    .is_some_and(|(v, _)| v.lines().any(|l| l == format!("\t\tPATH => {PATH}"))),
            "effective LaunchAgent differs from enrollment"
        );
        Ok(field("pid")?.map(str::parse).transpose()?)
    }

    fn denied(&self, overrides: &str) -> Result<bool> {
        let label = format!("\"{}\"", self.label());
        let mut found = None;
        for line in overrides.lines().map(str::trim) {
            if let Some(value) = line.strip_prefix(&label) {
                found = match (found, value.trim()) {
                    (None, "=> disabled") => Some(true),
                    (None, "=> enabled") => Some(false),
                    _ => {
                        return Err(super::refusal(
                            "task_inspection_failed",
                            "ambiguous launchd override",
                        )
                        .into())
                    }
                };
            }
        }
        Ok(found.unwrap_or(false))
    }

    fn disk(&self) -> Result<State> {
        let path = self.path();
        if std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(State::Missing);
        }
        let bytes = fs::read_owner_only_file(&path, 65536)?;
        if bytes == self.definition(true).as_bytes() {
            Ok(State::Enabled)
        } else if bytes == self.definition(false).as_bytes() {
            Ok(State::Disabled)
        } else {
            bail!("LaunchAgent definition changed")
        }
    }

    fn loaded(&self, gui: &str, target: &str, op: Operation) -> Result<Option<Option<u32>>> {
        ctl(&["print", target])?
            .map(|job| {
                self.verify_job(&job, gui, op)
                    .map_err(|e| anyhow::Error::from(super::refusal("task_inspection_failed", e)))
            })
            .transpose()
    }

    pub(super) fn verify_self(&self) -> Result<()> {
        let gui = domain()?;
        let target = format!("{gui}/{}", self.label());
        ensure!(
            self.loaded(&gui, &target, Operation::Inspect)? == Some(Some(std::process::id())),
            "activation must originate from the enrolled LaunchAgent"
        );
        Ok(())
    }

    pub(super) fn apply(&self, op: Operation) -> Result<State> {
        let gui = domain()?;
        ensure!(
            self.sid == format!("uid:{}", &gui[4..]),
            "wrong LaunchAgent user"
        );
        let target = format!("{gui}/{}", self.label());
        let path = self.path();
        // Serialize demand with disable/removal without occupying the owner
        // election or transition lock during native calls. Inspection is pure.
        let _guard = if op == Operation::Inspect {
            None
        } else {
            let lock_path = Path::new(&self.directory).join("managed-launchd.lock");
            let deadline = Instant::now() + Duration::from_millis(500);
            Some(loop {
                match fs::try_acquire_owner_private_advisory_lock(&lock_path) {
                    Ok(lock) => break lock,
                    Err(fs::FsError::Io { source, .. })
                        if source.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => return Err(super::refusal("activation_unconfirmed", e).into()),
                }
            })
        };
        let state = self.disk()?;
        let overrides = ctl(&["print-disabled", &gui])?.context("missing GUI domain")?;
        let denied = self.denied(&overrides)?;
        let loaded = self.loaded(&gui, &target, op)?;
        if state == State::Missing {
            ensure!(loaded.is_none(), "orphan LaunchAgent");
        }
        match op {
            Operation::Inspect => {
                ensure!(
                    state != State::Disabled || loaded.is_none(),
                    "disabled LaunchAgent still loaded"
                );
                if denied && state == State::Enabled {
                    return Ok(State::Disabled);
                }
                return Ok(state);
            }
            Operation::CreateDisabled => {
                ensure!(
                    state == State::Missing && !denied,
                    "existing LaunchAgent registration"
                );
                fs::write_owner_only_file_exact(&path, self.definition(false).as_bytes())?;
            }
            Operation::Enable => {
                ensure!(
                    !denied && state == State::Disabled && loaded.is_none(),
                    "cannot enable changed or externally disabled LaunchAgent"
                );
                fs::replace_owner_only_file_atomic(&path, self.definition(true).as_bytes())?;
            }
            Operation::Run => {
                if denied || state == State::Disabled {
                    return Err(super::refusal("task_disabled", "LaunchAgent disabled").into());
                }
                ensure!(state == State::Enabled, "missing LaunchAgent");
                if loaded.is_none() {
                    ctl(&[
                        "bootstrap",
                        &gui,
                        path.to_str().context("invalid plist path")?,
                    ])?;
                    self.loaded(&gui, &target, op)?.ok_or_else(|| {
                        super::refusal("activation_unconfirmed", "bootstrap unconfirmed")
                    })?;
                }
                // Never kickstart -k. launchd coalesces demand on a running job.
                ctl(&["kickstart", &target])?;
            }
            Operation::Disable => {
                ensure!(state != State::Missing, "missing LaunchAgent");
                if loaded.is_some() {
                    ctl(&["bootout", &target])?;
                    ensure!(
                        self.loaded(&gui, &target, op)?.is_none(),
                        "LaunchAgent unload unconfirmed"
                    );
                }
                fs::replace_owner_only_file_atomic(&path, self.definition(false).as_bytes())?;
            }
            Operation::Remove => {
                ensure!(
                    loaded.is_none() && state != State::Enabled,
                    "disable the LaunchAgent first"
                );
                if state == State::Disabled {
                    std::fs::remove_file(&path)?;
                }
            }
        }
        self.disk()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_launchctl_errors_preserve_the_authority_boundary() {
        for (verb, code, want) in [
            ("print-disabled", Some(112), "activation_host_ineligible"),
            ("print", Some(1), "task_inspection_failed"),
            ("print", None, "activation_unconfirmed"),
            ("kickstart", Some(5), "activation_unconfirmed"),
        ] {
            assert!(matches!(command_failure(verb,code),
                crate::daemon::DaemonError::Managed { reason, .. } if reason == want));
        }
    }

    #[test]
    fn inspect_checks_the_loaded_action_independently_of_the_plist() {
        let task = Task {
            name: "Telex-test".into(),
            sid: "uid:501".into(),
            executable: "/private/A & B/telex".into(),
            directory: "/private/A & B".into(),
            arguments: "daemon activate abc".into(),
        };
        assert!(task
            .denied(r#""org.telex.Telex-test" => disabled"#)
            .unwrap());
        assert!(!task.denied(r#""org.telex.Telex-test" => enabled"#).unwrap());
        assert!(!task
            .denied(r#""org.telex.Telex-test-extra" => disabled"#)
            .unwrap());
        assert!(task.denied(r#""org.telex.Telex-test" => unknown"#).is_err());
        for invalid in [
            r#""org.telex.Telex-test" => true"#,
            r#""org.telex.Telex-test" => false"#,
            r#""org.telex.Telex-test" => enabled
"org.telex.Telex-test" => disabled"#,
        ] {
            let err = task.denied(invalid).unwrap_err();
            assert!(matches!(
                err.downcast_ref::<crate::daemon::DaemonError>(),
                Some(crate::daemon::DaemonError::Managed {
                    reason: "task_inspection_failed",
                    ..
                })
            ));
        }
        // Enrollment may outlive the CLI that authored the private plist.
        // Freeze the full v1 bytes, including argument boundaries and escaping.
        const ENABLED: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>org.telex.Telex-test</string>
<key>Disabled</key><false/>
<key>ProgramArguments</key><array><string>/private/A &amp; B/telex</string><string>daemon</string><string>activate</string><string>abc</string></array>
<key>WorkingDirectory</key><string>/private/A &amp; B</string>
<key>LimitLoadToSessionType</key><string>Aqua</string>
<key>ProcessType</key><string>Interactive</string>
<key>ThrottleInterval</key><integer>1</integer>
<key>AbandonProcessGroup</key><true/>
<key>EnvironmentVariables</key><dict><key>PATH</key><string>/usr/bin:/bin:/usr/sbin:/sbin</string></dict>
</dict></plist>
"#;
        assert_eq!(super::super::ACTIVATION_ID, "launchd-gui-v1");
        assert_eq!(task.definition(true), ENABLED);
        assert_eq!(
            task.definition(false),
            ENABLED.replace("<false/>", "<true/>")
        );
        let plist = task.definition(true);
        assert!(plist.contains("<string>/private/A &amp; B/telex</string>"));
        for key in [
            "RunAtLoad",
            "KeepAlive",
            "StartInterval",
            "StartCalendarInterval",
        ] {
            assert!(!plist.contains(key));
        }
        let job = "gui/501/org.telex.Telex-test = {\n\
            \tpath = /private/A & B/managed-launchd.plist\n\
            \ttype = LaunchAgent\n\
            \tprogram = /private/A & B/telex\n\
            \targuments = {\n\t\t/private/A & B/telex\n\t\tdaemon\n\t\tactivate\n\t\tabc\n\t}\n\
            \tworking directory = /private/A & B\n\
            \tenvironment = {\n\t\tPATH => /usr/bin:/bin:/usr/sbin:/sbin\n\t}\n\
            \tdomain = gui/501 [100016]\n\
            \tminimum runtime = 1\n\
            \tpid = 42\n\
            \tspawn type = interactive (4)\n\
            \tproperties = abandon process group | inferred program\n}\n";
        assert_eq!(
            task.verify_job(job, "gui/501", Operation::Inspect).unwrap(),
            Some(42)
        );
        task.verify_job(
            &job.replace("runtime = 1", "runtime = 10"),
            "gui/501",
            Operation::Disable,
        )
        .unwrap();
        assert!(task
            .verify_job(
                &job.replace("activate", "serve"),
                "gui/501",
                Operation::Disable
            )
            .is_err());
        for changed in [
            job.replace("gui/501", "gui/502"),
            job.replace("activate", "serve"),
            job.replace("inferred program", "keepalive | inferred program"),
            job.replace("pid = 42", "pid = 42\n\tpid = 43"),
            job.replace("program = /private", "program = /foreign"),
            job.replace("runtime = 1", "runtime = 10"),
            job.replace("/usr/bin:/bin", "/tmp:/bin"),
        ] {
            assert!(task
                .verify_job(&changed, "gui/501", Operation::Inspect)
                .is_err());
        }
    }
}
