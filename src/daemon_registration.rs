//! Common interface to the per-user native demand registration.
#[derive(Debug)]
pub(super) struct Task {
    pub name: String,
    pub sid: String,
    pub executable: String,
    pub arguments: String,
    pub directory: String,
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
