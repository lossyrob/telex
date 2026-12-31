mod diagnostics;
mod failure_detector;

use anyhow::Context;
use clap::Parser;
use std::process::ExitCode;
use telex_watcher::cli::{Action, Cli, InputError};
use telex_watcher::management::{Command, Response};
use telex_watcher::presentation::{transport_error_message, Envelope};
use telex_watcher::{transport, Runtime, RuntimeConfig};

#[tokio::main]
async fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().collect();
    let args = match Cli::try_parse_from(&arguments) {
        Ok(args) => args,
        Err(error) => {
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                let _ = error.print();
                return ExitCode::SUCCESS;
            }
            if arguments.iter().any(|argument| argument == "--json") {
                print_envelope(
                    &Envelope::error(
                        "parse",
                        "invalid-arguments",
                        "invalid or missing command arguments; use --help",
                    ),
                    true,
                );
            } else {
                let _ = error.print();
            }
            return ExitCode::from(2);
        }
    };
    if matches!(args.action, Some(Action::HandoffInfo)) {
        return finish(telex_watcher::managed::handoff_info(), args.json);
    }
    if let Some(Action::HandoffStatus { record }) = &args.action {
        return finish(
            telex_watcher::managed::handoff_status(&args, record.as_deref()).await,
            args.json,
        );
    }
    if let Some(Action::Ensure { record }) = &args.action {
        return finish(
            telex_watcher::managed::ensure(&args, record.as_deref()).await,
            args.json,
        );
    }
    let Some(registry) = args.registry.as_ref() else {
        print_envelope(
            &Envelope::error(
                args.command_name(),
                "invalid-arguments",
                "--registry or TELEX_WATCHER_REGISTRY is required",
            ),
            args.json,
        );
        return ExitCode::from(2);
    };
    if let Some(Action::DetectFailures { id }) = &args.action {
        return failure_detector::run(registry, id).await;
    }
    let command_name = args.command_name();
    let envelope = if matches!(args.action, Some(Action::Inspect)) {
        telex_watcher::inspection::inspect(registry, args.install_root.as_deref()).await
    } else if matches!(args.action, Some(Action::InitializeManaged)) {
        telex_watcher::managed::initialize(registry)
    } else if let Some(Action::Restore { file }) = &args.action {
        match telex_watcher::backup::restore(registry, file) {
            Ok(report) => Envelope {
                schema_version: telex_watcher::presentation::OUTPUT_SCHEMA_VERSION,
                command: command_name.into(),
                ok: true,
                result: Some(telex_watcher::presentation::ProjectedResult {
                    r#type: "restore".into(),
                    value: serde_json::to_value(report).expect("restore report serialization"),
                }),
                error: None,
            },
            Err(error) => {
                let code =
                    telex_watcher::maintenance::failure_code(&error).unwrap_or("restore-failed");
                eprint!(
                    "{}",
                    diagnostics::runtime_failure(&error.context("offline restore"))
                );
                Envelope::error(command_name, code, "offline restore refused or failed; inspect stderr and preserved evidence before retrying")
            }
        }
    } else if args.is_runtime() {
        match run_host(&args).await {
            Ok(()) => Envelope::from_response(
                command_name,
                &Response::Stopping,
                None,
                chrono::Utc::now().timestamp_millis(),
            ),
            Err(error) => Envelope::error(command_name, error.code, error.message),
        }
    } else {
        match args.management_command() {
            Err(error) => Envelope::error(command_name, error.code, error.message),
            Ok(command) => {
                let command = match telex_watcher::managed::prepare(&args, command).await {
                    Ok(command) => command,
                    Err(error) => return finish(*error, args.json),
                };
                let response = transport::execute_for_installation(
                    registry,
                    command,
                    args.filters().cloned(),
                    args.expected_installation.clone(),
                )
                .await;
                match response {
                    Ok(mut envelope) => {
                        envelope.command = command_name.into();
                        envelope
                    }
                    Err(error) if args.managed_record.is_some() && error.code == transport::TransportErrorCode::RuntimeNotRunning =>
                        Envelope::error(command_name, error.code(), "no owner answered; use telex watcher inspect, then ensure if authorized"),
                    Err(error) => Envelope::error(
                        command_name,
                        error.code(),
                        transport_error_message(error.code()),
                    ),
                }
            }
        }
    };
    finish(envelope, args.json)
}

fn finish(envelope: Envelope, json: bool) -> ExitCode {
    let exit = if envelope.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    };
    print_envelope(&envelope, json);
    exit
}

fn print_envelope(envelope: &Envelope, json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string(envelope).expect("safe output serialization")
        );
    } else {
        println!("{}", envelope.human());
    }
}

async fn run_host(args: &Cli) -> Result<(), InputError> {
    let install_root = args.install_root.clone().ok_or(InputError {
        code: "install-root-required",
        message: "runtime startup requires --install-root or TELEX_INSTALL_ROOT",
    })?;
    let mut config = RuntimeConfig::installed(
        args.registry
            .clone()
            .expect("registry checked before runtime dispatch"),
        install_root,
    );
    config.concurrency = usize::from(args.concurrency);
    let registry = config.registry.clone();
    let (runtime, management) = match &args.action {
        Some(Action::RunManaged {
            record,
            fingerprint,
        }) => telex_watcher::managed::open(config, record, fingerprint).await,
        _ => Runtime::open(config),
    }
    .context("runtime open")
    .map_err(host_error)?;
    host(&registry, runtime, management)
        .await
        .map_err(host_error)
}

fn host_error(error: anyhow::Error) -> InputError {
    if error
        .chain()
        .any(|cause| cause.to_string() == "registry-already-owned")
    {
        InputError {
            code: "registry-already-owned",
            message: "another runtime owns this registry; manage the existing owner instead",
        }
    } else if let Some(code) = telex_watcher::maintenance::failure_code(&error) {
        InputError {
            code,
            message: "registry startup refused; inspect registry version and backup provenance before recovery",
        }
    } else if let Some(error) = error.downcast_ref::<transport::TransportError>() {
        InputError {
            code: error.code(),
            message: transport_error_message(error.code()),
        }
    } else {
        eprint!("{}", diagnostics::runtime_failure(&error));
        InputError {
            code: "runtime-failed",
            message: "runtime startup or execution failed; inspect stderr for the stage and cause",
        }
    }
}

async fn host(
    registry: &std::path::Path,
    runtime: Runtime,
    management: telex_watcher::management::LocalManagement,
) -> anyhow::Result<()> {
    let ownership = runtime.retain_registry_ownership();
    // Binding must follow ownership acquisition, never create an offline management owner.
    let server = transport::Server::bind(registry, management.clone()).context("endpoint bind")?;
    let mut server = tokio::spawn(server.run());
    let mut owner = tokio::spawn(runtime.run());
    let mut server_finished = false;
    let mut transport_shutdown = true;
    let mut result = tokio::select! {
        result = &mut owner => task_result(result, "runtime run"),
        result = &mut server => {
            server_finished = true;
            match result {
                Ok(Ok(())) => task_result(owner.await, "runtime run"),
                result => {
                    // A failed listener is not an operator withdrawal. Close
                    // the last sender so the owner performs ordinary teardown.
                    drop(management);
                    let _ = owner.await;
                    task_result(result, "management server")
                }
            }
        }
        signal = shutdown_signal() => {
            transport_shutdown = false;
            let shutdown = management.execute(Command::Shutdown).await;
            let result = task_result(owner.await, "runtime run");
            signal.context("shutdown signal")
                .and(shutdown.map(|_| ()).context("runtime shutdown"))
                .and(result)
        }
    };
    if !server_finished && result.is_ok() && transport_shutdown {
        // A transport Shutdown must finish its Stopping response before listener cleanup.
        if let Ok(server_result) = tokio::time::timeout(
            transport::WRITE_TIMEOUT + std::time::Duration::from_secs(1),
            &mut server,
        )
        .await
        {
            server_finished = true;
            result = task_result(server_result, "management server");
        }
    }
    if !server_finished {
        server.abort();
        let _ = server.await;
    }
    drop(ownership);
    result
}

fn task_result(
    result: Result<anyhow::Result<()>, tokio::task::JoinError>,
    stage: &'static str,
) -> anyhow::Result<()> {
    result.context(stage)?.context(stage)
}

async fn shutdown_signal() -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_context_preserves_specific_transport_codes() {
        for code in [
            transport::TransportErrorCode::Io,
            transport::TransportErrorCode::Unauthorized,
            transport::TransportErrorCode::RuntimeNotRunning,
        ] {
            let error = transport::TransportError {
                code,
                message: "safe transport error".into(),
            };
            let error = anyhow::Error::new(error).context("endpoint bind");
            assert_eq!(host_error(error).code, code.as_str());
        }
    }

    #[test]
    fn task_failures_name_the_owner_or_management_stage() {
        for stage in ["runtime run", "management server"] {
            let error =
                task_result(Ok(Err(anyhow::anyhow!("listener failed"))), stage).unwrap_err();
            assert_eq!(error.to_string(), stage);
            assert_eq!(error.root_cause().to_string(), "listener failed");
        }
    }
}
