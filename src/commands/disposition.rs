use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;

use crate::cli::{Ctx, DispArgs};
use crate::config;
use std::time::Duration;

use crate::daemon_ipc::{
    NeedsAttachReason, Request, Response, ERROR_NEEDS_ATTACH, ERROR_NOT_RUNNING,
};
use crate::identity::{default_occupant, resolve_session_id};
use crate::model::{cc_recipients, DeliveryOutcome, Disposition, MessageRow};
use crate::output::emit;

pub async fn ack(ctx: &Ctx, args: DispArgs) -> Result<i32> {
    let address = args
        .recipient
        .clone()
        .or_else(|| ctx.address.clone())
        .ok_or_else(|| anyhow!("ack requires --recipient or global --address"))?;
    let (profile, db) = ctx.delivery_profile(args.sqlite_store.as_deref())?;
    let store_key = crate::profiles::store_key(&profile, db);
    let session_id = resolve_session_id(args.session.as_deref())?;

    let response = match ack_with_retry(&store_key, &session_id, &address, args.id).await {
        Err(e) if e.is::<AckOutcomeUnknown>() => {
            let out = serde_json::json!({
                "state": "outcome-unknown",
                "message_id": args.id,
                "recipient": address,
                "message": e.to_string(),
            });
            emit(ctx.fmt, &out, || eprintln!("{e}"));
            return Ok(1);
        }
        result => result?,
    };
    match response {
        Response::Ack {
            delivery_outcome,
            address,
            message_id,
            lease_epoch,
            ..
        } => {
            let consumed = confirmed(delivery_outcome);
            let state = if consumed {
                "acknowledged"
            } else {
                "not-acknowledged"
            };
            let out = serde_json::json!({
                "state": state,
                "message_id": message_id.unwrap_or(args.id),
                "recipient": address,
                "delivery_outcome": delivery_outcome,
                "lease_epoch": lease_epoch,
            });
            emit(ctx.fmt, &out, || {
                println!(
                    "{state} #{} for {} ({:?})",
                    args.id,
                    out.get("recipient").and_then(|v| v.as_str()).unwrap_or("?"),
                    delivery_outcome
                );
            });
            Ok(if consumed { 0 } else { 1 })
        }
        Response::Error { code, message, .. } => Err(anyhow!("{code}: {message}")),
        other => Err(anyhow!("unexpected daemon ack response: {other:?}")),
    }
}

fn confirmed(outcome: Option<DeliveryOutcome>) -> bool {
    matches!(
        outcome,
        Some(DeliveryOutcome::Marked | DeliveryOutcome::AlreadyConsumed)
    )
}

#[derive(Debug)]
struct AckOutcomeUnknown(String);

impl std::fmt::Display for AckOutcomeUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ack outcome unknown: {}; retrying the same ack is safe",
            self.0
        )
    }
}

impl std::error::Error for AckOutcomeUnknown {}

const ACK_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

struct AckLoopConfig {
    store_key: String,
    session_id: String,
    address: String,
    message_id: i64,
    reconnect_grace_ms: u64,
}

async fn ack_with_retry(
    store_key: &str,
    session_id: &str,
    address: &str,
    message_id: i64,
) -> Result<Response> {
    let cfg = AckLoopConfig {
        store_key: store_key.to_string(),
        session_id: session_id.to_string(),
        address: address.to_string(),
        message_id,
        reconnect_grace_ms: reconnect_grace_ms(),
    };
    let mut connector = RealAckConnector;
    ack_loop(&mut connector, &cfg).await
}

#[async_trait(?Send)]
trait AckClient {
    #[must_use = "acknowledgement response must be awaited and handled"]
    async fn request(&mut self, request: Request) -> crate::daemon::Result<Response>;
}

#[async_trait(?Send)]
trait AckConnector {
    #[must_use = "acknowledgement connection result must be awaited and handled"]
    async fn connect_or_spawn(
        &mut self,
        store_key: &str,
    ) -> crate::daemon::Result<Box<dyn AckClient>>;
}

struct RealAckConnector;

#[async_trait(?Send)]
impl AckClient for crate::daemon::DaemonClient {
    async fn request(&mut self, request: Request) -> crate::daemon::Result<Response> {
        crate::daemon::DaemonClient::request(self, &request).await
    }
}

#[async_trait(?Send)]
impl AckConnector for RealAckConnector {
    async fn connect_or_spawn(
        &mut self,
        store_key: &str,
    ) -> crate::daemon::Result<Box<dyn AckClient>> {
        crate::daemon::connect_for_attendance(store_key)
            .await
            .map(|client| Box::new(client) as Box<dyn AckClient>)
    }
}

async fn ack_loop<C: AckConnector>(connector: &mut C, cfg: &AckLoopConfig) -> Result<Response> {
    let grace = Duration::from_millis(cfg.reconnect_grace_ms.max(1));
    let mut ambiguous = None;
    let result = ack_attempts(connector, cfg, grace, &mut ambiguous).await;
    match (ambiguous, result) {
        (
            _,
            Ok(
                response @ Response::Ack {
                    delivery_outcome, ..
                },
            ),
        ) if confirmed(delivery_outcome) => Ok(response),
        (Some(cause), result) => {
            let retry = match result {
                Err(e) => format!("{e:#}"),
                Ok(Response::Error { code, message, .. }) => format!("{code}: {message}"),
                Ok(other) => format!("{other:?}"),
            };
            Err(AckOutcomeUnknown(format!("{cause}; retry: {retry}")).into())
        }
        (_, result) => result,
    }
}

async fn ack_attempts<C: AckConnector>(
    connector: &mut C,
    cfg: &AckLoopConfig,
    grace: Duration,
    ambiguous: &mut Option<String>,
) -> Result<Response> {
    let mut retried_after_attach = false;
    let mut draining_deadline = None;
    loop {
        let deadline = draining_deadline.unwrap_or_else(|| tokio::time::Instant::now() + grace);
        let mut client = connect_for_retry(connector, &cfg.store_key, deadline).await?;
        let response = tokio::time::timeout(
            ACK_REQUEST_TIMEOUT,
            client.request(Request::Ack {
                store_key: cfg.store_key.clone(),
                session_id: cfg.session_id.clone(),
                address: cfg.address.clone(),
                message_id: cfg.message_id,
            }),
        )
        .await
        .map_err(|_| anyhow!("ack request/response timed out after {ACK_REQUEST_TIMEOUT:?}"))
        .and_then(|result| result.context("ack request/response"))
        .and_then(|response| match response {
            Response::Error { code, message, .. }
                if code == crate::daemon_ipc::ERROR_ACK_COMMIT_UNCONFIRMED =>
            {
                Err(anyhow!("{code}: {message}"))
            }
            response => Ok(response),
        });
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                if ambiguous.is_some() {
                    return Err(error);
                }
                *ambiguous = Some(format!("{error:#}"));
                continue;
            }
        };
        match &response {
            Response::Error {
                code,
                needs_attach_reason,
                ..
            } if code == ERROR_NEEDS_ATTACH
                && !retried_after_attach
                && *needs_attach_reason == Some(NeedsAttachReason::RestartLost) =>
            {
                register_for_retry(connector, cfg, tokio::time::Instant::now() + grace)
                    .await
                    .context("ack re-registration")?;
                retried_after_attach = true;
            }
            Response::Error { code, message, .. } if code == ERROR_NOT_RUNNING => {
                let deadline =
                    *draining_deadline.get_or_insert_with(|| tokio::time::Instant::now() + grace);
                retry_before(deadline, format!("ack request: {code}: {message}")).await?;
            }
            _ => return Ok(response),
        }
    }
}

fn remaining_before(deadline: tokio::time::Instant, context: &str) -> Result<Duration> {
    let now = tokio::time::Instant::now();
    if now >= deadline {
        Err(anyhow!("reconnect grace expired before {context}"))
    } else {
        Ok(deadline.duration_since(now))
    }
}

async fn retry_before(deadline: tokio::time::Instant, cause: String) -> Result<()> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    tokio::time::sleep(Duration::from_millis(50).min(remaining)).await;
    if tokio::time::Instant::now() >= deadline {
        return Err(anyhow!("reconnect grace exhausted: {cause}"));
    }
    Ok(())
}

async fn connect_for_retry<C: AckConnector>(
    connector: &mut C,
    store_key: &str,
    deadline: tokio::time::Instant,
) -> Result<Box<dyn AckClient>> {
    loop {
        let remaining = remaining_before(deadline, "ack connect/Hello")?;
        match tokio::time::timeout(remaining, connector.connect_or_spawn(store_key)).await {
            Ok(Ok(client)) => return Ok(client),
            #[cfg(any(windows, target_os = "macos"))]
            Ok(Err(e @ crate::daemon::DaemonError::Managed { .. })) => return Err(e.into()),
            Ok(Err(crate::daemon::DaemonError::Incompatible(e))) => {
                return Err(anyhow!("Incompatible: {e}"));
            }
            Ok(Err(e)) => retry_before(deadline, format!("ack connect/Hello: {e}")).await?,
            Err(_) => return Err(anyhow!("ack connect/Hello timed out")),
        }
    }
}

async fn register_for_retry<C: AckConnector>(
    connector: &mut C,
    cfg: &AckLoopConfig,
    deadline: tokio::time::Instant,
) -> Result<()> {
    loop {
        remaining_before(deadline, "ack re-attach completed")?;
        let mut client = connect_for_retry(connector, &cfg.store_key, deadline).await?;
        let response = tokio::time::timeout(
            ACK_REQUEST_TIMEOUT,
            client.request(Request::Register {
                store_key: cfg.store_key.clone(),
                address: cfg.address.clone(),
                session_id: cfg.session_id.clone(),
                occupant: default_occupant(),
                description: None,
                scope: None,
                tags: None,
                watch_pids: Vec::new(),
                replace_watch_pids: false,
                recovery: true,
                on_deliver: None,
                replace_on_deliver: false,
                on_deliver_wake_on_cc: false,
            }),
        )
        .await;
        match response {
            Ok(Ok(Response::Registered { .. })) => return Ok(()),
            Ok(Ok(Response::Error { code, message, .. })) if code == ERROR_NOT_RUNNING => {
                retry_before(deadline, format!("ack re-registration: {code}: {message}")).await?;
            }
            Ok(Ok(Response::Error { code, message, .. })) => {
                return Err(anyhow!("{code}: {message}"))
            }
            Ok(Ok(other)) => return Err(anyhow!("unexpected daemon register response: {other:?}")),
            Ok(Err(e)) => retry_before(deadline, format!("ack re-registration: {e}")).await?,
            Err(_) => return Err(anyhow!("ack re-registration response timed out")),
        }
    }
}

fn reconnect_grace_ms() -> u64 {
    std::env::var("TELEX_RECONNECT_GRACE_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(3_000)
}

/// Apply a disposition (`state` is one of the canonical disposition strings) to a message.
pub async fn run(ctx: &Ctx, state: &str, args: DispArgs) -> Result<i32> {
    // Validate the state up front so a bad call fails clearly.
    let _ = Disposition::parse(state)?;

    let (profile, db) = ctx.delivery_profile(args.sqlite_store.as_deref())?;
    let backend = crate::profiles::build(&profile, db).await?;
    let msg = backend
        .get_message(args.id)
        .await?
        .ok_or_else(|| anyhow!("message {} not found", args.id))?;

    let recipient = resolve_disposition_recipient(ctx, &args, &msg)?;
    let by = config::principal();
    let row = backend
        .insert_disposition(args.id, &recipient, state, args.note.as_deref(), Some(&by))
        .await?;

    emit(ctx.fmt, &row, || {
        println!(
            "{} #{} by {} ({}){}",
            row.state,
            row.message_id,
            row.by_principal.as_deref().unwrap_or("?"),
            row.recipient,
            row.note
                .as_ref()
                .map(|n| format!(": {n}"))
                .unwrap_or_default()
        );
    });
    Ok(0)
}

fn resolve_disposition_recipient(ctx: &Ctx, args: &DispArgs, msg: &MessageRow) -> Result<String> {
    if let Some(recipient) = &args.recipient {
        return Ok(recipient.clone());
    }
    let address = ctx.address.as_deref().ok_or_else(|| {
        anyhow!("disposition requires --address for the current recipient or explicit --recipient")
    })?;
    if address == msg.to_addr
        || cc_recipients(msg.cc.as_deref())
            .iter()
            .any(|cc| cc == address)
    {
        Ok(address.to_string())
    } else {
        Err(anyhow!(
            "address {address} is not a recipient of message {}; pass --recipient explicitly",
            msg.id
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::DaemonError;
    use crate::model::DeliveryOutcome;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct ScriptConnector {
        clients: VecDeque<ScriptClient>,
        connect_errors: VecDeque<DaemonError>,
        connect_delays: VecDeque<Duration>,
        connects: usize,
        requests: Arc<Mutex<Vec<Request>>>,
    }

    struct ScriptClient {
        actions: VecDeque<ScriptAction>,
        requests: Arc<Mutex<Vec<Request>>>,
    }

    enum ScriptAction {
        Response(Response),
        Error(DaemonError),
        DelayThenResponse(Duration, Response),
    }

    #[async_trait(?Send)]
    impl AckClient for ScriptClient {
        async fn request(&mut self, request: Request) -> crate::daemon::Result<Response> {
            self.requests.lock().unwrap().push(request);
            match self.actions.pop_front().expect("script action") {
                ScriptAction::Response(response) => Ok(response),
                ScriptAction::Error(error) => Err(error),
                ScriptAction::DelayThenResponse(delay, response) => {
                    tokio::time::sleep(delay).await;
                    Ok(response)
                }
            }
        }
    }

    #[async_trait(?Send)]
    impl AckConnector for ScriptConnector {
        async fn connect_or_spawn(
            &mut self,
            _store_key: &str,
        ) -> crate::daemon::Result<Box<dyn AckClient>> {
            self.connects += 1;
            if let Some(delay) = self.connect_delays.pop_front() {
                tokio::time::sleep(delay).await;
            }
            if let Some(error) = self.connect_errors.pop_front() {
                return Err(error);
            }
            Ok(Box::new(
                self.clients.pop_front().expect("scripted ack client"),
            ))
        }
    }

    impl ScriptConnector {
        fn new() -> Self {
            Self {
                clients: VecDeque::new(),
                connect_errors: VecDeque::new(),
                connect_delays: VecDeque::new(),
                connects: 0,
                requests: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn client(mut self, actions: Vec<ScriptAction>) -> Self {
            self.clients.push_back(ScriptClient {
                actions: actions.into(),
                requests: self.requests.clone(),
            });
            self
        }

        fn connect_error(mut self, error: DaemonError) -> Self {
            self.connect_errors.push_back(error);
            self
        }

        fn connect_delay(mut self, delay: Duration) -> Self {
            self.connect_delays.push_back(delay);
            self
        }

        fn request_ops(&self) -> Vec<&'static str> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| match request {
                    Request::Ack { .. } => "ack",
                    Request::Register { .. } => "register",
                    other => panic!("unexpected request in ack script: {other:?}"),
                })
                .collect()
        }
    }

    fn cfg() -> AckLoopConfig {
        AckLoopConfig {
            store_key: "sqlite:C:\\store.db".to_string(),
            session_id: "session-1".to_string(),
            address: "addr:a".to_string(),
            message_id: 7,
            reconnect_grace_ms: 500,
        }
    }

    fn short_grace_cfg(ms: u64) -> AckLoopConfig {
        AckLoopConfig {
            reconnect_grace_ms: ms,
            ..cfg()
        }
    }

    fn ack_marked() -> Response {
        Response::Ack {
            message: Some("ack".to_string()),
            delivery_outcome: Some(DeliveryOutcome::Marked),
            address: Some("addr:a".to_string()),
            message_id: Some(7),
            lease_epoch: Some(2),
            drain_intents: None,
        }
    }

    #[tokio::test]
    async fn ack_reconnects_registers_and_retries_after_restart_lost_membership() {
        let mut connector = ScriptConnector::new()
            .client(vec![ScriptAction::Error(DaemonError::Protocol(
                "daemon closed the connection".to_string(),
            ))])
            .client(vec![ScriptAction::Response(
                crate::daemon_ipc::needs_attach_with_reason(
                    "membership lost on restart",
                    NeedsAttachReason::RestartLost,
                ),
            )])
            .client(vec![ScriptAction::Response(Response::Registered {
                lease_epoch: 2,
                owner_instance_id: "new-daemon".to_string(),
            })])
            .client(vec![ScriptAction::Response(ack_marked())]);

        let response = ack_loop(&mut connector, &cfg()).await.unwrap();
        assert!(matches!(
            response,
            Response::Ack {
                delivery_outcome: Some(DeliveryOutcome::Marked),
                ..
            }
        ));
        assert_eq!(
            connector.request_ops(),
            vec!["ack", "ack", "register", "ack"]
        );
    }

    #[tokio::test]
    async fn ack_does_not_reattach_after_definite_detach() {
        let mut connector = ScriptConnector::new().client(vec![ScriptAction::Response(
            crate::daemon_ipc::needs_attach_with_reason(
                "session s1 was definitely ended by Detach",
                NeedsAttachReason::DeliberatelyDetached,
            ),
        )]);

        let response = ack_loop(&mut connector, &cfg()).await.unwrap();
        assert!(matches!(
            response,
            Response::Error { ref code, .. } if code == ERROR_NEEDS_ATTACH
        ));
        assert_eq!(connector.request_ops(), vec!["ack"]);
    }

    #[tokio::test(start_paused = true)]
    async fn ack_connect_or_spawn_is_bounded_by_reconnect_grace() {
        let mut connector = ScriptConnector::new()
            .connect_delay(Duration::from_millis(25))
            .client(vec![ScriptAction::Response(ack_marked())]);

        let err = ack_loop(&mut connector, &short_grace_cfg(5))
            .await
            .expect_err("connect delay should exhaust the ack grace");
        assert!(err.to_string().contains("ack connect/Hello timed out"));
        assert!(!err.is::<AckOutcomeUnknown>());
        assert!(connector.request_ops().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn ack_register_request_has_its_own_bound() {
        let mut connector = ScriptConnector::new()
            .client(vec![ScriptAction::Response(
                crate::daemon_ipc::needs_attach_with_reason(
                    "membership lost on restart",
                    NeedsAttachReason::RestartLost,
                ),
            )])
            .client(vec![ScriptAction::DelayThenResponse(
                ACK_REQUEST_TIMEOUT + Duration::from_secs(1),
                Response::Registered {
                    lease_epoch: 2,
                    owner_instance_id: "new-daemon".to_string(),
                },
            )]);

        let err = ack_loop(&mut connector, &short_grace_cfg(5))
            .await
            .expect_err("register delay should exhaust the ack grace");
        assert!(format!("{err:#}").contains("ack re-registration response timed out"));
        assert!(!err.is::<AckOutcomeUnknown>());
        assert_eq!(connector.request_ops(), vec!["ack", "register"]);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_first_ack_can_confirm_without_resending() {
        let mut connector = ScriptConnector::new().client(vec![ScriptAction::DelayThenResponse(
            Duration::from_secs(4),
            ack_marked(),
        )]);
        let response = ack_loop(&mut connector, &short_grace_cfg(3000))
            .await
            .unwrap();
        assert!(matches!(
            response,
            Response::Ack {
                delivery_outcome: Some(DeliveryOutcome::Marked),
                ..
            }
        ));
        assert_eq!(connector.request_ops(), ["ack"]);
    }

    #[tokio::test(start_paused = true)]
    async fn lost_reply_retries_exact_ack_and_requires_confirmation() {
        for outcome in [
            DeliveryOutcome::AlreadyConsumed,
            DeliveryOutcome::Marked,
            DeliveryOutcome::NotOwner,
        ] {
            let mut reply = ack_marked();
            if let Response::Ack {
                delivery_outcome, ..
            } = &mut reply
            {
                *delivery_outcome = Some(outcome);
            }
            let mut connector = ScriptConnector::new()
                .client(vec![ScriptAction::DelayThenResponse(
                    Duration::from_secs(30),
                    ack_marked(),
                )])
                .client(vec![ScriptAction::Response(reply)]);
            let result = ack_loop(&mut connector, &cfg()).await;
            if outcome == DeliveryOutcome::NotOwner {
                let err = result.unwrap_err();
                assert!(err.is::<AckOutcomeUnknown>() && err.to_string().contains("NotOwner"));
            } else {
                assert!(
                    matches!(result, Ok(Response::Ack { delivery_outcome: Some(actual), .. }) if actual == outcome)
                );
            }
            let requests = connector.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(requests.iter().all(|r| matches!(r, Request::Ack { store_key, session_id, address, message_id: 7 }
                if store_key == &cfg().store_key && session_id == "session-1" && address == "addr:a")));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn lost_reply_then_failed_reconnect_is_still_unknown() {
        let mut connector = ScriptConnector::new()
            .connect_delay(Duration::ZERO)
            .connect_delay(Duration::from_secs(2))
            .client(vec![ScriptAction::Error(DaemonError::Protocol(
                "reply lost".into(),
            ))]);
        let err = ack_loop(&mut connector, &cfg()).await.unwrap_err();
        assert!(err.is::<AckOutcomeUnknown>());
        assert!(err.to_string().contains("reply lost"));
        assert!(err.to_string().contains("connect/Hello timed out"));
        assert_eq!(connector.request_ops(), ["ack"]);
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_response_timeout_stops_after_one_replay() {
        let stalled = || {
            vec![ScriptAction::DelayThenResponse(
                2 * ACK_REQUEST_TIMEOUT,
                ack_marked(),
            )]
        };
        let mut connector = ScriptConnector::new().client(stalled()).client(stalled());
        let err = ack_loop(&mut connector, &cfg()).await.unwrap_err();
        assert!(err.is::<AckOutcomeUnknown>());
        assert!(err
            .to_string()
            .contains("retry: ack request/response timed out"));
        assert_eq!(connector.request_ops(), ["ack", "ack"]);
    }

    #[tokio::test]
    async fn two_unconfirmed_database_commits_remain_unknown() {
        let unconfirmed = || {
            vec![ScriptAction::Response(crate::daemon_ipc::error_response(
                crate::daemon_ipc::ERROR_ACK_COMMIT_UNCONFIRMED,
                "lost COMMIT reply",
            ))]
        };
        let mut connector = ScriptConnector::new()
            .client(unconfirmed())
            .client(unconfirmed());
        let error = ack_loop(&mut connector, &cfg()).await.unwrap_err();
        assert!(error.is::<AckOutcomeUnknown>());
        assert!(error.to_string().contains("lost COMMIT reply"));
        assert_eq!(connector.request_ops(), ["ack", "ack"]);
    }

    #[tokio::test]
    async fn ack_retries_stale_cap_unauthorized_inside_grace() {
        let mut connector = ScriptConnector::new()
            .connect_error(DaemonError::Unauthorized(
                "server pid/start-time did not match stale cap".to_string(),
            ))
            .client(vec![ScriptAction::Response(ack_marked())]);

        let response = ack_loop(&mut connector, &cfg()).await.unwrap();
        assert!(matches!(
            response,
            Response::Ack {
                delivery_outcome: Some(DeliveryOutcome::Marked),
                ..
            }
        ));
        assert_eq!(connector.connects, 2);
        assert_eq!(connector.request_ops(), vec!["ack"]);
    }
}
