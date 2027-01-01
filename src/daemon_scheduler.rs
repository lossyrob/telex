//! Native adapter for a per-user demand task with optional sign-in recovery. The scheduler
//! owns activation only: never use its Running state as a readiness check.
use anyhow::{ensure, Context, Result};
use windows::core::{Interface, BSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, VARIANT_BOOL};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::TaskScheduler::*;
use windows::Win32::System::Variant::VARIANT;

#[derive(Debug, Clone)]
pub(super) struct Task {
    pub name: String,
    pub sid: String,
    pub executable: String,
    pub arguments: String,
    pub directory: String,
    pub recover_on_login: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Operation {
    Inspect,
    CreateDisabled,
    Enable,
    Run,
    Disable,
    Remove,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    Missing,
    Disabled,
    Enabled,
}

fn inspection_error(error: anyhow::Error) -> anyhow::Error {
    let Some(com) = error.downcast_ref::<windows::core::Error>() else {
        return error;
    };
    use windows::Win32::Foundation::{
        ERROR_SERVICE_NOT_ACTIVE, ERROR_TIMEOUT, SCHED_E_SERVICE_NOT_AVAILABLE,
        SCHED_E_SERVICE_NOT_RUNNING, SCHED_E_SERVICE_TOO_BUSY,
    };
    let transient = [
        ERROR_SERVICE_NOT_ACTIVE.to_hresult(),
        ERROR_TIMEOUT.to_hresult(),
        windows::core::HRESULT::from_win32(1726), // RPC_S_CALL_FAILED
        windows::core::HRESULT::from_win32(1722), // RPC_S_SERVER_UNAVAILABLE
        SCHED_E_SERVICE_NOT_AVAILABLE,
        SCHED_E_SERVICE_NOT_RUNNING,
        SCHED_E_SERVICE_TOO_BUSY,
    ]
    .contains(&com.code());
    super::refusal(
        if transient {
            "activation_unconfirmed"
        } else {
            "task_inspection_failed"
        },
        com,
    )
    .into()
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: established on this thread, after all interfaces drop.
        unsafe { CoUninitialize() }
    }
}

fn field<T: Default>(read: impl FnOnce(*mut T) -> windows::core::Result<()>) -> Result<T> {
    let mut value = T::default();
    read(&mut value)?;
    Ok(value)
}

impl Task {
    fn dacl(&self) -> String {
        format!("D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{})", self.sid)
    }

    fn verify_security(&self, owner: &BSTR, dacl: &BSTR) -> Result<()> {
        let descriptor = [&owner[..], &dacl[..]].concat();
        ensure!(
            crate::platform_fs::task_security_matches(&descriptor, &self.sid)?,
            "unexpected scheduled task owner or permissions"
        );
        Ok(())
    }

    fn matches_user(&self, value: BSTR) -> Result<bool> {
        // Task Scheduler can normalize a SID to an unqualified account name.
        // Compare the resolved user identity, never a display name.
        if value == self.sid.as_str() {
            return Ok(true);
        }
        Ok(crate::platform_fs::windows_account_sid(&String::from_utf16(&value)?)? == self.sid)
    }

    fn definition(&self, service: &ITaskService) -> Result<ITaskDefinition> {
        // SAFETY: these interfaces stay in the calling COM apartment; strings
        // are allocated BSTRs, not command lines evaluated by a shell.
        unsafe {
            let definition = service.NewTask(0)?;
            let principal = definition.Principal()?;
            principal.SetUserId(&BSTR::from(&self.sid))?;
            principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
            principal.SetRunLevel(TASK_RUNLEVEL_LUA)?;
            let settings = definition.Settings()?;
            settings.SetEnabled(false.into())?;
            settings.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;
            settings.SetPriority(5)?;
            settings.SetDisallowStartIfOnBatteries(false.into())?;
            settings.SetStopIfGoingOnBatteries(false.into())?;
            settings.SetRunOnlyIfIdle(false.into())?;
            settings.SetRunOnlyIfNetworkAvailable(false.into())?;
            settings.SetWakeToRun(false.into())?;
            settings.SetAllowDemandStart(true.into())?;
            settings.SetStartWhenAvailable(false.into())?;
            settings.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
            if self.recover_on_login {
                let trigger = definition.Triggers()?.Create(TASK_TRIGGER_LOGON)?;
                trigger.SetEnabled(true.into())?;
                trigger.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
                let logon: ILogonTrigger = trigger.cast()?;
                logon.SetUserId(&BSTR::from(&self.sid))?;
            }
            let action: IExecAction = definition.Actions()?.Create(TASK_ACTION_EXEC)?.cast()?;
            action.SetPath(&BSTR::from(&self.executable))?;
            action.SetArguments(&BSTR::from(&self.arguments))?;
            action.SetWorkingDirectory(&BSTR::from(&self.directory))?;
            Ok(definition)
        }
    }

    fn verify(&self, definition: &ITaskDefinition) -> Result<()> {
        // SAFETY: each out parameter is a correctly typed, initialized value.
        unsafe {
            let principal = definition.Principal()?;
            ensure!(
                self.matches_user(field(|p| principal.UserId(p))?)?
                    && field(|p| principal.LogonType(p))? == TASK_LOGON_INTERACTIVE_TOKEN
                    && field(|p| principal.RunLevel(p))? == TASK_RUNLEVEL_LUA,
                "scheduled task principal changed"
            );
            let actions = definition.Actions()?;
            ensure!(field(|p| actions.Count(p))? == 1, "unexpected task actions");
            let exec: IExecAction = actions.get_Item(1)?.cast()?;
            ensure!(
                field(|p| exec.Path(p))? == self.executable.as_str()
                    && field(|p| exec.Arguments(p))? == self.arguments.as_str()
                    && field(|p| exec.WorkingDirectory(p))? == self.directory.as_str(),
                "scheduled action changed"
            );
            let settings = definition.Settings()?;
            ensure!(
                field(|p| settings.MultipleInstances(p))? == TASK_INSTANCES_IGNORE_NEW
                    && field(|p| settings.Priority(p))? == 5
                    && field(|p| settings.ExecutionTimeLimit(p))? == "PT0S"
                    && field(|p| settings.RestartCount(p))? == 0
                    && field(|p| settings.AllowDemandStart(p))?.as_bool()
                    && !field(|p| settings.StartWhenAvailable(p))?.as_bool()
                    && !field(|p| settings.DisallowStartIfOnBatteries(p))?.as_bool()
                    && !field(|p| settings.StopIfGoingOnBatteries(p))?.as_bool()
                    && !field(|p| settings.RunOnlyIfIdle(p))?.as_bool()
                    && !field(|p| settings.RunOnlyIfNetworkAvailable(p))?.as_bool()
                    && !field(|p| settings.WakeToRun(p))?.as_bool(),
                "scheduled task limits or conditions changed"
            );
            let triggers = definition.Triggers()?;
            ensure!(
                field(|p| triggers.Count(p))? == i32::from(self.recover_on_login),
                "scheduled triggers differ from enrollment"
            );
            if self.recover_on_login {
                let trigger = triggers.get_Item(1)?;
                ensure!(
                    field(|p| trigger.Type(p))? == TASK_TRIGGER_LOGON,
                    "expected a user sign-in trigger"
                );
                let logon: ILogonTrigger = trigger.cast()?;
                let repeat = trigger.Repetition()?;
                let delay = field(|p| logon.Delay(p))?;
                ensure!(
                    field(|p| trigger.Enabled(p))?.as_bool()
                        && self.matches_user(field(|p| logon.UserId(p))?)?
                        && field(|p| trigger.StartBoundary(p))?.is_empty()
                        && field(|p| trigger.EndBoundary(p))?.is_empty()
                        && field(|p| trigger.ExecutionTimeLimit(p))? == "PT0S"
                        && (delay.is_empty() || delay == "PT0S")
                        && field(|p| repeat.Interval(p))?.is_empty()
                        && field(|p| repeat.Duration(p))?.is_empty()
                        && !field(|p| repeat.StopAtDurationEnd(p))?.as_bool(),
                    "scheduled sign-in recovery changed"
                );
            }
            Ok(())
        }
    }

    fn create(&self, service: &ITaskService, folder: &ITaskFolder) -> Result<()> {
        let def = self.definition(service)?;
        self.verify(&def)?;
        let name = BSTR::from(&self.name);
        let security = VARIANT::from(self.dacl().as_str());
        let mut registered = std::ptr::null_mut();
        // SAFETY: the generated wrapper discards success-with-warning HRESULTs
        // during registration. Use the very same ABI and
        // release the returned reference even on partial registration.
        let result = unsafe {
            let hr = (folder.vtable().RegisterTaskDefinition)(
                folder.as_raw(),
                name.as_ptr() as *mut _,
                def.as_raw(),
                TASK_CREATE.0 | TASK_DONT_ADD_PRINCIPAL_ACE.0,
                VARIANT::default(),
                VARIANT::default(),
                TASK_LOGON_INTERACTIVE_TOKEN,
                // Borrow the VARIANT for this call, like the generated wrapper.
                std::mem::transmute_copy(&security),
                &mut registered,
            );
            if !registered.is_null() {
                drop(IRegisteredTask::from_raw(registered));
            }
            hr
        };
        result
            .ok()
            .context("register a disabled, current-user task")?;
        ensure!(
            result.0 == 0,
            "partial scheduled task registration: {result:?}"
        );
        Ok(())
    }

    pub fn apply(&self, operation: Operation) -> Result<State> {
        let result = self.apply_native(operation);
        if matches!(operation, Operation::Inspect | Operation::Run) {
            result.map_err(inspection_error)
        } else {
            result
        }
    }

    fn apply_native(&self, operation: Operation) -> Result<State> {
        // SAFETY: synchronous, no cross-thread COM objects or await points.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let _apartment = Apartment;
            let service: ITaskService =
                CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            let empty = VARIANT::default();
            service.Connect(&empty, &empty, &empty, &empty)?;
            let folder = service.GetFolder(&BSTR::from("\\"))?;
            let name = BSTR::from(&self.name);
            if operation == Operation::CreateDisabled {
                self.create(&service, &folder)?;
            }
            let get = || -> Result<Option<IRegisteredTask>> {
                match folder.GetTask(&name) {
                    Ok(task) => {
                        use windows_sys::Win32::Security::{
                            DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
                        };
                        ensure!(
                            task.Path()? == format!("\\{}", self.name).as_str(),
                            "unexpected scheduled task path"
                        );
                        self.verify_security(
                            &task.GetSecurityDescriptor(OWNER_SECURITY_INFORMATION as i32)?,
                            &task.GetSecurityDescriptor(DACL_SECURITY_INFORMATION as i32)?,
                        )?;
                        self.verify(&task.Definition()?)?;
                        Ok(Some(task))
                    }
                    Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => Ok(None),
                    Err(e) => Err(e.into()),
                }
            };
            let Some(task) = get()? else {
                ensure!(
                    matches!(operation, Operation::Inspect | Operation::Remove),
                    "task missing"
                );
                return Ok(State::Missing);
            };
            let enabled = task.Enabled()?.as_bool();
            match operation {
                Operation::Inspect => {}
                Operation::CreateDisabled => ensure!(!enabled, "registration is not disabled"),
                Operation::Enable | Operation::Disable => {
                    let wanted = operation == Operation::Enable;
                    task.SetEnabled(VARIANT_BOOL::from(wanted))?;
                    let actual = get()?.context("task vanished")?.Enabled()?.as_bool();
                    ensure!(actual == wanted, "task enabled state not confirmed");
                    return Ok(if actual {
                        State::Enabled
                    } else {
                        State::Disabled
                    });
                }
                Operation::Run => {
                    if !enabled {
                        return Err(super::refusal(
                            "task_disabled",
                            "verified task disabled; do not retry demand",
                        )
                        .into());
                    }
                    // IgnoreNew may report either success or an already-running
                    // instance. Neither proves supervision of this generation.
                    if let Err(error) = task.Run(&empty) {
                        if error.code() != windows::Win32::Foundation::SCHED_E_ALREADY_RUNNING {
                            return Err(super::refusal("activation_unconfirmed", error).into());
                        }
                    }
                }
                Operation::Remove => {
                    ensure!(
                        !enabled && task.GetInstances(0)?.Count()? == 0,
                        "task not quiescent"
                    );
                    folder.DeleteTask(&name, 0)?;
                    ensure!(get()?.is_none(), "task deletion not confirmed");
                    return Ok(State::Missing);
                }
            }

            Ok(if enabled {
                State::Enabled
            } else {
                State::Disabled
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_security_accepts_equivalent_protected_grants_only() -> Result<()> {
        let task = Task {
            sid: "S-1-5-21-1-2-3-1001".into(),
            name: "in-memory-only".into(),
            executable: "telex.exe".into(),
            directory: "fixture".into(),
            arguments: "daemon activate fixture".into(),
            recover_on_login: false,
        };
        let owner = BSTR::from(format!("O:{}", task.sid));
        let observed = "D:PAI(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;S-1-5-21-1-2-3-1001)";
        task.verify_security(&owner, &BSTR::from(observed))?;
        task.verify_security(&owner, &BSTR::from(task.dacl()))?;
        task.verify_security(
            &owner,
            &BSTR::from(
                "D:P(A;;0x1f01ff;;;S-1-5-21-1-2-3-1001)(A;;FA;;;S-1-5-32-544)(A;;FA;;;S-1-5-18)",
            ),
        )?;
        assert!(task
            .verify_security(&BSTR::from("O:SY"), &BSTR::from(observed))
            .is_err());
        for altered in [
            observed.replace("PAI", "AI"),
            observed.replace("PAI", "PAR"),
            observed.replace("(A;;FA;;;SY)", "(A;ID;FA;;;SY)"),
            observed.replace("(A;;FA;;;BA)", ""),
            observed.replace(";;;BA)", ";;;SY)"),
            observed.replace("(A;;FA;;;BA)", "(D;;FA;;;BA)"),
            observed.replace(";;FA;;;SY", ";;GA;;;SY"),
            observed.replace(";;FA;;;S-1", ";;FR;;;S-1"),
            observed.replace("1001", "1002"),
            format!("{observed}(A;;FA;;;WD)"),
            format!("{observed}\0(A;;FA;;;WD)"),
            "D:P(not an ACE)".into(),
            "D:NO_ACCESS_CONTROL".into(),
            String::new(),
        ] {
            assert!(
                task.verify_security(&owner, &BSTR::from(&altered)).is_err(),
                "{altered}"
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "opt-in: creates and removes one disabled inert current-user task"]
    fn native_disabled_task_round_trip() -> Result<()> {
        use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION};
        crate::daemon::platform::require_interactive_user()?;
        let name = crate::daemon::random_token("Telex-ACL-fixture")?;
        let dir = crate::platform_fs::ensure_owner_private_dir(&std::env::temp_dir().join(&name))?;
        let task = Task {
            name,
            sid: crate::daemon::platform::current_user_identity()?,
            executable: dir
                .join("never-created.exe")
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .into(),
            directory: dir.to_string_lossy().trim_start_matches(r"\\?\").into(),
            arguments: "inert".into(),
            recover_on_login: false,
        };
        eprintln!("Disabled test task: {}", task.name);
        ensure!(
            task.apply(Operation::Inspect)? == State::Missing,
            "name in use"
        );
        // SAFETY: keep all COM references on this thread. Use the production
        // definition and registration, but read the actual descriptor before
        // comparing both verifiers. Never enable or run the action.
        let result = (|| -> Result<()> {
            unsafe {
                CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
                let _apartment = Apartment;
                let service: ITaskService =
                    CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
                let empty = VARIANT::default();
                service.Connect(&empty, &empty, &empty, &empty)?;
                let folder = service.GetFolder(&BSTR::from("\\"))?;
                task.create(&service, &folder)?;
                let registered = folder.GetTask(&BSTR::from(&task.name))?;
                ensure!(!registered.Enabled()?.as_bool(), "unexpected enabled task");
                let owner = registered.GetSecurityDescriptor(OWNER_SECURITY_INFORMATION as i32)?;
                let acl = registered.GetSecurityDescriptor(DACL_SECURITY_INFORMATION as i32)?;
                let rc1 = owner == BSTR::from(format!("O:{}", task.sid))
                    && acl == BSTR::from(task.dacl());
                let control = String::from_utf16(&acl)?;
                let rc2 = task.verify_security(&owner, &acl);
                eprintln!(
                    "DACL control: {}; RC1 accepted: {rc1}; RC2 accepted: {}",
                    control.split('(').next().unwrap_or_default(),
                    rc2.is_ok()
                );
                rc2?;
                task.verify(&registered.Definition()?)?;
                ensure!(
                    task.apply(Operation::Inspect)? == State::Disabled,
                    "task changed"
                );
            }
            Ok(())
        })();
        ensure!(
            task.apply(Operation::Remove)? == State::Missing,
            "task removal failed"
        );
        std::fs::remove_dir(dir)?;
        result
    }

    #[test]
    fn service_inspection_separates_unavailability_from_definition_drift() {
        use windows::Win32::Foundation::{E_ACCESSDENIED, SCHED_E_SERVICE_NOT_RUNNING};
        for (code, expected) in [
            (SCHED_E_SERVICE_NOT_RUNNING, "activation_unconfirmed"),
            (E_ACCESSDENIED, "task_inspection_failed"),
        ] {
            let error = inspection_error(windows::core::Error::from_hresult(code).into());
            assert!(matches!(error.downcast_ref::<crate::daemon::DaemonError>(),
                Some(crate::daemon::DaemonError::Managed { reason, .. }) if *reason == expected));
        }
        assert!(
            inspection_error(anyhow::anyhow!("scheduled action changed"))
                .downcast_ref::<crate::daemon::DaemonError>()
                .is_none()
        );
    }

    #[test]
    fn scheduled_action_round_trips_without_registration_and_rejects_drift() -> Result<()> {
        let task = Task {
            sid: crate::daemon::platform::current_user_identity()?,
            name: "in-memory-only".into(),
            executable: r"C:\Program Files\Telex\telex.exe".into(),
            directory: r"C:\Program Files\Telex".into(),
            arguments: "daemon activate fixture".into(),
            recover_on_login: false,
        };
        let owner = BSTR::from(format!("O:{}", task.sid));
        let acl = BSTR::from(task.dacl());
        task.verify_security(&owner, &acl)?;
        assert!(task.verify_security(&BSTR::from("O:SY"), &acl).is_err());
        let extra = BSTR::from(format!("{}(A;;FA;;;WD)", task.dacl()));
        assert!(task.verify_security(&owner, &extra).is_err());
        // SAFETY: this creates an in-memory definition only. No task folder
        // is opened and no registration or activation is performed.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let _apartment = Apartment;
            let service: ITaskService =
                CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            let empty = VARIANT::default();
            service.Connect(&empty, &empty, &empty, &empty)?;
            let def = task.definition(&service)?;
            let copy = service.NewTask(0)?;
            copy.SetXmlText(&field(|p| def.XmlText(p))?)?;
            task.verify(&copy)?;
            let login = Task {
                recover_on_login: true,
                ..task.clone()
            };
            assert!(login.verify(&copy).is_err());
            let proposed = login.definition(&service)?;
            let recovered = service.NewTask(0)?;
            recovered.SetXmlText(&field(|p| proposed.XmlText(p))?)?;
            login.verify(&recovered)?;
            assert!(task.verify(&recovered).is_err());
            let triggers = recovered.Triggers()?;
            let trigger = triggers.get_Item(1)?;
            let logon: ILogonTrigger = trigger.cast()?;
            trigger.SetEnabled(false.into())?;
            assert!(login.verify(&recovered).is_err());
            trigger.SetEnabled(true.into())?;
            logon.SetUserId(&BSTR::from("S-1-5-18"))?;
            assert!(login.verify(&recovered).is_err());
            logon.SetUserId(&BSTR::from(&task.sid))?;
            login.verify(&recovered)?;
            triggers.Create(TASK_TRIGGER_LOGON)?;
            assert!(login.verify(&recovered).is_err());
            triggers.Remove(&VARIANT::from(2))?;
            login.verify(&recovered)?;
            trigger.Repetition()?.SetInterval(&BSTR::from("PT5M"))?;
            assert!(login.verify(&recovered).is_err());
            triggers.Clear()?;
            triggers.Create(TASK_TRIGGER_TIME)?;
            assert!(login.verify(&recovered).is_err());
            copy.Settings()?.SetPriority(7)?;
            assert!(task.verify(&copy).is_err());
            copy.Settings()?.SetPriority(5)?;
            copy.Principal()?.SetRunLevel(TASK_RUNLEVEL_HIGHEST)?;
            assert!(task.verify(&copy).is_err());
            copy.Principal()?.SetRunLevel(TASK_RUNLEVEL_LUA)?;
            copy.Settings()?.SetStopIfGoingOnBatteries(true.into())?;
            assert!(task.verify(&copy).is_err());
            copy.Settings()?.SetStopIfGoingOnBatteries(false.into())?;
            task.verify(&copy)?;
            copy.Settings()?.SetAllowDemandStart(false.into())?;
            assert!(task.verify(&copy).is_err());
            copy.Settings()?.SetAllowDemandStart(true.into())?;
            for kind in [TASK_TRIGGER_LOGON, TASK_TRIGGER_TIME] {
                copy.Triggers()?.Create(kind)?;
                assert!(task.verify(&copy).is_err());
                copy.Triggers()?.Clear()?;
            }
            task.verify(&copy)?;
            copy.Actions()?
                .get_Item(1)?
                .cast::<IExecAction>()?
                .SetArguments(&BSTR::from("other"))?;
            assert!(task.verify(&copy).is_err());
        }
        Ok(())
    }
}
