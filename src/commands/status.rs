use anyhow::Result;
use std::collections::BTreeMap;

use crate::cli::Ctx;
use crate::daemon_ipc::{DaemonStatus, MemberStatus, Request, Response, ERROR_UNAUTHORIZED};
use crate::identity::optional_session_id;
use crate::output::emit;

pub async fn run(ctx: &Ctx) -> Result<i32> {
    let (name, profile) = ctx.resolved()?;
    let backend = ctx.backend().await?;
    let store_key = ctx.store_key()?;
    let caps = backend.capabilities();
    let version = crate::install::version_info(None)?;
    let mut info = serde_json::json!({
        "version": version,
        "backend": name,
        "kind": backend.kind(),
        "target": profile.target(),
        "default_address": ctx.cfg.default_address,
        "liveness_window_secs": ctx.cfg.liveness_window_secs,
        "capabilities": {
            "durable": caps.durable,
            "push": caps.push,
            "lease": caps.lease,
        },
    });

    let mut daemon_status_unavailable = false;
    if let Some(addr) = ctx.address.clone() {
        let occ = backend
            .occupancy(&addr, ctx.cfg.liveness_window_secs)
            .await?;
        let lease = backend.get_lease(&addr).await?;
        info["last_handoff"] = serde_json::to_value(backend.last_handoff(&addr).await?)?;
        let daemon_status = daemon_detail(ctx).await?;
        daemon_status_unavailable = daemon_status.is_none();
        info["daemon_status_available"] = serde_json::json!(!daemon_status_unavailable);
        info["daemon_host_contained"] = serde_json::json!(daemon_status
            .as_ref()
            .and_then(|status| status.daemon_host_contained));
        let daemon_members = daemon_status
            .as_ref()
            .map(|status| {
                status
                    .members
                    .iter()
                    .filter(|member| {
                        member.store_key == store_key && member.address == addr && !member.idle
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let live_waiters = daemon_status
            .as_ref()
            .map(|status| {
                status
                    .live_waiters
                    .iter()
                    .filter(|waiter| waiter.store_key == store_key && waiter.address == addr)
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let also_active_on = daemon_status
            .as_ref()
            .map(|status| alternate_backend_activity(status, &store_key, &addr))
            .unwrap_or_default();
        let current_session_id = optional_session_id(None);
        let foreign_members: Vec<_> = daemon_members
            .iter()
            .filter(|member| {
                current_session_id
                    .as_ref()
                    .is_none_or(|session_id| member.session_id != *session_id)
            })
            .cloned()
            .collect();
        let daemon_member_present = !daemon_members.is_empty();
        info["address"] = serde_json::json!(addr);
        info["occupancy"] = serde_json::to_value(&occ)?;
        info["durable_lease_live"] = serde_json::json!(occ.occupied);
        info["daemon_member_present"] = serde_json::json!(daemon_member_present);
        project_attendance(&mut info, occ.occupied, lease.as_ref(), &daemon_members);
        info["lease"] = serde_json::to_value(&lease)?;
        info["daemon_members"] = serde_json::to_value(&daemon_members)?;
        info["foreign_members"] = serde_json::to_value(&foreign_members)?;
        info["live_waiters"] = serde_json::to_value(&live_waiters)?;
        info["also_active_on"] = serde_json::to_value(&also_active_on)?;
        // Station-intent rows for this address (issue #106 / ADR 0052), including **intent-only**
        // rows with no member — which is exactly the degraded state a daemon replacement leaves
        // behind and the one a member-only projection cannot show.
        let station_intents: Vec<_> = daemon_status
            .as_ref()
            .map(|status| {
                status
                    .intents
                    .iter()
                    .filter(|intent| intent.store_key == store_key && intent.address == addr)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        info["station_intents"] = serde_json::to_value(&station_intents)?;
        info["station_intent_index_as_of_ms"] = serde_json::json!(daemon_status
            .as_ref()
            .and_then(|status| status.intent_index_as_of_ms));
        // The three issue-named conditions, derived once so a reader does not have to.
        info["live_intent_missing_member"] = serde_json::json!(station_intents
            .iter()
            .any(|intent| !intent.has_member && intent.state.is_recoverable()));
        info["intent_protocol_incompatible"] =
            serde_json::json!(station_intents.iter().any(|intent| matches!(
                intent.state,
                crate::daemon_ipc::IntentRecoveryState::Incompatible
                    | crate::daemon_ipc::IntentRecoveryState::LegacyProducer
            )));
        if daemon_members.is_empty() && !also_active_on.is_empty() {
            info["backend_warning"] = serde_json::json!(
                "address has live station activity on another backend/store; current backend may be wrong"
            );
        }
    }

    emit(ctx.fmt, &info, || {
        println!("telex   {}", env!("CARGO_PKG_VERSION"));
        if let Some(error) = info["version"]["install"]["bundle_verification_error"].as_str() {
            println!("warning bundled Watcher unavailable: {error}");
        }
        if let Some(current) = info
            .get("version")
            .and_then(|v| v.get("install"))
            .and_then(|v| v.get("current_tag"))
            .and_then(|v| v.as_str())
        {
            println!("current {current}");
        }
        println!("backend  {} ({})", name, backend.kind());
        println!("target   {}", profile.target());
        if info["daemon_host_contained"] == true {
            println!("{}", crate::daemon::HOST_CONTAINMENT_WARNING);
        }
        println!(
            "address  {}",
            ctx.address.clone().unwrap_or_else(|| "(none)".into())
        );
        if let Some(occ) = info.get("occupancy") {
            println!(
                "occupied {}  (age {:.1}s)",
                occ["occupied"], occ["age_secs"]
            );
        }
        if let Some(line) = daemon_members_line(daemon_status_unavailable, &info) {
            println!("{line}");
        }
        if let Some(binding) = info["session_binding"].as_str() {
            println!("session_binding {binding}");
        }
        if let Some(note) = info["attendance_note"].as_str() {
            println!("attendance {note}");
        }
        if let Some(handoff) = info["last_handoff"].as_object() {
            println!(
                "last_handoff {} -> {} epoch={} at_ms={}",
                handoff["old_instance"],
                handoff["new_instance"],
                handoff["lease_epoch"],
                handoff["at_ms"]
            );
        }
        if let Some(intents) = info.get("station_intents").and_then(|v| v.as_array()) {
            for intent in intents {
                let state = intent
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let has_member = intent
                    .get("has_member")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let failure = intent
                    .get("failure_code")
                    .and_then(|v| v.as_str())
                    .map(|code| format!(" cause={code}"))
                    .unwrap_or_default();
                let next = intent
                    .get("next_attempt_ms")
                    .and_then(|v| v.as_i64())
                    .map(|ms| format!(" next_attempt_ms={ms}"))
                    .unwrap_or_default();
                println!(
                    "station_intent {state} member={has_member} attempts={}{failure}{next}",
                    intent
                        .get("attempts")
                        .and_then(|v| v.as_u64())
                        .unwrap_or_default()
                );
            }
        }
        for note in push_intent_notes(&info) {
            println!("{note}");
        }
        if info
            .get("member_missing_live_producer")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            println!(
                "station_intent WARNING member_missing_live_producer: push is registered but the producer has gone quiet"
            );
        }
        if info
            .get("daemon_member_present")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            && !info
                .get("durable_lease_live")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        {
            println!("daemon_member present but durable lease is not live");
        }
        if let Some(health) = info.get("station_health").and_then(|v| v.as_str()) {
            let pending = info
                .get("pending_unconsumed_count")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "null".to_string());
            let push = if info
                .get("push_registered")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                format!(
                    " push={}",
                    info.get("push_delivery")
                        .and_then(|v| v.as_str())
                        .unwrap_or("registered")
                )
            } else {
                String::new()
            };
            println!(
                "station_health {} mode={} pending={}{}{}",
                health,
                info.get("delivery_mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown"),
                pending,
                push,
                if info
                    .get("deaf_warn")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    " DEAF"
                } else {
                    ""
                }
            );
        }
        if let Some(foreign) = info.get("foreign_members").and_then(|v| v.as_array()) {
            if !foreign.is_empty() {
                println!("foreign_sessions {}", foreign.len());
            }
        }
        if !daemon_status_unavailable {
            if let Some(waiters) = info.get("live_waiters").and_then(|v| v.as_array()) {
                println!("live_waiters {}", waiters.len());
            }
        }
        if let Some(warning) = info.get("backend_warning").and_then(|v| v.as_str()) {
            println!("warning  {warning}");
        }
    });
    Ok(0)
}

pub(super) fn project_attendance(
    info: &mut serde_json::Value,
    occupied: bool,
    lease: Option<&crate::model::LeaseRow>,
    members: &[MemberStatus],
) {
    info["daemon_observation_scope"] = serde_json::json!("local-daemon-selected-store");
    let current = members.iter().find(|m| {
        lease.is_some_and(|l| {
            l.owner_instance_id.as_deref() == Some(m.owner_instance_id.as_str())
                && l.lease_epoch == Some(m.lease_epoch)
        })
    });
    info["session_binding"] = serde_json::json!(if !occupied {
        "inactive"
    } else {
        current.map_or("unknown", MemberStatus::session_binding)
    });
    if occupied && current.is_none() {
        info["attendance_note"] = serde_json::json!(
            "durable lease is live; its owner is not visible in this local daemon/store snapshot; remote membership and push health are unknown, not absent"
        );
    }
    info["member_missing_live_producer"] = serde_json::json!(current
        .is_some_and(|m| m.push_registered
            && m.push_delivery == crate::daemon_ipc::PushDeliveryHealth::StaleAccepted));
    if let Some(m) = current {
        info["station_health"] = serde_json::json!(m.station_health);
        info["scheduled_check"] = serde_json::json!(m.scheduled_check);
        info["delivery_mode"] = serde_json::json!(m.delivery_mode);
        info["health_detail"] = serde_json::json!(m.health_detail);
        info["pending_unconsumed_count"] = serde_json::json!(m.pending_unconsumed_count);
        info["live_waiters_count"] = serde_json::json!(m.live_waiters_count);
        info["unattended_since_ms"] = serde_json::json!(m.unattended_since_ms);
        info["unattended_for_ms"] = serde_json::json!(m.unattended_for_ms);
        info["deaf_since_ms"] = serde_json::json!(m.deaf_since_ms);
        info["deaf_for_ms"] = serde_json::json!(m.deaf_for_ms);
        info["deaf_warn"] = serde_json::json!(m.deaf_warn);
        info["push_registered"] = serde_json::json!(m.push_registered);
        info["push_delivery"] = serde_json::json!(m.push_delivery);
        info["push_wake_on_cc"] = serde_json::json!(m.push_wake_on_cc);
        info["push_deferred_count"] = serde_json::json!(m.push_deferred_count);
        info["push_suppressed_count"] = serde_json::json!(m.push_suppressed_count);
        info["watch_pids"] = serde_json::json!(m.watch_pids);
        info["last_waiter_outcome"] = serde_json::json!(m.last_waiter_outcome);
        info["last_waiter_exit_code"] = serde_json::json!(m.last_waiter_exit_code);
        info["last_waiter_detail"] = serde_json::json!(m.last_waiter_detail);
        info["last_waiter_pid"] = serde_json::json!(m.last_waiter_pid);
    }
}

fn daemon_members_line(
    daemon_status_unavailable: bool,
    info: &serde_json::Value,
) -> Option<String> {
    if daemon_status_unavailable {
        return Some(
            "daemon_members unknown (daemon status unavailable; push attendance could not be verified)"
                .to_string(),
        );
    }
    info["daemon_members"]
        .as_array()
        .map(|members| format!("daemon_members {}", members.len()))
}

fn push_intent_notes(info: &serde_json::Value) -> impl Iterator<Item = &'static str> {
    [
        (info["live_intent_missing_member"].as_bool() == Some(true)).then_some(
            "station_intent WARNING live_intent_missing_member: a recorded push intent has no member in this snapshot",
        ),
        (info["intent_protocol_incompatible"].as_bool() == Some(true)).then_some(
            "station_intent WARNING intent_protocol_incompatible: this daemon cannot reconcile the recorded intent",
        ),
    ]
    .into_iter()
    .flatten()
}

fn alternate_backend_activity(
    status: &DaemonStatus,
    selected_store_key: &str,
    address: &str,
) -> Vec<serde_json::Value> {
    let names = store_key_backend_names();
    status
        .members
        .iter()
        .filter(|member| {
            member.address == address && !member.idle && member.store_key != selected_store_key
        })
        .map(|member| {
            serde_json::json!({
                "store_key": member.store_key,
                "backend": names.get(&member.store_key).cloned(),
                "session_id": member.session_id,
                "station_health": member.station_health,
                "delivery_mode": member.delivery_mode,
                "pending_unconsumed_count": member.pending_unconsumed_count,
                "live_waiters_count": member.live_waiters_count,
            })
        })
        .collect()
}

fn store_key_backend_names() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Ok(cfg) = crate::profiles::load() {
        for (name, profile) in cfg.backends {
            out.insert(crate::profiles::store_key(&profile, None), name);
        }
    }
    let implicit = crate::profiles::implicit_sqlite(None);
    out.entry(crate::profiles::store_key(&implicit, None))
        .or_insert_with(|| "default".to_string());
    out
}

async fn daemon_detail(ctx: &Ctx) -> Result<Option<DaemonStatus>> {
    let paths = crate::daemon::DaemonPaths::current()?;
    let store_key = ctx.store_key()?;
    for attempt in 0..2 {
        let cap = match crate::daemon::read_cap_file(&paths.cap_path) {
            Ok(cap) => cap,
            Err(_) => return Ok(None),
        };
        match crate::daemon::connect_existing(&store_key).await {
            Ok(mut client) => {
                let response = client
                    .request(&Request::Status {
                        // Top-level status needs the all-store view to warn
                        // when the requested address is active on another
                        // backend. Store-scoped consumers request an exact
                        // store directly.
                        store_key: None,
                        detail: true,
                        proof: Some(cap.admin_cap),
                    })
                    .await?;
                match response {
                    Response::StatusReport { status } => return Ok(Some(status)),
                    Response::Error { code, .. } if code == ERROR_UNAUTHORIZED && attempt == 0 => {
                        continue;
                    }
                    Response::Error { code, message, .. } => {
                        return Err(anyhow::anyhow!("{code}: {message}"))
                    }
                    other => {
                        return Err(anyhow::anyhow!(
                            "unexpected daemon status response: {other:?}"
                        ))
                    }
                }
            }
            Err(crate::daemon::DaemonError::NotRunning(_)) => return Ok(None),
            Err(crate::daemon::DaemonError::Unauthorized(_)) if attempt == 0 => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::{daemon_members_line, push_intent_notes};
    use serde_json::json;

    #[test]
    fn remote_lease_does_not_imply_absent_push_attendance() {
        let mut info = json!({});
        super::project_attendance(&mut info, true, None, &[]);
        assert_eq!(
            info["daemon_observation_scope"],
            "local-daemon-selected-store"
        );
        assert_eq!(info["session_binding"], "unknown");
        assert!(info["attendance_note"]
            .as_str()
            .unwrap()
            .contains("unknown, not absent"));
        assert!(info.get("push_registered").is_none());
        assert!(info.get("station_health").is_none());

        let mut inactive = json!({});
        super::project_attendance(&mut inactive, false, None, &[]);
        assert_eq!(inactive["session_binding"], "inactive");
        assert!(inactive.get("attendance_note").is_none());
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn stale_source_snapshot_does_not_project_push_after_takeover() {
        use crate::daemon::test_support::{register_request, TestDaemon};
        use crate::daemon_ipc::{Request, Response};
        let source = TestDaemon::new("source-status");
        let store = source.store_key("handoff");
        let address = "station:moved";
        let mut register = register_request(&store, "s", address);
        if let Request::Register { on_deliver, .. } = &mut register {
            *on_deliver = Some(vec!["unused-handler".into()]);
        }
        let Response::Registered {
            lease_epoch,
            owner_instance_id,
        } = source.request(register).await
        else {
            panic!("source registration failed");
        };
        let backend = source.open_backend(&store).await;
        let project = |lease: &crate::model::LeaseRow, members: &[super::MemberStatus]| {
            let mut info = json!({});
            super::project_attendance(&mut info, true, Some(lease), members);
            info
        };
        let before = backend.get_lease(address).await.unwrap().unwrap();
        let snapshot = source.status().await;
        assert_eq!(project(&before, &snapshot.members)["push_registered"], true);
        let mut expired = json!({});
        super::project_attendance(&mut expired, false, Some(&before), &snapshot.members);
        assert_eq!(expired["session_binding"], "inactive");
        assert_eq!(expired["push_registered"], true);
        backend
            .takeover_epoch(address, &owner_instance_id, lease_epoch, "remote", "s")
            .await
            .unwrap();
        let after = backend.get_lease(address).await.unwrap().unwrap();
        let snapshot = source.status().await;
        assert!(snapshot.members[0].push_registered);
        let info = project(&after, &snapshot.members);
        assert_eq!(info["session_binding"], "unknown");
        for field in [
            "station_health",
            "delivery_mode",
            "push_registered",
            "push_delivery",
            "live_waiters_count",
        ] {
            assert!(
                info.get(field).is_none(),
                "{field} describes the fenced source"
            );
        }
    }

    #[test]
    fn push_attendance_missing_daemon_snapshot_does_not_infer_health_from_lease() {
        for live_lease in [true, false] {
            let info = json!({
                "durable_lease_live": live_lease,
                "daemon_members": [],
            });
            assert_eq!(
                daemon_members_line(true, &info).as_deref(),
                Some("daemon_members unknown (daemon status unavailable; push attendance could not be verified)")
            );
            assert_eq!(
                daemon_members_line(false, &info).as_deref(),
                Some("daemon_members 0")
            );
        }
        assert!(daemon_members_line(false, &json!({})).is_none());
    }

    #[test]
    fn push_attendance_intent_warnings_do_not_authorize_recovery() {
        // Address status may expose someone else's recorded intent.
        let info = json!({
            "live_intent_missing_member": true,
            "intent_protocol_incompatible": true,
        });
        let notes: Vec<_> = push_intent_notes(&info).collect();
        assert_eq!(notes.len(), 2);
        assert!(notes
            .iter()
            .any(|note| note.contains("live_intent_missing_member")));
        assert!(notes
            .iter()
            .any(|note| note.contains("intent_protocol_incompatible")));
        assert!(notes.iter().all(|note| !note.contains("resume")));
        assert_eq!(push_intent_notes(&json!({})).count(), 0);
    }
}
