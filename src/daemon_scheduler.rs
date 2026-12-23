//! Native adapter for the two triggers of one per-user task. The scheduler
//! owns activation only: never use its Running state as a readiness check.
use anyhow::{ensure, Context, Result};
use windows::core::{Interface, BSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, VARIANT_BOOL};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::TaskScheduler::*;
use windows::Win32::System::Variant::VARIANT;

#[derive(Debug)]
pub(super) struct Task {
    pub name: String,
    pub sid: String,
    pub executable: String,
    pub arguments: String,
    pub directory: String,
    pub first_tick: String,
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
        ensure!(
            owner == &BSTR::from(format!("O:{}", self.sid)) && dacl == &BSTR::from(self.dacl()),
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
            settings.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
            let triggers = definition.Triggers()?;
            let login = triggers.Create(TASK_TRIGGER_LOGON)?;
            login
                .cast::<ILogonTrigger>()?
                .SetUserId(&BSTR::from(&self.sid))?;
            login.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
            login.SetEnabled(true.into())?;
            // A separate timer is needed even when enrollment happens after
            // logon. Native RestartOnFailure did not retry actual action exits.
            let tick = triggers.Create(TASK_TRIGGER_TIME)?;
            tick.SetStartBoundary(&BSTR::from(&self.first_tick))?;
            tick.Repetition()?.SetInterval(&BSTR::from("PT1M"))?;
            tick.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
            tick.SetEnabled(true.into())?;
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
                    && !field(|p| settings.DisallowStartIfOnBatteries(p))?.as_bool()
                    && !field(|p| settings.StopIfGoingOnBatteries(p))?.as_bool()
                    && !field(|p| settings.RunOnlyIfIdle(p))?.as_bool()
                    && !field(|p| settings.RunOnlyIfNetworkAvailable(p))?.as_bool()
                    && !field(|p| settings.WakeToRun(p))?.as_bool(),
                "scheduled task limits or conditions changed"
            );
            let triggers = definition.Triggers()?;
            ensure!(
                field(|p| triggers.Count(p))? == 2,
                "missing or extra trigger"
            );
            let login = triggers.get_Item(1)?;
            let tick = triggers.get_Item(2)?;
            for trigger in [&login, &tick] {
                ensure!(
                    field(|p| trigger.Enabled(p))?.as_bool()
                        && field(|p| trigger.ExecutionTimeLimit(p))? == "PT0S"
                        && field(|p| trigger.EndBoundary(p))?.is_empty(),
                    "scheduled trigger disabled, expired or time limited"
                );
            }
            let user: ILogonTrigger = login.cast()?;
            let timer: ITimeTrigger = tick.cast()?;
            let repeat = tick.Repetition()?;
            ensure!(
                self.matches_user(field(|p| user.UserId(p))?)?
                    && field(|p| user.Delay(p))?.is_empty()
                    && field(|p| login.StartBoundary(p))?.is_empty()
                    && field(|p| login.Repetition()?.Interval(p))?.is_empty()
                    && field(|p| timer.RandomDelay(p))?.is_empty()
                    && field(|p| tick.Type(p))? == TASK_TRIGGER_TIME
                    && field(|p| repeat.Interval(p))? == "PT1M"
                    && field(|p| repeat.Duration(p))?.is_empty()
                    && !field(|p| repeat.StopAtDurationEnd(p))?.as_bool()
                    && field(|p| tick.StartBoundary(p))? == self.first_tick.as_str(),
                "scheduled login or recovery trigger changed"
            );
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
        // (including SCHED_S_SOME_TRIGGERS_FAILED). Use the very same ABI and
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
                    ensure!(enabled, "task disabled; explicitly enable it first");
                    // IgnoreNew may report either success or an already-running
                    // instance. Neither proves supervision of this generation.
                    if let Err(error) = task.Run(&empty) {
                        if error.code() != windows::Win32::Foundation::SCHED_E_ALREADY_RUNNING {
                            return Err(error.into());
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
    fn scheduled_action_round_trips_without_registration_and_rejects_drift() -> Result<()> {
        let task = Task {
            sid: crate::daemon::platform::current_user_identity()?,
            name: "in-memory-only".into(),
            executable: r"C:\Program Files\Telex\telex.exe".into(),
            directory: r"C:\Program Files\Telex".into(),
            arguments: "daemon activate fixture".into(),
            first_tick: "2030-02-01T00:00:00Z".into(),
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
            copy.Triggers()?.get_Item(2)?.SetEnabled(false.into())?;
            assert!(task.verify(&copy).is_err());
            copy.Triggers()?.get_Item(2)?.SetEnabled(true.into())?;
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
