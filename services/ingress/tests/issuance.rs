// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! `T-018-16` (`REQ-AU-2`, `REQ-AU-10`, `NFR-11`): the signals say how much of each issuance day
//! limit is used, and list every refused issue or redemption until a person confirms it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use ingress::boundary::{CoreReply, InputKey, Outcome};
use ingress::clock::Clock;
use ingress::issuance::{self, Founding, Issuance, Link, MAX_PENDING, MAX_TRACKED, Named};
use ingress::store::mem::MemStore;
use ingress::store::{InputKind, NewRow, RowCaller, Store};
use ingress::testkit::{Deployment, Party, USD};
use ingress::wire::{CommandBody, CommandResult, IssueBody, OperatorCommand};
use ledger_core::lifecycle::keys::Surface;
use ledger_core::refusal::Refusal;
use serde_json::{Value, json};

const DAY: u64 = 86_400_000;
const TEN_MINUTES: u64 = 600_000;

/// A deployment, and a party that reads the signals.
async fn deployment() -> (Deployment, Party) {
    let d = Deployment::start().await;
    let reader = d.party("reader", 0).await;
    let body = json!({
        "principal": reader.identity,
        "kinds": ["read_signals", "freeze_account"],
        "justification": "a test",
    });
    let (s, v) = d
        .call(
            "POST",
            "/v1/ops/operator-grants",
            Some(&d.operator.token),
            &[],
            Some(body),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    // The operator gives issuance grants only while it holds this right.
    let body = json!({
        "principal": d.operator.identity,
        "kinds": ["issuance_authority"],
        "justification": "a test",
    });
    let (s, v) = d
        .call(
            "POST",
            "/v1/ops/operator-grants",
            Some(&d.operator.token),
            &[],
            Some(body),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    (d, reader)
}

/// An issuance grant on the operator surface; its number.
async fn permit(
    d: &Deployment,
    to: &Party,
    ops: Value,
    limit: u64,
    expires: Option<u64>,
) -> String {
    let mut grant = json!({
        "kind": "issuance",
        "principal": to.identity,
        "subject": { "asset": USD },
        "ops": ops,
        "assets": [USD],
        "per_window": { "length": DAY, "limit": limit.to_string() },
    });
    if let Some(t) = expires {
        grant["expires"] = json!(t);
    }
    let (s, v) = d
        .call(
            "POST",
            "/v1/ops/issuance-grants",
            Some(&d.operator.token),
            &[],
            Some(json!({ "grant": grant, "justification": "a test" })),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["result"]["grant"].as_str().unwrap().to_owned()
}

async fn revoke(d: &Deployment, grant: &str) {
    let (s, v) = d
        .call(
            "POST",
            &format!("/v1/ops/issuance-grants/{grant}/revoke"),
            Some(&d.operator.token),
            &[],
            Some(json!({ "justification": "a test" })),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

fn issuance_of(account: &str, amount: u64) -> Value {
    json!({ "asset": USD, "destination": account, "amount": amount.to_string() })
}

async fn issue(d: &Deployment, by: &Party, amount: u64, key: &str) -> (StatusCode, Value) {
    let body = issuance_of(by.account.as_deref().unwrap(), amount);
    d.call(
        "POST",
        "/v1/issuances",
        Some(&by.token),
        &[("client-key", key)],
        Some(body),
    )
    .await
}

async fn redeem(d: &Deployment, by: &Party, amount: u64, key: &str) -> (StatusCode, Value) {
    let body = json!({ "asset": USD, "source": by.account, "amount": amount.to_string() });
    d.call(
        "POST",
        "/v1/redemptions",
        Some(&by.token),
        &[("client-key", key)],
        Some(body),
    )
    .await
}

async fn signals(d: &Deployment, reader: &Party) -> Value {
    let (s, v) = d
        .call("GET", "/v1/ops/signals", Some(&reader.token), &[], None)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

/// The day's use as (operation, percent, limit), in the signals' order; `None` without a count.
fn day(v: &Value) -> Option<Vec<(String, u64, String)>> {
    Some(
        v.get("issuance_day")?
            .as_array()?
            .iter()
            .map(|d| {
                assert_eq!(d["asset"], USD);
                (
                    d["operation"].as_str().unwrap().to_owned(),
                    d["used_percent"].as_u64().unwrap(),
                    d["limit"].as_str().unwrap().to_owned(),
                )
            })
            .collect(),
    )
}

fn issued(percent: u64, limit: u64) -> Option<Vec<(String, u64, String)>> {
    Some(vec![("issue".into(), percent, limit.to_string())])
}

/// The codes of the open refusals, oldest first, and the number open.
fn codes(v: &Value) -> Vec<String> {
    let r = &v["issuance_refusals"];
    assert_eq!(r["counted"], true, "{v}");
    let codes: Vec<String> = r["oldest"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["code"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(r["open"].as_u64().unwrap(), codes.len() as u64, "{v}");
    codes
}

/// 79.99% reads as 79 and 80% as 80; the next window starts at zero; a refused operation is not
/// counted; of several principals the one closest to its limit is shown, and nobody is named.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_the_days_use_is_the_closest_principals_share_of_its_limit() {
    let (d, reader) = deployment().await;
    assert_eq!(day(&signals(&d, &reader).await), Some(vec![]), "no limit");
    let a = d.party("a", 0).await;
    let b = d.party("b", 0).await;
    permit(&d, &a, json!(["issue"]), 10_000, None).await;
    permit(&d, &b, json!(["issue"]), 1_000, None).await;
    assert_eq!(day(&signals(&d, &reader).await), issued(0, 1_000));
    let (s, v) = issue(&d, &a, 7_999, "1").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(day(&signals(&d, &reader).await), issued(79, 10_000));
    let (s, _) = issue(&d, &a, 1, "2").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(day(&signals(&d, &reader).await), issued(80, 10_000));
    let (s, v) = issue(&d, &a, 3_000, "over").await;
    assert_eq!(v["error"], "ERR-BoundExceeded", "{s} {v}");
    assert_eq!(day(&signals(&d, &reader).await), issued(80, 10_000));
    let (s, _) = issue(&d, &b, 900, "3").await;
    assert_eq!(s, StatusCode::OK);
    let v = signals(&d, &reader).await;
    assert_eq!(day(&v), issued(90, 1_000));
    assert!(!v["issuance_day"].to_string().contains("did:"), "{v}");

    d.clock.advance(DAY);
    assert_eq!(day(&signals(&d, &reader).await), issued(0, 1_000));
    let (s, _) = issue(&d, &a, 2_000, "next").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(day(&signals(&d, &reader).await), issued(20, 10_000));
}

/// A redemption is counted apart from an issue.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_redemption_is_counted_under_its_own_operation() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 5_000).await;
    permit(&d, &a, json!(["redeem"]), 1_000, None).await;
    let (s, v) = redeem(&d, &a, 250, "1").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let v = signals(&d, &reader).await;
    assert_eq!(day(&v), Some(vec![("redeem".into(), 25, "1000".into())]));
}

/// Of limits over one window the smallest gives the highest share; a revoked or expired one stops
/// counting; a restart in the middle of the day loses nothing.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_the_highest_share_of_the_live_limits_is_shown() {
    let (mut d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    let wide = permit(&d, &a, json!(["issue"]), 10_000, None).await;
    let (s, _) = issue(&d, &a, 500, "1").await;
    assert_eq!(s, StatusCode::OK);
    let narrow = permit(&d, &a, json!(["issue"]), 1_000, None).await;
    assert_eq!(day(&signals(&d, &reader).await), issued(50, 1_000));
    revoke(&d, &narrow).await;
    assert_eq!(day(&signals(&d, &reader).await), issued(5, 10_000));
    let lapses = d.clock.clone();
    let at = ingress::clock::Clock::now(&lapses) + 1_000;
    permit(&d, &a, json!(["issue"]), 2_000, Some(at)).await;
    assert_eq!(day(&signals(&d, &reader).await), issued(25, 2_000));
    d.clock.advance(1_000);
    assert_eq!(day(&signals(&d, &reader).await), issued(5, 10_000));

    // Another replica, which has read nothing yet, counts the same.
    let (_replica, router) = d.another_replica(ingress::testkit::fast_config("ingress-1"));
    d.router = router;
    assert_eq!(day(&signals(&d, &reader).await), issued(5, 10_000));
    revoke(&d, &wide).await;
    assert_eq!(day(&signals(&d, &reader).await), Some(vec![]));
}

/// A store that does not answer for the log gives no count, never a zero.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_silent_store_gives_no_count() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    permit(&d, &a, json!(["issue"]), 1_000, None).await;
    for call in ["log_head", "issuance_grant_rows", "command_rows"] {
        d.store.fail(&[call]);
        assert_eq!(day(&signals(&d, &reader).await), None, "{call}");
    }
    d.store.fail(&[]);
    assert_eq!(day(&signals(&d, &reader).await), issued(0, 1_000));
}

/// A log written row by row, with the core's replies.
struct Log(MemStore, u64);

impl Log {
    fn new() -> Log {
        Log(MemStore::new(Duration::from_secs(1)), 0)
    }

    async fn append(&mut self, surface: Surface, body: Vec<u8>, at: u64) -> InputKey {
        self.1 += 1;
        let mut key = [0; 16];
        key[..8].copy_from_slice(&self.1.to_be_bytes());
        let row = NewRow {
            op_ref: InputKey(key),
            kind: InputKind::Command,
            caller: Some(RowCaller {
                principal: "p".into(),
                credential: "c".into(),
                on_behalf_of: None,
            }),
            surface,
            client_key: Some(self.1.to_string()),
            key_domain: Some("p".into()),
            key_derived: false,
            body_digest: [0; 32],
            body,
            pass_through: None,
            reserves: false,
            overtakes: false,
            synchronous: false,
            received_at: at,
            arrived_at: None,
        };
        self.0.append(row).await.unwrap();
        InputKey(key)
    }

    async fn decide(&self, key: InputKey, seq: u64, outcome: Outcome, at: u64) {
        let reply = serde_json::to_vec(&CoreReply {
            input_seq: seq,
            outcome,
        })
        .unwrap();
        self.0.mark_forwarded(key, at).await.unwrap();
        self.0.mark_decided(key, seq, reply, at).await.unwrap();
    }

    async fn granted(&mut self, limit: u64, length: u64, at: u64) {
        self.granted_for("issue", limit, length, at).await;
    }

    async fn granted_for(&mut self, operation: &str, limit: u64, length: u64, at: u64) {
        self.granted_over(USD, operation, limit, length, at).await;
    }

    async fn granted_over(
        &mut self,
        asset: &str,
        operation: &str,
        limit: u64,
        length: u64,
        at: u64,
    ) {
        let grant = serde_json::from_value(json!({
            "grant": {
                "kind": "issuance", "principal": "p", "subject": { "asset": asset },
                "ops": [operation], "assets": [asset],
                "per_window": { "length": length, "limit": limit.to_string() },
            },
            "justification": "j",
        }))
        .unwrap();
        let body = CommandBody::Operator(OperatorCommand::GrantIssuance(grant));
        let body = serde_json::to_vec(&body).unwrap();
        let key = self.append(Surface::Operator, body, at).await;
        let id = format!("grant-{}", self.1);
        self.decide(key, self.1, gives(Some(id)), at).await;
    }

    async fn revoked(&mut self, grant: &str, at: u64) {
        let body = CommandBody::Operator(OperatorCommand::RevokeIssuance {
            grant: grant.into(),
            justification: "j".into(),
        });
        let body = serde_json::to_vec(&body).unwrap();
        let key = self.append(Surface::Operator, body, at).await;
        self.decide(key, self.1, gives(None), at).await;
    }

    async fn moved(&mut self, operation: &str, asset: &str, amount: u64, at: u64) {
        let body = json!({
            "command": operation, "asset": asset, "source": "a", "destination": "a",
            "amount": amount.to_string(),
        });
        let body = serde_json::to_vec(&body).unwrap();
        let key = self.append(Surface::Command, body, at).await;
        self.decide(key, self.1, gives(None), at).await;
    }

    async fn issue(&mut self, amount: u64, at: u64) -> InputKey {
        let body = CommandBody::Issue(IssueBody {
            asset: USD.into(),
            destination: "a".into(),
            amount: amount.to_string(),
            reference: None,
        });
        let body = serde_json::to_vec(&body).unwrap();
        self.append(Surface::Command, body, at).await
    }

    async fn issued(&mut self, amount: u64, at: u64) {
        let key = self.issue(amount, at).await;
        self.decide(key, self.1, gives(None), at).await;
    }

    async fn redeemed(&mut self, amount: u64, at: u64) {
        let body = json!({
            "command": "redeem", "asset": USD, "source": "a", "amount": amount.to_string(),
        });
        let body = serde_json::to_vec(&body).unwrap();
        let key = self.append(Surface::Command, body, at).await;
        self.decide(key, self.1, gives(None), at).await;
    }

    async fn other(&mut self, rows: u64, at: u64) {
        for _ in 0..rows {
            self.append(Surface::Command, b"{\"command\":\"transfer\"}".to_vec(), at)
                .await;
        }
    }
}

fn gives(grant: Option<String>) -> Outcome {
    Outcome::Decided {
        operation_reference: "o".into(),
        state: None,
        result: CommandResult {
            grant,
            ..CommandResult::default()
        },
    }
}

fn refused(error: Refusal) -> Outcome {
    Outcome::Refused {
        operation_reference: "o".into(),
        error,
    }
}

async fn percent(i: &Issuance, log: &Log, now: u64) -> Option<u64> {
    i.day(&log.0, now).await.map(|d| d[0].used_percent)
}

/// The count starts where the window does, however many rows lie before; a longer window
/// permitted later is read back to its own start; an issue decided late is still counted.
#[tokio::test]
async fn t_018_16_the_log_is_read_back_to_the_window_and_no_further() {
    let (mut log, i) = (Log::new(), Issuance::default());
    let now = 100 * DAY + 10;
    log.granted(1_000, DAY, 1).await;
    log.issued(500, 95 * DAY).await;
    log.other(25_000, 98 * DAY).await;
    log.issued(300, 98 * DAY).await;
    log.other(25_000, 100 * DAY).await;
    log.issued(100, now).await;
    assert_eq!(percent(&i, &log, now).await, Some(10));
    let late = log.issue(50, now).await;
    log.other(25_000, now).await;
    assert_eq!(percent(&i, &log, now).await, Some(10), "not decided");
    log.decide(late, 1_000_000, gives(None), now).await;
    assert_eq!(percent(&i, &log, now).await, Some(15));
    // Ten days at a time: a smaller limit over a longer window, which began before them all.
    log.granted(950, 10 * DAY, now).await;
    assert_eq!(percent(&i, &log, now).await, Some(15), "starts at day 100");
    let (mut log, i) = (Log::new(), Issuance::default());
    log.granted(1_000, DAY, 1).await;
    log.issued(300, 98 * DAY).await;
    log.issued(100, now).await;
    assert_eq!(percent(&i, &log, now).await, Some(10));
    log.granted(800, 7 * DAY, now).await;
    assert_eq!(
        percent(&i, &log, now).await,
        Some(50),
        "400 of 800 in the week"
    );
}

/// Of two limits over windows of different lengths, each counts its own window only, though the
/// log is read back to the longer one's start.
#[tokio::test]
async fn t_018_16_each_limit_counts_its_own_window() {
    let (mut log, i) = (Log::new(), Issuance::default());
    let now = 105 * DAY + 10;
    log.granted(1_000, 10 * DAY, 1).await;
    log.granted_for("redeem", 1_000, DAY, 1).await;
    log.issued(200, 102 * DAY).await;
    log.redeemed(300, 102 * DAY).await;
    log.redeemed(100, now).await;
    let day = i.day(&log.0, now).await.unwrap();
    let shares: Vec<(&str, u64)> = day
        .iter()
        .map(|d| (d.operation.as_str(), d.used_percent))
        .collect();
    assert_eq!(shares, [("issue", 20), ("redeem", 10)]);
}

/// An issue that cannot be read gives no count.
#[tokio::test]
async fn t_018_16_a_row_that_cannot_be_read_gives_no_count() {
    let (mut log, i) = (Log::new(), Issuance::default());
    log.granted(1_000, DAY, 1).await;
    assert_eq!(percent(&i, &log, 2).await, Some(0));
    let key = log
        .append(Surface::Command, b"not a command".to_vec(), 2)
        .await;
    log.decide(key, 9, gives(None), 2).await;
    assert_eq!(percent(&i, &log, 2).await, None);
    assert!(!i.refusals(&log.0, 2).await.counted);
}

/// The core's refusals are found by the scan: after many rows, late, once each, and not those
/// from before the point the migration left it at.
#[tokio::test]
async fn t_018_16_the_cores_refusals_are_scanned_from_the_kept_position() {
    let (mut log, i) = (Log::new(), Issuance::default());
    let old = log.issue(1, 1).await;
    log.decide(old, 1, refused(Refusal::BoundExceeded), 1).await;
    log.0.set_refusal_scan(1, 1).await.unwrap();
    let late = log.issue(2, 1).await;
    log.other(25_000, 1).await;
    assert_eq!(i.refusals(&log.0, 1).await.open, Some(0));
    log.decide(late, 2, refused(Refusal::AccountFrozen), 1)
        .await;
    let got = i.refusals(&log.0, 1).await;
    assert_eq!(got.open, Some(1), "{got:?}");
    assert_eq!(got.oldest[0].code, "ERR-AccountFrozen");
    assert_eq!(got.oldest[0].amount, "2");
    assert_eq!(i.refusals(&log.0, 1).await.open, Some(1), "once");
}

/// Each refusal of the core shows its code, and so does one before the log and one from nobody;
/// `ERR-DecisionUnavailable` leaves none, and the same request again adds none.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_every_final_refusal_is_listed_with_its_code() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 100).await;
    let nobody = d.party("nobody", 0).await;
    let (s, v) = issue(&d, &nobody, 1, "none").await;
    assert_eq!(v["error"], "ERR-NotAuthorised", "{s} {v}");
    permit(&d, &a, json!(["issue", "redeem"]), 1_000, None).await;
    let (_, v) = issue(&d, &a, 2_000, "limit").await;
    assert_eq!(v["error"], "ERR-BoundExceeded", "{v}");
    let (_, v) = redeem(&d, &a, 500, "low").await;
    assert_eq!(v["error"], "ERR-InsufficientAvailable", "{v}");
    let account = a.account.clone().unwrap();
    let (s, v) = d
        .call(
            "POST",
            &format!("/v1/ops/accounts/{account}/freeze"),
            Some(&reader.token),
            &[],
            Some(json!({ "justification": "a test" })),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, v) = redeem(&d, &a, 1, "frozen").await;
    assert_eq!(v["error"], "ERR-AccountFrozen", "{v}");
    let core = [
        "ERR-NotAuthorised",
        "ERR-BoundExceeded",
        "ERR-InsufficientAvailable",
        "ERR-AccountFrozen",
    ];
    assert_eq!(codes(&signals(&d, &reader).await), core);
    // Repeats add nothing.
    issue(&d, &a, 2_000, "limit").await;
    redeem(&d, &a, 500, "low").await;
    assert_eq!(codes(&signals(&d, &reader).await), core);

    // Before the log: a body that is no command, a key used for another, and nobody at all.
    for _ in 0..2 {
        let (s, _) = d
            .call(
                "POST",
                "/v1/issuances",
                Some(&a.token),
                &[],
                Some(json!({ "asset": USD })),
            )
            .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (_, v) = issue(&d, &a, 3, "limit").await;
        assert_eq!(v["error"], "ERR-ClientKeyReused", "{v}");
        for amount in [1, 2] {
            let body = issuance_of(&account, amount);
            let (s, _) = d
                .call("POST", "/v1/redemptions", Some("who"), &[], Some(body))
                .await;
            assert_eq!(s, StatusCode::UNAUTHORIZED);
        }
    }
    let v = signals(&d, &reader).await;
    let all = codes(&v);
    let mut door = all[core.len()..].to_vec();
    door.sort();
    assert_eq!(
        door,
        [
            "ERR-ClientKeyReused",
            "ERR-CredentialInvalid",
            "ERR-MalformedCommand"
        ],
        "{v}"
    );
}

/// Open until a person confirms it: not closed by a restart, a month, or a later success.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_refusal_ends_only_when_a_person_confirms_it() {
    let (mut d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    permit(&d, &a, json!(["issue"]), 1_000, None).await;
    issue(&d, &a, 2_000, "1").await;
    let v = signals(&d, &reader).await;
    assert_eq!(codes(&v), ["ERR-BoundExceeded"]);
    let id = v["issuance_refusals"]["oldest"][0]["refusal"]
        .as_u64()
        .unwrap();
    let (s, _) = issue(&d, &a, 1, "2").await;
    assert_eq!(s, StatusCode::OK);
    d.clock.advance(30 * DAY);
    let (_replica, router) = d.another_replica(ingress::testkit::fast_config("ingress-1"));
    d.router = router;
    assert_eq!(codes(&signals(&d, &reader).await), ["ERR-BoundExceeded"]);

    let now = 7;
    assert!(issuance::confirm(&d.store, id, "  ", now).await.is_err());
    assert!(issuance::confirm(&d.store, id + 1, "x", now).await.is_err());
    assert_eq!(codes(&signals(&d, &reader).await).len(), 1);
    issuance::confirm(&d.store, id, "first", now).await.unwrap();
    assert!(
        issuance::confirm(&d.store, id, "second", now)
            .await
            .is_err()
    );
    assert!(codes(&signals(&d, &reader).await).is_empty());
    assert!(issuance::open(&d.store).await.unwrap().is_empty());
}

/// The oldest fifty are listed, and all are counted.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_the_fifty_first_refusal_is_counted() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    for n in 0..51 {
        issue(&d, &a, n + 1, &n.to_string()).await;
    }
    let v = signals(&d, &reader).await;
    assert_eq!(v["issuance_refusals"]["open"], 51, "{v}");
    let listed = v["issuance_refusals"]["oldest"].as_array().unwrap();
    assert_eq!(listed.len(), 50);
    assert_eq!(listed[0]["amount"], "1");
    assert_eq!(listed[49]["amount"], "50");
    assert_eq!(issuance::open(&d.store).await.unwrap().len(), 51);
}

/// An entry that cannot be written is held, and there is no count until it is.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_refusal_that_cannot_be_written_is_held_and_not_counted() {
    let (d, reader) = deployment().await;
    d.store.fail(&["add_refusal"]);
    let (s, _) = d
        .call(
            "POST",
            "/v1/issuances",
            Some(&d.operator.token),
            &[],
            Some(json!({})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let v = signals(&d, &reader).await;
    assert_eq!(v["issuance_refusals"]["counted"], false, "{v}");
    assert!(v["issuance_refusals"]["open"].is_null(), "{v}");
    d.store.fail(&[]);
    assert_eq!(codes(&signals(&d, &reader).await), ["ERR-MalformedCommand"]);
}

/// More than can be held is no count, never silence.
#[tokio::test]
async fn t_018_16_more_than_can_be_held_is_not_counted() {
    let store = MemStore::new(Duration::from_secs(1));
    let (refusals, asked) = (Issuance::default(), Issuance::default());
    for n in 0..=MAX_PENDING {
        refusals.refuse(issuance::door_refusal(
            issuance::ISSUE,
            Some(("p", n.to_string().as_bytes())),
            Named::default(),
            Refusal::MalformedCommand,
            1,
        ));
    }
    assert!(!refusals.refusals(&store, 1).await.counted);
    for n in 0..=MAX_TRACKED {
        let request = issuance::Asked {
            principal: "p".into(),
            client_key: n.to_string(),
            body_digest: [0; 32],
        };
        asked.ask(request, issuance::ISSUE, Named::default(), 1);
    }
    assert!(!asked.refusals(&store, 1).await.counted);
}

/// Send an issue whose caller hangs up while the store takes no append.
async fn abandoned(d: &Deployment, by: &Party, key: &str) {
    d.store.fail(&["append"]);
    let sent = tokio::time::timeout(Duration::from_millis(300), issue(d, by, 5, key)).await;
    assert!(sent.is_err(), "the request is held open: {sent:?}");
    d.store.fail(&[]);
}

/// A request that never reached the log, and was never tried again, sounds after ten minutes,
/// not before.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_request_never_logged_sounds_after_ten_minutes() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    abandoned(&d, &a, "1").await;
    d.clock.advance(TEN_MINUTES - 1);
    assert!(codes(&signals(&d, &reader).await).is_empty());
    d.clock.advance(1);
    let v = signals(&d, &reader).await;
    assert_eq!(codes(&v), ["ERR-DecisionUnavailable"]);
    let r = &v["issuance_refusals"]["oldest"][0];
    assert_eq!(
        (&r["operation"], &r["asset"], &r["amount"]),
        (&json!("issue"), &json!(USD), &json!("5"))
    );
    d.clock.advance(TEN_MINUTES);
    assert_eq!(codes(&signals(&d, &reader).await).len(), 1);
}

/// The same request tried again and logged within the ten minutes leaves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_request_logged_on_a_retry_is_silent() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    permit(&d, &a, json!(["issue"]), 1_000, None).await;
    abandoned(&d, &a, "1").await;
    let (s, v) = issue(&d, &a, 5, "1").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    d.clock.advance(TEN_MINUTES);
    assert!(codes(&signals(&d, &reader).await).is_empty());
}

/// `ERR-DecisionUnavailable` by itself leaves no entry; ten minutes with no row does.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_decision_unavailable_before_the_log_sounds_only_if_it_stays() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    d.store.put_tie(&a.identity, "a-party").await.unwrap();
    d.store.fail(&["find"]);
    let (s, v) = issue(&d, &a, 5, "1").await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    d.store.fail(&[]);
    assert!(codes(&signals(&d, &reader).await).is_empty());
    d.clock.advance(TEN_MINUTES);
    assert_eq!(
        codes(&signals(&d, &reader).await),
        ["ERR-DecisionUnavailable"]
    );
}

/// The longest a signals read may take here: under the five seconds the exporter waits.
const INSIDE_THE_EXPORTERS_WAIT: Duration = Duration::from_secs(4);

/// The signals, read in time.
async fn signals_in_time(d: &Deployment, reader: &Party) -> Value {
    let started = std::time::Instant::now();
    let v = signals(d, reader).await;
    let took = started.elapsed();
    assert!(took < INSIDE_THE_EXPORTERS_WAIT, "{took:?}");
    v
}

/// Which of ingress's own counts the signals hold: the operator rights, the day, the refusals.
fn counted(v: &Value) -> [bool; 3] {
    [
        v.get("operator_rights").is_some(),
        v.get("issuance_day").is_some(),
        v["issuance_refusals"]["counted"] == true,
    ]
}

/// A store that does not answer in time does not hold up the signals: they say "no count", and
/// count again when it answers.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_stalled_store_does_not_hold_up_the_signals() {
    let (d, reader) = deployment().await;
    d.store.slow(
        &[
            "oldest_undecided",
            "log_head",
            "operator_rows",
            "command_rows",
            "open_refusals",
            "refusal_scan",
        ],
        Duration::from_secs(60),
    );
    let v = signals_in_time(&d, &reader).await;
    assert_eq!(counted(&v), [false; 3], "{v}");
    assert!(v["issuance_refusals"]["open"].is_null(), "{v}");
    d.store.slow(&[], Duration::ZERO);
    assert_eq!(counted(&signals(&d, &reader).await), [true; 3]);
}

/// A long log read over a slow store: each read answers in time, a count that can finish is not
/// held up by one that cannot, and every one finishes over later reads.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_long_catch_up_finishes_over_later_reads() {
    let (mut d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    permit(&d, &a, json!(["issue"]), 1_000, None).await;
    // No forwarder: the rows written here stay as they are.
    d.replica.kill();
    let now = ingress::clock::Clock::now(&d.clock);
    let mut log = Log(d.store.clone(), 1_000_000);
    log.other(35_000, now).await;
    d.store.slow(
        &["operator_rows", "command_rows"],
        Duration::from_millis(700),
    );
    let mut reads = vec![counted(&signals_in_time(&d, &reader).await)];
    assert_eq!(reads[0], [true, false, false], "the rights are one query");
    while reads.last() != Some(&[true; 3]) {
        assert!(reads.len() < 10, "{reads:?}");
        reads.push(counted(&signals_in_time(&d, &reader).await));
    }
}

/// A caller whose credential cannot be resolved just now is answered
/// `ERR-DecisionUnavailable`, which keeps no refusal.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_an_authentication_that_cannot_be_decided_keeps_nothing() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    let (s, v) = d
        .call(
            "POST",
            "/v1/credentials",
            Some(&a.token),
            &[("client-key", "key")],
            Some(json!({ "marker": "ordinary", "scheme": "api-key" })),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let key = v["api_key"].as_str().unwrap().to_owned();
    d.core.stop();
    let body = issuance_of(a.account.as_deref().unwrap(), 1);
    let (s, v) = d
        .call("POST", "/v1/issuances", Some(&key), &[], Some(body))
        .await;
    assert_eq!(v["error"], "ERR-DecisionUnavailable", "{s} {v}");
    d.core.start().unwrap();
    d.clock.advance(TEN_MINUTES);
    assert!(codes(&signals(&d, &reader).await).is_empty());
}

/// An instance nobody reads the signals of still writes what it alone holds.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_an_instance_nobody_reads_still_keeps_its_refusals() {
    let (d, _reader) = deployment().await;
    let a = d.party("a", 0).await;
    abandoned(&d, &a, "1").await;
    d.clock.advance(TEN_MINUTES);
    let kept = tokio::time::timeout(ingress::testkit::PATIENCE, async {
        loop {
            let open = issuance::open(&d.store).await.unwrap();
            if !open.is_empty() {
                return open;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("kept without a signals read");
    assert_eq!(kept[0].code, "ERR-DecisionUnavailable");
}

// --- limits with no figure, and figures that never read low ---

const HOUR: u64 = 3_600_000;
const WEEK: u64 = 7 * DAY;

/// The body of an issuance grant on the general route.
fn general(to: &Party, ops: Value, limit: u64, length: u64) -> Value {
    json!({
        "kind": "issuance",
        "principal": to.identity,
        "subject": { "asset": USD },
        "ops": ops,
        "assets": [USD],
        "per_window": { "length": length, "limit": limit.to_string() },
    })
}

/// `by` grants on the general route; the grant's number.
async fn give(d: &Deployment, by: &Party, grant: Value) -> String {
    static GIVEN: AtomicU64 = AtomicU64::new(0);
    let key = format!("give-{}", GIVEN.fetch_add(1, Ordering::Relaxed));
    let (s, v) = d
        .call(
            "POST",
            "/v1/grants",
            Some(&by.token),
            &[("client-key", &key)],
            Some(grant),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["result"]["grant"].as_str().unwrap().to_owned()
}

/// `by` narrows its grant `parent` to `to`.
async fn narrow(
    d: &Deployment,
    by: &Party,
    parent: &str,
    to: &Party,
    length: u64,
    expires: Option<u64>,
) -> String {
    let mut grant = general(to, json!(["issue"]), 10_000, length);
    grant["parent"] = json!(parent);
    if let Some(t) = expires {
        grant["expires"] = json!(t);
    }
    give(d, by, grant).await
}

async fn withdraw(d: &Deployment, by: &Party, grant: &str) {
    let key = format!("revoke-{}", &grant[grant.len() - 32..]);
    let (s, v) = d
        .call(
            "POST",
            &format!("/v1/grants/{grant}/revoke"),
            Some(&by.token),
            &[("client-key", &key)],
            Some(json!({})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

/// The live limits with no figure, as the signals say, beside the deployment's own: the grant the
/// operator funds parties under is made on the general route, so it is always one.
async fn unread(d: &Deployment, reader: &Party) -> Option<u64> {
    signals(d, reader).await["issuance_limits_unread"]
        .as_u64()
        .map(|n| n.checked_sub(1).expect("the deployment's own grant"))
}

/// Move the clock to the next start of a window of `length`.
fn next_window(d: &Deployment, length: u64) -> u64 {
    let now = d.clock.now();
    d.clock.advance(length - now % length);
    d.clock.now()
}

/// A limit of the general route sounds and hides no other figure; either route's revocation
/// retires a grant of either route, and so does its expiry. A grant that is not of the issuance
/// kind is no limit.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_limit_with_no_figure_is_counted_until_either_route_retires_it() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    let b = d.party("b", 0).await;
    permit(&d, &a, json!(["issue"]), 1_000, None).await;
    let (s, v) = issue(&d, &a, 100, "1").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let v = signals(&d, &reader).await;
    assert_eq!(unread(&d, &reader).await, Some(0), "{v}");
    assert!(v.get("issuance_founding_unknown").is_none(), "{v}");

    let first = give(&d, &d.operator, general(&b, json!(["issue"]), 5, DAY)).await;
    let v = signals(&d, &reader).await;
    assert_eq!(unread(&d, &reader).await, Some(1), "{v}");
    assert_eq!(day(&v), issued(10, 1_000), "the readable figure stays");
    revoke(&d, &first).await;
    assert_eq!(unread(&d, &reader).await, Some(0), "revoke_issuance");

    let second = give(&d, &d.operator, general(&b, json!(["issue"]), 6, DAY)).await;
    assert_eq!(unread(&d, &reader).await, Some(1));
    withdraw(&d, &d.operator, &second).await;
    assert_eq!(unread(&d, &reader).await, Some(0), "revoke_authority");

    let mut lapsing = general(&b, json!(["issue"]), 7, DAY);
    lapsing["expires"] = json!(d.clock.now() + 1_000);
    give(&d, &d.operator, lapsing).await;
    assert_eq!(unread(&d, &reader).await, Some(1));
    d.clock.advance(1_000);
    assert_eq!(unread(&d, &reader).await, Some(0), "expired");

    let dedicated = permit(&d, &b, json!(["redeem"]), 1_000, None).await;
    let both = |v: &Value| day(v).unwrap().len();
    assert_eq!(both(&signals(&d, &reader).await), 2);
    withdraw(&d, &d.operator, &dedicated).await;
    let v = signals(&d, &reader).await;
    assert_eq!(day(&v), issued(10, 1_000), "a dedicated one, general route");
    assert_eq!(unread(&d, &reader).await, Some(0), "{v}");

    // A grant over an account is authority too, and no issuance limit.
    let delegated = json!({
        "kind": "delegated", "principal": b.identity, "subject": { "account": a.account },
        "ops": ["transfer"], "per_operation": "1",
    });
    give(&d, &a, delegated).await;
    assert_eq!(unread(&d, &reader).await, Some(0));
    d.store.fail(&["issuance_grant_rows"]);
    assert_eq!(unread(&d, &reader).await, None, "not read is not zero");
}

/// A narrowed limit sounds while it lives; it stops when the limit above it is revoked, and when
/// that one expires.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_narrowed_limit_stops_with_the_one_above_it() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    let b = d.party("b", 0).await;
    let root = permit(&d, &a, json!(["issue"]), 1_000, None).await;
    narrow(&d, &a, &root, &b, DAY, None).await;
    assert_eq!(unread(&d, &reader).await, Some(1));
    // What the narrowed one issues charges the one above, whose figure does not show it.
    let (s, v) = issue(&d, &b, 300, "1").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let v = signals(&d, &reader).await;
    assert_eq!(day(&v), issued(0, 1_000));
    assert_eq!(unread(&d, &reader).await, Some(1), "{v}");
    revoke(&d, &root).await;
    assert_eq!(unread(&d, &reader).await, Some(0), "its parent is revoked");

    let at = d.clock.now() + 1_000;
    let lapsing = permit(&d, &a, json!(["issue"]), 2_000, Some(at)).await;
    narrow(&d, &a, &lapsing, &b, DAY, None).await;
    assert_eq!(unread(&d, &reader).await, Some(1));
    d.clock.advance(1_000);
    assert_eq!(unread(&d, &reader).await, Some(0), "its parent expired");
}

/// A narrowed limit revoked, or expired, in the middle of a window keeps sounding until the
/// window of the limit above it ends: its charges are still in that counter.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_stopped_narrowed_limit_sounds_until_the_window_above_ends() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    let b = d.party("b", 0).await;
    next_window(&d, DAY);
    let root = permit(&d, &a, json!(["issue"]), 1_000, None).await;
    let child = narrow(&d, &a, &root, &b, HOUR, None).await;
    let (s, v) = issue(&d, &b, 900, "1").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    d.clock.advance(1_000);
    withdraw(&d, &a, &child).await;
    let v = signals(&d, &reader).await;
    assert_eq!(unread(&d, &reader).await, Some(1), "{v}");
    assert_eq!(day(&v), issued(0, 1_000), "which is why it sounds");
    d.clock.advance(HOUR);
    assert_eq!(unread(&d, &reader).await, Some(1), "its own window ended");
    d.clock.advance(DAY - d.clock.now() % DAY - 1);
    assert_eq!(unread(&d, &reader).await, Some(1));
    d.clock.advance(1);
    assert_eq!(unread(&d, &reader).await, Some(0));

    let at = d.clock.now() + 1_000;
    narrow(&d, &a, &root, &b, HOUR, Some(at)).await;
    d.clock.advance(HOUR);
    assert_eq!(unread(&d, &reader).await, Some(1), "expired in the window");
    next_window(&d, DAY);
    assert_eq!(unread(&d, &reader).await, Some(0));
}

/// Three levels: a stopped limit is counted until the longest window of the live limits above it
/// ends, whether it stopped itself or because the one above it did.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_stopped_limit_waits_for_the_longest_window_above_it() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    let b = d.party("b", 0).await;
    let c = d.party("c", 0).await;
    next_window(&d, WEEK);
    // A day above a week above an hour: the middle one is the longest.
    let top = permit(&d, &a, json!(["issue"]), 100_000, None).await;
    let middle = narrow(&d, &a, &top, &b, WEEK, None).await;
    let bottom = narrow(&d, &b, &middle, &c, HOUR, None).await;
    assert_eq!(unread(&d, &reader).await, Some(2));
    withdraw(&d, &b, &bottom).await;
    d.clock.advance(DAY);
    assert_eq!(unread(&d, &reader).await, Some(2), "the week runs");
    next_window(&d, WEEK);
    assert_eq!(unread(&d, &reader).await, Some(1), "the middle one lives");
    withdraw(&d, &a, &middle).await;
    next_window(&d, WEEK);
    assert_eq!(unread(&d, &reader).await, Some(0));
    revoke(&d, &top).await;

    // A week above a day above an hour: the middle one is revoked, and both under the week wait.
    // Then the same, the middle one expiring.
    let long = general(&a, json!(["issue"]), 100_000, WEEK);
    let top = give(&d, &d.operator, long).await;
    for expires in [false, true] {
        next_window(&d, WEEK);
        let at = d.clock.now() + 1_000;
        let middle = narrow(&d, &a, &top, &b, DAY, expires.then_some(at)).await;
        narrow(&d, &b, &middle, &c, HOUR, None).await;
        assert_eq!(unread(&d, &reader).await, Some(3), "{expires}");
        if expires {
            d.clock.advance(1_000);
        } else {
            withdraw(&d, &a, &middle).await;
        }
        d.clock.advance(2 * DAY);
        assert_eq!(unread(&d, &reader).await, Some(3), "{expires}");
        next_window(&d, WEEK);
        assert_eq!(unread(&d, &reader).await, Some(1), "{expires}");
    }
}

fn shares(issue: u64, redeem: u64, limit: u64) -> Option<Vec<(String, u64, String)>> {
    Some(vec![
        ("issue".into(), issue, limit.to_string()),
        ("redeem".into(), redeem, limit.to_string()),
    ])
}

/// Which grant the core charges is its choice by operations and per-operation bound, not by
/// window: here the daily one, though it is not the smaller window limit.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_the_core_charges_the_narrower_grant_whatever_its_window() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    next_window(&d, DAY);
    let hourly = general(&a, json!(["issue"]), 10, HOUR);
    let mut daily = general(&a, json!(["issue"]), 100, DAY);
    daily["per_operation"] = json!("50");
    for grant in [hourly, daily] {
        let body = json!({ "grant": grant, "justification": "a test" });
        let (s, v) = d
            .call(
                "POST",
                "/v1/ops/issuance-grants",
                Some(&d.operator.token),
                &[],
                Some(body),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    for key in ["1", "2"] {
        let (s, v) = issue(&d, &a, 45, key).await;
        assert_eq!(s, StatusCode::OK, "the core charges the daily one: {v}");
        d.clock.advance(HOUR);
    }
    assert_eq!(day(&signals(&d, &reader).await), issued(90, 100));
}

/// 10 an hour and 100 a day with the daily one at 90: the daily share is shown though the hourly limit, the smaller, is empty.
#[tokio::test]
async fn t_018_16_ten_an_hour_and_a_hundred_a_day_reads_the_day() {
    let (mut log, i) = (Log::new(), Issuance::default());
    let start = 100 * DAY;
    log.granted(10, HOUR, 1).await;
    log.granted(100, DAY, 1).await;
    for hour in 0..9 {
        log.issued(10, start + hour * HOUR).await;
    }
    let now = start + 9 * HOUR;
    let day = i.day(&log.0, now).await.unwrap();
    assert_eq!((day[0].used_percent, day[0].limit.as_str()), (90, "100"));
}

/// A limit replaced in the middle of the window: what was moved before counts against the new one.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_replaced_limit_counts_what_was_moved_before_it() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 0).await;
    next_window(&d, DAY);
    let old = permit(&d, &a, json!(["issue"]), 1_000, None).await;
    let (s, v) = issue(&d, &a, 600, "1").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    revoke(&d, &old).await;
    // Another request than the first one, or it is answered with the first one's grant.
    let later = d.clock.now() + WEEK;
    permit(&d, &a, json!(["issue"]), 1_000, Some(later)).await;
    assert_eq!(day(&signals(&d, &reader).await), issued(60, 1_000));
    let (s, v) = issue(&d, &a, 300, "2").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(day(&signals(&d, &reader).await), issued(90, 1_000));
}

/// A limit on issue and redeem beside one on issue alone: the core charges the one with fewer
/// operations, and both figures count the issue.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_shared_limit_beside_a_separate_one_never_reads_low() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 5_000).await;
    permit(&d, &a, json!(["issue", "redeem"]), 1_000, None).await;
    permit(&d, &a, json!(["issue"]), 100_000, None).await;
    let (s, v) = issue(&d, &a, 2_000, "1").await;
    assert_eq!(s, StatusCode::OK, "over the shared one, so not it: {v}");
    let (s, v) = redeem(&d, &a, 300, "2").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(day(&signals(&d, &reader).await), shares(230, 230, 1_000));
}

/// One limit on both: the two add up, under both operations, at the 80% line.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_shared_limit_adds_issues_and_redemptions() {
    let (d, reader) = deployment().await;
    let a = d.party("a", 5_000).await;
    next_window(&d, DAY);
    permit(&d, &a, json!(["issue", "redeem"]), 1_000, None).await;
    let (s, v) = issue(&d, &a, 500, "1").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = redeem(&d, &a, 299, "2").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(day(&signals(&d, &reader).await), shares(79, 79, 1_000));
    let (s, v) = redeem(&d, &a, 1, "3").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(day(&signals(&d, &reader).await), shares(80, 80, 1_000));
}

// --- what the chainspec founded ---

fn founding(grants: &[(&str, Option<&str>, Option<u64>, u64)]) -> Founding {
    let grants = grants.iter().map(|(id, parent, expires, window)| {
        let link = Link {
            parent: parent.map(str::to_owned),
            expires: *expires,
            window: Some(*window),
        };
        ((*id).to_owned(), link)
    });
    Founding::Grants(Arc::new(grants.collect::<BTreeMap<_, _>>()))
}

/// Founding limits all revoked, and eight made with `grant_issuance`, one operation each: eight
/// limits read, none unread, and counted.
#[tokio::test]
async fn t_018_16_revoked_founding_limits_are_silent() {
    let founded: Vec<String> = (0..8).map(|n| format!("founded-{n}")).collect();
    let list: Vec<_> = founded.iter().map(|id| (&**id, None, None, DAY)).collect();
    let (mut log, i) = (Log::new(), Issuance::new(founding(&list)));
    let now = 100 * DAY + 10;
    assert_eq!(i.count(&log.0, now).await.unread, Some(8), "while live");
    for id in &founded {
        log.revoked(id, now).await;
    }
    let assets = ["AAA", "BBB", "CCC", "DDD"];
    for asset in assets {
        for operation in ["issue", "redeem"] {
            log.granted_over(asset, operation, 100, DAY, now).await;
            log.moved(operation, asset, 7, now).await;
        }
    }
    let count = i.count(&log.0, now).await;
    assert_eq!(count.unread, Some(0));
    assert!(!count.founding_unknown);
    let day = count.day.expect("counted");
    assert_eq!(day.len(), 8, "{day:?}");
    assert!(day.iter().all(|d| d.used_percent == 7), "{day:?}");
}

/// A founding limit counts until it expires; a founding narrowed one waits for the window above.
#[tokio::test]
async fn t_018_16_founding_limits_expire_and_narrow_as_any_other() {
    let start = 100 * DAY;
    let list = [
        ("top", None, None, DAY),
        ("under", Some("top"), Some(start + 1_000), HOUR),
    ];
    let (log, i) = (Log::new(), Issuance::new(founding(&list)));
    assert_eq!(i.count(&log.0, start).await.unread, Some(2));
    assert_eq!(i.count(&log.0, start + 2 * HOUR).await.unread, Some(2));
    assert_eq!(i.count(&log.0, start + DAY).await.unread, Some(1));
}

/// A chainspec that cannot be read gives no number of limits, never none; the figures stay.
#[tokio::test]
async fn t_018_16_unknown_founding_limits_are_never_none() {
    let mut log = Log::new();
    let i = Issuance::new(Founding::Unknown("no file".into()));
    log.granted(1_000, DAY, 1).await;
    let count = i.count(&log.0, 2).await;
    assert!(count.founding_unknown);
    assert_eq!(count.unread, None);
    assert_eq!(count.day.map(|d| d.len()), Some(1));
}

/// What the replica is configured with is what its signals say.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_the_signals_say_what_the_replica_was_founded_with() {
    for (founded, unknown, count) in [
        (founding(&[("one", None, None, DAY)]), false, Some(1)),
        (Founding::Unknown("no file".into()), true, None),
    ] {
        let mut config = ingress::testkit::fast_config("ingress-0");
        config.founding = founded;
        let d = Deployment::start_with(config).await;
        let reader = d.party("reader", 0).await;
        let body = json!({
            "principal": reader.identity,
            "kinds": ["read_signals"],
            "justification": "a test",
        });
        let (s, v) = d
            .call(
                "POST",
                "/v1/ops/operator-grants",
                Some(&d.operator.token),
                &[],
                Some(body),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let v = signals(&d, &reader).await;
        assert_eq!(
            v["issuance_founding_unknown"].as_bool().unwrap_or(false),
            unknown,
            "{v}"
        );
        assert_eq!(unread(&d, &reader).await, count, "{v}");
    }
}

/// The log names the limits not read, at warn, once per change; and says in its own words that the
/// founding ones cannot be known.
#[tokio::test]
async fn t_018_16_the_limits_not_read_are_named_once_per_change() {
    #[derive(Clone, Default)]
    struct Buffer(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Buffer {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buffer = Buffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let lines = |what: &str| {
        let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        text.lines().filter(|l| l.contains(what)).count()
    };

    let named = "issuance limits are live and not watched";
    let mut log = Log::new();
    let i = Issuance::new(founding(&[
        ("one", None, None, DAY),
        ("two", None, None, DAY),
    ]));
    i.count(&log.0, 2).await;
    i.count(&log.0, 3).await;
    assert_eq!(lines(named), 1);
    assert_eq!(lines("grants=one two"), 1);
    log.revoked("one", 3).await;
    i.count(&log.0, 4).await;
    i.count(&log.0, 5).await;
    assert_eq!(lines(named), 2);

    let unknown = "the number of founding issuance limits cannot be known";
    let i = Issuance::new(Founding::Unknown("no file".into()));
    i.count(&log.0, 2).await;
    i.count(&log.0, 3).await;
    assert_eq!(lines(unknown), 1);
}
