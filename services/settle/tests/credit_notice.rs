// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The notice of a credit, followed from the settlement layer to its recipient (`REQ-EV-1`,
//! `REQ-EV-3`, `REQ-EV-4`, `INV-9`): a deposit to a frozen account settles, and the notification
//! that says so is delivered once, also when the recipient was down at first, and also after the
//! adapter restarts and reads the layer again. A deposit has no initiator, so its notifications
//! are owed to the operator.

use std::time::Duration;

use ingress::testkit::PATIENCE;
use ingress::wire::NotificationBody;
use ledger_core::id::{AccountId, OperationId, account_reference};
use ledger_core::lifecycle::Origin;
use ledger_core::settlement::DEPOSIT_CREDITS;
use serde_json::json;
use settle::testkit::{INSTANCE, Kit, KitOptions, chain_usd};

/// The operator's notifications of a deposit that settled, repeats included: each one's identity
/// and operation.
fn settled(k: &Kit) -> Vec<(String, String)> {
    let r = k.d.recipients.received(&k.d.operator.endpoint);
    let of = |id: &String| -> Option<(String, String)> {
        let n: &NotificationBody = r.fresh.iter().find(|n| n.id == *id)?;
        (n.state == "Settled").then(|| (n.id.clone(), n.operation_reference.clone()))
    };
    r.deliveries.iter().filter_map(of).collect()
}

/// Let the delivery worker run a while, the clock moving so that backoffs run out.
async fn deliver(k: &Kit) {
    for _ in 0..100 {
        k.d.clock.advance(50);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_ev_3_the_notice_of_a_credit_to_a_frozen_account_is_delivered_once() {
    let mut k = Kit::start_with(KitOptions {
        core_generation: DEPOSIT_CREDITS,
        ..KitOptions::default()
    })
    .await;
    assert!(k.step().await.unwrap().serving, "{:?}", k.adapter.status());
    let alice = k.d.party("alice", 0).await;
    let guard = k.d.party("guard", 0).await;
    let account = alice.account.clone().unwrap();
    for (token, path, body) in [
        (
            &k.d.operator.token,
            "/v1/ops/operator-grants".to_owned(),
            json!({
                "principal": guard.identity, "kinds": ["freeze_account"], "justification": "a test",
            }),
        ),
        (
            &guard.token,
            format!("/v1/ops/accounts/{account}/freeze"),
            json!({ "justification": "a test" }),
        ),
    ] {
        let (s, v) = k.d.call("POST", &path, Some(token), &[], Some(body)).await;
        assert!(s.is_success(), "{path}: {s} {v}");
    }
    assert!(k.d.all_delivered(PATIENCE).await);
    let before = settled(&k).len();

    // The recipient is down while the deposit is credited.
    k.d.recipients.set_up(&k.d.operator.endpoint, false);
    let from = [0x77; 32];
    k.chain.mint(from, &chain_usd(), 5_000);
    let to = account_reference(&AccountId::parse(&account).unwrap());
    k.chain.deposit(from, INSTANCE, to, &chain_usd(), 1_200);
    k.rounds(3).await.unwrap();
    assert_eq!(k.balances(&alice).await, (1_200, 0), "credited, once");
    deliver(&k).await;
    assert_eq!(settled(&k).len(), before, "nothing accepted while down");

    // Up again: it arrives.
    k.d.recipients.set_up(&k.d.operator.endpoint, true);
    let mut got = Vec::new();
    for _ in 0..100 {
        deliver(&k).await;
        got = settled(&k).split_off(before);
        if !got.is_empty() {
            break;
        }
    }
    assert_eq!(got.len(), 1, "the notice of the credit: {got:?}");
    let op = OperationId::parse(&got[0].1).unwrap();
    let origin =
        k.d.core
            .with_ledger(|l| l.state().operations().get(&op).map(|o| o.origin()));
    assert_eq!(
        origin.flatten(),
        Some(Origin::UnoriginatedInbound),
        "it names the deposit"
    );

    // And once: nothing that follows sends it again, or credits again.
    k.restart();
    k.rounds(3).await.unwrap();
    assert!(k.d.all_delivered(PATIENCE).await);
    deliver(&k).await;
    assert_eq!(settled(&k).split_off(before), got);
    assert_eq!(k.balances(&alice).await, (1_200, 0));
}
