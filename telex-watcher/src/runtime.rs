use crate::client::{bounded, Clients};
use crate::evidence::*;
use crate::management::{Command, LocalManagement, Request, Response};
use crate::process::{self, ContainmentIdentity, ProcessOutput, ProcessSpec};
use crate::protocol_v2::{self, AttemptRequest, DetectorRequest, Outcome, WatchRequest};
use crate::registry_v2::{now_ms, timestamp, Change, Refusal, Registry};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use telex::application_client::{ApplicationClientError, ApplicationDaemonBootstrap};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use uuid::Uuid;

/// Bootstrap authority is explicit. Production hosts use InstalledCurrent;
/// tests may supply ExactExecutable without any fallback.
pub struct RuntimeConfig {
    pub registry: PathBuf,
    pub daemon: ApplicationDaemonBootstrap,
    pub concurrency: usize,
    pub retention_warning_rows: u64,
    pub retention_warning_bytes: u64,
}

impl RuntimeConfig {
    pub fn installed(registry: PathBuf, trusted_root: PathBuf) -> Self {
        Self {
            registry,
            daemon: ApplicationDaemonBootstrap::InstalledCurrent { trusted_root },
            concurrency: 4,
            retention_warning_rows: 100_000,
            retention_warning_bytes: 256 * 1024 * 1024,
        }
    }
}

type SharedRegistry = Arc<Mutex<Registry>>;

pub struct Runtime {
    registry: SharedRegistry,
    id: String,
    installation: Option<String>,
    #[cfg(any(windows, target_os = "macos"))]
    grant: Option<telex::daemon::WatcherGrant>,
    clients: Clients,
    requests: mpsc::Receiver<Request>,
    concurrency: usize,
    attempts: JoinSet<CompletedObservation>,
    // process::execute cancels when the last interested watch drops its sender.
    cancellations: BTreeMap<String, Arc<oneshot::Sender<()>>>,
    containment_directory: PathBuf,
    reconciled_registry_revision: Option<u64>,
    quiesce_until: Option<tokio::time::Instant>,
    stopping: bool,
    maintenance_deferred: bool,
    #[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
    pub(crate) send_barrier: Option<crate::runtime_resilience_tests::SendBarrier>,
}

const MAX_OBSERVATION_MEMBERS: usize = 16;
pub(crate) const SCHEDULER_TICK_MS: i64 = 200;

struct CompletedObservation {
    members: Vec<(Watch, Attempt)>,
    output: Result<ProcessOutput, process::ProcessFailure>,
}

impl CompletedObservation {
    fn stderr_excerpt(&self) -> Option<&str> {
        match &self.output {
            Ok(output) => Some(output.stderr_excerpt.as_str()),
            Err(error) => error.stderr_excerpt.as_deref(),
        }
    }
}

fn can_share(a: &Watch, b: &Watch) -> bool {
    let (Some(left), Some(right)) = (&a.registration, &b.registration) else {
        return false;
    };
    let (Some(source), Some(other)) = (&left.shared_observation, &right.shared_observation) else {
        return false;
    };
    source.has_known_scopes()
        && source.source_id == other.source_id
        && source.semantics == other.semantics
        && source.credential_scope == other.credential_scope
        && source.visibility_scope == other.visibility_scope
        && a.logical_store_id.is_some()
        && a.logical_store_id == b.logical_store_id
        && left.backend_profile == right.backend_profile
        && left.sender == right.sender
        && left.command == right.command
        && left.working_directory == right.working_directory
        && left.environment_allowlist == right.environment_allowlist
        && left.interval_seconds == right.interval_seconds
        && left.timeout_seconds == right.timeout_seconds
        // Compare the actual transport, not JCS hashes (which normalize numbers).
        && matches!(
            (serde_json::to_vec(&(&left.parameters, &a.state)),
             serde_json::to_vec(&(&right.parameters, &b.state))),
            (Ok(left), Ok(right)) if left == right
        )
}

struct HeartbeatTask(Option<tokio::task::JoinHandle<()>>);

impl Drop for HeartbeatTask {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

fn lock(registry: &SharedRegistry) -> Result<MutexGuard<'_, Registry>> {
    registry
        .lock()
        .map_err(|_| anyhow::anyhow!("watcher registry owner poisoned"))
}

impl Runtime {
    pub fn open(config: RuntimeConfig) -> Result<(Self, LocalManagement)> {
        Self::open_inner(config, None)
    }

    pub(crate) fn open_inner(
        config: RuntimeConfig,
        installation: Option<&telex::watcher_installation::Installation>,
    ) -> Result<(Self, LocalManagement)> {
        anyhow::ensure!(
            (1..=16).contains(&config.concurrency),
            "concurrency must be 1..16"
        );
        let id = format!("watcher-runtime-{}", Uuid::new_v4());
        #[cfg(any(windows, target_os = "macos"))]
        let grant = {
            let root = match &config.daemon {
                ApplicationDaemonBootstrap::InstalledCurrent { trusted_root } => {
                    Some(trusted_root.as_path())
                }
                _ => None,
            };
            telex::daemon::WatcherGrant::admit(&config.registry, root, installation, &id)?
        };
        let registry = match installation {
            Some(installation) => Registry::open_checked(
                &config.registry,
                config.retention_warning_rows,
                config.retention_warning_bytes,
                Some(
                    installation
                        .record
                        .managed
                        .as_ref()
                        .context("managed installation required")?,
                ),
            ),
            None => Registry::open(
                &config.registry,
                config.retention_warning_rows,
                config.retention_warning_bytes,
            ),
        }
        .context("registry open")?;
        let containment_directory = registry.containment_directory();
        let clients = Clients::new(registry.responsibility.clone(), config.daemon);
        let (mut management, requests) = LocalManagement::channel();
        management.installation = installation.map(|i| i.fingerprint.clone());
        Ok((
            Self {
                registry: Arc::new(Mutex::new(registry)),
                id,
                installation: management.installation.clone(),
                #[cfg(any(windows, target_os = "macos"))]
                grant,
                clients,
                requests,
                concurrency: config.concurrency,
                attempts: JoinSet::new(),
                cancellations: BTreeMap::new(),
                containment_directory,
                reconciled_registry_revision: None,
                quiesce_until: None,
                stopping: false,
                maintenance_deferred: false,
                #[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
                send_barrier: None,
            },
            management,
        ))
    }

    pub fn runtime_id(&self) -> &str {
        &self.id
    }

    #[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
    pub(crate) fn interrupt_next_compaction(&self) -> Result<()> {
        lock(&self.registry)?.fail_next_compaction_deadline = true;
        Ok(())
    }

    /// Keep the existing registry lock alive until a host has removed its
    /// management endpoint. The guard exposes no registry access or mutation.
    pub fn retain_registry_ownership(&self) -> impl Send + 'static {
        self.registry.clone()
    }

    /// Owns scheduling and administration until Shutdown or a registry failure.
    pub async fn run(mut self) -> Result<()> {
        let previous = lock(&self.registry)
            .and_then(|registry| registry.unfinished_containment())
            .context("runtime start: unfinished containment")?;
        let mut proofs = Vec::new();
        for (_, evidence) in &previous {
            if let Some(value) = evidence {
                proofs.push((value.clone(), containment_ended(value).await));
            }
        }
        lock(&self.registry)
            .and_then(|mut registry| {
                registry.start_runtime(&self.id, now_ms(), |evidence| {
                    evidence.is_none_or(|value| {
                        proofs.iter().any(|(prior, ended)| prior == value && *ended)
                    })
                })
            })
            .context("runtime start: registry record")?;
        let registry = self.registry.clone();
        let id = self.id.clone();
        let (heartbeat_error, mut heartbeat_failure) = mpsc::channel(1);
        let mut heartbeat = HeartbeatTask(Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                let update = (|| -> Result<()> {
                    let registry = lock(&registry)?;
                    let mut health = registry.runtime(&id)?.context("runtime record missing")?;
                    health.heartbeat_at = timestamp(now_ms());
                    health.registry_revision = registry.revision()?;
                    if health.reconciled_registry_revision != Some(health.registry_revision) {
                        health.production_ready = false;
                        if !health
                            .diagnostics
                            .contains(&RuntimeDiagnostic::MembershipReconciliationPending)
                        {
                            health
                                .diagnostics
                                .push(RuntimeDiagnostic::MembershipReconciliationPending);
                        }
                    }
                    health.retention = registry.retention(None)?;
                    registry.save_runtime(&health)
                })();
                if let Err(error) = update {
                    let _ = heartbeat_error
                        .send(error.context("runtime heartbeat"))
                        .await;
                    break;
                }
            }
        })));
        let mut result = self.run_inner(&mut heartbeat_failure).await;
        self.stopping = true;
        self.cancellations.clear();
        while let Some(completion) = self.attempts.join_next().await {
            match completion {
                Ok(completion) => {
                    let mut registry = lock(&self.registry)?;
                    for (watch, attempt) in &completion.members {
                        if let Some(excerpt) = completion.stderr_excerpt() {
                            registry.record_stderr(&attempt.id, excerpt)?;
                        }
                        registry.fail_attempt(
                            &attempt.id,
                            DiagnosticCategory::RuntimeInterrupted,
                            "runtime shutting down",
                            now_ms(),
                        )?;
                        if completion
                            .output
                            .as_ref()
                            .is_err_and(|error| error.category() == "orphan-containment-unproven")
                        {
                            registry
                                .block_watch(&watch.id, BlockedReason::OrphanContainmentUnproven)?;
                        }
                    }
                }
                Err(error) => {
                    if result.is_ok() {
                        result =
                            Err(anyhow::Error::from(error)
                                .context("runtime shutdown: attempt task"));
                    }
                }
            }
        }
        let detach = self.clients.shutdown().await;
        let heartbeat = heartbeat.0.take().context("heartbeat task missing")?;
        heartbeat.abort();
        match heartbeat.await {
            Ok(()) => {}
            Err(error) if error.is_cancelled() => {}
            Err(error) => return Err(error.into()),
        }
        {
            let registry = lock(&self.registry)?;
            let mut health = registry
                .runtime(&self.id)?
                .context("runtime record missing")?;
            health.status = RuntimeStatus::Stopped;
            health.production_ready = false;
            if result.is_err() {
                health.diagnostics.push(RuntimeDiagnostic::RegistryFailure);
            }
            health.heartbeat_at = timestamp(now_ms());
            health.detach = detach;
            registry.save_runtime(&health)?;
        }
        result
    }

    async fn run_inner(
        &mut self,
        heartbeat_failure: &mut mpsc::Receiver<anyhow::Error>,
    ) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_millis(SCHEDULER_TICK_MS as u64));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut next_membership = 0_i64;
        let mut next_compaction = 0_i64;
        while !self.stopping {
            tokio::select! {
                error = heartbeat_failure.recv() => {
                    return Err(error.context("heartbeat task stopped")?);
                }
                request = self.requests.recv() => {
                    if let Some(request) = request {
                        let response = self.manage(request.command).await;
                        // Losing a caller does not undo an admitted operation.
                        let _ = request.reply.send(response);
                    } else {
                        self.stopping = true;
                    }
                }
                completed = self.attempts.join_next(), if !self.attempts.is_empty() => {
                    let completed = completed.context("attempt completion missing")??;
                    self.complete_observation(completed).await?;
                }
                _ = tick.tick() => {
                    #[cfg(any(windows, target_os = "macos"))]
                    if let Some(grant) = &self.grant {
                        if !grant.authorized()? {
                            self.stopping = true;
                            continue;
                        }
                    }
                    let now = now_ms();
                    let revision = lock(&self.registry)?.revision()?;
                    if now >= next_membership || Some(revision) != self.reconciled_registry_revision || self.clients.reconciliation_needed {
                        let watches = lock(&self.registry)?.list()?;
                        self.reconciled_registry_revision = None;
                        self.refresh_health()?;
                        self.clients.reconcile(&watches).await;
                        for watch in watches {
                            if let Some(registration) = &watch.registration {
                                if let Some(client) = self.clients.get(&registration.backend_profile) {
                                    lock(&self.registry)?.bind_store(&watch.id, &client.logical_store_id().0)?;
                                }
                            }
                        }
                        self.reconciled_registry_revision = Some(revision);
                        next_membership = now_ms().saturating_add(30_000);
                    }
                    lock(&self.registry)?.coalesce(now)?;
                    let watches = lock(&self.registry)?.list()?;
                    for watch in &watches {
                        if watch.lifecycle == Lifecycle::Active {
                            if let Some(operation) = &watch.pending_operation_id {
                                self.recover(operation, false).await?;
                            }
                        }
                    }
                    self.launch_due()?;
                    if now >= next_compaction {
                        let result = lock(&self.registry)?.compact_automatic();
                        let delay = match result {
                            Ok(report) => {
                                self.maintenance_deferred = false;
                                if report.attempts_deleted + report.runtimes_deleted
                                    == u64::from(crate::maintenance::COMPACTION_BATCH_LIMIT) { 1000 } else { 60_000 }
                            }
                            Err(error) if error.downcast_ref::<crate::maintenance::CompactionBudgetExceeded>().is_some() => {
                                self.maintenance_deferred = true;
                                60_000
                            }
                            Err(error) => return Err(error),
                        };
                        next_compaction = now_ms().saturating_add(delay);
                    }
                    self.refresh_health()?;
                }
            }
        }
        Ok(())
    }

    fn launch_due(&mut self) -> Result<()> {
        if self
            .quiesce_until
            .is_some_and(|until| until > tokio::time::Instant::now())
        {
            return Ok(());
        }
        self.quiesce_until = None;
        let now = now_ms();
        let watches = lock(&self.registry)?.list()?;
        let mut due: Vec<_> = watches
            .iter()
            .rev()
            .filter(|watch| {
                watch.lifecycle == Lifecycle::Active
                    && watch.eligibility == Eligibility::Eligible
                    && watch.pending_operation_id.is_none()
                    && watch.running_attempt_id.is_none()
                    && now >= watch.next_attempt_ms
                    && (watch.coalesced_due || now >= watch.next_due_ms)
                    && watch.store_verified()
                    && watch.registration.as_ref().is_some_and(|registration| {
                        self.clients.ready(
                            &registration.backend_profile,
                            &registration.sender,
                            watch.logical_store_id.as_deref(),
                        )
                    })
            })
            .collect();
        while let Some(watch) = due.pop() {
            if self.attempts.len() >= self.concurrency {
                break;
            }
            let registration = watch
                .registration
                .as_ref()
                .context("v2 registration missing")?;
            let shared = registration.shared_observation.as_ref();
            let mut ids = vec![watch.id.as_str()];
            if shared.is_some_and(|source| source.has_known_scopes()) {
                due.retain(|candidate| {
                    if ids.len() < MAX_OBSERVATION_MEMBERS && can_share(watch, candidate) {
                        ids.push(candidate.id.as_str());
                        false
                    } else {
                        true
                    }
                });
            }
            let observation_id = shared.map(|_| format!("observation-{}", Uuid::new_v4()));
            let members = lock(&self.registry)?.begin_observation(
                &ids,
                &self.id,
                now,
                observation_id.as_deref(),
            )?;
            let attempt = &members[0].1;
            // Opted-in detectors see only source context, even for a single reader.
            let (id, activated_at, last_success_at) = match shared {
                Some(source) => (source.source_id.clone(), attempt.started_at.clone(), None),
                None => (
                    watch.id.clone(),
                    watch.activated_at.clone(),
                    watch.last_success_at.clone(),
                ),
            };
            let request = DetectorRequest {
                schema_version: 2,
                attempt: AttemptRequest {
                    id: observation_id.unwrap_or_else(|| attempt.id.clone()),
                    now: attempt.started_at.clone(),
                },
                watch: WatchRequest {
                    id,
                    activated_at,
                    last_success_at,
                    parameters: registration.parameters.clone(),
                },
                state: watch.state.clone(),
            };
            let bytes = protocol_v2::encode_request(&request)?;
            let spec = ProcessSpec {
                command: registration.command.clone(),
                working_directory: registration.working_directory.clone(),
                environment_allowlist: registration.environment_allowlist.clone(),
                timeout: Duration::from_secs(registration.timeout_seconds),
                containment_directory: self.containment_directory.clone(),
            };
            let (cancel, receive) = oneshot::channel();
            let cancel = Arc::new(cancel);
            for id in ids {
                self.cancellations.insert(id.to_owned(), cancel.clone());
            }
            let registry = self.registry.clone();
            let attempt_ids: Vec<_> = members.iter().map(|(_, a)| a.id.clone()).collect();
            self.attempts.spawn(async move {
                let output = process::execute(&spec, bytes, receive, move |identity| async move {
                    (|| -> Result<()> {
                        lock(&registry)?
                            .bind_containment(&attempt_ids, serde_json::to_value(identity)?)
                    })()
                    .map_err(|error| error.to_string())
                })
                .await;
                CompletedObservation { members, output }
            });
        }
        Ok(())
    }

    async fn complete_observation(&mut self, completion: CompletedObservation) -> Result<()> {
        let result = completion
            .output
            .as_ref()
            .map_err(|error| (process_category(error), error.to_string()))
            .and_then(|output| {
                protocol_v2::parse_result(&output.stdout)
                    .map_err(|error| (protocol_category(&error), error.to_string()))
            });
        for (watch, attempt) in &completion.members {
            self.cancellations.remove(&watch.id);
            if let Some(excerpt) = completion.stderr_excerpt() {
                lock(&self.registry)?.record_stderr(&attempt.id, excerpt)?;
            }
            if !lock(&self.registry)?.attempt_is_current(attempt)? {
                lock(&self.registry)?.fail_attempt(
                    &attempt.id,
                    DiagnosticCategory::RuntimeInterrupted,
                    "registration or lifecycle changed during attempt",
                    now_ms(),
                )?;
            } else {
                match &result {
                    Ok(result) => self.complete_attempt(watch, attempt, result).await?,
                    Err((category, message)) => lock(&self.registry)?.fail_attempt(
                        &attempt.id,
                        *category,
                        message,
                        now_ms(),
                    )?,
                }
            }
            if completion
                .output
                .as_ref()
                .is_err_and(|error| error.category() == "orphan-containment-unproven")
            {
                lock(&self.registry)?
                    .block_watch(&watch.id, BlockedReason::OrphanContainmentUnproven)?;
            }
        }
        Ok(())
    }

    async fn complete_attempt(
        &mut self,
        watch: &Watch,
        attempt: &Attempt,
        result: &protocol_v2::DetectorResult,
    ) -> Result<()> {
        if result.outcome == Outcome::Degraded {
            return lock(&self.registry)?.fail_attempt(
                &attempt.id,
                DiagnosticCategory::DetectorDegraded,
                "detector returned degraded",
                now_ms(),
            );
        }
        let next_state = result.next_state.as_ref().unwrap_or(&watch.state).clone();
        let terminal = result.outcome == Outcome::Terminal;
        let registration = watch
            .registration
            .as_ref()
            .context("registration missing")?;
        if let Some(event) = result.event.as_ref().filter(|event| {
            registration
                .shared_observation
                .as_ref()
                .is_none_or(|shared| shared.accepts(&event.kind))
        }) {
            let client = self
                .clients
                .get(&registration.backend_profile)
                .context("client missing")?;
            let proposal = EventProposal {
                event: event.clone(),
                next_state,
                terminal,
            };
            let prepared =
                crate::staging::prepare(&client, watch, attempt, proposal, now_ms()).await;
            match prepared {
                Ok(operation) => {
                    lock(&self.registry)?.stage(&operation, now_ms())?;
                    // Stage all subscribers before any send. The ordinary recovery
                    // tick handles each staged operation independently.
                    if attempt.observation_id.is_some() {
                        Ok(())
                    } else {
                        self.recover(&operation.operation_id, false).await
                    }
                }
                Err(error) => lock(&self.registry)?.fail_attempt(
                    &attempt.id,
                    DiagnosticCategory::SendFailure,
                    &error.to_string(),
                    now_ms(),
                ),
            }
        } else {
            lock(&self.registry)?.finish_direct(&attempt.id, next_state, terminal, now_ms())
        }
    }

    async fn recover(&mut self, id: &str, manual: bool) -> Result<()> {
        if !manual && !lock(&self.registry)?.expire_recovery(id, now_ms())? {
            return Ok(());
        }
        let operation = lock(&self.registry)?
            .operation(id)?
            .context("pending operation missing")?;
        if crate::staging::verify(&operation).is_err() {
            lock(&self.registry)?.block_operation(id, BlockedReason::OperationIdentityConflict)?;
            return Ok(());
        }
        let profile = &operation.registration.backend_profile;
        let Some(client) = self.clients.get(profile) else {
            return Ok(());
        };
        if client.logical_store_id() != &operation.recovery.logical_store_id
            || client.responsibility() != &operation.recovery.responsibility
        {
            return lock(&self.registry)?.evidence(
                id,
                SendEvidence::Reconciliation(Err(ApplicationClientError::StoreBindingMismatch {
                    staged: operation.recovery.logical_store_id.clone(),
                    current: client.logical_store_id().clone(),
                })),
                now_ms(),
            );
        }
        let send = !manual
            && matches!(
                operation.status,
                OperationStatus::Staged | OperationStatus::RetryPermitted
            );
        if send
            && !self.clients.ready(
                profile,
                &operation.envelope.sender,
                Some(&operation.recovery.logical_store_id.0),
            )
        {
            return Ok(());
        }
        if !lock(&self.registry)?.reserve_recovery(id, send, manual, now_ms())? {
            return Ok(());
        }
        #[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
        if send
            && self
                .send_barrier
                .as_ref()
                .is_some_and(|barrier| barrier.event_sequence == operation.event_sequence)
        {
            // Hold the real send after readiness admission while the fixture induces its fault.
            let barrier = self.send_barrier.take().expect("send barrier present");
            barrier.reached.send(()).expect("send barrier observer");
            barrier.resume.await.expect("send barrier release");
        }
        let evidence = if send {
            let result = bounded(client.send(operation.envelope.clone())).await;
            if let Err(error) = &result {
                if matches!(
                    error,
                    ApplicationClientError::MembershipLost { .. }
                        | ApplicationClientError::Collision(_)
                        | ApplicationClientError::DaemonBootstrap(_)
                        | ApplicationClientError::Unavailable(_)
                        | ApplicationClientError::UnsupportedCapability(_)
                        | ApplicationClientError::TransportUncertain(_)
                        | ApplicationClientError::Indeterminate { .. }
                ) {
                    self.clients.invalidate(profile, error.clone());
                }
            }
            SendEvidence::send(result)
        } else {
            SendEvidence::Reconciliation(
                bounded(client.reconcile_operation(&operation.recovery)).await,
            )
        };
        lock(&self.registry)?.evidence(id, evidence, now_ms())
    }

    fn refresh_health(&self) -> Result<()> {
        let registry = lock(&self.registry)?;
        let health = self.current_health(&registry, &registry.list()?)?;
        registry.save_runtime(&health)
    }

    fn current_health(&self, registry: &Registry, watches: &[Watch]) -> Result<RuntimeHealth> {
        let mut health = registry
            .runtime(&self.id)?
            .context("runtime record missing")?;
        health.senders = self.clients.health.values().cloned().collect();
        health.retention = registry.retention(None)?;
        health.registry_revision = registry.revision()?;
        health.reconciled_registry_revision = self.reconciled_registry_revision;
        health.diagnostics.clear();
        if self.reconciled_registry_revision != Some(health.registry_revision)
            || self.clients.reconciliation_needed
        {
            health
                .diagnostics
                .push(RuntimeDiagnostic::MembershipReconciliationPending);
        }
        for watch in watches {
            let Some(registration) = &watch.registration else {
                continue;
            };
            if watch.lifecycle == Lifecycle::Removed && watch.pending_operation_id.is_none() {
                continue;
            }
            let ready = self.clients.ready(
                &registration.backend_profile,
                &registration.sender,
                watch.logical_store_id.as_deref(),
            );
            let position = health
                .senders
                .iter()
                .position(|sender| sender.backend_profile == registration.backend_profile);
            let sender = if let Some(position) = position {
                &mut health.senders[position]
            } else {
                health.senders.push(SenderHealth {
                    backend_profile: registration.backend_profile.clone(),
                    required_senders: Vec::new(),
                    logical_store_id: None,
                    ready: false,
                    membership: Vec::new(),
                    lifecycle: None,
                    compensation: Vec::new(),
                    error: None,
                });
                health
                    .senders
                    .last_mut()
                    .expect("inserted required sender profile")
            };
            sender.required_senders.push(registration.sender.clone());
            sender.ready &= ready;
        }
        for sender in &mut health.senders {
            sender.required_senders.sort();
            sender.required_senders.dedup();
        }
        if health.senders.iter().any(|sender| !sender.ready) {
            health.diagnostics.push(RuntimeDiagnostic::SenderUnready);
        }
        if health
            .senders
            .iter()
            .any(|sender| sender.lifecycle.as_ref().is_some_and(|l| !l.ready))
        {
            health
                .diagnostics
                .push(RuntimeDiagnostic::PartialMembership);
        }
        if health
            .senders
            .iter()
            .any(|sender| sender.membership.iter().any(|m| m.inbound_actionable > 0))
        {
            health
                .diagnostics
                .push(RuntimeDiagnostic::InboundActionableBacklog);
        }
        if health.retention.warning {
            health.diagnostics.push(RuntimeDiagnostic::RetentionWarning);
        }
        if self.maintenance_deferred {
            health
                .diagnostics
                .push(RuntimeDiagnostic::MaintenanceDeferred);
        }
        if watches
            .iter()
            .any(|watch| watch.blocked_reason == Some(BlockedReason::OrphanContainmentUnproven))
        {
            health
                .diagnostics
                .push(RuntimeDiagnostic::ContainmentUnproven);
        }
        health.production_ready = health.diagnostics.is_empty() && health.restart_reconciled;
        Ok(health)
    }

    fn owner_snapshot(&self, registry: &Registry) -> Result<crate::inspection::Owner> {
        let watches = registry.list()?;
        let health = self.current_health(registry, &watches)?;
        Ok(crate::inspection::Owner::snapshot(
            registry.responsibility.clone(),
            self.installation.clone(),
            health,
            watches,
            self.installation.is_some() && registry.requires_shared_observations()?,
        ))
    }

    async fn manage(&mut self, command: Command) -> Result<Response> {
        let allow_match = matches!(command, Command::RegisterOrMatch { .. });
        match command {
            Command::Inspect => {
                let registry = lock(&self.registry)?;
                Ok(Response::Owner(self.owner_snapshot(&registry)?))
            }
            Command::Register {
                json,
                working_directory,
            }
            | Command::RegisterOrMatch {
                json,
                working_directory,
            } => {
                let registration = match protocol_v2::parse_registration(&json, &working_directory)
                {
                    Ok(registration) => registration,
                    Err(error) => {
                        return self.refuse(
                            None,
                            "register",
                            Refusal::InvalidRegistration,
                            &error.to_string(),
                        )
                    }
                };
                let mut registry = lock(&self.registry)?;
                Ok(Response::Mutation(if allow_match {
                    registry.register_or_match(registration, now_ms())?
                } else {
                    registry.register(registration, now_ms())?
                }))
            }
            Command::List {
                include_removed,
                include_unsupported,
            } => Ok(Response::Watches(
                lock(&self.registry)?
                    .list()?
                    .into_iter()
                    .filter(|w| {
                        (include_removed || w.lifecycle != Lifecycle::Removed)
                            && (include_unsupported || w.schema_version == 2)
                    })
                    .collect(),
            )),
            Command::Show { id } => Ok(Response::Watch(lock(&self.registry)?.get(&id)?)),
            Command::Pause { id } => self.mutate(&id, Change::Pause),
            Command::Resume { id } => {
                let previous = lock(&self.registry)?.containment_for_resume(&id)?;
                if let Some(previous) = previous {
                    let ended = containment_ended(&previous).await;
                    lock(&self.registry)?.recheck_containment(&id, |_| ended)?;
                }
                self.mutate(&id, Change::Resume)
            }
            Command::Update {
                id,
                json,
                working_directory,
                state,
            } => {
                let registration = match protocol_v2::parse_registration(&json, &working_directory)
                {
                    Ok(registration) => registration,
                    Err(error) => {
                        return self.refuse(
                            Some(&id),
                            "update",
                            Refusal::InvalidRegistration,
                            &error.to_string(),
                        )
                    }
                };
                if let Some(value) = &state {
                    match protocol_v2::canonical_bytes(value) {
                        Ok(bytes) if bytes.len() <= 256 * 1024 => {}
                        Ok(_) => {
                            return self.refuse(
                                Some(&id),
                                "update",
                                Refusal::InvalidState,
                                "state replacement exceeds 256 KiB",
                            )
                        }
                        Err(error) => {
                            return self.refuse(
                                Some(&id),
                                "update",
                                Refusal::InvalidState,
                                &error.to_string(),
                            )
                        }
                    }
                }
                self.mutate(
                    &id,
                    Change::Update {
                        registration: Box::new(registration),
                        state,
                    },
                )
            }
            Command::GrantReconciliation {
                id,
                attempts,
                seconds,
            } => self.mutate(&id, Change::GrantReconciliation { attempts, seconds }),
            Command::GrantSendRetry {
                id,
                attempts,
                seconds,
            } => self.mutate(&id, Change::GrantSendRetry { attempts, seconds }),
            Command::CloseNotAccepted { id } => self.mutate(&id, Change::CloseNotAccepted),
            Command::Remove { id } => self.mutate(&id, Change::Remove),
            Command::ReconcileNow { id } => {
                let watch = lock(&self.registry)?.get(&id)?;
                let Some(watch) = watch else {
                    return self.refuse(
                        Some(&id),
                        "reconcile-now",
                        Refusal::NotFound,
                        "watch not found",
                    );
                };
                let Some(operation) = watch.pending_operation_id.as_deref() else {
                    return self.refuse(
                        Some(&id),
                        "reconcile-now",
                        Refusal::NoPendingOperation,
                        "watch has no pending operation",
                    );
                };
                let profile = &watch
                    .registration
                    .as_ref()
                    .context("pending registration missing")?
                    .backend_profile;
                if self.clients.get(profile).is_none() {
                    return self.refuse(
                        Some(&id),
                        "reconcile-now",
                        Refusal::RecoveryUnavailable,
                        "selected backend client is unavailable",
                    );
                }
                self.recover(operation, true).await?;
                Ok(Response::Mutation(
                    lock(&self.registry)?.recovery_result(&watch)?,
                ))
            }
            Command::Health => {
                self.refresh_health()?;
                Ok(Response::Health(
                    lock(&self.registry)?
                        .runtime(&self.id)?
                        .context("runtime missing")?,
                ))
            }
            Command::WatchHealth { id } => {
                let registry = lock(&self.registry)?;
                let watch = registry.get(&id)?.context("watch not found")?;
                let ready = watch.registration.as_ref().is_some_and(|r| {
                    self.clients.ready(
                        &r.backend_profile,
                        &r.sender,
                        watch.logical_store_id.as_deref(),
                    )
                });
                Ok(Response::WatchHealth(registry.health(&id, ready)?))
            }
            Command::Attempts { id, limit } => Ok(Response::Attempts(
                lock(&self.registry)?.attempts(&id, limit)?,
            )),
            Command::Events { id, limit } => {
                Ok(Response::Events(lock(&self.registry)?.events(&id, limit)?))
            }
            Command::RemovedEvidence { id, limit } => {
                let registry = lock(&self.registry)?;
                anyhow::ensure!(
                    registry
                        .get(&id)?
                        .is_some_and(|w| w.lifecycle == Lifecycle::Removed),
                    "removed-evidence requires a removed watch"
                );
                Ok(Response::Events(registry.events(&id, limit)?))
            }
            Command::Pending { id } => {
                let registry = lock(&self.registry)?;
                let watch = registry.get(&id)?.context("watch not found")?;
                let pending = watch
                    .pending_operation_id
                    .as_deref()
                    .map(|id| registry.operation(id))
                    .transpose()?
                    .flatten();
                Ok(Response::Pending(pending.map(Box::new)))
            }
            Command::ReceiptEvidence {
                operation_id,
                limit,
            } => Ok(Response::ReceiptEvidence(
                lock(&self.registry)?.receipt_evidence(&operation_id, limit)?,
            )),
            Command::Compact => {
                let report = lock(&self.registry)?
                    .compact()
                    .context("compaction-failed")?;
                self.maintenance_deferred = false;
                self.refresh_health()?;
                Ok(Response::Compaction(report))
            }
            Command::Backup { path } => Ok(Response::Backup(
                lock(&self.registry)?
                    .backup(&path)
                    .context("backup-failed")?,
            )),
            Command::Handoff(target) => {
                let registry = lock(&self.registry)?;
                if self.installation.as_ref() != Some(&target.installation)
                    || self.id != target.runtime_id
                    || target.build_id != telex::install::BUILD_ID
                    || registry.responsibility != target.registry_id
                    || registry.revision()? != target.registry_revision
                {
                    return Ok(Response::HandoffRefused);
                }
                let owner = self.owner_snapshot(&registry)?;
                if owner.state(now_ms()) != "healthy" {
                    return Ok(Response::HandoffRefused);
                }
                #[cfg(any(windows, target_os = "macos"))]
                if let Some(grant) = &self.grant {
                    grant.verify_handoff()?;
                }
                if !self.attempts.is_empty() {
                    // Completions still take the normal durable path. A lost
                    // controller must not leave scheduling paused indefinitely.
                    self.quiesce_until = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                    return Ok(Response::Draining {
                        in_flight: self.attempts.len(),
                    });
                }
                self.stopping = true;
                Ok(Response::Stopping)
            }
            Command::Shutdown => {
                #[cfg(any(windows, target_os = "macos"))]
                if let Some(grant) = &self.grant {
                    grant.withdraw()?;
                }
                self.stopping = true;
                Ok(Response::Stopping)
            }
        }
    }

    fn refuse(
        &self,
        id: Option<&str>,
        action: &str,
        reason: Refusal,
        diagnostic: &str,
    ) -> Result<Response> {
        Ok(Response::Mutation(
            lock(&self.registry)?.refuse(id, action, reason, diagnostic)?,
        ))
    }

    fn mutate(&mut self, id: &str, change: Change) -> Result<Response> {
        let cancels = matches!(
            change,
            Change::Pause | Change::Remove | Change::Update { .. }
        );
        let result = lock(&self.registry)?.change(id, change, now_ms())?;
        if result.refusal.is_none() && cancels {
            self.cancellations.remove(id);
        }
        Ok(Response::Mutation(result))
    }
}

fn process_category(error: &process::ProcessFailure) -> DiagnosticCategory {
    match error.category() {
        "timeout" => DiagnosticCategory::Timeout,
        "output-limit" => DiagnosticCategory::OutputLimit,
        "runtime-interrupted" => DiagnosticCategory::RuntimeInterrupted,
        _ => DiagnosticCategory::ProcessFailure,
    }
}

async fn containment_ended(value: &serde_json::Value) -> bool {
    match serde_json::from_value::<ContainmentIdentity>(value.clone()) {
        Ok(identity) => matches!(
            process::probe_previous(&identity).await,
            process::ContainmentStatus::Ended
        ),
        Err(_) => false,
    }
}

fn protocol_category(error: &protocol_v2::ProtocolError) -> DiagnosticCategory {
    match error {
        protocol_v2::ProtocolError::Malformed(_) => DiagnosticCategory::MalformedOutput,
        protocol_v2::ProtocolError::Canonicalization(_) => {
            DiagnosticCategory::CanonicalizationFailed
        }

        protocol_v2::ProtocolError::OutputLimit(_) => DiagnosticCategory::OutputLimit,
    }
}

#[cfg(test)]
#[path = "runtime_management_tests.rs"]
mod tests;
