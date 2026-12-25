// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! A payment that reaches the settlement layer after its withdrawal was released (`INV-11`,
//! `REQ-RC-5` step 3, `REQ-OP-10`): the adapter raises it and keeps it raised until a person
//! confirms it, and the book is corrected with the commands it has
//! (`ops/runbooks/release/late-payment.md`).

use ingress::testkit::{Party, USD};
use serde_json::{Value, json};
use settle::adapter::CrashPoint;
use settle::late_payment;
use settle::store::{AlertRow, Store};
use settle::testkit::{INSTANCE, Kit, KitOptions, PAYEE, chain_usd};

async fn post(k: &Kit, token: &str, path: &str, key: &str, body: Value) -> (u16, Value) {
    let (s, v) =
        k.d.call_decided(
            "POST",
            path,
            Some(token),
            &[("client-key", key)],
            Some(body),
        )
        .await;
    (s.as_u16(), v)
}

async fn may(k: &Kit, who: &Party, kinds: &[&str]) {
    let body = json!({ "principal": who.identity, "kinds": kinds, "justification": "t" });
    let (s, v) = post(
        k,
        &k.d.operator.token,
        "/v1/ops/operator-grants",
        &format!("may-{}-{}", who.identity, kinds.join("-")),
        body,
    )
    .await;
    assert_eq!(s, 200, "{v}");
}

async fn late(k: &Kit) -> Vec<AlertRow> {
    let all = k.store.alerts().await.unwrap();
    all.into_iter()
        .filter(|a| a.key.starts_with("late-payment:") && a.cleared_at.is_none())
        .collect()
}

/// A withdrawal of `amount` in `Needs-Review`: the layer went silent with its transaction in hand,
/// and nothing was seen of it.
async fn in_review(k: &mut Kit, owner: &Party, amount: u64) -> String {
    let op = k.withdrawal(owner, amount, "w").await;
    k.step().await.unwrap();
    k.chain.halt(true);
    k.pass(600_000).await;
    assert_eq!(k.state(owner, &op).await, "Needs-Review");
    let kinds = ["resolve_operation", "freeze_account", "unfreeze_account"];
    may(k, &k.d.operator.clone(), &kinds).await;
    op
}

/// Two people release `op` without proof (`REQ-RC-5` step 3), after the evidence one of them
/// submitted was checked and proved nothing.
async fn release(k: &Kit, owner: &Party, op: &str) {
    let first = k.d.operator.clone();
    let second = k.d.party("second", 0).await;
    may(k, &second, &["resolve_operation"]).await;
    let ops = format!("/v1/ops/operations/{op}");
    let evidence = json!({ "block": 1, "transaction": "ee".repeat(32), "justification": "t" });
    let path = format!("{ops}/evidence");
    let (s, v) = post(k, &first.token, &path, "evidence", evidence).await;
    assert_eq!(s, 200, "{v}");
    let adapter = k.adapter_party.token.clone();
    let (s, v) =
        k.d.call("GET", "/v1/settlement/evidence", Some(&adapter), &[], None)
            .await;
    assert_eq!(s.as_u16(), 200, "{v}");
    assert_eq!(v[0]["operation_reference"], json!(op), "{v}");
    let checked = json!({ "operation_reference": op, "submission": v[0]["submission"] });
    let path = "/v1/settlement/evidence-checks";
    let (s, v) = post(k, &adapter, path, "checked", checked).await;
    assert_eq!(s, 200, "{v}");
    let release = json!({ "target": "release", "evidence": "no_proof", "justification": "t" });
    for who in [&first, &second] {
        let key = format!("release-{}", who.identity);
        let path = format!("{ops}/resolve");
        let (s, v) = post(k, &who.token, &path, &key, release.clone()).await;
        assert_eq!(s, 200, "{v}");
    }
    assert_eq!(k.state(owner, op).await, "Released");
}

/// [`in_review`], then [`release`].
async fn released_without_proof(k: &mut Kit, owner: &Party, amount: u64) -> String {
    let op = in_review(k, owner, amount).await;
    release(k, owner, &op).await;
    op
}

/// The layer produces blocks again: the payment goes out, final.
async fn pays_late(k: &mut Kit) {
    k.chain.halt(false);
    k.rounds(3).await.unwrap();
}

/// `INV-11`, `REQ-RC-5`: the payment of a released withdrawal, once final on the layer, is raised
/// as one alert that names the operation, the asset, the amount, the transaction and its block, and
/// neither the account it came from nor where it went.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_11_a_payment_seen_after_its_release_raises_one_alert_that_names_it() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    k.step().await.unwrap();
    let alice = k.d.party("alice", 1_000).await;
    let op = released_without_proof(&mut k, &alice, 40).await;
    assert_eq!(k.balances(&alice).await, (1_000, 0));
    assert!(late(&k).await.is_empty(), "nothing went out yet");
    pays_late(&mut k).await;
    assert_eq!(k.chain.balance_of(&PAYEE, &chain_usd()), 40, "it went out");
    let raised = late(&k).await;
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].key, format!("late-payment:{op}"));

    let signed = k.store.extrinsics().await.unwrap();
    let hash = signed.iter().find(|x| x.operation == op).unwrap();
    let signals = k.adapter.signals(k.now()).await.unwrap();
    assert_eq!(signals.alerts.get("late-payment"), Some(&1));
    let [p] = signals.late_payments.as_slice() else {
        panic!("{:?}", signals.late_payments);
    };
    assert_eq!(
        (p.operation.as_str(), p.state.as_str()),
        (op.as_str(), "Released")
    );
    assert_eq!((p.asset.as_str(), p.amount.as_str()), (USD, "40"));
    assert_eq!(p.transaction, hex::encode(hash.extrinsic.hash));
    let (position, entry) = k.chain.finalized_entries(INSTANCE).pop().unwrap();
    assert_eq!((p.block, p.position), (entry.at, position));
    let told = format!("{raised:?} {}", serde_json::to_string(&signals).unwrap());
    for private in [alice.account.as_ref().unwrap(), &alice.identity] {
        assert!(!told.contains(private.as_str()), "{told}");
    }
    assert!(!told.contains(&hex::encode(PAYEE)), "{told}");
    // The book still shows the amount, and it can be spent: that is what the alert is for.
    assert_eq!(k.state(&alice, &op).await, "Released");
    assert_eq!(k.balances(&alice).await, (1_000, 0));
}

/// The core releases `op` by itself, on a proof that is false: the adapter's party reports a
/// finalised head past the operation's expiry, its inbox read to the end and the signing key's
/// nonce unused, while the signed transaction is still waiting on the layer.
async fn released_on_a_false_proof(k: &mut Kit, owner: &Party, amount: u64) -> String {
    let op = k.withdrawal(owner, amount, "w").await;
    k.step().await.unwrap();
    k.chain.halt(true);
    let instructions = k.store.instructions().await.unwrap();
    let expiry = instructions
        .iter()
        .find(|i| i.operation == op)
        .unwrap()
        .expiry;
    let signed = k.store.extrinsics().await.unwrap();
    let signed = signed.iter().find(|x| x.operation == op).unwrap();
    let head = json!({
        "height": expiry + 1,
        "next_seq": k.chain.finalized_entries(INSTANCE).len(),
        "nonces": [{ "key": signed.lane, "nonce": signed.nonce }],
    });
    let adapter = k.adapter_party.token.clone();
    let (s, v) = post(k, &adapter, "/v1/settlement/heads", "false-head", head).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(k.state(owner, &op).await, "Released");
    op
}

/// `INV-11`, `REQ-RC-5`: a payment made after its withdrawal was released on a proof, with no
/// person involved, raises the same alert as after a release without one, and it too stays open
/// through a restart until a person confirms it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_11_a_payment_after_a_release_on_a_proof_raises_the_same_alert() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    k.step().await.unwrap();
    let alice = k.d.party("alice", 1_000).await;
    let op = released_on_a_false_proof(&mut k, &alice, 40).await;
    assert!(late(&k).await.is_empty(), "nothing went out yet");
    pays_late(&mut k).await;
    assert_eq!(k.chain.balance_of(&PAYEE, &chain_usd()), 40, "it went out");
    let raised = late(&k).await;
    assert_eq!(raised.len(), 1, "{raised:?}");
    assert_eq!(raised[0].key, format!("late-payment:{op}"));
    k.restart();
    k.rounds(3).await.unwrap();
    assert_eq!(late(&k).await.len(), 1, "open after a restart");
    let now = k.now();
    assert!(
        late_payment::confirm(&k.store, &op, "Ana", now)
            .await
            .unwrap()
    );
    assert!(late(&k).await.is_empty());
}

/// A payment that settles, and one that was never made, raise nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_11_a_payment_that_settles_raises_no_late_payment() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    k.step().await.unwrap();
    let alice = k.d.party("alice", 1_000).await;
    let op = k.withdrawal(&alice, 40, "w").await;
    k.rounds(5).await.unwrap();
    assert_eq!(k.state(&alice, &op).await, "Settled");
    assert!(
        k.adapter
            .signals(k.now())
            .await
            .unwrap()
            .late_payments
            .is_empty()
    );
}

/// `REQ-SA-5`: an adapter that dies anywhere between reading the record and moving past it raises
/// the alert when it comes back: the core's second answer to the same record says it too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_sa_5_a_crash_while_reporting_a_late_payment_never_loses_its_alert() {
    for point in [
        CrashPoint::AfterObserve,
        CrashPoint::AfterReport,
        CrashPoint::AfterVerdict,
    ] {
        let mut k = Kit::start_with(KitOptions::default()).await;
        k.step().await.unwrap();
        let alice = k.d.party("alice", 1_000).await;
        released_without_proof(&mut k, &alice, 40).await;
        k.chain.halt(false);
        k.chain.advance(2);
        k.adapter.crash_at(point);
        assert!(k.step().await.is_err(), "{point:?}");
        k.restart();
        k.rounds(2).await.unwrap();
        assert_eq!(late(&k).await.len(), 1, "{point:?}");
    }
}

/// `REQ-OP-10`: the alert stays open however long the adapter runs, and through a restart, until a
/// person confirms it; it then keeps who did, and does not come back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_op_10_a_late_payment_stays_raised_until_a_person_confirms_it() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    k.step().await.unwrap();
    let alice = k.d.party("alice", 1_000).await;
    let op = released_without_proof(&mut k, &alice, 40).await;
    pays_late(&mut k).await;
    k.rounds(10).await.unwrap();
    k.restart();
    k.rounds(3).await.unwrap();
    assert_eq!(late(&k).await.len(), 1);
    let now = k.now();
    let other = "did:aledgent:op:00000000000000000000000001";
    assert!(
        !late_payment::confirm(&k.store, other, "Ana", now)
            .await
            .unwrap()
    );
    assert_eq!(late(&k).await.len(), 1, "another operation's says nothing");
    assert!(
        late_payment::confirm(&k.store, &op, "Ana", now)
            .await
            .unwrap()
    );
    assert!(
        !late_payment::confirm(&k.store, &op, "Luis", now)
            .await
            .unwrap()
    );
    k.rounds(3).await.unwrap();
    assert!(
        k.adapter
            .signals(k.now())
            .await
            .unwrap()
            .late_payments
            .is_empty()
    );
    let alerts = k.store.alerts().await.unwrap();
    let kept = alerts.iter().find(|a| a.key.ends_with(&op)).unwrap();
    assert_eq!(kept.confirmed_by.as_deref(), Some("Ana"));
    assert_eq!(kept.cleared_at, Some(now));
}

// ------------------------------------------------------------------------------ the correction

/// What the book holds beyond the settlement layer since the start, in minor units: `book` is
/// every account of the test, funded with `funded`, and the layer started with `position`.
async fn gap(k: &Kit, book: &[&Party], funded: u64) -> i128 {
    let mut held = 0;
    for p in book {
        let (available, reserved) = k.balances(p).await;
        held += i128::from(available + reserved);
    }
    // Nothing but the withdrawal moves on the layer: what the payee holds is what left it.
    let left = k.chain.balance_of(&PAYEE, &chain_usd());
    held - (i128::from(funded) - i128::try_from(left).unwrap())
}

async fn transfer(k: &Kit, from: &Party, to: &Party, amount: u64, key: &str) -> (u16, Value) {
    let leg = json!({
        "from": from.account, "to": to.account, "asset": USD, "amount": amount.to_string(),
    });
    post(
        k,
        &from.token,
        "/v1/transfers",
        key,
        json!({ "legs": [leg] }),
    )
    .await
}

async fn reserve(k: &Kit, owner: &Party, amount: u64, key: &str) -> (u16, Value) {
    let body = json!({ "payer": owner.account, "asset": USD, "amount": amount.to_string() });
    post(k, &owner.token, "/v1/reservations", key, body).await
}

async fn freeze(k: &Kit, owner: &Party, verb: &str) {
    let path = format!(
        "/v1/ops/accounts/{}/{verb}",
        owner.account.as_ref().unwrap()
    );
    let body = json!({ "justification": "t" });
    let (s, v) = post(k, &k.d.operator.token, &path, verb, body).await;
    assert_eq!(s, 200, "{v}");
}

/// `who` may redeem up to 40 of the asset, from the accounts it has authority over.
async fn may_redeem(k: &Kit, who: &Party) {
    may(k, &k.d.operator.clone(), &["issuance_authority"]).await;
    let grant = json!({
        "kind": "issuance", "principal": who.identity, "subject": { "asset": USD },
        "ops": ["redeem"], "assets": [USD], "per_operation": "40",
        "per_window": { "length": 3_600_000, "limit": "40" },
    });
    let body = json!({ "grant": grant, "justification": "t" });
    let path = "/v1/ops/issuance-grants";
    let (s, v) = post(k, &k.d.operator.token, path, "may-redeem", body).await;
    assert_eq!(s, 200, "{v}");
}

/// `INV-11`, `REQ-RC-5`: the amount a release gives back can be spent at once, before the payment
/// is seen and after it. Spent, it is no longer there to correct the book with: the whole amount
/// of the payment stays missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_11_what_a_release_gave_back_can_be_spent_before_the_correction() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    k.step().await.unwrap();
    let alice = k.d.party("alice", 40).await;
    let bob = k.d.party("bob", 0).await;
    released_without_proof(&mut k, &alice, 40).await;
    assert_eq!(gap(&k, &[&alice, &bob], 40).await, 0);
    let (s, v) = transfer(&k, &alice, &bob, 40, "spend").await;
    assert_eq!(s, 200, "the next command spends it: {v}");
    pays_late(&mut k).await;
    assert_eq!(late(&k).await.len(), 1);
    let (s, v) = reserve(&k, &alice, 40, "hold").await;
    assert_ne!(s, 200, "nothing is left to hold: {v}");
    assert_eq!(gap(&k, &[&alice, &bob], 40).await, 40);
}

/// `REQ-RC-5`, `REQ-AT-3`: the procedure of `ops/runbooks/release/late-payment.md`, with commands
/// only. The account is frozen before the release, so nothing is spent; the amount is held as soon
/// as it is unfrozen; once the payment is confirmed on the layer the hold is captured and redeemed,
/// and the book equals the layer again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_rc_5_the_book_is_corrected_with_a_hold_a_capture_and_a_redemption() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    k.step().await.unwrap();
    let alice = k.d.party("alice", 100).await;
    let bob = k.d.party("bob", 0).await;
    let treasury = k.d.party("treasury", 0).await;
    let all = [&alice, &bob, &treasury];
    let op = in_review(&mut k, &alice, 40).await;
    freeze(&k, &alice, "freeze").await;
    release(&k, &alice, &op).await;
    let (s, v) = transfer(&k, &alice, &bob, 40, "spend").await;
    assert_ne!(s, 200, "frozen: {v}");
    let (s, v) = reserve(&k, &alice, 40, "early").await;
    assert_ne!(s, 200, "frozen, so it cannot be held either: {v}");
    freeze(&k, &alice, "unfreeze").await;
    let (s, v) = reserve(&k, &alice, 40, "hold").await;
    assert_eq!(s, 200, "{v}");
    let hold = v["operation_reference"].as_str().unwrap().to_owned();
    assert_eq!(k.balances(&alice).await, (60, 40));

    pays_late(&mut k).await;
    assert_eq!(late(&k).await.len(), 1);
    assert_eq!(
        gap(&k, &all, 100).await,
        40,
        "the book is over by the payment"
    );

    let body = json!({ "destination": treasury.account, "cleared": "40" });
    let path = format!("/v1/reservations/{hold}/capture");
    let (s, v) = post(&k, &alice.token, &path, "capture", body).await;
    assert_eq!(s, 200, "{v}");
    may_redeem(&k, &treasury).await;
    let body = json!({ "asset": USD, "source": treasury.account, "amount": "40" });
    let (s, v) = post(&k, &treasury.token, "/v1/redemptions", "redeem", body).await;
    assert_eq!(s, 200, "{v}");

    assert_eq!(gap(&k, &all, 100).await, 0, "the book equals the layer");
    assert_eq!(k.balances(&alice).await, (60, 0), "she paid once");
    // The correction does not answer the alert: a person does, last.
    assert_eq!(late(&k).await.len(), 1);
    let now = k.now();
    assert!(
        late_payment::confirm(&k.store, &op, "Ana", now)
            .await
            .unwrap()
    );
    assert!(late(&k).await.is_empty());
}

/// `REQ-RC-5`, `REQ-AT-3`: whoever may withdraw from the account needs no other right on it to
/// correct the book, and no other account: it redeems the amount from the account itself. It may
/// not hold the amount, so the account stays frozen until the payment is confirmed on the layer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_rc_5_the_book_is_corrected_with_a_redemption_from_the_account_itself() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    k.step().await.unwrap();
    let alice = k.d.party("alice", 100).await;
    let bob = k.d.party("bob", 0).await;
    let payouts = k.d.party("payouts", 0).await;
    let grant = json!({
        "kind": "delegated", "principal": payouts.identity,
        "subject": { "account": alice.account }, "ops": ["redeem"], "assets": [USD],
    });
    let (s, v) = post(&k, &alice.token, "/v1/grants", "delegate", grant).await;
    assert_eq!(s, 200, "{v}");
    may_redeem(&k, &payouts).await;

    let op = in_review(&mut k, &alice, 40).await;
    freeze(&k, &alice, "freeze").await;
    release(&k, &alice, &op).await;
    let redeem = json!({ "asset": USD, "source": alice.account, "amount": "40" });
    let path = "/v1/redemptions";
    let (s, v) = post(&k, &payouts.token, path, "early", redeem.clone()).await;
    assert_ne!(s, 200, "frozen: {v}");
    let body = json!({ "payer": alice.account, "asset": USD, "amount": "40" });
    let (s, v) = post(&k, &payouts.token, "/v1/reservations", "hold", body).await;
    assert_ne!(s, 200, "it holds no right to reserve: {v}");
    pays_late(&mut k).await;
    assert_eq!(late(&k).await.len(), 1, "seen while the account is frozen");
    assert_eq!(gap(&k, &[&alice, &bob, &payouts], 100).await, 40);

    freeze(&k, &alice, "unfreeze").await;
    let (s, v) = post(&k, &payouts.token, path, "redeem", redeem).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(k.balances(&alice).await, (60, 0), "she paid once");
    assert_eq!(gap(&k, &[&alice, &bob, &payouts], 100).await, 0);
}

/// What the core's own comparison with the layer (axis 3, `REQ-PR-5`) says of `USD`: the layer's
/// position less the book's, at the latest cut the adapter reported.
async fn compared(k: &Kit, key: &str) -> i128 {
    let (s, v) = post(
        k,
        &k.d.operator.token,
        "/v1/ops/settlement/comparisons",
        key,
        json!({ "justification": "t" }),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let rows = v["result"]["anchoring"]["comparison"]["rows"].as_array();
    let rows = rows.unwrap_or_else(|| panic!("{v}"));
    let row = rows.iter().find(|r| r["asset"] == USD).unwrap();
    row["difference"].as_str().unwrap().parse().unwrap()
}

/// `REQ-PR-5`: the correction makes the balances equal the layer, but the core's comparison goes on
/// showing the payment, because it counts only what the operations with a record on the layer
/// settled, and the released withdrawal settled nothing. A redemption has no record there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_the_comparison_still_shows_a_late_payment_after_the_correction() {
    let mut k = Kit::start_with(KitOptions {
        anchoring: true,
        ..KitOptions::default()
    })
    .await;
    k.step().await.unwrap();
    may(&k, &k.d.operator, &["compare_settlement"]).await;
    let alice = k.d.party("alice", 100).await;
    k.rounds(3).await.unwrap();
    let before = compared(&k, "before").await;
    released_without_proof(&mut k, &alice, 40).await;
    pays_late(&mut k).await;
    let paid = compared(&k, "paid").await;
    assert_eq!(paid - before, -40, "the payment shows");

    may_redeem(&k, &alice).await;
    let body = json!({ "asset": USD, "source": alice.account, "amount": "40" });
    let (s, v) = post(&k, &alice.token, "/v1/redemptions", "redeem", body).await;
    assert_eq!(s, 200, "{v}");
    k.rounds(3).await.unwrap();
    let corrected = compared(&k, "corrected").await;
    assert_eq!(corrected - before, -40, "and still does");
}
