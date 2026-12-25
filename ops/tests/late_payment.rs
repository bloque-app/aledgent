// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! `INV-11`, `REQ-RC-8` (amendment 0047): from the incident itself to the page. A withdrawal is
//! released on a proof, its payment becomes final all the same, and two persons match it with the
//! redemption that corrects it; the incident that raises reaches the pager through the real signals,
//! the exporter's text and the committed rules. No name of the incident is written here: the rule,
//! the exporter and the core have to agree on it by themselves.

use axum::http::StatusCode;
use ingress::query::SignalsBody;
use ingress::testkit::{Deployment, Party, fast_config};
use ledger_core::account::Time;
use ledger_core::asset::{AssetId, Minor};
use ledger_core::authority::OperationKind;
use ledger_core::id::{AccountId, CredentialId, IdentityId, OperationId};
use ledger_core::ledger::Ctx;
use ledger_core::ledger::settlement::Withdrawal;
use ledger_core::lifecycle::State as OpState;
use ledger_core::operator::CORRECTION_MATCHES;
use ledger_core::principal::Caller;
use ledger_core::settlement::{
    CanonicalCheck, Coordinate, Destination, EventKind, FinalisedHead, KeyNonce, Movement,
    Observation, ObservedFinality, Payload, SettlementConfig, Signing, SigningRecord, SourceId,
    SupportDeclaration,
};
use ledger_kernel::posting::OperationRef;
use ops::alerts::{Alert, Evaluator, Routing, Rules, TestRoute};
use ops::signals::{Snapshot, parse, render};
use serde_json::{Value, json};

const ADAPTER: SourceId = SourceId([0xAD; 16]);
const AMOUNT: u64 = 30;
/// Past every instruction's last block.
const HEAD: u64 = 1_000;

fn coordinate(seq: u64) -> Coordinate {
    Coordinate {
        instance: 1,
        seq,
        digest: [0xA5; 32],
    }
}

fn caller(p: &Party) -> Caller {
    Caller::new(
        IdentityId::parse(&p.identity).unwrap(),
        CredentialId::parse(&p.credential).unwrap(),
    )
}

async fn post(d: &Deployment, as_: &Party, path: &str, key: &str, body: Value) -> Value {
    let h = [("client-key", key)];
    let (s, v) = d
        .call_decided("POST", path, Some(&as_.token), &h, Some(body))
        .await;
    assert_eq!(s, StatusCode::OK, "{path}: {v}");
    v
}

/// The alerts that fire from what the core answers to `reader`.
async fn firing(d: &Deployment, reader: &Party) -> Vec<Alert> {
    let (s, v) = d
        .call("GET", "/v1/ops/signals", Some(&reader.token), &[], None)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let core: SignalsBody = serde_json::from_value(v).unwrap();
    let s = Snapshot {
        at: core.now,
        core: Some(core),
        ..Snapshot::default()
    };
    Evaluator::new(Rules::committed().unwrap()).step(s.at, &parse(&render(&s)))
}

/// The settlement layer's part, in the core's own book: `owner` withdraws, the adapter signs, the
/// finalised head shows the transaction can no longer take effect, so the amount is released; then
/// the payment is there, final, at position 0.
fn released_on_a_proof_then_paid(d: &Deployment, owner: &Party, now: Time) -> OperationId {
    let usd = AssetId::parse("USD").unwrap();
    let payer = AccountId::parse(owner.account.as_deref().unwrap()).unwrap();
    let ctx = |who: &Party, n: u8| Ctx {
        caller: caller(who),
        op: OperationId::from_ref(OperationRef([n; 16])),
        now,
    };
    let (operator, withdrawing) = (ctx(&d.operator, 0xE1), ctx(owner, 0xE2));
    let op = withdrawing.op;
    d.core
        .checkpoint(|l, _| {
            l.set_generation(CORRECTION_MATCHES, false);
            let config = SettlementConfig {
                authoritative: ADAPTER,
                instance: 1,
                suspense: None,
                inbound_deadline: 1_000_000,
                expiry_window: 20,
                block_time: 1,
                finality_margin: 1,
            };
            l.configure_settlement(&operator, config).unwrap();
            let legs = [(OperationKind::Redeem, usd), (OperationKind::Issue, usd)].into();
            l.declare_support(ADAPTER, SupportDeclaration { legs })
                .unwrap();
            let w = Withdrawal {
                payer,
                asset: usd,
                amount: Minor::new(AMOUNT),
                deadline: Some(now + 1_000),
            };
            l.withdraw(&withdrawing, &w).unwrap();
            let to = Destination::Account([0x77; 32]);
            let sent = l.submit_outbound(&withdrawing, to).unwrap().value;
            l.acknowledge(ADAPTER, op, sent.digest(), now).unwrap();
            let (key, nonce) = ([0x5C; 32], 0);
            let signed = SigningRecord::Signed(Signing {
                key,
                nonce,
                last_valid: sent.expiry(),
            });
            l.record_signing(ADAPTER, op, sent.digest(), signed, now)
                .unwrap();
            let head = FinalisedHead {
                height: HEAD,
                next_seq: 0,
            };
            l.tick(now + 1_001).unwrap();
            l.observe_head(ADAPTER, head, &[KeyNonce { key, nonce }], now + 1_002)
                .unwrap();
            assert_eq!(l.operation(&op).unwrap().state(), OpState::Released);
            let payment = Observation {
                anchor: None,
                source: ADAPTER,
                coordinate: coordinate(0),
                at: HEAD,
                kind: EventKind::Withdrawn,
                payload: Payload::default(),
                observed_finality: ObservedFinality::Provisional,
                operation_ref: Some(op),
                account_ref: None,
                movement: Some(Movement {
                    asset: usd,
                    amount: Minor::new(AMOUNT),
                }),
            };
            // What it says of an operation that is over is a refusal; the record is kept.
            let _ = l.record_observation(payment, now + 1_003);
            let check = CanonicalCheck {
                source: ADAPTER,
                coordinate: coordinate(0),
                finalised_through: HEAD,
                still_matches: true,
            };
            l.verify(check, now + 1_004).unwrap();
        })
        .unwrap();
    d.clock.advance(2_000);
    op
}

/// The first person's match raises nothing; the second one's makes it, and pages at once, on the
/// late payments' route.
#[tokio::test(flavor = "multi_thread")]
async fn inv_11_a_real_payment_after_a_release_on_a_proof_reaches_the_page() {
    let d = Deployment::start_with(fast_config("ingress-0")).await;
    let owner = d.party("owner", 100).await;
    let mut staff = Vec::new();
    for (name, kind) in [
        ("reader", "read_signals"),
        ("first", "match_correction"),
        ("second", "match_correction"),
    ] {
        staff.push((d.party(name, 0).await, kind));
    }
    let now = ingress::clock::Clock::now(&d.clock);
    let op = released_on_a_proof_then_paid(&d, &owner, now);
    for (p, kind) in &staff {
        let body = json!({ "principal": p.identity, "kinds": [kind], "justification": "a test" });
        let key = format!("grant-{}", p.token);
        post(&d, &d.operator, "/v1/ops/operator-grants", &key, body).await;
    }
    let (reader, first, second) = (&staff[0].0, &staff[1].0, &staff[2].0);

    // The redemption that corrects it, as the operator, on the owner's delegation.
    let account = owner.account.as_deref().unwrap();
    let delegated = json!({
        "kind": "delegated",
        "principal": d.operator.identity,
        "subject": { "account": account },
        "ops": ["redeem"],
        "per_operation": AMOUNT.to_string(),
    });
    post(&d, &owner, "/v1/grants", "delegate", delegated).await;
    let redeem = json!({ "asset": "USD", "source": account, "amount": AMOUNT.to_string() });
    let redeemed = post(&d, &d.operator, "/v1/redemptions", "redeem", redeem).await;

    let facts = json!({
        "record": { "instance": 1, "seq": 0, "digest": "a5".repeat(32) },
        "correction": redeemed["operation_reference"],
        "justification": "ticket 70: paid after the release",
    });
    let path = format!("/v1/ops/operations/{}/correction", op.to_did());
    let names = |all: &[Alert]| -> Vec<String> { all.iter().map(|a| a.alert.clone()).collect() };
    let before = names(&firing(&d, reader).await);
    post(&d, first, &path, "match-1", facts.clone()).await;
    assert_eq!(names(&firing(&d, reader).await), before, "proposed");
    post(&d, second, &path, "match-2", facts).await;

    let mut now = firing(&d, reader).await;
    now.retain(|a| !before.contains(&a.alert));
    assert_eq!(now.len(), 1, "matched: {now:#?}");
    let label = |k: &str| now[0].labels.get(k).map(String::as_str);
    assert_eq!(label("severity"), Some("page"));
    let mut route = TestRoute::default();
    route.deliver(&Routing::committed().unwrap(), "late-payment", &now);
    assert!(route.got(&now[0].alert), "{:#?}", route.delivered);
}
