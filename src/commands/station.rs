use anyhow::{anyhow, Result};
use serde_json::json;

use crate::cli::{Ctx, StationCmd, StationStatusArgs, StationStopArgs};
use crate::daemon_ipc::{Request, Response};
use crate::identity::{optional_session_id, resolve_session_id};
use crate::output::emit;

pub async fn run(ctx: &Ctx, cmd: StationCmd) -> Result<i32> {
    match cmd {
        StationCmd::Takeover(args) => {
            let address = ctx.cfg.require_address(&ctx.address)?;
            let store_key = ctx.store_key()?;
            let session_id = resolve_session_id(args.session.as_deref())?;
            let mut client = crate::daemon::connect_or_spawn(&store_key).await?;
            if !client
                .ack
                .capabilities
                .iter()
                .any(|c| c == crate::daemon_ipc::CAP_STATION_TAKEOVER)
            {
                anyhow::bail!("the destination daemon does not support station takeover; upgrade it before transferring the station");
            }
            let proof = crate::daemon::read_cap_file(&client.paths.cap_path)?.admin_cap;
            let response = client
                .request(&Request::StationTakeover {
                    store_key,
                    address: address.clone(),
                    session_id: session_id.clone(),
                    occupant: crate::identity::default_occupant(),
                    watch_pids: args
                        .session_pid
                        .map(crate::daemon_ipc::WatchPidSpec::anchor)
                        .into_iter()
                        .collect(),
                    from_instance: args.from_instance.clone(),
                    from_epoch: args.from_epoch,
                    proof,
                })
                .await?;
            match response {
                Response::Registered {
                    lease_epoch,
                    owner_instance_id,
                } => {
                    let out = json!({ "address": address, "session_id": session_id, "old_instance": args.from_instance, "owner_instance_id": owner_instance_id, "lease_epoch": lease_epoch });
                    emit(ctx.fmt, &out, || {
                        println!("transferred {address} from {} to {owner_instance_id} at epoch {lease_epoch}", args.from_instance)
                    });
                    Ok(0)
                }
                Response::Error { code, message, .. } => Err(anyhow!("{code}: {message}")),
                _ => Err(anyhow!("unexpected station takeover response")),
            }
        }
        StationCmd::Status(args) => status(ctx, args).await,
        StationCmd::Stop(args) => stop(ctx, args).await,
    }
}

async fn status(ctx: &Ctx, args: StationStatusArgs) -> Result<i32> {
    let paths = crate::daemon::DaemonPaths::current()?;
    let cap = crate::daemon::read_cap_file(&paths.cap_path)?;
    let store_key = ctx.store_key()?;
    let current_session_id = if args.all_sessions {
        optional_session_id(args.session.as_deref())
    } else {
        Some(resolve_session_id(args.session.as_deref())?)
    };
    let mut client = crate::daemon::connect_existing(&store_key).await?;
    let response = client
        .request(&Request::Status {
            store_key: Some(store_key.clone()),
            detail: true,
            proof: Some(cap.admin_cap),
        })
        .await?;
    match response {
        Response::StatusReport { status } => {
            let stations: Vec<_> = status
                .members
                .into_iter()
                .filter(|member| {
                    member.store_key == store_key
                        && (args.all_sessions
                            || current_session_id
                                .as_ref()
                                .is_some_and(|session_id| member.session_id == *session_id))
                })
                .filter(|member| {
                    ctx.address
                        .as_ref()
                        .is_none_or(|addr| member.address == *addr)
                })
                .map(|member| {
                    let foreign_session = current_session_id
                        .as_ref()
                        .is_none_or(|session_id| member.session_id != *session_id);
                    json!({
                        "store_key": member.store_key,
                        "backend": member.backend,
                        "session_id": member.session_id,
                        "foreign_session": foreign_session,
                        "address": member.address,
                        "station_health": member.station_health,
                        "session_binding": member.session_binding(),
                        "scheduled_check": member.scheduled_check,
                        "delivery_mode": member.delivery_mode,
                        "health_detail": member.health_detail,
                        "waiters": member.waiters,
                        "push_registered": member.push_registered,
                        "push_delivery": member.push_delivery,
                        "push_wake_on_cc": member.push_wake_on_cc,
                        "push_deferred_count": member.push_deferred_count,
                        "push_suppressed_count": member.push_suppressed_count,
                        "live_waiters_count": member.live_waiters_count,
                        "pending_unconsumed_count": member.pending_unconsumed_count,
                        "unattended_since_ms": member.unattended_since_ms,
                        "unattended_for_ms": member.unattended_for_ms,
                        "deaf_since_ms": member.deaf_since_ms,
                        "deaf_for_ms": member.deaf_for_ms,
                        "deaf_warn": member.deaf_warn,
                        "last_waiter_exit_at_ms": member.last_waiter_exit_at_ms,
                        "last_waiter_outcome": member.last_waiter_outcome,
                        "last_waiter_exit_code": member.last_waiter_exit_code,
                        "last_waiter_detail": member.last_waiter_detail,
                        "last_waiter_pid": member.last_waiter_pid,
                        "last_delivered_message_id": member.last_delivered_message_id,
                        "idle": member.idle,
                        "live_waiters": member.live_waiters,
                        "watch_pids": member.watch_pids,
                    })
                })
                .collect();
            let out = json!({
                "session_id": current_session_id,
                "store_key": store_key,
                "all_sessions": args.all_sessions,
                "count": stations.len(),
                "stations": stations.clone(),
            });
            emit(ctx.fmt, &out, || {
                if stations.is_empty() {
                    let session_label = out["session_id"].as_str().unwrap_or("(none)");
                    println!("(no stations for session {session_label})");
                } else {
                    for station in &stations {
                        let push = if station["push_registered"].as_bool().unwrap_or(false) {
                            format!(
                                " push={}",
                                station["push_delivery"].as_str().unwrap_or("registered")
                            )
                        } else {
                            String::new()
                        };
                        println!(
                            "{} session={}{} mode={} waiters={} pending={} health={} binding={}{}{}",
                            station["address"].as_str().unwrap_or("?"),
                            station["session_id"].as_str().unwrap_or("?"),
                            if station["foreign_session"].as_bool().unwrap_or(false) {
                                " foreign"
                            } else {
                                ""
                            },
                            station["delivery_mode"].as_str().unwrap_or("unknown"),
                            station["live_waiters_count"],
                            station["pending_unconsumed_count"],
                            station["station_health"].as_str().unwrap_or("?"),
                            station["session_binding"].as_str().unwrap_or("unknown"),
                            push,
                            if station["deaf_warn"].as_bool().unwrap_or(false) {
                                " DEAF"
                            } else {
                                ""
                            }
                        );
                    }
                }
            });
            Ok(0)
        }
        Response::Error { code, message, .. } => Err(anyhow!("{code}: {message}")),
        other => Err(anyhow!(
            "unexpected daemon station-status response: {other:?}"
        )),
    }
}

async fn stop(ctx: &Ctx, args: StationStopArgs) -> Result<i32> {
    let address = ctx.cfg.require_address(&ctx.address)?;
    let store_key = ctx.store_key()?;
    let session_id = resolve_session_id(args.session.as_deref())?;

    let mut client = crate::daemon::connect_existing(&store_key).await?;
    let response = client
        .request(&Request::StationStop {
            store_key: store_key.clone(),
            session_id: session_id.clone(),
            address: address.clone(),
            wait_grace_ms: args.wait_grace_ms,
        })
        .await?;

    match response {
        Response::StationStopped {
            detached,
            waiters_before,
            waiters_after,
            live_waiters,
            push_registered,
            message,
            lease_epoch,
            ..
        } => {
            let out = json!({
                "address": address,
                "store_key": store_key,
                "session_id": session_id,
                "detached": detached,
                "message": message,
                "lease_epoch": lease_epoch,
                "waiters_before": waiters_before,
                "waiters_after": waiters_after,
                "live_waiters": live_waiters,
                "push_registered": push_registered,
            });
            emit(ctx.fmt, &out, || {
                if waiters_after == 0 {
                    println!(
                        "station stopped {address} session={session_id} waiters={waiters_before}->0"
                    );
                } else {
                    println!(
                        "station stopped {address} session={session_id} waiters={waiters_before}->{waiters_after}"
                    );
                }
                if push_registered {
                    println!(
                        "warning: this station had a registered push handler; membership was released but the in-session push producer may still be loaded. Use the harness-specific detach/unload command (e.g. `telex copilot detach` for a Copilot bridge) to fully stop delivery."
                    );
                }
            });
            Ok(0)
        }
        Response::Error { code, message, .. } => Err(anyhow!("{code}: {message}")),
        other => Err(anyhow!(
            "unexpected daemon station-stop response: {other:?}"
        )),
    }
}
