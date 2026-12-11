use telex::daemon::test_support::{registered_epoch, send_request, TestDaemon};
use telex::daemon_ipc::{Request, Response, StationCapability};

pub async fn attendance_receipts(
    sender: &TestDaemon,
    recipient: &TestDaemon,
    sender_store: &str,
    recipient_store: &str,
) {
    let sender_address = format!("receipt:sender:{}", telex::model::now_ms());
    let recipient_address = format!("receipt:recipient:{}", telex::model::now_ms());
    registered_epoch(sender, sender_store, "sender", &sender_address).await;
    let (recipient_epoch, recipient_owner) =
        registered_epoch(recipient, recipient_store, "recipient", &recipient_address).await;
    if sender_store != recipient_store {
        assert!(!sender.has_member(sender_store, "recipient", &recipient_address));
    }
    let backend = sender.open_backend(sender_store).await;
    assert!(
        backend
            .occupancy(&recipient_address, 30)
            .await
            .unwrap()
            .occupied
    );

    let response = sender
        .request(send_request(
            sender_store,
            "sender",
            None,
            &recipient_address,
            None,
            "cross-daemon message",
        ))
        .await;
    let Response::Sent { receipt } = response else {
        panic!("send failed: {response:?}");
    };
    assert_eq!(receipt.occupied, Some(true));
    assert_eq!(receipt.receipt, "delivered");
    let parent_id = receipt.id;
    let received = recipient
        .wait(recipient_store, "recipient", &recipient_address, 5_000)
        .await;
    assert!(
        matches!(received, Response::Message { id, .. } if id == parent_id),
        "remote recipient did not receive committed message: {received:?}"
    );
    assert!(matches!(
        recipient
            .ack(recipient_store, "recipient", &recipient_address, parent_id)
            .await,
        Response::Ack { .. }
    ));
    let response = recipient
        .request(Request::Reply {
            store_key: recipient_store.into(),
            session_id: "recipient".into(),
            from_addr: None,
            message_id: parent_id,
            kind: "reply".into(),
            attention: "background".into(),
            requires_disposition: false,
            subject: None,
            cc: None,
            body: "cross-daemon reply".into(),
        })
        .await;
    assert!(
        matches!(response, Response::Sent { ref receipt }
            if receipt.occupied == Some(true) && receipt.receipt == "delivered"),
        "reply must observe the remote sender lease: {response:?}"
    );

    assert!(backend
        .release_epoch_lease(&recipient_address, &recipient_owner, recipient_epoch)
        .await
        .unwrap());
    assert!(
        !backend
            .occupancy(&recipient_address, 30)
            .await
            .unwrap()
            .occupied
    );
    let response = sender
        .request(send_request(
            sender_store,
            "sender",
            None,
            &recipient_address,
            None,
            "unoccupied message",
        ))
        .await;
    assert!(
        matches!(response, Response::Sent { ref receipt }
            if receipt.occupied == Some(false) && receipt.receipt == "queued-unoccupied"),
        "released lease must remain queued-unoccupied: {response:?}"
    );
    recipient.session_end(recipient_store, "recipient").await;

    // A live send-only lease is not inbound attendance, wherever the sender attends.
    let send_only = format!("receipt:send-only:{}", telex::model::now_ms());
    let registered = recipient
        .request(Request::ApplicationRegister {
            store_key: recipient_store.into(),
            address: send_only.clone(),
            session_id: "send-only".into(),
            application_responsibility: "receipt-app".into(),
            occupant: "receipt-app".into(),
            capability: StationCapability::SendOnly,
            description: None,
            scope: None,
            tags: None,
            watch_pids: Vec::new(),
            recovery: false,
        })
        .await;
    assert!(
        matches!(registered, Response::Registered { .. }),
        "{registered:?}"
    );
    assert!(backend.occupancy(&send_only, 30).await.unwrap().occupied);
    assert_queued_unoccupied(sender, sender_store, &send_only, "send-only lease").await;
    recipient.session_end(recipient_store, "send-only").await;

    // An idle-TTL reap ends presence but leaves the lease to age out; it is not attendance.
    let idle = format!("receipt:idle:{}", telex::model::now_ms());
    registered_epoch(recipient, recipient_store, "idle", &idle).await;
    let reaped = recipient
        .wait_with_idle_ttl(
            recipient_store,
            "idle",
            &idle,
            10_000,
            std::time::Duration::from_millis(50),
        )
        .await;
    assert!(matches!(reaped, Response::PresenceEnded), "{reaped:?}");
    assert!(backend.occupancy(&idle, 30).await.unwrap().occupied);
    assert_queued_unoccupied(sender, sender_store, &idle, "idle-TTL member").await;
    recipient.session_end(recipient_store, "idle").await;
    sender.session_end(sender_store, "sender").await;
}

async fn assert_queued_unoccupied(sender: &TestDaemon, store: &str, to: &str, case: &str) {
    let response = sender
        .request(send_request(store, "sender", None, to, None, case))
        .await;
    assert!(
        matches!(response, Response::Sent { ref receipt }
            if receipt.occupied == Some(false) && receipt.receipt == "queued-unoccupied"),
        "{case} must remain queued-unoccupied: {response:?}"
    );
}
