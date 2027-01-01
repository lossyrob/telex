//! Backend conformance suite: one shared battery of scenarios that runs against *any*
//! `Backend` implementation. A contributor adding a new backend implements the `Backend`
//! trait, wires up a fixture (a `Store` factory), and runs `cargo test` to prove their
//! backend honours the trait's contract.
//!
//! The scenarios assert only on *observable trait behavior* — never on storage internals —
//! so the same `run_all` battery validates SQLite, Postgres, and any future backend
//! identically. The battery is written generically over a `Store` factory so it can be
//! lifted into a standalone `telex-backend-tests` crate once the modular-backend crate
//! split (DECISIONS 0008) happens.
//!
//! Fixtures:
//! - **SQLite** runs by default in CI: each `Store` is a fresh temp-file database.
//! - **Postgres** runs only when `TELEX_PG_URL` is set, against an isolated schema
//!   (`TELEX_PG_SCHEMA`, default `telex_conformance`, suffixed per run); it is dropped and
//!   recreated per run and *skips cleanly* (does not fail) when no database is configured,
//!   so CI without a Postgres server stays green.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use telex::backend::Backend;
use telex::model::{
    now_ms, Attention, DeliveryOutcome, EpochClaimResult, LeaseClaim, LeaseOutcome, NewMessage,
};

type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// A handle to one underlying store. `connect` opens a *fresh connection* to the **same**
/// store every time, so scenarios that need multiple concurrent occupants (lease
/// exclusivity, concurrent inserts) can model independent processes. A new `Store`
/// produced by the harness factory always starts empty.
#[derive(Clone)]
struct Store {
    connect: Arc<dyn Fn() -> BoxFut<Arc<dyn Backend>> + Send + Sync>,
}

impl Store {
    async fn connect(&self) -> Arc<dyn Backend> {
        (self.connect)().await
    }
}

// ----------------------------------------------------------------------------------------
// Builders
// ----------------------------------------------------------------------------------------

fn new_msg(to: &str) -> NewMessage {
    NewMessage {
        parent_id: None,
        from_addr: None,
        to_addr: to.to_string(),
        cc: None,
        kind: "note".to_string(),
        attention: Attention::Background,
        requires_disposition: false,
        subject: None,
        body: "body".to_string(),
        metadata: None,
        sent_at_ms: now_ms(),
    }
}

fn new_claim(addr: &str, occupant: &str) -> LeaseClaim {
    LeaseClaim {
        address: addr.to_string(),
        occupant: occupant.to_string(),
        host: "host".to_string(),
        principal: "principal".to_string(),
        description: Some("holder".to_string()),
        tags: None,
        scope: None,
        pid: 1,
    }
}

// ----------------------------------------------------------------------------------------
// The shared battery
// ----------------------------------------------------------------------------------------

/// Run every scenario against fresh, empty stores produced by `make_store`.
async fn run_all<F>(make_store: F)
where
    F: Fn() -> BoxFut<Store>,
{
    // Coverage checklist — every `Backend` trait method must be exercised by at least one
    // scenario here; when the trait grows, add the method + a scenario so the battery fails
    // loudly instead of silently leaving new contract surface untested:
    //   kind / capabilities / notify_new ........ capabilities_and_signals
    //   init_schema ............................. schema_idempotent
    //   ensure_address / get_address /
    //     set_address_status / list_addresses ... addresses_directory
    //   claim_lease / heartbeat / release_lease /
    //     get_lease / occupancy ................. leases_liveness
    //   fetch_undelivered ....................... undelivered_delivery, delivery_backlog, concurrency
    //   mark_delivered .......................... undelivered_delivery, delivery_backlog
    //   insert_message / get_message /
    //     thread_messages ....................... messages_threading
    //   inbox ................................... inbox_derivation
    //   message_wake_counts / undelivered_counts . message_wake_observation
    //   pending_unconsumed_count / inbound_actionable_count /
    //     pending_and_actionable_counts ......... actionable_and_pending_counts
    //   claim_epoch_lease / heartbeat_epoch /
    //     release_epoch_lease / reset_epoch_lease
    //     / mark_consumed_if_current_owner ...... epoch_leases_and_ack_fence
    //   record/clear/detach_tombstone .......... detach_tombstones
    //   record/clear/application_detach_intent /
    //     release_epoch_lease_for_application_detach ... application_detach_intents
    //   insert_disposition / dispositions_for ... dispositions, inbox_derivation
    //   export .................................. export_filters
    capabilities_and_signals(make_store().await).await;
    schema_idempotent(make_store().await).await;
    addresses_directory(make_store().await).await;
    leases_liveness(make_store().await).await;
    undelivered_delivery(make_store().await).await;
    delivery_backlog(make_store().await).await;
    epoch_leases_and_ack_fence(make_store().await).await;
    epoch_concurrent_first_claim(make_store().await).await;
    detach_tombstones(make_store().await).await;
    application_detach_intents(make_store().await).await;
    messages_threading(make_store().await).await;
    inbox_derivation(make_store().await).await;
    message_wake_observation(make_store().await).await;
    actionable_and_pending_counts(make_store().await).await;
    dispositions(make_store().await).await;
    export_filters(make_store().await).await;
    concurrency(make_store().await).await;
}

/// Epoch leases + explicit Ack fence: the durable owner/epoch row is the authority
/// for Ack, stale reclaim advances epochs, old owners get NotOwner, and reset preserves
/// the epoch high-water.
async fn epoch_leases_and_ack_fence(store: Store) {
    let b = store.connect().await;
    let addr = "epoch:1";

    let first = match b.claim_epoch_lease(addr, "owner-a", 15).await.unwrap() {
        EpochClaimResult::Claimed(claimed) => claimed,
        other => panic!("expected first epoch claim, got {other:?}"),
    };
    assert_eq!(first.lease_epoch, 1);
    let store_id = b.logical_store_id().await.unwrap();
    let previous = Some((store_id.as_str(), "owner-a", first.lease_epoch));
    for wrong in [
        ("other-store", "owner-a", first.lease_epoch),
        (store_id.as_str(), "other-owner", first.lease_epoch),
    ] {
        assert!(b
            .claim_epoch_lease_checked(addr, "returning", 0, Some(wrong))
            .await
            .unwrap_err()
            .is::<telex::backend::HandoffRefusal>());
    }
    assert!(matches!(
        b.claim_epoch_lease_checked(addr, "returning", 15, previous)
            .await
            .unwrap(),
        EpochClaimResult::AlreadyOwned { .. }
    ));
    assert!(b
        .heartbeat_epoch(addr, "owner-a", first.lease_epoch)
        .await
        .unwrap());

    match b.claim_epoch_lease(addr, "owner-b", 15).await.unwrap() {
        EpochClaimResult::AlreadyOwned {
            lease_epoch,
            owner_instance_id,
            ..
        } => {
            assert_eq!(lease_epoch, first.lease_epoch);
            assert_eq!(owner_instance_id, "owner-a");
        }
        other => panic!("live owner should block claim, got {other:?}"),
    }

    let message = b.insert_message(&new_msg(addr)).await.unwrap();
    assert_eq!(
        b.mark_consumed_if_current_owner(addr, "owner-b", first.lease_epoch + 1, message.id)
            .await
            .unwrap(),
        DeliveryOutcome::NotOwner,
        "NotOwner has precedence for non-current owners"
    );
    assert_eq!(
        b.mark_consumed_if_current_owner(addr, "owner-a", first.lease_epoch, message.id)
            .await
            .unwrap(),
        DeliveryOutcome::Marked
    );
    assert_eq!(
        b.mark_consumed_if_current_owner(addr, "owner-a", first.lease_epoch, message.id)
            .await
            .unwrap(),
        DeliveryOutcome::AlreadyConsumed
    );

    assert!(b
        .release_epoch_lease(addr, "owner-a", first.lease_epoch)
        .await
        .unwrap());
    let second = match b
        .claim_epoch_lease_checked(addr, "owner-b", 15, previous)
        .await
        .unwrap()
    {
        EpochClaimResult::Claimed(claimed) => claimed,
        other => panic!("expected successor claim after release, got {other:?}"),
    };
    assert_eq!(second.lease_epoch, first.lease_epoch + 1);

    assert_eq!(
        b.reset_epoch_lease(addr).await.unwrap(),
        Some(second.lease_epoch)
    );
    // Even a released successor cannot be reclaimed with the first owner's evidence.
    assert!(b
        .claim_epoch_lease_checked(addr, "returning", 0, previous)
        .await
        .unwrap_err()
        .is::<telex::backend::HandoffRefusal>());
    let third = match b.claim_epoch_lease(addr, "owner-c", 15).await.unwrap() {
        EpochClaimResult::Claimed(claimed) => claimed,
        other => panic!("expected successor claim after reset, got {other:?}"),
    };
    assert_eq!(third.lease_epoch, second.lease_epoch + 1);
}

async fn detach_tombstones(store: Store) {
    let b = store.connect().await;
    let addr = "detach:1";
    let claimed = match b.claim_epoch_lease(addr, "owner-a", 15).await.unwrap() {
        EpochClaimResult::Claimed(claimed) => claimed,
        other => panic!("expected claim, got {other:?}"),
    };
    assert!(
        b.release_epoch_lease_for_detach(
            addr,
            "owner-a",
            claimed.lease_epoch,
            "session-a",
            "Detach",
        )
        .await
        .unwrap()
    );
    let tombstone = b
        .detach_tombstone("session-a", addr)
        .await
        .unwrap()
        .expect("detach tombstone");
    assert_eq!(tombstone.reason, "Detach");
    b.clear_detach_tombstone("session-a", addr).await.unwrap();
    assert!(b
        .detach_tombstone("session-a", addr)
        .await
        .unwrap()
        .is_none());
}

async fn application_detach_intents(store: Store) {
    let b = store.connect().await;
    let responsibility = "application";
    let first_address = "application-detach:1";
    let claimed = match b
        .claim_epoch_lease(first_address, "owner-a", 15)
        .await
        .unwrap()
    {
        EpochClaimResult::Claimed(claimed) => claimed,
        other => panic!("expected claim, got {other:?}"),
    };
    assert!(b
        .release_epoch_lease_for_application_detach(
            first_address,
            "owner-a",
            claimed.lease_epoch,
            responsibility,
            "runtime-a",
            "send-only",
            "ApplicationDetach",
        )
        .await
        .unwrap());
    let first = b
        .application_detach_intent(responsibility, first_address)
        .await
        .unwrap()
        .expect("application detach intent");
    assert_eq!(first.runtime_id, "runtime-a");
    assert_eq!(first.capability, "send-only");
    assert_eq!(first.reason, "ApplicationDetach");

    b.record_application_detach_intent(
        responsibility,
        "application-detach:2",
        "runtime-b",
        "bidirectional",
        "CompensationDetach",
    )
    .await
    .unwrap();
    let intents = b.application_detach_intents(responsibility).await.unwrap();
    assert_eq!(
        intents
            .iter()
            .map(|intent| intent.address.as_str())
            .collect::<Vec<_>>(),
        vec!["application-detach:1", "application-detach:2"]
    );

    b.clear_application_detach_intent(responsibility, first_address)
        .await
        .unwrap();
    assert!(b
        .application_detach_intent(responsibility, first_address)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        b.application_detach_intents(responsibility)
            .await
            .unwrap()
            .len(),
        1
    );
}

async fn epoch_concurrent_first_claim(store: Store) {
    let addr = "epoch:first-race";
    let first_backend = store.connect().await;
    let second_backend = store.connect().await;
    let first = {
        tokio::spawn(async move {
            first_backend
                .claim_epoch_lease(addr, "owner-race-a", 15)
                .await
                .expect("first concurrent claim must not error")
        })
    };
    let second = {
        tokio::spawn(async move {
            second_backend
                .claim_epoch_lease(addr, "owner-race-b", 15)
                .await
                .expect("second concurrent claim must not error")
        })
    };
    let results = vec![first.await.unwrap(), second.await.unwrap()];
    let claimed = results
        .iter()
        .filter(|result| matches!(result, EpochClaimResult::Claimed(_)))
        .count();
    let already_owned = results
        .iter()
        .filter(|result| matches!(result, EpochClaimResult::AlreadyOwned { .. }))
        .count();
    assert_eq!(claimed, 1, "exactly one fresh claimant should win");
    assert_eq!(already_owned, 1, "the loser should see AlreadyOwned");
}

/// Capabilities + signals smoke coverage: `kind`, `capabilities`, and the best-effort
/// `notify_new` must be callable and self-consistent, so a new backend can't leave the
/// metadata/notify surface silently untested.
async fn capabilities_and_signals(store: Store) {
    let b = store.connect().await;

    assert!(
        !b.kind().is_empty(),
        "kind() must be a non-empty backend name"
    );
    let caps = b.capabilities();
    assert!(
        !caps.push.is_empty(),
        "capabilities.push must describe a delivery mechanism"
    );
    assert!(
        !caps.lease.is_empty(),
        "capabilities.lease must describe a liveness mechanism"
    );

    // notify_new is a best-effort signal (a no-op where push is unsupported); it must never
    // error, even for an address with no occupant or messages.
    b.notify_new("sig:1", 1, now_ms())
        .await
        .expect("notify_new must be a safe best-effort signal");
}

/// `init_schema` must be safe to call repeatedly *and non-destructive*: re-initialising a
/// store that already holds data must preserve it (a backend that drops/recreates tables on
/// init would corrupt a live store and must fail here).
async fn schema_idempotent(store: Store) {
    let b = store.connect().await;

    // Seed one of each persisted entity (connect already ran init_schema once).
    b.ensure_address("idem:1", Some("d"), None, None)
        .await
        .unwrap();
    let mut needs = new_msg("idem:1");
    needs.requires_disposition = true;
    let m = b.insert_message(&needs).await.unwrap();
    b.insert_disposition(m.id, "idem:1", "acknowledged", None, None)
        .await
        .unwrap();
    b.claim_lease(&new_claim("idem:1", "A"), 15).await.unwrap();

    // Re-initialising repeatedly must be a no-op that preserves existing data.
    for _ in 0..3 {
        b.init_schema()
            .await
            .expect("init_schema must be idempotent");
    }

    assert!(
        b.get_address("idem:1").await.unwrap().is_some(),
        "init_schema must not drop existing addresses"
    );
    assert!(
        b.get_message(m.id).await.unwrap().is_some(),
        "init_schema must not drop existing messages"
    );
    assert_eq!(
        b.dispositions_for(m.id).await.unwrap().len(),
        1,
        "init_schema must not drop existing dispositions"
    );
    assert!(
        b.get_lease("idem:1").await.unwrap().is_some(),
        "init_schema must not drop existing leases"
    );
}

/// Addresses/directory: ensure/get/list; status transitions; retired drops from default
/// listings; scope filtering.
async fn addresses_directory(store: Store) {
    let b = store.connect().await;

    b.ensure_address("addr:1", Some("desc"), Some("scope:x"), Some("t1,t2"))
        .await
        .unwrap();
    let a = b
        .get_address("addr:1")
        .await
        .unwrap()
        .expect("address exists");
    assert_eq!(a.address, "addr:1");
    assert_eq!(a.description.as_deref(), Some("desc"));
    assert_eq!(a.scope.as_deref(), Some("scope:x"));
    assert_eq!(a.tags.as_deref(), Some("t1,t2"));
    assert_eq!(a.status, "active");

    // ensure with a None description must not clobber the existing one.
    b.ensure_address("addr:1", None, None, None).await.unwrap();
    let a = b.get_address("addr:1").await.unwrap().unwrap();
    assert_eq!(
        a.description.as_deref(),
        Some("desc"),
        "ensure_address must not overwrite descriptive fields with NULL"
    );
    // ensure with a new description updates it.
    b.ensure_address("addr:1", Some("desc2"), None, None)
        .await
        .unwrap();
    assert_eq!(
        b.get_address("addr:1")
            .await
            .unwrap()
            .unwrap()
            .description
            .as_deref(),
        Some("desc2")
    );

    // A second address in a different scope.
    b.ensure_address("addr:2", None, Some("scope:y"), None)
        .await
        .unwrap();

    // Scope filtering.
    let in_x = b.list_addresses(Some("scope:x"), false).await.unwrap();
    assert_eq!(in_x.len(), 1);
    assert_eq!(in_x[0].address, "addr:1");

    let all = b.list_addresses(None, false).await.unwrap();
    assert_eq!(all.len(), 2);

    // Status transition: active -> retired; retired drops from the default listing.
    assert!(b.set_address_status("addr:1", "retired").await.unwrap());
    assert_eq!(
        b.get_address("addr:1").await.unwrap().unwrap().status,
        "retired"
    );
    let default_list = b.list_addresses(None, false).await.unwrap();
    assert_eq!(default_list.len(), 1, "retired drops from default listing");
    assert_eq!(default_list[0].address, "addr:2");
    let with_retired = b.list_addresses(None, true).await.unwrap();
    assert_eq!(with_retired.len(), 2, "include_retired surfaces retired");

    // Status update on a missing address reports no change.
    assert!(!b.set_address_status("addr:nope", "retired").await.unwrap());
}

/// Leases/liveness: claim, exclusivity, heartbeat refresh, stale reclaim, release, and an
/// honest occupancy TTL window.
async fn leases_liveness(store: Store) {
    let b = store.connect().await;
    let addr = "lease:1";

    // Claim a free address.
    assert!(matches!(
        b.claim_lease(&new_claim(addr, "A"), 15).await.unwrap(),
        LeaseOutcome::Claimed
    ));
    let l1 = b.get_lease(addr).await.unwrap().expect("lease exists");
    assert_eq!(l1.occupant.as_deref(), Some("A"));
    let since1 = l1.since_ms;

    // Exclusivity: a second live occupant is rejected, and the current occupant is reported.
    match b.claim_lease(&new_claim(addr, "B"), 15).await.unwrap() {
        LeaseOutcome::AlreadyOccupied(cur) => {
            assert_eq!(
                cur.occupant.as_deref(),
                Some("A"),
                "current occupant reported"
            )
        }
        LeaseOutcome::Claimed => panic!("a live address must not be reclaimable by another"),
    }

    // Authorization: a non-holder cannot release someone else's lease (no lease theft).
    assert!(
        !b.release_lease(addr, "B").await.unwrap(),
        "release_lease must reject a non-holder"
    );
    assert_eq!(
        b.get_lease(addr)
            .await
            .unwrap()
            .unwrap()
            .occupant
            .as_deref(),
        Some("A"),
        "a rejected release leaves the original holder in place"
    );

    // Same-occupant re-claim is a heartbeat refresh: since_ms is preserved, heartbeat moves.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(matches!(
        b.claim_lease(&new_claim(addr, "A"), 15).await.unwrap(),
        LeaseOutcome::Claimed
    ));
    let l2 = b.get_lease(addr).await.unwrap().unwrap();
    assert_eq!(l2.since_ms, since1, "since_ms is stable across refresh");
    assert!(
        l2.heartbeat_at_ms > l1.heartbeat_at_ms,
        "a same-occupant re-claim must advance heartbeat_at_ms"
    );

    // Explicit heartbeat keeps the lease live.
    b.heartbeat(addr).await.unwrap();
    let occ = b.occupancy(addr, 15).await.unwrap();
    assert!(occ.occupied);
    assert_eq!(occ.occupant.as_deref(), Some("A"));

    // Occupancy honesty: a zero-width window is never live.
    assert!(
        !b.occupancy(addr, 0).await.unwrap().occupied,
        "a zero-second window can never read as occupied"
    );

    // Stale lease past the TTL window is reclaimable.
    let stale = "lease:2";
    assert!(matches!(
        b.claim_lease(&new_claim(stale, "A"), 1).await.unwrap(),
        LeaseOutcome::Claimed
    ));
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(
        !b.occupancy(stale, 1).await.unwrap().occupied,
        "a lease past its TTL window must read as unoccupied"
    );
    match b.claim_lease(&new_claim(stale, "B"), 1).await.unwrap() {
        LeaseOutcome::Claimed => {}
        LeaseOutcome::AlreadyOccupied(_) => panic!("a stale lease must be reclaimable"),
    }
    assert_eq!(
        b.get_lease(stale)
            .await
            .unwrap()
            .unwrap()
            .occupant
            .as_deref(),
        Some("B")
    );

    // Release clears occupant fields but retains the row (epoch preserved for monotonicity).
    assert!(b.release_lease(stale, "B").await.unwrap());
    // Row persists; occupancy is now false.
    assert!(!b.occupancy(stale, 1).await.unwrap().occupied);

    // Releasing a non-existent lease reports no change.
    assert!(!b.release_lease("lease:none", "X").await.unwrap());
}

/// Undelivered delivery: `fetch_undelivered` returns every message addressed here that has no
/// delivery record and a non-terminal disposition, in id order, scoped to one recipient — and
/// crucially returns a lower undelivered id even after a HIGHER id has been delivered. That last
/// property is what closes the Postgres commit-order gap (issue #18): visibility no longer depends
/// on a monotonic id cursor, so a concurrently-committed lower id is never skipped.
async fn undelivered_delivery(store: Store) {
    let b = store.connect().await;
    let addr = "und:1";

    let m1 = b.insert_message(&new_msg(addr)).await.unwrap();
    let m2 = b.insert_message(&new_msg(addr)).await.unwrap();
    let m3 = b.insert_message(&new_msg(addr)).await.unwrap();
    assert!(m1.id < m2.id && m2.id < m3.id, "ids are monotonic");

    // A message to another address must not bleed into this recipient's undelivered set.
    b.insert_message(&new_msg("und:other")).await.unwrap();

    let all = b.fetch_undelivered(addr).await.unwrap();
    assert_eq!(
        all.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![m1.id, m2.id, m3.id],
        "all undelivered messages for the address, ordered by id, nothing from other addresses"
    );

    // The gap-closing invariant: deliver the HIGHER ids m2 and m3; the lower undelivered m1 must
    // still be returned. A high-water cursor parked at m3 would skip m1 — `fetch_undelivered` does
    // not, because delivery state (not id ordering) decides visibility.
    b.mark_delivered(m2.id, addr, Some("holderA"))
        .await
        .unwrap();
    b.mark_delivered(m3.id, addr, Some("holderA"))
        .await
        .unwrap();
    assert_eq!(
        b.fetch_undelivered(addr)
            .await
            .unwrap()
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![m1.id],
        "a lower undelivered id survives delivery of higher ids (issue #18 invariant)"
    );

    // Delivering the last one empties the set.
    b.mark_delivered(m1.id, addr, Some("holderA"))
        .await
        .unwrap();
    assert!(
        b.fetch_undelivered(addr).await.unwrap().is_empty(),
        "no undelivered messages remain once all are delivered"
    );
}

/// Delivery + disposition interplay: `mark_delivered` records a holder->waiter handoff, and
/// `fetch_undelivered` excludes a message once it is delivered OR terminally dispositioned, in id
/// order — the two orthogonal do-not-deliver signals (a delivery record, primary; a terminal
/// disposition, secondary for out-of-band `inbox` recovery), with the delivery record dominating.
async fn delivery_backlog(store: Store) {
    let b = store.connect().await;
    let addr = "backlog:1";

    // Three messages queued while the address was unoccupied (no holder ever delivered them).
    let m1 = b.insert_message(&new_msg(addr)).await.unwrap();
    let m2 = b.insert_message(&new_msg(addr)).await.unwrap();
    let m3 = b.insert_message(&new_msg(addr)).await.unwrap();
    // A message to another address must never leak into this address's undelivered set.
    let other = b.insert_message(&new_msg("backlog:other")).await.unwrap();

    // All three are undelivered and undispositioned -> the full set, ordered by id.
    let bl = b.fetch_undelivered(addr).await.unwrap();
    assert_eq!(
        bl.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![m1.id, m2.id, m3.id],
        "undelivered, non-terminal messages, ordered by id"
    );
    assert!(
        !bl.iter().any(|m| m.id == other.id),
        "another address's messages never appear here"
    );

    // Delivering m1 (the holder->waiter handoff) drops it from the undelivered set: not redelivered.
    b.mark_delivered(m1.id, addr, Some("holderA"))
        .await
        .unwrap();
    let after = b.fetch_undelivered(addr).await.unwrap();
    assert_eq!(
        after.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![m2.id, m3.id],
        "a delivered message is not re-surfaced as undelivered"
    );

    // A terminal disposition on a never-delivered message also removes it — covers out-of-band
    // recovery via `inbox` + manual disposition without the message ever passing through `wait`.
    b.insert_disposition(m2.id, addr, "handled", None, None)
        .await
        .unwrap();
    let after2 = b.fetch_undelivered(addr).await.unwrap();
    assert_eq!(
        after2.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![m3.id],
        "a terminally dispositioned message is excluded"
    );

    // A non-terminal disposition keeps a never-delivered message in the undelivered set.
    b.insert_disposition(m3.id, addr, "acknowledged", None, None)
        .await
        .unwrap();
    assert_eq!(
        b.fetch_undelivered(addr)
            .await
            .unwrap()
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![m3.id],
        "a non-terminal disposition (acknowledged) does not exclude a message"
    );

    // Two-signal interaction: a *delivered* message that is later terminally dispositioned and then
    // reopened (latest disposition non-terminal) must STILL stay excluded. The durable delivery
    // record dominates the disposition state, so a reopen never resurrects an already-delivered
    // message — distinguishing this from inbox's latest-disposition-wins rule.
    b.mark_delivered(m3.id, addr, Some("holderA"))
        .await
        .unwrap();
    b.insert_disposition(m3.id, addr, "closed", None, None)
        .await
        .unwrap();
    b.insert_disposition(m3.id, addr, "acknowledged", None, None)
        .await
        .unwrap();
    assert!(
        b.fetch_undelivered(addr).await.unwrap().is_empty(),
        "a delivered message stays excluded even when reopened (delivery record dominates)"
    );
}

/// Messages/threading: insert returns id/thread_id; a root threads itself; a reply inherits
/// the parent's thread_id; `thread_messages` returns the whole thread ordered.
async fn messages_threading(store: Store) {
    let b = store.connect().await;
    let addr = "thr:1";

    let root = b.insert_message(&new_msg(addr)).await.unwrap();
    assert_eq!(root.thread_id, root.id, "a root message threads itself");
    assert!(root.parent_id.is_none());

    let mut r1 = new_msg(addr);
    r1.parent_id = Some(root.id);
    let reply1 = b.insert_message(&r1).await.unwrap();
    assert_eq!(
        reply1.thread_id, root.id,
        "a reply inherits the parent's thread_id"
    );
    assert_eq!(reply1.parent_id, Some(root.id));

    // A nested reply stays in the original thread.
    let mut r2 = new_msg(addr);
    r2.parent_id = Some(reply1.id);
    let reply2 = b.insert_message(&r2).await.unwrap();
    assert_eq!(
        reply2.thread_id, root.id,
        "nested replies keep the root thread"
    );

    let thread = b.thread_messages(root.id).await.unwrap();
    assert_eq!(
        thread.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![root.id, reply1.id, reply2.id],
        "thread_messages returns the whole thread ordered by id"
    );

    assert!(b.get_message(root.id).await.unwrap().is_some());
    assert!(b.get_message(9_999_999).await.unwrap().is_none());
}

/// Inbox derivation: actionable = requires-disposition AND latest disposition not terminal;
/// `--all` includes non-actionable; terminal dispositions drop a message, non-terminal keep it.
async fn inbox_derivation(store: Store) {
    let b = store.connect().await;
    let addr = "inbox:1";

    let mut needs = new_msg(addr);
    needs.requires_disposition = true;
    let m1 = b.insert_message(&needs).await.unwrap();

    // requires_disposition = false -> never actionable.
    let m2 = b.insert_message(&new_msg(addr)).await.unwrap();

    let actionable = b.inbox(addr, false, 50).await.unwrap();
    assert_eq!(actionable.len(), 1);
    assert_eq!(actionable[0].message.id, m1.id);
    assert!(actionable[0].actionable);

    let all = b.inbox(addr, true, 50).await.unwrap();
    assert_eq!(all.len(), 2, "--all includes non-actionable messages");
    let m2_item = all.iter().find(|it| it.message.id == m2.id).unwrap();
    assert!(!m2_item.actionable);

    // A terminal disposition drops the message from the actionable set.
    b.insert_disposition(m1.id, addr, "handled", None, None)
        .await
        .unwrap();
    assert!(
        b.inbox(addr, false, 50).await.unwrap().is_empty(),
        "terminal disposition removes a message from the actionable inbox"
    );

    // Non-terminal dispositions keep the message actionable.
    let mut needs3 = new_msg(addr);
    needs3.requires_disposition = true;
    let m3 = b.insert_message(&needs3).await.unwrap();
    for state in ["acknowledged", "deferred", "escalated"] {
        b.insert_disposition(m3.id, addr, state, None, None)
            .await
            .unwrap();
        let inbox = b.inbox(addr, false, 50).await.unwrap();
        assert_eq!(
            inbox.len(),
            1,
            "non-terminal disposition '{state}' keeps the message actionable"
        );
        assert_eq!(inbox[0].message.id, m3.id);
        assert_eq!(inbox[0].latest_disposition.as_deref(), Some(state));
    }

    // A terminal disposition then drops it.
    b.insert_disposition(m3.id, addr, "closed", None, None)
        .await
        .unwrap();
    assert!(b.inbox(addr, false, 50).await.unwrap().is_empty());

    // Reopen: a *later* non-terminal disposition makes the message actionable again. This
    // distinguishes "latest-per-(message,recipient) wins" from a weaker "any terminal
    // disposition exists" rule — a backend implementing the latter would wrongly keep it gone.
    b.insert_disposition(m3.id, addr, "acknowledged", None, None)
        .await
        .unwrap();
    let reopened = b.inbox(addr, false, 50).await.unwrap();
    assert_eq!(
        reopened.len(),
        1,
        "a later non-terminal disposition reopens the message (latest wins, not any-terminal)"
    );
    assert_eq!(reopened[0].message.id, m3.id);
    assert_eq!(
        reopened[0].latest_disposition.as_deref(),
        Some("acknowledged")
    );
}

/// Dispositions: insert; latest-per-(message, recipient) wins; terminality semantics; and a
/// disposition for a different recipient does not affect this recipient's inbox.
async fn dispositions(store: Store) {
    let b = store.connect().await;
    let addr = "disp:1";

    let mut needs = new_msg(addr);
    needs.requires_disposition = true;
    let m = b.insert_message(&needs).await.unwrap();

    let d1 = b
        .insert_disposition(m.id, addr, "acknowledged", Some("ack note"), Some("me"))
        .await
        .unwrap();
    let d2 = b
        .insert_disposition(m.id, addr, "handled", None, None)
        .await
        .unwrap();
    assert!(d1.id < d2.id);

    let all = b.dispositions_for(m.id).await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].state, "acknowledged");
    assert_eq!(all[0].note.as_deref(), Some("ack note"));
    assert_eq!(all[0].by_principal.as_deref(), Some("me"));
    assert_eq!(all[1].state, "handled");

    // Latest-per-recipient wins: the terminal "handled" is the latest, so it drops out.
    assert!(b.inbox(addr, false, 50).await.unwrap().is_empty());

    // A disposition recorded for a *different* recipient must not affect this recipient.
    let mut needs2 = new_msg(addr);
    needs2.requires_disposition = true;
    let m2 = b.insert_message(&needs2).await.unwrap();
    b.insert_disposition(m2.id, "someone:else", "handled", None, None)
        .await
        .unwrap();
    let inbox = b.inbox(addr, false, 50).await.unwrap();
    assert_eq!(
        inbox.len(),
        1,
        "another recipient's disposition does not resolve this recipient's message"
    );
    assert_eq!(inbox[0].message.id, m2.id);
    assert!(inbox[0].latest_disposition.is_none());
}

/// Observability counts: `pending_unconsumed_count` counts all unconsumed non-terminal deliveries
/// to a recipient, while `inbound_actionable_count` counts only messages requiring THIS recipient's
/// disposition (primary + requires_disposition, non-terminal, unconsumed). A no-disposition note is
/// pending but not actionable; a terminally-dispositioned message is neither.
async fn actionable_and_pending_counts(store: Store) {
    let b = store.connect().await;
    let addr = "count:1";

    // A requires_disposition message to addr: pending AND actionable-inbound.
    let mut needs = new_msg(addr);
    needs.requires_disposition = true;
    let a = b.insert_message(&needs).await.unwrap();
    // A no-disposition note to addr: pending but NOT actionable-inbound.
    let note = b.insert_message(&new_msg(addr)).await.unwrap();

    assert_eq!(
        b.pending_unconsumed_count(addr).await.unwrap(),
        2,
        "both the note and the requires-disposition message are pending/unconsumed"
    );
    assert_eq!(
        b.inbound_actionable_count(addr).await.unwrap(),
        1,
        "only the requires-disposition message is actionable inbound; the note is not"
    );

    // Terminally disposition the actionable one: it leaves both counts (consumed + terminal).
    b.insert_disposition(a.id, addr, "handled", None, None)
        .await
        .unwrap();
    assert_eq!(
        b.pending_unconsumed_count(addr).await.unwrap(),
        1,
        "the handled message is consumed; only the note remains pending"
    );
    assert_eq!(
        b.inbound_actionable_count(addr).await.unwrap(),
        0,
        "no actionable inbound remains once the requires-disposition message is handled"
    );

    // The no-disposition note never contributes to actionable inbound.
    assert_ne!(note.id, a.id);

    // A requires_disposition message where `other` is the primary recipient and `addr` is only a
    // CC recipient must NOT count as `addr`'s actionable inbound (the `m.to_addr = recipient`
    // primary-recipient predicate), even though it is delivered to `addr`.
    let other = "count:other";
    let mut cc = new_msg(other);
    cc.cc = Some(addr.to_string());
    cc.requires_disposition = true;
    b.insert_message(&cc).await.unwrap();
    assert_eq!(
        b.inbound_actionable_count(addr).await.unwrap(),
        0,
        "a requires_disposition message where addr is only a CC recipient is not actionable for addr"
    );

    // The batched single-pass counts agree with the individual counts.
    let (pending, actionable) = b.pending_and_actionable_counts(addr).await.unwrap();
    assert_eq!(pending, b.pending_unconsumed_count(addr).await.unwrap());
    assert_eq!(actionable, b.inbound_actionable_count(addr).await.unwrap());
}

async fn assert_message_wakes(backend: &dyn Backend, address: &str, expected: (i64, i64)) {
    assert_eq!(
        backend.message_wake_counts(address).await.unwrap(),
        expected
    );
    let existing_count = backend
        .undelivered_counts()
        .await
        .unwrap()
        .into_iter()
        .find(|(recipient, _)| recipient == address)
        .map_or(0, |(_, count)| count);
    assert_eq!(expected.0, existing_count);
}

async fn message_wake_observation(store: Store) {
    let b = store.connect().await;
    let addr = "wake:1";
    assert_message_wakes(b.as_ref(), addr, (0, 0)).await;

    let old = b.insert_message(&new_msg(addr)).await.unwrap();
    assert_message_wakes(b.as_ref(), addr, (1, 0)).await;
    b.insert_disposition(old.id, addr, "deferred", None, None)
        .await
        .unwrap();
    assert_message_wakes(b.as_ref(), addr, (1, 1)).await;
    b.mark_delivered(old.id, addr, None).await.unwrap();
    assert_message_wakes(b.as_ref(), addr, (0, 1)).await;
    b.insert_disposition(old.id, "wake:other", "handled", None, None)
        .await
        .unwrap();
    assert_message_wakes(b.as_ref(), addr, (0, 1)).await;

    let mut cc = new_msg("wake:other");
    cc.cc = Some(addr.into());
    let cc = b.insert_message(&cc).await.unwrap();
    b.insert_disposition(cc.id, addr, "deferred", None, None)
        .await
        .unwrap();
    assert_message_wakes(b.as_ref(), addr, (0, 1)).await;
    assert_message_wakes(b.as_ref(), "wake:other", (1, 0)).await;

    // The oldest deferred message remains visible beyond the former inbox suffix.
    for _ in 0..1100 {
        let message = b.insert_message(&new_msg(addr)).await.unwrap();
        b.mark_delivered(message.id, addr, None).await.unwrap();
    }
    assert_message_wakes(b.as_ref(), addr, (0, 1)).await;
    for state in ["handled", "acknowledged", "rejected", "escalated", "closed"] {
        b.insert_disposition(old.id, addr, state, None, None)
            .await
            .unwrap();
        assert_message_wakes(b.as_ref(), addr, (0, 0)).await;
    }
    b.insert_disposition(old.id, addr, "deferred", None, None)
        .await
        .unwrap();
    assert_message_wakes(b.as_ref(), addr, (0, 1)).await;

    let pending = b.insert_message(&new_msg(addr)).await.unwrap();
    b.insert_disposition(pending.id, "wake:other", "deferred", None, None)
        .await
        .unwrap();
    assert_message_wakes(b.as_ref(), addr, (1, 1)).await;
    for state in telex::model::TERMINAL_DISPOSITIONS {
        b.insert_disposition(pending.id, addr, state, None, None)
            .await
            .unwrap();
        assert_message_wakes(b.as_ref(), addr, (0, 1)).await;
    }
}

/// Export: address (to or from), thread, and since-cursor filters.
async fn export_filters(store: Store) {
    let b = store.connect().await;

    // From e:1 -> e:2.
    let mut m1 = new_msg("e:2");
    m1.from_addr = Some("e:1".to_string());
    let a = b.insert_message(&m1).await.unwrap();
    // To e:1.
    let bmsg = b.insert_message(&new_msg("e:1")).await.unwrap();
    // A reply on a's thread, unrelated to e:1.
    let mut m3 = new_msg("e:3");
    m3.parent_id = Some(a.id);
    let c = b.insert_message(&m3).await.unwrap();
    // Wholly unrelated.
    let d = b.insert_message(&new_msg("e:9")).await.unwrap();

    let all = b.export(None, None, 0).await.unwrap();
    assert_eq!(all.len(), 4);

    // Address filter matches to_addr OR from_addr.
    let by_addr = b.export(Some("e:1"), None, 0).await.unwrap();
    let ids: HashSet<i64> = by_addr.iter().map(|m| m.id).collect();
    assert_eq!(by_addr.len(), 2, "address filter matches to OR from");
    assert!(ids.contains(&a.id) && ids.contains(&bmsg.id));
    assert!(!ids.contains(&d.id));

    // Thread filter returns the root and its replies, ordered.
    let by_thread = b.export(None, Some(a.id), 0).await.unwrap();
    assert_eq!(
        by_thread.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![a.id, c.id]
    );

    // Since cursor returns rows strictly after the given id.
    let since = b.export(None, None, a.id).await.unwrap();
    assert_eq!(since.len(), 3);
    assert!(since.iter().all(|m| m.id > a.id));
}

/// Concurrency: multiple independent connections inserting concurrently each receive a
/// distinct id with no lost writes. Each writer records the ids it was handed, so the assertions
/// exercise concurrent id *assignment* rather than merely restating `fetch_undelivered`'s
/// `ORDER BY id`.
async fn concurrency(store: Store) {
    let addr = "conc:1";
    const WRITERS: usize = 4;
    const PER_WRITER: usize = 10;

    // Establish the store (file/schema) before writers attach, as in real use where a store
    // already exists before independent processes connect to it.
    let _ = store.connect().await;

    let mut handles = Vec::new();
    for _ in 0..WRITERS {
        let store = store.clone();
        handles.push(tokio::spawn(async move {
            let b = store.connect().await;
            let mut mine = Vec::with_capacity(PER_WRITER);
            for _ in 0..PER_WRITER {
                mine.push(b.insert_message(&new_msg(addr)).await.unwrap().id);
            }
            mine
        }));
    }
    let mut assigned: Vec<i64> = Vec::new();
    for h in handles {
        assigned.extend(h.await.unwrap());
    }

    let total = WRITERS * PER_WRITER;
    // Every insert across every connection was handed a distinct id (no collisions).
    let assigned_set: HashSet<i64> = assigned.iter().copied().collect();
    assert_eq!(
        assigned_set.len(),
        total,
        "concurrent inserts must each receive a distinct id"
    );

    // The store holds exactly the ids handed back to the writers — no lost writes, none extra.
    // None are delivered, so the undelivered set is the full set of stored ids.
    let conn = store.connect().await;
    let rows = conn.fetch_undelivered(addr).await.unwrap();
    let stored: HashSet<i64> = rows.iter().map(|m| m.id).collect();
    assert_eq!(
        stored, assigned_set,
        "persisted ids must be exactly the ids handed back to the writers (no lost writes)"
    );
    assert_eq!(
        rows.iter().map(|m| m.id).max().unwrap(),
        *assigned_set.iter().max().unwrap(),
        "the highest persisted id matches the highest assigned id"
    );
}

// ----------------------------------------------------------------------------------------
// Fixture harness
// ----------------------------------------------------------------------------------------

/// Run the full battery, then run `cleanup` whether the battery succeeded *or panicked*, and
/// finally re-raise any panic so the test still fails. Centralises the panic-safe teardown so
/// each fixture only supplies its own store factory and cleanup action.
async fn run_with_cleanup<F, C, CFut>(make_store: F, cleanup: C)
where
    F: Fn() -> BoxFut<Store> + Send + 'static,
    C: FnOnce() -> CFut,
    CFut: Future<Output = ()>,
{
    let result = tokio::spawn(async move { run_all(make_store).await }).await;
    cleanup().await;
    if let Err(e) = result {
        std::panic::resume_unwind(e.into_panic());
    }
}

async fn watch_binding_proofs(profile: &telex::profiles::BackendProfile) -> anyhow::Result<()> {
    use telex::profiles::{build, watch_binding_current};
    let backend = build(profile, None).await?;
    let address = "watch:receiver";
    let EpochClaimResult::Claimed(lease) = backend.claim_epoch_lease(address, "owner", 60).await?
    else {
        anyhow::bail!("expected a fresh watch lease");
    };
    let epoch = lease.lease_epoch;
    let current = |session, owner, epoch, window| {
        watch_binding_current(profile, None, session, address, owner, epoch, window)
    };
    anyhow::ensure!(current("session", "owner", epoch, 60).await?);
    anyhow::ensure!(!current("session", "owner", epoch, 0).await?);
    anyhow::ensure!(!current("session", "other", epoch, 60).await?);
    anyhow::ensure!(!current("session", "owner", epoch + 1, 60).await?);
    backend
        .record_detach_tombstone("session", address, "Detach")
        .await?;
    anyhow::ensure!(!current("session", "owner", epoch, 60).await?);
    anyhow::ensure!(current("other", "owner", epoch, 60).await?);
    Ok(())
}

// ----------------------------------------------------------------------------------------
// SQLite fixture (always runs)
// ----------------------------------------------------------------------------------------

#[cfg(feature = "sqlite")]
mod sqlite_fixture {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_temp_root() -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "telex-conformance-{}-{}",
            std::process::id(),
            now_ms()
        ));
        p
    }

    fn make_store(root: PathBuf, counter: Arc<AtomicU64>) -> Store {
        let n = counter.fetch_add(1, Ordering::SeqCst);
        let path = root
            .join(format!("conf-{n}.db"))
            .to_string_lossy()
            .to_string();
        Store {
            connect: Arc::new(move || {
                let path = path.clone();
                Box::pin(async move {
                    let b = telex::backend::sqlite::SqliteBackend::open(&path)
                        .expect("open sqlite backend");
                    b.init_schema().await.expect("init sqlite schema");
                    Arc::new(b) as Arc<dyn Backend>
                })
            }),
        }
    }

    #[tokio::test]
    async fn sqlite_watch_binding_proofs() {
        let root = unique_temp_root().with_extension("watch");
        let path = root.join("watch.db");
        let profile = telex::profiles::implicit_sqlite(Some(path.to_str().unwrap()));
        let result = watch_binding_proofs(&profile).await;
        std::fs::remove_dir_all(root).unwrap();
        result.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sqlite_conformance() {
        let root = unique_temp_root();
        std::fs::create_dir_all(&root).unwrap();
        let counter = Arc::new(AtomicU64::new(0));

        let run_root = root.clone();
        run_with_cleanup(
            move || {
                let root = run_root.clone();
                let counter = counter.clone();
                Box::pin(async move { make_store(root, counter) })
            },
            move || async move {
                std::fs::remove_dir_all(&root).ok();
            },
        )
        .await;
    }
}

// ----------------------------------------------------------------------------------------
// Postgres fixture (runs only when TELEX_PG_URL is set; skips cleanly otherwise)
// ----------------------------------------------------------------------------------------

#[cfg(feature = "postgres")]
mod postgres_fixture {
    use super::*;
    use telex::backend::postgres::{make_tls, sanitize_ident, PgBackend};

    /// Run a statement on a short-lived admin connection (search_path = public), so schema
    /// DDL and `TRUNCATE` can use schema-qualified names regardless of the connection state.
    async fn admin_exec(cfg: &tokio_postgres::Config, sql: &str) -> anyhow::Result<()> {
        let (client, connection) = cfg.connect(make_tls()?).await?;
        let handle = tokio::spawn(async move {
            let _ = connection.await;
        });
        let res = client.batch_execute(sql).await;
        drop(client);
        let _ = handle.await;
        res?;
        Ok(())
    }

    fn make_store(cfg: tokio_postgres::Config, schema: String) -> BoxFut<Store> {
        make_store_as(cfg.clone(), cfg, schema)
    }

    /// Set up and empty the store as the owner (`cfg`); scenarios connect with `connect_cfg`.
    fn make_store_as(
        cfg: tokio_postgres::Config,
        connect_cfg: tokio_postgres::Config,
        schema: String,
    ) -> BoxFut<Store> {
        Box::pin(async move {
            // Create the schema + tables, then truncate to guarantee an empty store.
            let b = PgBackend::connect_with(cfg.clone(), Some(&schema))
                .await
                .expect("connect postgres");
            b.init_schema().await.expect("init postgres schema");
            admin_exec(
                &cfg,
                &format!(
                    "TRUNCATE {schema}.addresses, {schema}.leases, {schema}.messages, \
                     {schema}.dispositions, {schema}.deliveries RESTART IDENTITY"
                ),
            )
            .await
            .expect("truncate schema");

            let cfg2 = connect_cfg;
            let schema2 = schema.clone();
            Store {
                connect: Arc::new(move || {
                    let cfg2 = cfg2.clone();
                    let schema2 = schema2.clone();
                    Box::pin(async move {
                        let b = PgBackend::connect_with(cfg2, Some(&schema2))
                            .await
                            .expect("connect postgres");
                        Arc::new(b) as Arc<dyn Backend>
                    })
                }),
            }
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_conformance() {
        // `TELEX_PG_REQUIRE=1` turns a missing/empty `TELEX_PG_URL` into a failure instead of a
        // silent skip, so a CI job that means to exercise the Postgres leg can't pass by
        // accidentally skipping it.
        let require = std::env::var("TELEX_PG_REQUIRE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let url = match std::env::var("TELEX_PG_URL") {
            Ok(u) if !u.trim().is_empty() => u,
            _ => {
                assert!(
                    !require,
                    "TELEX_PG_REQUIRE is set but TELEX_PG_URL is unset/empty; \
                     refusing to skip the Postgres conformance suite."
                );
                eprintln!(
                    "[conformance] TELEX_PG_URL not set; skipping the Postgres conformance suite."
                );
                return;
            }
        };

        let mut cfg: tokio_postgres::Config = url
            .parse()
            .expect("TELEX_PG_URL must be a libpq URI or key=value DSN");
        if let Ok(pw) = std::env::var("TELEX_PG_PASSWORD") {
            if !pw.is_empty() {
                cfg.password(pw);
            }
        }

        let base = sanitize_ident(
            &std::env::var("TELEX_PG_SCHEMA").unwrap_or_else(|_| "telex_conformance".into()),
        )
        .expect("TELEX_PG_SCHEMA must be a valid identifier");
        let schema = sanitize_ident(&format!("{base}_{}_{}", std::process::id(), now_ms()))
            .expect("derived schema name must be a valid identifier");

        // Reclaim schemas leaked by a previously *hard-killed* run without ever touching a live
        // one. Match only the exact per-run shape `^{base}_<pid>_<ms>$` AND require the embedded
        // creation timestamp to be older than a generous cutoff, so a concurrently running
        // suite's recent schema is never dropped; the active schema is excluded too. Unrelated
        // operator schemas don't match the shape and are left alone. (`base` is a sanitised
        // identifier, so it is safe to interpolate into the regex and literal.)
        let cutoff_ms = now_ms() - 3_600_000; // 1 hour
        admin_exec(
            &cfg,
            &format!(
                "DO $$ DECLARE s text; ts bigint; BEGIN \
                   FOR s IN SELECT schema_name FROM information_schema.schemata \
                            WHERE schema_name ~ '^{base}_[0-9]+_[0-9]+$' \
                   LOOP ts := substring(s from '_([0-9]+)$')::bigint; \
                     IF ts < {cutoff_ms} AND s <> '{schema}' THEN \
                       EXECUTE format('DROP SCHEMA IF EXISTS %I CASCADE', s); \
                     END IF; \
                   END LOOP; END $$;"
            ),
        )
        .await
        .expect("pre-run leftover sweep");

        let cfg_run = cfg.clone();
        let schema_run = schema.clone();
        let cfg_cleanup = cfg.clone();
        let schema_cleanup = schema.clone();
        run_with_cleanup(
            move || make_store(cfg_run.clone(), schema_run.clone()),
            move || async move {
                admin_exec(
                    &cfg_cleanup,
                    &format!("DROP SCHEMA IF EXISTS {schema_cleanup} CASCADE"),
                )
                .await
                .expect("post-run schema drop");
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_delivery_consumed_backfill_retries_until_marker() {
        let require = std::env::var("TELEX_PG_REQUIRE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let url = match std::env::var("TELEX_PG_URL") {
            Ok(u) if !u.trim().is_empty() => u,
            _ => {
                assert!(
                    !require,
                    "TELEX_PG_REQUIRE is set but TELEX_PG_URL is unset/empty; \
                     refusing to skip the Postgres backfill retry test."
                );
                eprintln!(
                    "[conformance] TELEX_PG_URL not set; skipping the Postgres backfill retry test."
                );
                return;
            }
        };
        let mut cfg: tokio_postgres::Config = url
            .parse()
            .expect("TELEX_PG_URL must be a libpq URI or key=value DSN");
        if let Ok(pw) = std::env::var("TELEX_PG_PASSWORD") {
            if !pw.is_empty() {
                cfg.password(pw);
            }
        }
        let schema = sanitize_ident(&format!(
            "telex_backfill_{}_{}",
            std::process::id(),
            now_ms()
        ))
        .expect("derived schema name must be valid");

        admin_exec(
            &cfg,
            &format!(
                "DROP SCHEMA IF EXISTS {schema} CASCADE;
                 CREATE SCHEMA {schema};
                 CREATE TABLE {schema}.deliveries (
                    id bigserial PRIMARY KEY,
                    message_id bigint NOT NULL,
                    recipient text NOT NULL,
                    occupant text,
                    delivered_at_ms bigint NOT NULL,
                    UNIQUE(message_id, recipient)
                 );
                 CREATE TABLE {schema}.telex_schema_meta (
                    key text PRIMARY KEY,
                    value text NOT NULL
                 );
                 INSERT INTO {schema}.deliveries(message_id, recipient, delivered_at_ms)
                 VALUES (1, 'addr:old', 123);"
            ),
        )
        .await
        .expect("seed partial migration state");

        let backend = PgBackend::connect_with(cfg.clone(), Some(&schema))
            .await
            .expect("connect postgres");
        backend.init_schema().await.expect("retry init schema");
        drop(backend);

        let (client, connection) = cfg
            .connect(make_tls().expect("tls"))
            .await
            .expect("connect");
        let handle = tokio::spawn(async move {
            let _ = connection.await;
        });
        let row = client
            .query_one(
                &format!(
                    "SELECT consumed_at_ms,
                            EXISTS(
                              SELECT 1 FROM {schema}.telex_schema_meta
                              WHERE key='delivery_consumed_backfill_v1_complete' AND value='1'
                            ) AS marker
                     FROM {schema}.deliveries
                     WHERE message_id=1 AND recipient='addr:old'"
                ),
                &[],
            )
            .await
            .expect("read backfilled row");
        let consumed_at_ms: Option<i64> = row.get("consumed_at_ms");
        let marker: bool = row.get("marker");
        assert_eq!(consumed_at_ms, Some(123));
        assert!(marker, "migration marker should be written after backfill");
        let index_exists: bool = client
            .query_one(
                "SELECT to_regclass($1) IS NOT NULL",
                &[&format!("{schema}.deliveries_recipient_pending_idx")],
            )
            .await
            .expect("check pending index")
            .get(0);
        assert!(
            index_exists,
            "pending-delivery index should be created after ALTER"
        );
        drop(client);
        let _ = handle.await;

        admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .await
            .expect("post-test schema drop");
    }

    /// `TELEX_PG_URL`-derived config for the Postgres tests below; `None` means skip.
    fn pg_test_config(test: &str) -> Option<tokio_postgres::Config> {
        let require = std::env::var("TELEX_PG_REQUIRE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let url = match std::env::var("TELEX_PG_URL") {
            Ok(u) if !u.trim().is_empty() => u,
            _ => {
                assert!(
                    !require,
                    "TELEX_PG_REQUIRE is set but TELEX_PG_URL is unset/empty; \
                     refusing to skip the {test}."
                );
                eprintln!("[conformance] TELEX_PG_URL not set; skipping the {test}.");
                return None;
            }
        };
        let mut cfg: tokio_postgres::Config = url
            .parse()
            .expect("TELEX_PG_URL must be a libpq URI or key=value DSN");
        if let Ok(pw) = std::env::var("TELEX_PG_PASSWORD") {
            if !pw.is_empty() {
                cfg.password(pw);
            }
        }
        Some(cfg)
    }

    /// Create `schema` and bring it to the current schema as the connecting (owner) role.
    async fn init_owned_schema(cfg: &tokio_postgres::Config, schema: &str) {
        PgBackend::connect_with(cfg.clone(), Some(schema))
            .await
            .expect("connect as owner")
            .init_schema()
            .await
            .expect("owner init schema");
    }

    fn unique_suffix() -> String {
        format!("{}_{}", std::process::id(), now_ms())
    }

    /// One row from a short-lived admin connection.
    async fn admin_row(
        cfg: &tokio_postgres::Config,
        sql: &str,
    ) -> anyhow::Result<tokio_postgres::Row> {
        let (client, connection) = cfg.connect(make_tls()?).await?;
        let handle = tokio::spawn(async move {
            let _ = connection.await;
        });
        let row = client.query_one(sql, &[]).await;
        drop(client);
        let _ = handle.await;
        Ok(row?)
    }

    #[tokio::test]
    async fn postgres_repairs_missing_deliveries_in_message_order() -> anyhow::Result<()> {
        let Some(cfg) = pg_test_config("legacy delivery lock order") else {
            return Ok(());
        };
        let schema = sanitize_ident(&format!("telex_repair_order_{}", unique_suffix()))?;
        let store = make_store(cfg.clone(), schema.clone()).await;
        let backend = store.connect().await;
        // Legacy messages without delivery rows, physically stored out of ID order.
        admin_exec(
            &cfg,
            &format!(
                "INSERT INTO {schema}.messages(id, to_addr, cc, body, sent_at_ms, created_at_ms)
                 VALUES (3, 'primary', 'copy', 'three', 3, 3),
                        (1, 'primary', 'copy', 'one', 1, 1),
                        (2, 'primary', 'copy', 'two', 2, 2)"
            ),
        )
        .await?;
        backend
            .insert_disposition(2, "primary", "handled", None, None)
            .await?;
        let copies = backend.fetch_undelivered("copy").await?;
        let rows = admin_row(
            &cfg,
            &format!(
                "SELECT array_agg(message_id ORDER BY id) FILTER (WHERE recipient='primary'),
                        array_agg(message_id ORDER BY id) FILTER (WHERE recipient='copy'),
                        array_agg(message_id ORDER BY id) FILTER (WHERE consumed_at_ms IS NULL)
                 FROM {schema}.deliveries"
            ),
        )
        .await?;
        admin_exec(&cfg, &format!("DROP SCHEMA {schema} CASCADE")).await?;
        assert_eq!(rows.get::<_, Vec<i64>>(0), [1, 2, 3]);
        assert_eq!(rows.get::<_, Vec<i64>>(1), [1, 2, 3]);
        assert_eq!(rows.get::<_, Vec<i64>>(2), [1, 3]);
        assert!(copies.is_empty());
        Ok(())
    }

    async fn wait_for_blocked_writer(
        control: &tokio_postgres::Transaction<'_>,
        blocker: i32,
    ) -> anyhow::Result<i32> {
        loop {
            if let Some(row) = control
                .query_opt(
                    "SELECT pid FROM pg_locks
                     WHERE NOT granted AND $1 = ANY(pg_blocking_pids(pid)) LIMIT 1",
                    &[&blocker],
                )
                .await?
            {
                return Ok(row.get(0));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // Wait for second -> first -> gate before releasing the gate. Neither the
    // polling cadence nor which transaction Postgres aborts decides the result.
    async fn run_blocked_writers<A, B>(
        gate: tokio_postgres::Transaction<'_>,
        first: impl Future<Output = anyhow::Result<A>>,
        second: impl Future<Output = anyhow::Result<B>>,
    ) -> anyhow::Result<(A, B)> {
        tokio::time::timeout(Duration::from_secs(15), async {
            let pid = gate.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
            tokio::try_join!(first, async {
                let first_pid = wait_for_blocked_writer(&gate, pid).await?;
                let (result, ()) = tokio::try_join!(second, async {
                    wait_for_blocked_writer(&gate, first_pid).await?;
                    gate.rollback().await?;
                    Ok(())
                })?;
                Ok(result)
            })
        })
        .await?
    }

    #[tokio::test]
    async fn postgres_disposition_and_unrelated_ack_share_lock_order() -> anyhow::Result<()> {
        let Some(cfg) = pg_test_config("disposition and ACK lock order") else {
            return Ok(());
        };
        let schema = sanitize_ident(&format!("telex_lock_order_{}", unique_suffix()))?;
        let store = make_store(cfg.clone(), schema.clone()).await;
        let handler = store.connect().await;
        let writer = store.connect().await;
        let addr = "lock:recipient";
        let EpochClaimResult::Claimed(lease) = writer.claim_epoch_lease(addr, "owner", 60).await?
        else {
            anyhow::bail!("expected a fresh lease");
        };
        let target = writer.insert_message(&new_msg(addr)).await?;
        let fresh = writer.insert_message(&new_msg(addr)).await?;
        let epoch = lease.lease_epoch;
        assert_eq!(
            writer
                .mark_consumed_if_current_owner(addr, "owner", epoch, target.id)
                .await?,
            DeliveryOutcome::Marked
        );
        let version = writer.current_state_version().await?;

        // Stop the handler after it takes the clock. Release it only once the fresh ACK
        // is blocked behind it: a version-first ACK would now deadlock the handler.
        let (mut control, connection) = cfg.connect(make_tls()?).await?;
        let driver = tokio::spawn(connection);
        let gate = control.transaction().await?;
        gate.batch_execute(&format!("LOCK TABLE {schema}.dispositions IN SHARE MODE"))
            .await?;
        let result = run_blocked_writers(
            gate,
            handler.insert_disposition(target.id, addr, "handled", None, None),
            writer.mark_consumed_if_current_owner(addr, "owner", epoch, fresh.id),
        )
        .await;
        let deltas = writer.state_deltas(version, 3).await?;

        // Now queue an ACK first on a pending delivery. A clock-first handler
        // would hold the clock while waiting for that same delivery behind the ACK.
        let pending = writer.insert_message(&new_msg(addr)).await?;
        let before = writer.current_state_version().await?;
        let gate = control.transaction().await?;
        gate.query_one(
            &format!("SELECT id FROM {schema}.deliveries WHERE message_id=$1 FOR UPDATE"),
            &[&pending.id],
        )
        .await?;
        let same_delivery = run_blocked_writers(
            gate,
            writer.mark_consumed_if_current_owner(addr, "owner", epoch, pending.id),
            handler.insert_disposition(pending.id, addr, "handled", None, None),
        )
        .await;
        drop(control);
        driver.await??;
        let same_deltas = writer.state_deltas(before, 3).await?;
        admin_exec(&cfg, &format!("DROP SCHEMA {schema} CASCADE")).await?;

        let (disposition, ack) = result?;
        assert_eq!(ack, DeliveryOutcome::Marked);
        assert_eq!(deltas.len(), 2);
        assert_eq!(deltas[0].axis, "disposition");
        assert_eq!(deltas[1].axis, "acknowledgment");
        assert_eq!(deltas[0].version, version + 1);
        assert_eq!(deltas[1].version, version + 2);
        assert!(disposition.at_ms < deltas[0].at_ms && deltas[0].at_ms < deltas[1].at_ms);
        let (ack, disposition) = same_delivery?;
        assert_eq!(ack, DeliveryOutcome::Marked);
        assert_eq!(same_deltas.len(), 2);
        assert_eq!(same_deltas[0].axis, "acknowledgment");
        assert_eq!(same_deltas[1].axis, "disposition");
        assert!(
            same_deltas[0].at_ms < disposition.at_ms && disposition.at_ms < same_deltas[1].at_ms
        );
        Ok(())
    }

    /// A runtime role with exactly the grants the Postgres guide documents.
    async fn create_runtime_role(cfg: &tokio_postgres::Config, schema: &str, role: &str) {
        admin_exec(
            cfg,
            &format!(
                "CREATE ROLE {role} NOLOGIN;
                 GRANT USAGE ON SCHEMA {schema} TO {role};
                 GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {schema} TO {role};
                 REVOKE INSERT, UPDATE, DELETE ON {schema}.telex_schema_version,
                     {schema}.telex_schema_meta, {schema}.application_store_identity
                     FROM {role};
                 GRANT USAGE ON ALL SEQUENCES IN SCHEMA {schema} TO {role};
                 ALTER DEFAULT PRIVILEGES IN SCHEMA {schema}
                     GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {role};
                 ALTER DEFAULT PRIVILEGES IN SCHEMA {schema}
                     GRANT USAGE ON SEQUENCES TO {role};"
            ),
        )
        .await
        .expect("create runtime role");
    }

    /// `cfg`, with every session running as `role`.
    fn as_role(cfg: &tokio_postgres::Config, role: &str) -> tokio_postgres::Config {
        let mut cfg = cfg.clone();
        cfg.options(format!("-c role={role}"));
        cfg
    }

    async fn drop_schema_and_role(cfg: &tokio_postgres::Config, schema: &str, role: &str) {
        admin_exec(
            cfg,
            &format!(
                "DROP SCHEMA IF EXISTS {schema} CASCADE; DROP OWNED BY {role}; DROP ROLE {role};"
            ),
        )
        .await
        .expect("post-test cleanup");
    }

    /// Issue #273: once an owner has set the store up, a runtime role with the documented
    /// grants (no database CREATE, no table ownership) runs commands without DDL. Pending setup
    /// names the owner remedy, and objects the owner's setup adds stay usable by the role.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_current_schema_needs_no_ddl_privileges() {
        let Some(cfg) = pg_test_config("runtime-role schema test") else {
            return;
        };
        let suffix = unique_suffix();
        let schema = sanitize_ident(&format!("telex_runtime_{suffix}")).unwrap();
        let role = sanitize_ident(&format!("telex_runtime_role_{suffix}")).unwrap();
        init_owned_schema(&cfg, &schema).await;
        create_runtime_role(&cfg, &schema, &role).await;

        let outcome: anyhow::Result<_> = async {
            let backend = PgBackend::connect_with(as_role(&cfg, &role), Some(&schema)).await?;
            backend.init_schema().await?;
            backend.ensure_address("rt:a", None, None, None).await?;
            backend.insert_message(&new_msg("rt:a")).await?;
            let inbox_len = backend.inbox("rt:a", true, 10).await?.len();
            // Setup an upgrade adds is pending: the runtime role cannot apply it...
            admin_exec(
                &cfg,
                &format!(
                    "DROP TABLE {schema}.station_handoffs;
                     DELETE FROM {schema}.telex_schema_meta
                     WHERE key = 'postgres_schema_setup_revision';"
                ),
            )
            .await?;
            let pending = backend.init_schema().await;
            // ...the owner applies it, and the role can use the table it recreated.
            PgBackend::connect_with(cfg.clone(), Some(&schema))
                .await?
                .init_schema()
                .await?;
            backend.init_schema().await?;
            let handoff = backend.last_handoff("rt:a").await?;
            Ok((inbox_len, pending, handoff))
        }
        .await;

        drop_schema_and_role(&cfg, &schema, &role).await;
        let (inbox_len, pending, handoff) =
            outcome.expect("runtime role must not need DDL privileges");
        assert_eq!(inbox_len, 1);
        let err = format!(
            "{:#}",
            pending.expect_err("runtime role cannot apply pending schema setup")
        );
        assert!(
            err.contains("setup is pending") && err.contains("telex init --backend"),
            "pending setup error should name the owner remedy: {err}"
        );
        assert!(handoff.is_none());
    }

    /// A role without USAGE on the configured schema must fail at connect instead of falling
    /// through to `public`: PostgreSQL silently skips search-path entries a role cannot use.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_role_without_schema_usage_fails_at_connect() {
        let Some(cfg) = pg_test_config("schema USAGE test") else {
            return;
        };
        let suffix = unique_suffix();
        let schema = sanitize_ident(&format!("telex_nousage_{suffix}")).unwrap();
        let role = sanitize_ident(&format!("telex_nousage_role_{suffix}")).unwrap();
        init_owned_schema(&cfg, &schema).await;
        admin_exec(
            &cfg,
            &format!(
                "CREATE ROLE {role} NOLOGIN;
                 GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {schema} TO {role};
                 GRANT USAGE ON ALL SEQUENCES IN SCHEMA {schema} TO {role};"
            ),
        )
        .await
        .expect("create role without schema USAGE");

        let connected = PgBackend::connect_with(as_role(&cfg, &role), Some(&schema))
            .await
            .map(drop);
        drop_schema_and_role(&cfg, &schema, &role).await;
        let err = format!(
            "{:#}",
            connected.expect_err("a role without schema USAGE must not fall through to public")
        );
        assert!(
            err.contains(&format!("GRANT USAGE ON SCHEMA {schema}")),
            "error should name the missing grant: {err}"
        );
    }

    /// A current store in `public` (a profile without `--schema`) must not certify a new
    /// configured schema as set up: each schema gets its own store identity and data.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_public_store_does_not_certify_configured_schema() {
        let Some(cfg) = pg_test_config("public-store schema test") else {
            return;
        };
        // A scratch database, so the store in its `public` cannot affect concurrent tests.
        let db = sanitize_ident(&format!("telex_publicstore_{}", unique_suffix())).unwrap();
        admin_exec(&cfg, &format!("CREATE DATABASE {db}"))
            .await
            .expect("create scratch database");
        let mut scratch = cfg.clone();
        scratch.dbname(&db);

        let outcome = async {
            let public = PgBackend::connect_with(scratch.clone(), None).await?;
            public.init_schema().await?;
            let fresh = PgBackend::connect_with(scratch.clone(), Some("telex_fresh")).await?;
            fresh.init_schema().await?;
            public.ensure_address("public:a", None, None, None).await?;
            public.insert_message(&new_msg("public:a")).await?;
            fresh.ensure_address("fresh:a", None, None, None).await?;
            fresh.insert_message(&new_msg("fresh:a")).await?;
            let identities = (
                public.logical_store_id().await?,
                fresh.logical_store_id().await?,
            );
            drop((public, fresh));
            let counts = admin_row(
                &scratch,
                "SELECT (SELECT count(*) FROM telex_fresh.messages WHERE to_addr = 'fresh:a'),
                        (SELECT count(*) FROM public.messages WHERE to_addr = 'public:a'),
                        (SELECT count(*) FROM telex_fresh.messages)
                            + (SELECT count(*) FROM public.messages)",
            )
            .await?;
            anyhow::Ok((identities, counts))
        }
        .await;

        admin_exec(&cfg, &format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"))
            .await
            .expect("drop scratch database");
        let ((public_id, fresh_id), counts) =
            outcome.expect("the configured schema must get its own store");
        assert_ne!(public_id, fresh_id, "each schema holds a distinct store");
        assert_eq!(counts.get::<_, i64>(0), 1);
        assert_eq!(counts.get::<_, i64>(1), 1);
        assert_eq!(counts.get::<_, i64>(2), 2, "each message is stored once");
    }

    #[tokio::test]
    async fn postgres_watch_binding_proofs() {
        let Some(cfg) = pg_test_config("watch binding proofs") else {
            return;
        };
        let schema = sanitize_ident(&format!("telex_watch_{}", unique_suffix())).unwrap();
        let profile = serde_json::from_value(serde_json::json!({
            "kind": "postgres", "url": std::env::var("TELEX_PG_URL").unwrap(),
            "password_env": std::env::var("TELEX_PG_PASSWORD").ok().filter(|s| !s.is_empty()).map(|_| "TELEX_PG_PASSWORD"),
            "schema": schema
        })).unwrap();
        let result = watch_binding_proofs(&profile).await;
        admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .await
            .unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn postgres_withdrawal_proof_never_creates_or_falls_back_to_public() {
        let Some(cfg) = pg_test_config("read-only withdrawal proof") else {
            return;
        };
        let db = format!("telex_withdrawal_{}", unique_suffix());
        let url = std::env::var("TELEX_PG_URL").unwrap();
        let separator = if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            if url.contains('?') {
                "&"
            } else {
                "?"
            }
        } else {
            " "
        };
        let mut profile: telex::profiles::BackendProfile = serde_json::from_value(serde_json::json!({
            "kind": "postgres", "url": format!("{url}{separator}dbname={db}"),
            "password_env": std::env::var("TELEX_PG_PASSWORD").ok().filter(|s| !s.is_empty()).map(|_| "TELEX_PG_PASSWORD"),
            "schema": "requested"
        })).unwrap();
        admin_exec(&cfg, &format!("CREATE DATABASE {db}"))
            .await
            .unwrap();
        let mut scratch = cfg.clone();
        scratch.dbname(&db);
        let outcome = async {
            use telex::profiles::{lease_matches, read_withdrawal_proof};
            admin_exec(&scratch, "CREATE TABLE public.detach_tombstones(session_id text, address text, reason text, at_ms bigint);
                INSERT INTO public.detach_tombstones VALUES ('s','a','other store',123);
                CREATE TABLE public.leases(address text, owner_instance_id text, lease_epoch bigint);
                INSERT INTO public.leases VALUES ('a','decoy',1);").await?;
            let missing = read_withdrawal_proof(&profile, None, "s", "a").await;
            anyhow::ensure!(lease_matches(&profile, None, "a", "decoy", 1).await.is_err(),
                "missing schema must not resolve a public lease");
            let absent = admin_row(&scratch, "SELECT to_regnamespace('requested') IS NULL").await?.get::<_,bool>(0);
            admin_exec(&scratch, "CREATE SCHEMA requested").await?;
            let empty = read_withdrawal_proof(&profile, None, "s", "a").await;
            anyhow::ensure!(lease_matches(&profile, None, "a", "decoy", 1).await.is_err(),
                "missing leases table must not resolve through public");
            admin_exec(&scratch, "CREATE TABLE requested.detach_tombstones (LIKE public.detach_tombstones);
                INSERT INTO requested.detach_tombstones VALUES ('s','a','intended store',456);
                CREATE TABLE requested.leases (LIKE public.leases);
                INSERT INTO requested.leases VALUES ('a','owner',2);").await?;
            let intended = read_withdrawal_proof(&profile, None, "s", "a").await?;
            anyhow::ensure!(lease_matches(&profile, None, "a", "owner", 2).await?);
            anyhow::ensure!(!lease_matches(&profile, None, "a", "owner", 1).await?);
            anyhow::ensure!(!lease_matches(&profile, None, "a", "decoy", 2).await?);
            profile.schema = Some("public".into());
            let decoy = read_withdrawal_proof(&profile, None, "s", "a").await?;
            anyhow::Ok((missing, absent, empty, intended, decoy))
        }.await;
        admin_exec(&cfg, &format!("DROP DATABASE {db} WITH (FORCE)"))
            .await
            .unwrap();
        let (missing, absent, empty, intended, decoy) = outcome.unwrap();
        assert!(
            missing.is_err() && absent,
            "proof must not create the requested schema"
        );
        assert!(
            empty.is_err(),
            "missing table must not resolve through public"
        );
        assert_eq!(intended.unwrap().at_ms, 456);
        assert_eq!(decoy.unwrap().at_ms, 123);
    }

    /// Concurrent first use of a missing schema: `CREATE SCHEMA IF NOT EXISTS` does not
    /// serialize creators, so a client that loses the race must use the schema the winner made.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_concurrent_schema_creation_tolerates_losing_the_race() {
        let Some(cfg) = pg_test_config("concurrent schema creation test") else {
            return;
        };
        let schema = sanitize_ident(&format!("telex_createrace_{}", unique_suffix())).unwrap();
        let (creator, connection) = cfg.connect(make_tls().unwrap()).await.expect("connect");
        let creator_handle = tokio::spawn(async move {
            let _ = connection.await;
        });

        let outcome: anyhow::Result<anyhow::Result<()>> = async {
            creator
                .batch_execute(&format!("BEGIN; CREATE SCHEMA {schema};"))
                .await?;
            let (cfg2, schema2) = (cfg.clone(), schema.clone());
            let init = tokio::spawn(async move {
                PgBackend::connect_with(cfg2, Some(&schema2))
                    .await?
                    .init_schema()
                    .await
            });
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let waiting: i64 = admin_row(
                    &cfg,
                    &format!(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE wait_event_type = 'Lock'
                           AND query LIKE 'CREATE SCHEMA IF NOT EXISTS {schema}%'"
                    ),
                )
                .await?
                .get(0);
                if waiting > 0 {
                    break;
                }
                anyhow::ensure!(
                    tokio::time::Instant::now() < deadline,
                    "the client never waited on the concurrent CREATE SCHEMA"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            creator.batch_execute("COMMIT").await?;
            Ok(tokio::time::timeout(Duration::from_secs(10), init).await??)
        }
        .await;

        drop(creator);
        let _ = creator_handle.await;
        admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .await
            .expect("post-test schema drop");
        outcome
            .expect("concurrent creation scenario")
            .expect("the client that lost the CREATE SCHEMA race must use the schema");
    }

    /// Issue #284: on a current store `init_schema` takes neither the migration lock nor any
    /// lock on the queue tables, so it cannot queue behind or deadlock with other clients.
    /// Every command used to re-run `ALTER TABLE leases ...` under the migration lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_current_schema_init_takes_no_migration_or_table_locks() {
        let Some(cfg) = pg_test_config("schema-init lock test") else {
            return;
        };
        let schema = sanitize_ident(&format!("telex_initlock_{}", unique_suffix())).unwrap();
        init_owned_schema(&cfg, &schema).await;

        let (holder, connection) = cfg.connect(make_tls().unwrap()).await.expect("connect");
        let holder_handle = tokio::spawn(async move {
            let _ = connection.await;
        });
        holder
            .batch_execute(&format!(
                "BEGIN;
                 SELECT pg_advisory_xact_lock(hashtextextended('{schema}', 0));
                 LOCK TABLE {schema}.leases, {schema}.deliveries, {schema}.dispositions
                     IN ACCESS EXCLUSIVE MODE;"
            ))
            .await
            .expect("hold the migration lock and queue-table locks");

        let init = tokio::time::timeout(Duration::from_secs(10), async {
            PgBackend::connect_with(cfg.clone(), Some(&schema))
                .await?
                .init_schema()
                .await
        })
        .await;

        holder.batch_execute("ROLLBACK").await.expect("release");
        drop(holder);
        let _ = holder_handle.await;
        admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .await
            .expect("post-test schema drop");
        init.expect("init_schema waited on the migration lock or a queue-table lock")
            .expect("init_schema");
    }

    /// A client that waited on the migration lock while the owner applied setup re-checks
    /// before running DDL, so a runtime role queued behind the owner proceeds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_setup_rechecks_under_migration_lock() {
        let Some(cfg) = pg_test_config("migration-lock re-check test") else {
            return;
        };
        let suffix = unique_suffix();
        let schema = sanitize_ident(&format!("telex_recheck_{suffix}")).unwrap();
        let role = sanitize_ident(&format!("telex_recheck_role_{suffix}")).unwrap();
        init_owned_schema(&cfg, &schema).await;
        create_runtime_role(&cfg, &schema, &role).await;

        let (holder, connection) = cfg.connect(make_tls().unwrap()).await.expect("connect");
        let holder_handle = tokio::spawn(async move {
            let _ = connection.await;
        });
        let outcome: anyhow::Result<anyhow::Result<()>> = async {
            holder
                .batch_execute(&format!(
                    "SELECT pg_advisory_lock(hashtextextended('{schema}', 0))"
                ))
                .await?;
            admin_exec(
                &cfg,
                &format!(
                    "DELETE FROM {schema}.telex_schema_meta
                     WHERE key = 'postgres_schema_setup_revision'"
                ),
            )
            .await?;
            let runtime = PgBackend::connect_with(as_role(&cfg, &role), Some(&schema)).await?;
            let init = tokio::spawn(async move { runtime.init_schema().await });
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let waiting: i64 = admin_row(
                    &cfg,
                    &format!(
                        "SELECT count(*) FROM pg_locks
                         WHERE locktype = 'advisory' AND NOT granted
                           AND objid::bigint = hashtextextended('{schema}', 0) & 4294967295"
                    ),
                )
                .await?
                .get(0);
                if waiting > 0 {
                    break;
                }
                anyhow::ensure!(
                    tokio::time::Instant::now() < deadline,
                    "runtime init never waited on the migration lock"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            admin_exec(
                &cfg,
                &format!(
                    "INSERT INTO {schema}.telex_schema_meta(key, value)
                     VALUES ('postgres_schema_setup_revision', '2')"
                ),
            )
            .await?;
            holder
                .batch_execute(&format!(
                    "SELECT pg_advisory_unlock(hashtextextended('{schema}', 0))"
                ))
                .await?;
            Ok(tokio::time::timeout(Duration::from_secs(10), init).await??)
        }
        .await;

        drop(holder);
        let _ = holder_handle.await;
        drop_schema_and_role(&cfg, &schema, &role).await;
        outcome
            .expect("re-check scenario")
            .expect("setup the owner applied while this client waited must not run again");
    }

    /// The setup revision only moves forward: a newer revision counts as current, re-applying
    /// setup keeps it, and a value that is not a revision is replaced.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_schema_setup_revision_is_forward_only() {
        let Some(cfg) = pg_test_config("setup revision ordering test") else {
            return;
        };
        let suffix = unique_suffix();
        let schema = sanitize_ident(&format!("telex_revorder_{suffix}")).unwrap();
        let role = sanitize_ident(&format!("telex_revorder_role_{suffix}")).unwrap();
        init_owned_schema(&cfg, &schema).await;
        create_runtime_role(&cfg, &schema, &role).await;
        let set_revision = |value: &str| {
            format!(
                "UPDATE {schema}.telex_schema_meta SET value = '{value}'
                 WHERE key = 'postgres_schema_setup_revision'"
            )
        };
        let read_revision = format!(
            "SELECT value FROM {schema}.telex_schema_meta
             WHERE key = 'postgres_schema_setup_revision'"
        );

        let outcome: anyhow::Result<(String, String)> = async {
            admin_exec(&cfg, &set_revision("99")).await?;
            PgBackend::connect_with(as_role(&cfg, &role), Some(&schema))
                .await?
                .init_schema()
                .await?;
            let owner = PgBackend::connect_with(cfg.clone(), Some(&schema)).await?;
            owner.repair_schema().await?;
            let kept: String = admin_row(&cfg, &read_revision).await?.get(0);
            admin_exec(&cfg, &set_revision("not-a-revision")).await?;
            owner.init_schema().await?;
            let replaced: String = admin_row(&cfg, &read_revision).await?.get(0);
            Ok((kept, replaced))
        }
        .await;

        drop_schema_and_role(&cfg, &schema, &role).await;
        let (kept, replaced) = outcome.expect("setup revision ordering");
        assert_eq!(kept, "99");
        assert_eq!(replaced, "2");
    }

    /// Stores marked v3 before the setup-revision marker existed can lack objects added since
    /// (e.g. `station_handoffs`): the next init repairs them and records the revision. On a
    /// marked store only `repair_schema` (explicit `telex init`) re-applies setup. Either way
    /// the store keeps its data, identity and clock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_schema_setup_repairs_populated_store() {
        let Some(cfg) = pg_test_config("schema repair test") else {
            return;
        };
        let schema = sanitize_ident(&format!("telex_setuprev_{}", unique_suffix())).unwrap();
        init_owned_schema(&cfg, &schema).await;
        let state = format!(
            "SELECT (SELECT count(*) FROM {schema}.messages) AS messages,
                    (SELECT count(*) FROM {schema}.deliveries) AS deliveries,
                    (SELECT logical_store_id FROM {schema}.application_store_identity)
                        AS store_id,
                    (SELECT hwm_ms FROM {schema}.clock_hwm) AS hwm,
                    (SELECT version FROM {schema}.telex_schema_version) AS version,
                    (SELECT value FROM {schema}.telex_schema_meta
                     WHERE key = 'postgres_schema_setup_revision') AS revision,
                    to_regclass('{schema}.station_handoffs') IS NOT NULL AS handoffs"
        );

        let outcome: anyhow::Result<_> = async {
            let backend = PgBackend::connect_with(cfg.clone(), Some(&schema)).await?;
            backend.ensure_address("repair:a", None, None, None).await?;
            backend.insert_message(&new_msg("repair:a")).await?;
            backend.insert_message(&new_msg("repair:a")).await?;
            backend.inbox("repair:a", true, 10).await?;
            let before = admin_row(&cfg, &state).await?;
            admin_exec(
                &cfg,
                &format!(
                    "DROP TABLE {schema}.station_handoffs;
                     DELETE FROM {schema}.telex_schema_meta
                     WHERE key = 'postgres_schema_setup_revision';"
                ),
            )
            .await?;
            backend.init_schema().await?;
            let upgraded = admin_row(&cfg, &state).await?;
            admin_exec(&cfg, &format!("DROP TABLE {schema}.station_handoffs")).await?;
            backend.init_schema().await?;
            let skipped = admin_row(&cfg, &state).await?;
            backend.repair_schema().await?;
            let repaired = admin_row(&cfg, &state).await?;
            Ok((before, upgraded, skipped, repaired))
        }
        .await;

        admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .await
            .expect("post-test schema drop");
        let (before, upgraded, skipped, repaired) = outcome.expect("repair scenario");
        assert_eq!(before.get::<_, i64>("messages"), 2);
        assert!(
            !skipped.get::<_, bool>("handoffs"),
            "routine init skips setup on a marked store"
        );
        for (stage, row) in [("upgraded", &upgraded), ("repaired", &repaired)] {
            assert!(row.get::<_, bool>("handoffs"), "{stage}: station_handoffs");
            assert_eq!(
                row.get::<_, Option<String>>("revision").as_deref(),
                Some("2"),
                "{stage}: revision"
            );
            assert_eq!(row.get::<_, i64>("version"), 3, "{stage}: version");
            for column in ["messages", "deliveries"] {
                assert_eq!(
                    row.get::<_, i64>(column),
                    before.get::<_, i64>(column),
                    "{stage}: {column}"
                );
            }
            assert_eq!(
                row.get::<_, String>("store_id"),
                before.get::<_, String>("store_id"),
                "{stage}: logical store id"
            );
            assert!(
                row.get::<_, i64>("hwm") >= before.get::<_, i64>("hwm"),
                "{stage}: clock_hwm"
            );
        }
    }

    /// The documented runtime-role grants cover every backend operation: the whole battery,
    /// with the owner setting each store up and a runtime role running the scenarios.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_conformance_as_runtime_role() {
        let Some(cfg) = pg_test_config("runtime-role conformance suite") else {
            return;
        };
        let suffix = unique_suffix();
        let schema = sanitize_ident(&format!("telex_rtconformance_{suffix}")).unwrap();
        let role = sanitize_ident(&format!("telex_rtconformance_role_{suffix}")).unwrap();
        init_owned_schema(&cfg, &schema).await;
        create_runtime_role(&cfg, &schema, &role).await;

        let runtime_cfg = as_role(&cfg, &role);
        let (cfg_run, schema_run) = (cfg.clone(), schema.clone());
        run_with_cleanup(
            move || make_store_as(cfg_run.clone(), runtime_cfg.clone(), schema_run.clone()),
            move || async move { drop_schema_and_role(&cfg, &schema, &role).await },
        )
        .await;
    }

    /// Issue #18, against real Postgres MVCC: a lower id committed AFTER a higher id (reverse commit
    /// order) must still be delivered by the LIVE holder with no restart. Two independent
    /// connections insert to one address; connection A holds the LOWER id in an open transaction
    /// while connection B commits the HIGHER id. After the higher id is delivered and A finally
    /// commits, `fetch_undelivered` must return the lower id — whereas the old high-water cursor
    /// (`WHERE id > <delivered>`) would skip it. This is the faithful reproduction the conformance
    /// battery (which inserts via auto-committing `insert_message`) cannot express. Gated on
    /// `TELEX_PG_URL`; uses a distinct `telex_issue18_*` schema so it never collides with the
    /// conformance schema.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres_out_of_order_commit_delivers_lower_id() {
        let require = std::env::var("TELEX_PG_REQUIRE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let url = match std::env::var("TELEX_PG_URL") {
            Ok(u) if !u.trim().is_empty() => u,
            _ => {
                assert!(
                    !require,
                    "TELEX_PG_REQUIRE is set but TELEX_PG_URL is unset/empty; \
                     refusing to skip the issue-#18 out-of-order-commit test."
                );
                eprintln!(
                    "[conformance] TELEX_PG_URL not set; skipping the issue-#18 out-of-order test."
                );
                return;
            }
        };

        let mut cfg: tokio_postgres::Config = url
            .parse()
            .expect("TELEX_PG_URL must be a libpq URI or key=value DSN");
        if let Ok(pw) = std::env::var("TELEX_PG_PASSWORD") {
            if !pw.is_empty() {
                cfg.password(pw);
            }
        }
        let schema = sanitize_ident(&format!(
            "telex_issue18_{}_{}",
            std::process::id(),
            now_ms()
        ))
        .expect("derived schema name must be a valid identifier");

        // Create the schema + tables via the backend, then run the body with panic-safe cleanup.
        let b = PgBackend::connect_with(cfg.clone(), Some(&schema))
            .await
            .expect("connect postgres");
        b.init_schema().await.expect("init postgres schema");
        drop(b);

        let cfg_body = cfg.clone();
        let schema_body = schema.clone();
        let result = tokio::spawn(async move {
            out_of_order_commit_body(cfg_body, &schema_body).await;
        })
        .await;

        admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .await
            .expect("post-test schema drop");
        if let Err(e) = result {
            std::panic::resume_unwind(e.into_panic());
        }
    }

    /// Open two independent connections, force reverse-id commit order, and assert
    /// `fetch_undelivered` sees the late lower id while a raw `id > <delivered>` cursor does not.
    async fn out_of_order_commit_body(cfg: tokio_postgres::Config, schema: &str) {
        let addr = "reorder:pg";

        // Connection A: BEGIN; insert the LOWER id; hold the transaction open (uncommitted, so the
        // row is invisible to every other connection).
        let (ca, ca_conn) = cfg
            .connect(make_tls().expect("tls"))
            .await
            .expect("connect A");
        let ca_handle = tokio::spawn(async move {
            let _ = ca_conn.await;
        });
        ca.batch_execute(&format!("SET search_path TO {schema}; BEGIN"))
            .await
            .unwrap();
        let id_lower: i64 = ca
            .query_one(
                "INSERT INTO messages(to_addr, body, sent_at_ms, created_at_ms) \
                 VALUES ($1,'lower',0,0) RETURNING id",
                &[&addr],
            )
            .await
            .unwrap()
            .get("id");

        // Connection B (auto-commit): insert the HIGHER id and commit it immediately.
        let (cb, cb_conn) = cfg
            .connect(make_tls().expect("tls"))
            .await
            .expect("connect B");
        let cb_handle = tokio::spawn(async move {
            let _ = cb_conn.await;
        });
        cb.batch_execute(&format!("SET search_path TO {schema}"))
            .await
            .unwrap();
        let id_higher: i64 = cb
            .query_one(
                "INSERT INTO messages(to_addr, body, sent_at_ms, created_at_ms) \
                 VALUES ($1,'higher',0,0) RETURNING id",
                &[&addr],
            )
            .await
            .unwrap()
            .get("id");
        assert!(
            id_higher > id_lower,
            "B must allocate a higher id than A (got {id_higher} vs {id_lower})"
        );

        // The holder's backend connection. Only the committed higher id is visible; A's lower id is
        // still in flight.
        let backend = PgBackend::connect_with(cfg.clone(), Some(schema))
            .await
            .expect("connect backend");
        let before: Vec<i64> = backend
            .fetch_undelivered(addr)
            .await
            .unwrap()
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            before,
            vec![id_higher],
            "only the committed higher id is visible while A's transaction is open"
        );

        // The holder delivers the higher id (this is the moment a high-water cursor would advance
        // past it and lose the still-uncommitted lower id forever, until a restart).
        backend
            .mark_delivered(id_higher, addr, Some("holder-pg"))
            .await
            .unwrap();

        // Now A commits: the LOWER id becomes visible, committed *behind* the delivered higher id.
        ca.batch_execute("COMMIT").await.unwrap();

        // THE FIX: the live holder's drain query returns the late lower id — no restart required.
        let undelivered: Vec<i64> = backend
            .fetch_undelivered(addr)
            .await
            .unwrap()
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            undelivered,
            vec![id_lower],
            "fetch_undelivered returns the concurrently-committed lower id (issue #18 closed)"
        );

        // CONTRAST: the OLD high-water cursor model (`id > <delivered>`) skips it. We run that raw
        // query inline (the `fetch_after` method that did this is removed) to show it misses the
        // lower id even though it is now committed and undelivered — exactly the bug #18 fixes.
        let cursor_rows = cb
            .query(
                "SELECT id FROM messages WHERE to_addr=$1 AND id>$2 ORDER BY id",
                &[&addr, &id_higher],
            )
            .await
            .unwrap();
        assert!(
            cursor_rows.is_empty(),
            "a high-water cursor parked at the delivered id skips the lower id (the #18 bug)"
        );

        drop(ca);
        drop(cb);
        let _ = ca_handle.await;
        let _ = cb_handle.await;
    }
}

// ----------------------------------------------------------------------------------------
// SQLite epoch-aware storage tests (P1 — §11 / §13 / §17 rows 2,4,5,7,12,17,19)
// ----------------------------------------------------------------------------------------

#[cfg(feature = "sqlite")]
mod sqlite_epoch_tests {
    use super::*;
    use telex::backend::sqlite::SqliteBackend;
    use telex::model::{DeliveryOutcome, EpochClaimResult};

    fn tmp_path(label: &str) -> String {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "telex-epoch-{}-{}-{}.db",
            label,
            std::process::id(),
            now_ms()
        ));
        p.to_string_lossy().to_string()
    }

    async fn fresh(label: &str) -> (SqliteBackend, String) {
        let path = tmp_path(label);
        let b = SqliteBackend::open(&path).expect("open");
        b.init_schema().await.expect("init");
        (b, path)
    }

    /// After `release_lease`, the row must persist (epoch preserved); a second claim must get
    /// epoch+1, not epoch=1 — proving the monotonic high-water mark is never reset.
    #[tokio::test]
    async fn epoch_non_deleting_release_and_monotonicity() {
        let (b, _path) = fresh("epoch-monotone").await;
        let addr = "epoch:monotone";
        let claim = LeaseClaim {
            address: addr.to_string(),
            occupant: "A".into(),
            ..Default::default()
        };

        // First claim → epoch 1.
        b.claim_lease(&claim, 60).await.unwrap();
        let row1 = b.get_lease(addr).await.unwrap().expect("row after claim");
        assert_eq!(row1.lease_epoch, Some(1), "first claim epoch=1");

        // Release — row must survive.
        assert!(b.release_lease(addr, "A").await.unwrap());
        let row2 = b.get_lease(addr).await.unwrap().expect("row after release");
        assert_eq!(row2.lease_epoch, Some(1), "epoch preserved after release");
        assert_eq!(row2.owner_instance_id, None, "owner cleared after release");

        // Second claim (different occupant) must increment to epoch 2.
        let claim2 = LeaseClaim {
            address: addr.to_string(),
            occupant: "B".into(),
            ..Default::default()
        };
        b.claim_lease(&claim2, 60).await.unwrap();
        let row3 = b
            .get_lease(addr)
            .await
            .unwrap()
            .expect("row after re-claim");
        assert_eq!(
            row3.lease_epoch,
            Some(2),
            "second claim epoch=2 (monotonic)"
        );
    }

    /// `release_lease` must NOT delete the row (§11.2 non-deleting release).
    #[tokio::test]
    async fn epoch_release_no_row_deletion() {
        let (b, _path) = fresh("epoch-nodelete").await;
        let addr = "epoch:nodelete";
        let claim = LeaseClaim {
            address: addr.to_string(),
            occupant: "X".into(),
            ..Default::default()
        };
        b.claim_lease(&claim, 60).await.unwrap();
        assert!(b.release_lease(addr, "X").await.unwrap());
        // Row must still exist after release.
        assert!(
            b.get_lease(addr).await.unwrap().is_some(),
            "release_lease must not delete the row"
        );
        // And occupancy must be false.
        assert!(!b.occupancy(addr, 60).await.unwrap().occupied);
    }

    /// A v0 store with an existing `deliveries` table but no `consumed_at_ms` column must migrate
    /// cleanly. This exercises the guarded ALTER TABLE path.
    #[tokio::test]
    async fn legacy_deliveries_table_migrates_consumed_column() {
        let path = tmp_path("legacy-deliveries");
        {
            let conn = rusqlite::Connection::open(&path).expect("open legacy sqlite");
            conn.execute_batch(
                "CREATE TABLE deliveries (
                    id              INTEGER PRIMARY KEY AUTOINCREMENT,
                    message_id      INTEGER NOT NULL,
                    recipient       TEXT NOT NULL,
                    occupant        TEXT,
                    delivered_at_ms INTEGER NOT NULL,
                    UNIQUE(message_id, recipient)
                );
                INSERT INTO deliveries(message_id, recipient, occupant, delivered_at_ms)
                VALUES (7, 'addr:a', 'old-holder', 1234);",
            )
            .expect("seed legacy deliveries");
        }

        let b = SqliteBackend::open(&path).expect("open migrated sqlite");
        b.init_schema().await.expect("migrate schema");

        let conn = rusqlite::Connection::open(&path).expect("reopen migrated sqlite");
        let consumed_at: i64 = conn
            .query_row(
                "SELECT consumed_at_ms FROM deliveries WHERE message_id=7 AND recipient='addr:a'",
                [],
                |r| r.get(0),
            )
            .expect("consumed_at_ms backfilled");
        assert_eq!(consumed_at, 1234);
    }

    /// `heartbeat_epoch` returns `true` for current owner/epoch, `false` for stale/wrong.
    #[tokio::test]
    async fn epoch_heartbeat_staleness() {
        let (b, _path) = fresh("epoch-hb").await;
        let addr = "epoch:hb";
        let owner = "owner-hb";

        // Set up via claim_epoch_lease.
        let result = b.claim_epoch_lease(addr, owner, 15).await.unwrap();
        let epoch = match result {
            EpochClaimResult::Claimed(ref e) => e.lease_epoch,
            other => panic!("expected Claimed, got {:?}", other),
        };

        // Correct owner+epoch → returns true.
        assert!(
            b.heartbeat_epoch(addr, owner, epoch).await.unwrap(),
            "heartbeat with correct owner+epoch must return true"
        );

        // Wrong epoch → returns false.
        assert!(
            !b.heartbeat_epoch(addr, owner, epoch + 99).await.unwrap(),
            "heartbeat with wrong epoch must return false"
        );

        // Wrong owner → returns false.
        assert!(
            !b.heartbeat_epoch(addr, "impostor", epoch).await.unwrap(),
            "heartbeat with wrong owner must return false"
        );
    }

    /// `mark_consumed_if_current_owner` returns the correct `DeliveryOutcome` variant based on
    /// ownership check and existing delivery state (§11.3 / §13).
    #[tokio::test]
    async fn epoch_mark_consumed_outcomes() {
        let (b, _path) = fresh("epoch-consume").await;

        let addr = "epoch:consume";
        let owner = "owner-consume";

        // Claim lease.
        let claim_result = b.claim_epoch_lease(addr, owner, 15).await.unwrap();
        let epoch = match claim_result {
            EpochClaimResult::Claimed(ref e) => e.lease_epoch,
            other => panic!("expected Claimed, got {:?}", other),
        };

        // Insert a message addressed to addr.
        let msg = b
            .insert_message(&NewMessage {
                to_addr: addr.to_string(),
                body: "hello".to_string(),
                attention: Attention::Background,
                ..Default::default()
            })
            .await
            .unwrap();
        let mid = msg.id;

        // Not owner (wrong owner_instance_id) → NotOwner wins over all.
        assert_eq!(
            b.mark_consumed_if_current_owner(addr, "impostor", epoch, mid)
                .await
                .unwrap(),
            DeliveryOutcome::NotOwner
        );

        // AckNoOp case: message exists, delivery row pending (fan-out created by insert_message)
        // but we haven't consumed it yet from the correct owner side — wait, the row DOES exist
        // (fan-out created NULL). So this should be pending → Marked on first call.
        // First call with correct owner/epoch → Marked.
        assert_eq!(
            b.mark_consumed_if_current_owner(addr, owner, epoch, mid)
                .await
                .unwrap(),
            DeliveryOutcome::Marked,
            "first mark should return Marked"
        );

        // Second call → AlreadyConsumed.
        assert_eq!(
            b.mark_consumed_if_current_owner(addr, owner, epoch, mid)
                .await
                .unwrap(),
            DeliveryOutcome::AlreadyConsumed,
            "second mark should return AlreadyConsumed"
        );

        // AckNoOp: legacy generic ack with no delivery row at all.
        let msg2 = b
            .insert_message(&NewMessage {
                to_addr: "epoch:other".to_string(),
                body: "other".to_string(),
                attention: Attention::Background,
                ..Default::default()
            })
            .await
            .unwrap();
        // msg2.id was sent to a different address, so no delivery row for addr.
        assert_eq!(
            b.mark_consumed_if_current_owner(addr, owner, epoch, msg2.id)
                .await
                .unwrap(),
            DeliveryOutcome::AckNoOp,
            "legacy no delivery row should return AckNoOp"
        );

        // NotOwner still takes precedence even if delivery row exists.
        assert_eq!(
            b.mark_consumed_if_current_owner(addr, "impostor", epoch, mid)
                .await
                .unwrap(),
            DeliveryOutcome::NotOwner,
            "NotOwner precedence over AlreadyConsumed"
        );
    }

    /// Fan-out creates a pending primary delivery and a visibility-only CC delivery. The CC
    /// recipient can observe the message in inbox/read surfaces, but it is auto-seen for transport
    /// and does not wedge `wait`.
    #[tokio::test]
    async fn epoch_fanout_is_per_recipient() {
        let (b, _path) = fresh("epoch-fanout").await;

        let to = "epoch:fanout:to";
        let cc = "epoch:fanout:cc";
        let owner_to = "owner-to";
        let owner_cc = "owner-cc";

        let to_epoch = match b.claim_epoch_lease(to, owner_to, 15).await.unwrap() {
            EpochClaimResult::Claimed(e) => e.lease_epoch,
            other => panic!("expected to claim, got {:?}", other),
        };
        let cc_epoch = match b.claim_epoch_lease(cc, owner_cc, 15).await.unwrap() {
            EpochClaimResult::Claimed(e) => e.lease_epoch,
            other => panic!("expected cc claim, got {:?}", other),
        };

        let msg = b
            .insert_message(&NewMessage {
                to_addr: to.to_string(),
                cc: Some(cc.to_string()),
                body: "fanout".to_string(),
                attention: Attention::Background,
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(
            b.fetch_undelivered(to).await.unwrap().len(),
            1,
            "to recipient has a pending delivery"
        );
        assert_eq!(
            b.fetch_undelivered(cc).await.unwrap().len(),
            0,
            "cc recipient is visible but not wait-deliverable"
        );
        let cc_inbox = b.inbox(cc, true, 10).await.unwrap();
        assert!(cc_inbox.iter().any(|item| {
            item.message.id == msg.id
                && item.delivery_role == "cc"
                && !item.requires_disposition_for_current_recipient
        }));

        assert_eq!(
            b.mark_consumed_if_current_owner(to, owner_to, to_epoch, msg.id)
                .await
                .unwrap(),
            DeliveryOutcome::Marked
        );

        assert!(
            b.fetch_undelivered(to).await.unwrap().is_empty(),
            "to recipient consumed"
        );
        assert_eq!(
            b.fetch_undelivered(cc).await.unwrap().len(),
            0,
            "cc recipient remains auto-seen after primary ack"
        );

        assert_eq!(
            b.mark_consumed_if_current_owner(cc, owner_cc, cc_epoch, msg.id)
                .await
                .unwrap(),
            DeliveryOutcome::AlreadyConsumed,
            "cc recipient transport row is already seen"
        );
    }

    /// The durable clock must be monotonically non-decreasing across backend reopens.
    #[tokio::test]
    async fn epoch_durable_clock_monotonic() {
        let path = tmp_path("epoch-clock");
        let t2;
        {
            let b = SqliteBackend::open(&path).expect("open1");
            b.init_schema().await.expect("init");
            let t1 = b.durable_clock_now_ms().await.unwrap();
            t2 = b.durable_clock_now_ms().await.unwrap();
            assert!(t2 >= t1, "clock must not go backward within same session");
        }
        // Reopen: clock must be >= last persisted HWM.
        {
            let b2 = SqliteBackend::open(&path).expect("open2");
            b2.init_schema().await.expect("init2");
            let t3 = b2.durable_clock_now_ms().await.unwrap();
            assert!(t3 >= t2, "clock after reopen must not move backward");
        }
    }

    /// Opening the same SQLite store via `open_locked` twice must fail on the second call
    /// while the first lock holder is alive.
    #[tokio::test]
    async fn epoch_store_lock_contention() {
        let path = tmp_path("epoch-lock");
        // Create the DB first so `open_locked` can stat the file for its ID.
        {
            let b = SqliteBackend::open(&path).expect("create db");
            b.init_schema().await.expect("init");
        }

        let _b1 = SqliteBackend::open_locked(&path).expect("first lock must succeed");
        let second = SqliteBackend::open_locked(&path);
        assert!(
            second.is_err(),
            "second open_locked must fail while the first store lock is held"
        );
    }
}
