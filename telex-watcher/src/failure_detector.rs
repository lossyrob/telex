//! Opt-in v2 detector. The observing watch owns the episode and ordinary event delivery.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;
use telex_watcher::evidence::{DiagnosticCategory, Eligibility, Health, Lifecycle};
use telex_watcher::management::Command;
use telex_watcher::protocol_v2::{self, DetectorEvent, DetectorResult, Outcome, SCHEMA_VERSION};
use telex_watcher::transport;

const FAILURE_LIMIT: u32 = 3;
const MAX_INPUT: u64 = 1024 * 1024;

// Consume only the public health fields used here. Nullable evidence must be
// present, but unrelated additions to the owner's projection need not break us.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceHealth {
    schema_version: u32,
    detector_schema_version: u32,
    id: String,
    activated_at: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    last_success_at: Option<String>,
    lifecycle: Lifecycle,
    eligibility: Eligibility,
    health: Health,
    consecutive_failures: u32,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    diagnostic_category: Option<DiagnosticCategory>,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Episode {
    id: String,
    activated_at: String,
    last_success_at: Option<String>,
}

pub async fn run(registry: &Path, id: &str) -> ExitCode {
    let result = match detect(registry, id).await {
        Ok(result) => result,
        Err(reason) => {
            eprintln!("detect-failures: {reason}");
            DetectorResult {
                schema_version: SCHEMA_VERSION,
                outcome: Outcome::Degraded,
                next_state: None,
                event: None,
            }
        }
    };
    println!(
        "{}",
        serde_json::to_string(&result).expect("detector result")
    );
    ExitCode::SUCCESS
}

async fn detect(registry: &Path, id: &str) -> Result<DetectorResult, &'static str> {
    let mut input = Vec::new();
    std::io::stdin()
        .take(MAX_INPUT + 1)
        .read_to_end(&mut input)
        .map_err(|_| "cannot read detector request")?;
    if input.len() as u64 > MAX_INPUT {
        return Err("detector request exceeds byte limit");
    }
    let request = protocol_v2::parse_request(&input).map_err(|_| "invalid detector request")?;
    // Shared observations substitute a source ID for the subscriber ID, hiding self-watches.
    if request.attempt.id.starts_with("observation-") {
        return Err("shared observation is not supported");
    }
    if !registry.is_absolute() || request.watch.id == id || request.watch.parameters != json!({}) {
        return Err("use an absolute registry, a different watch ID and no parameters");
    }
    let previous = serde_json::from_value(request.state).map_err(|_| "invalid episode state")?;
    let command = Command::WatchHealth { id: id.to_owned() };
    let envelope = tokio::time::timeout(
        Duration::from_secs(5),
        transport::execute(registry, command, None),
    )
    .await
    .map_err(|_| "watch health query timed out")?
    .map_err(|_| "watch health unavailable; check the owner and source ID")?;
    let result = envelope
        .result
        .filter(|r| {
            envelope.ok
                && envelope.schema_version == telex_watcher::presentation::OUTPUT_SCHEMA_VERSION
                && envelope.command == "health"
                && r.r#type == "watchHealth"
        })
        .ok_or("missing watch health")?;
    let health: SourceHealth =
        serde_json::from_value(result.value).map_err(|_| "invalid watch health")?;
    if health.id != id
        || health.schema_version != SCHEMA_VERSION
        || health.detector_schema_version != SCHEMA_VERSION
        || protocol_v2::validate_timestamp(&health.activated_at).is_err()
        || health
            .last_success_at
            .as_deref()
            .is_some_and(|t| protocol_v2::validate_timestamp(t).is_err())
    {
        return Err("unsupported or mismatched watch health");
    }
    let result = evaluate(health, previous)?;
    protocol_v2::validate_result(&result).map_err(|_| "invalid detector result")?;
    Ok(result)
}

fn evaluate(
    health: SourceHealth,
    previous: Option<Episode>,
) -> Result<DetectorResult, &'static str> {
    let mut result = DetectorResult {
        schema_version: SCHEMA_VERSION,
        outcome: Outcome::Idle,
        next_state: Some(Value::Null),
        event: None,
    };
    match health.lifecycle {
        Lifecycle::Removed | Lifecycle::Terminal => {
            result.outcome = Outcome::Terminal;
            return Ok(result);
        }
        Lifecycle::Paused if health.health == Health::Inactive => return Ok(result),
        Lifecycle::Paused => return Err("source watch is blocked; inspect its health"),
        Lifecycle::Active => {}
    }
    let id = &health.id;
    let episode = Episode {
        id: id.clone(),
        activated_at: health.activated_at,
        last_success_at: health.last_success_at,
    };
    // Resume resets the counter without a commit. Neither it nor a pending send is recovery.
    let previous = previous.filter(|p| p.id == *id && p.activated_at == episode.activated_at);
    let count = health.consecutive_failures;
    let (kind, subject, body) = match (health.eligibility, health.health) {
        (Eligibility::ReconciliationPending, Health::Degraded) => {
            result.next_state = Some(json!(previous));
            return Ok(result);
        }
        (Eligibility::Eligible, Health::Degraded) => {
            let category = health
                .diagnostic_category
                .ok_or("missing failure category")?;
            if count < FAILURE_LIMIT
                || !matches!(
                    category,
                    DiagnosticCategory::ProcessFailure
                        | DiagnosticCategory::DetectorDegraded
                        | DiagnosticCategory::MalformedOutput
                        | DiagnosticCategory::CanonicalizationFailed
                        | DiagnosticCategory::OutputLimit
                        | DiagnosticCategory::Timeout
                )
            {
                result.next_state = Some(json!(previous));
                return Ok(result);
            }
            result.next_state = Some(json!(episode));
            if previous.as_ref() == Some(&episode) {
                return Ok(result);
            }
            let last = episode.last_success_at.as_deref().unwrap_or("none");
            let category = json!(category);
            (
                "watcher.detector.failing",
                format!("Watcher: {id} has not committed in {count} attempts"),
                format!(
                    "Watch {id}: {count} consecutive failures; latest: {}. Last successful scan: {last}. \
                     Inspect `telex watcher health {id}` and `telex watcher attempts {id} --limit 3` \
                     on the source installation.",
                    category.as_str().expect("diagnostic category is a string")
                ),
            )
        }
        (Eligibility::Eligible, Health::Ready)
            if count == 0 && health.diagnostic_category.is_none() =>
        {
            let Some(prior) = previous else {
                return Ok(result);
            };
            let Some(last) = &episode.last_success_at else {
                return Err("missing commit evidence during recovery");
            };
            if prior.last_success_at == episode.last_success_at {
                return Err("no new commit evidence during recovery");
            }
            (
                "watcher.detector.recovered",
                format!("Watcher: {id} committed again"),
                format!("Watch {id} committed a successful scan started at {last}."),
            )
        }
        _ => return Err("inconsistent active watch health"),
    };
    result.outcome = Outcome::Event;
    result.event = Some(DetectorEvent {
        kind: kind.into(),
        subject,
        body,
        metadata: json!({"watchId": id}),
    });
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_prior_commit_is_distinct_from_missing_evidence_and_blocking_is_not_a_pause() {
        let mut source = json!({
            "schemaVersion":2,"detectorSchemaVersion":2,"id":"source",
            "activatedAt":"2026-10-26T11:00:00Z","lastSuccessAt":null,
            "lifecycle":"active","eligibility":"eligible","health":"degraded",
            "consecutiveFailures":2,"diagnosticCategory":"process-failure",
            "futureOwnerField":"unrelated"
        });
        let read = |value: &Value| serde_json::from_value::<SourceHealth>(value.clone()).unwrap();
        assert_eq!(
            evaluate(read(&source), None).unwrap().outcome,
            Outcome::Idle
        );
        source["consecutiveFailures"] = json!(3);
        let alert = evaluate(read(&source), None).unwrap();
        assert_eq!(alert.outcome, Outcome::Event);
        assert!(alert
            .event
            .unwrap()
            .body
            .contains("latest: process-failure."));
        let previous = serde_json::from_value(alert.next_state.unwrap()).unwrap();
        source["lifecycle"] = json!("paused");
        source["eligibility"] = json!("inactive");
        source["health"] = json!("blocked");
        assert!(evaluate(read(&source), previous).is_err());
        source.as_object_mut().unwrap().remove("lastSuccessAt");
        assert!(serde_json::from_value::<SourceHealth>(source).is_err());
    }
}
