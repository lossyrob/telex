use telex::daemon::test_support::{registered_epoch, send_request, TestDaemon};
use telex::daemon_ipc::{Request, Response};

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
    sender.session_end(sender_store, "sender").await;
}
