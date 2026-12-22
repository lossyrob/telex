//! Read-only discovery. The owner supplies one consistent snapshot; the caller
//! inspects its own selector. Neither observation conveys lifecycle authority.

use crate::evidence::{Lifecycle, RuntimeDiagnostic, RuntimeHealth, RuntimeStatus, Watch};
use crate::presentation::{
    Envelope, ProjectedResult, PublicError, HEARTBEAT_STALE_AFTER_MS, OUTPUT_SCHEMA_VERSION,
};
use crate::transport::{self, TransportErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use telex::install;
use telex::watcher_installation::RegistrySummary;

/// Allowlist only: never transport raw registrations, state, or client errors.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Owner {
    pub(crate) registry_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) installation: Option<String>,
    pub(crate) runtime_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) handoff: Option<RegistrySummary>,
    pub(crate) pid: u32,
    watcher_version: String,
    pub(crate) build_id: String,
    management_protocol: u16,
    heartbeat_at: String,
    status: RuntimeStatus,
    production_ready: bool,
    registry_revision: u64,
    reconciled_registry_revision: Option<u64>,
    diagnostics: Vec<RuntimeDiagnostic>,
    active_watches: Vec<String>,
}

impl Owner {
    pub(crate) fn waiting_for_senders(&self) -> bool {
        self.state(chrono::Utc::now().timestamp_millis()) == "degraded"
            && !self.diagnostics.is_empty()
            && self.diagnostics.iter().all(|diagnostic| {
                matches!(
                    diagnostic,
                    RuntimeDiagnostic::SenderUnready
                        | RuntimeDiagnostic::PartialMembership
                        | RuntimeDiagnostic::MembershipReconciliationPending
                )
            })
    }

    pub(crate) fn reconciling(&self) -> bool {
        self.diagnostics
            .contains(&RuntimeDiagnostic::MembershipReconciliationPending)
            && self.state(chrono::Utc::now().timestamp_millis()) == "degraded"
    }

    pub(crate) fn snapshot(
        registry_id: String,
        installation: Option<String>,
        health: RuntimeHealth,
        watches: Vec<Watch>,
        requires_shared_observations: bool,
    ) -> Self {
        let handoff = installation.as_ref().map(|_| {
            summary(
                &registry_id,
                health.registry_revision,
                &watches,
                requires_shared_observations,
            )
        });
        Self {
            registry_id,
            installation,
            handoff,
            runtime_id: health.runtime_id,
            pid: health.pid,
            watcher_version: env!("CARGO_PKG_VERSION").into(),
            build_id: install::BUILD_ID.into(),
            management_protocol: transport::PROTOCOL_VERSION,
            heartbeat_at: health.heartbeat_at,
            status: health.status,
            production_ready: health.production_ready,
            registry_revision: health.registry_revision,
            reconciled_registry_revision: health.reconciled_registry_revision,
            diagnostics: health.diagnostics,
            active_watches: watches
                .into_iter()
                .filter(|watch| watch.lifecycle == Lifecycle::Active)
                .map(|watch| watch.id)
                .collect(),
        }
    }

    pub(crate) fn state(&self, now_ms: i64) -> &'static str {
        let age = chrono::DateTime::parse_from_rfc3339(&self.heartbeat_at)
            .ok()
            .map(|t| now_ms.saturating_sub(t.timestamp_millis()));
        if self.status != RuntimeStatus::Running
            || age.is_none_or(|age| !(0..=HEARTBEAT_STALE_AFTER_MS).contains(&age))
        {
            "stale"
        } else if !self.production_ready
            || self.reconciled_registry_revision != Some(self.registry_revision)
        {
            "degraded"
        } else {
            "healthy"
        }
    }
}

pub(crate) fn summary(
    id: &str,
    revision: u64,
    watches: &[Watch],
    requires_shared_observations: bool,
) -> RegistrySummary {
    RegistrySummary {
        requires_shared_observations,
        registry_id: id.into(),
        registry_revision: revision,
        active: watches
            .iter()
            .filter(|w| w.lifecycle == Lifecycle::Active)
            .count(),
        paused: watches
            .iter()
            .filter(|w| w.lifecycle == Lifecycle::Paused)
            .count(),
        pending: watches
            .iter()
            .filter(|w| w.pending_operation_id.is_some())
            .count(),
        in_flight: watches
            .iter()
            .filter(|w| w.running_attempt_id.is_some())
            .count(),
        profiles: watches
            .iter()
            .filter(|w| w.lifecycle != Lifecycle::Removed || w.pending_operation_id.is_some())
            .filter_map(|w| w.registration.as_ref().map(|r| r.backend_profile.clone()))
            .collect(),
    }
}

#[derive(Serialize)]
#[serde(
    tag = "state",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
enum Selection {
    NotRequested,
    Unselected,
    Invalid,
    TelexOnly { tag: String },
    Verified { tag: String, build_id: String },
}

fn selection(root: &Path) -> anyhow::Result<Selection> {
    let layout = install::layout_for_root(root);
    let Some(binary) = install::current_binary(&layout)? else {
        return Ok(Selection::Unselected);
    };
    let tag = install::active_tag_from_exe(&binary)
        .ok_or_else(|| anyhow::anyhow!("invalid selected path"))?;
    let manifest = install::read_manifest(&layout, &tag)?;
    anyhow::ensure!(manifest.tag == tag && binary.is_file(), "invalid selection");
    let Some(bundle) = manifest.bundle else {
        return Ok(Selection::TelexOnly { tag });
    };
    bundle.verify(&layout.versions_dir.join(&tag), &manifest.build_id, true)?;
    Ok(Selection::Verified {
        tag,
        build_id: manifest.build_id,
    })
}

pub(crate) enum Observation {
    Absent,
    Unowned,
    Owner(Box<Owner>),
}

pub(crate) async fn probe(registry: &Path) -> Result<Observation, TransportErrorCode> {
    match std::fs::symlink_metadata(registry) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Observation::Absent)
        }
        Err(_) => return Err(TransportErrorCode::Io),
        Ok(_) => {}
    }
    let Some(reply) = transport::inspect_owner(registry)
        .await
        .map_err(|error| error.code)?
    else {
        return Ok(Observation::Unowned);
    };
    decode_owner(reply).map(Box::new).map(Observation::Owner)
}

fn decode_owner(reply: Envelope) -> Result<Owner, TransportErrorCode> {
    let result = reply
        .result
        .filter(|r| reply.ok && reply.command == "inspect" && r.r#type == "owner")
        .ok_or(TransportErrorCode::IncompatibleResponse)?;
    // Drop additive fields before output, but never use a different protocol.
    let owner: Owner = serde_json::from_value(result.value)
        .map_err(|_| TransportErrorCode::IncompatibleResponse)?;
    if owner.management_protocol != transport::PROTOCOL_VERSION {
        return Err(TransportErrorCode::IncompatibleResponse);
    }
    Ok(owner)
}

pub async fn inspect(registry: &Path, install_root: Option<&Path>) -> Envelope {
    let selected = install_root.map_or(Selection::NotRequested, |root| {
        selection(root).unwrap_or(Selection::Invalid)
    });
    report(
        registry,
        selected,
        probe(registry).await,
        chrono::Utc::now().timestamp_millis(),
    )
}

fn report(
    registry: &Path,
    selected: Selection,
    probe: Result<Observation, TransportErrorCode>,
    now_ms: i64,
) -> Envelope {
    let (state, owner) = match &probe {
        Ok(Observation::Absent) => ("absent", None),
        Ok(Observation::Unowned) => ("unowned", None),
        Ok(Observation::Owner(owner)) => (owner.state(now_ms), Some(owner)),
        Err(TransportErrorCode::InvalidRequest | TransportErrorCode::IncompatibleResponse) => {
            ("incompatible", None)
        }
        Err(TransportErrorCode::Busy) => ("busy", None),
        Err(_) => ("unreachable", None),
    };
    let matches = match (&selected, owner) {
        (Selection::Verified { build_id, .. }, Some(owner))
            if owner.build_id != install::UNKNOWN_BUILD_ID =>
        {
            Some(*build_id == owner.build_id)
        }
        _ => None,
    };
    let next = match state {
        "absent" => "Check the registry path and installation record before initializing anything.",
        "unowned" => "No owner lock observed. Verify the registry and follow the operator's approved startup procedure.",
        "busy" => "Management is busy. Retry shortly. Do not start a replacement.",
        "unreachable" => "Retry inspection and check the owner logs. Do not start a replacement.",
        "incompatible" => "Use the owner's matching management client. Do not replace the owner.",
        "stale" => "Check the owner heartbeat and system clock before taking action.",
        "degraded" => "Check health and per-watch status for reconciliation or sender failures.",
        _ if matches!(selected, Selection::Invalid) => {
            "Verify the selected installation with telex version before comparing builds."
        }
        _ if matches == Some(false) => {
            "Builds differ. Confirm the operator's pin or cutover plan; do not restart the owner."
        }
        _ => "Use list or show on this registry. Leave process control to its operator.",
    };
    let result = ProjectedResult {
        r#type: "inspection".into(),
        value: json!({
            "registry":registry.to_string_lossy(),
            "state":state,
            "management":owner.map(|o| if o.installation.is_some() { "managed" } else { "external" }),
            "owner":owner,
            "selected":selected,
            "buildMatches":matches,
            "nextStep":next,
        }),
    };
    let error = match probe {
        Err(code) => Some(PublicError {
            code: code.as_str().into(),
            message: "could not inspect the owner".into(),
        }),
        _ if matches!(selected, Selection::Invalid) => Some(PublicError {
            code: "invalid-selection".into(),
            message: "could not verify the selected installation; check telex version".into(),
        }),
        _ => None,
    };
    Envelope {
        schema_version: OUTPUT_SCHEMA_VERSION,
        command: "inspect".into(),
        ok: error.is_none(),
        result: Some(result),
        error,
    }
}

pub(crate) fn human(value: &Value) -> Vec<String> {
    let display = |field: &Value| match field.as_str() {
        Some(text) if !text.chars().any(char::is_control) => text.to_owned(),
        _ => field.to_string(),
    };
    let selected = &value["selected"];
    let mut lines = vec![format!(
        "{} registry={}",
        value["state"].as_str().unwrap_or("unknown"),
        display(&value["registry"])
    )];
    let mut summary = format!("selected: {}", display(&selected["state"]));
    if let Some(tag) = selected.get("tag") {
        summary.push_str(&format!(" tag={}", display(tag)));
    }
    if let Some(build) = selected.get("buildId") {
        summary.push_str(&format!(" build={}", display(build)));
    }
    lines.push(summary);
    let owner = &value["owner"];
    if !owner.is_null() {
        lines.push(format!(
            "owner: {} pid={} management={} registryId={} Watcher={} build={} buildMatches={}",
            display(&owner["runtimeId"]),
            owner["pid"],
            display(&value["management"]),
            display(&owner["registryId"]),
            display(&owner["watcherVersion"]),
            display(&owner["buildId"]),
            value["buildMatches"]
        ));
        lines.push(format!(
            "heartbeat={} ready={} diagnostics={} active watches={}",
            display(&owner["heartbeatAt"]),
            owner["productionReady"],
            owner["diagnostics"],
            owner["activeWatches"]
        ));
    }
    if let Some(next) = value["nextStep"].as_str() {
        lines.push(next.into());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspection_distinguishes_stale_incompatible_and_uncertain_owners() {
        let registry = Path::new("registry.sqlite");
        let corpus: Value =
            serde_json::from_str(include_str!("../tests/fixtures/evidence-v2.json")).unwrap();
        let mut health: RuntimeHealth = serde_json::from_value(corpus["runtime"].clone()).unwrap();
        health.heartbeat_at = "1970-01-01T00:00:00Z".into();
        health.status = RuntimeStatus::Running;
        health.production_ready = true;
        health.reconciled_registry_revision = Some(health.registry_revision);
        let owner = Owner::snapshot("registry".into(), None, health, vec![], false);
        assert_eq!(owner.state(HEARTBEAT_STALE_AFTER_MS), "healthy");
        assert_eq!(owner.state(HEARTBEAT_STALE_AFTER_MS + 1), "stale");
        let mut reply = Envelope::from_response(
            "inspect",
            &crate::management::Response::Owner(owner),
            None,
            0,
        );
        reply.result.as_mut().unwrap().value["futureField"] = json!("never echo this");
        let decoded = decode_owner(reply).unwrap();
        assert!(serde_json::to_value(decoded)
            .unwrap()
            .get("futureField")
            .is_none());
        for (code, state) in [
            (TransportErrorCode::OutcomeUnknown, "unreachable"),
            (TransportErrorCode::RuntimeNotRunning, "unreachable"),
            (TransportErrorCode::InvalidRequest, "incompatible"),
            (TransportErrorCode::IncompatibleResponse, "incompatible"),
            (TransportErrorCode::Timeout, "unreachable"),
            (TransportErrorCode::Busy, "busy"),
        ] {
            let envelope = report(registry, Selection::NotRequested, Err(code), 0);
            assert!(!envelope.ok);
            assert_eq!(envelope.error.unwrap().code, code.as_str());
            let value = envelope.result.unwrap().value;
            assert_eq!(value["state"], state);
            assert!(value["owner"].is_null());
            assert!(value["nextStep"].as_str().unwrap().contains("Do not"));
        }
    }
}
