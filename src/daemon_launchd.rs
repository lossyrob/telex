//! No native registration until the launchd adapter is qualified.
use anyhow::Result;

use super::registration::{Operation, State, Task};

impl Task {
    pub(super) fn apply(&self, _operation: Operation) -> Result<State> {
        anyhow::bail!(
            "macOS registration is not available for {} ({} in {}, {})",
            self.name,
            self.sid,
            self.directory,
            self.arguments
        )
    }
}
