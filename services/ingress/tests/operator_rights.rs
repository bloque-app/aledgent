// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! `T-018-15` (`REQ-OS-1`, `REQ-AT-3`): the signals count who was given the right to resolve
//! operations, to freeze accounts or to unfreeze them, from ingress's own log.

use axum::http::StatusCode;
use ingress::boundary::{CoreReply, InputKey, Outcome};
use ingress::operator_rights::{KEPT, OVERLAP, OperatorRights};
use ingress::store::mem::MemStore;
use ingress::store::{InputKind, NewRow, RowCaller, Store};
use ingress::testkit::Deployment;
use ingress::wire::{CommandBody, CommandResult, OperatorCommand};
use ledger_core::lifecycle::keys::Surface;
use ledger_core::refusal::Refusal;
use serde_json::{Value, json};

/// The counts as (resolve, freeze, unfreeze), as the signals carry them.
async fn signals(d: &Deployment, reader: &str) -> (u64, u64, u64) {
    let (s, v) = d
        .call("GET", "/v1/ops/signals", Some(reader), &[], None)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let of = |right: &str| {
        let all = v["operator_rights"].as_array().expect("counted");
        assert_eq!(all.len(), 3, "each right is listed: {v}");
        let one = all.iter().find(|r| r["right"] == right).unwrap();
        one["grants"].as_u64().unwrap()
    };
    (
        of("resolve_operation"),
        of("freeze_account"),
        of("unfreeze_account"),
    )
}

async fn grant(d: &Deployment, as_: &str, to: &str, kinds: Value) -> (StatusCode, Value) {
    let body = json!({ "principal": to, "kinds": kinds, "justification": "a test" });
    d.call(
        "POST",
        "/v1/ops/operator-grants",
        Some(as_),
        &[],
        Some(body),
    )
    .await
}

/// Through the surface: other rights do not count, a refused grant does not count, each right counts
/// by itself, and a grant taken back at once is still seen. The signals name no one.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_15_a_grant_of_each_right_is_counted_even_when_it_is_taken_back() {
    let d = Deployment::start().await;
    let op = d.operator.token.clone();
    let reader = d.party("reader", 0).await;
    let holder = d.party("holder", 0).await;
    let (s, v) = grant(&d, &op, &reader.identity, json!(["read_signals"])).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(signals(&d, &reader.token).await, (0, 0, 0));

    let (s, _) = grant(
        &d,
        &holder.token,
        &holder.identity,
        json!(["freeze_account"]),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(signals(&d, &reader.token).await, (0, 0, 0), "refused");

    let (s, v) = grant(&d, &op, &holder.identity, json!(["resolve_operation"])).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(signals(&d, &reader.token).await, (1, 0, 0));
    let both = json!(["freeze_account", "unfreeze_account"]);
    let (s, v) = grant(&d, &op, &holder.identity, both).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(signals(&d, &reader.token).await, (1, 1, 1));

    let id = v["result"]["grant"].as_str().unwrap();
    let (s, v) = d
        .call(
            "POST",
            &format!("/v1/ops/operator-grants/{id}/revoke"),
            Some(&op),
            &[],
            Some(json!({ "justification": "a test" })),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(signals(&d, &reader.token).await, (1, 1, 1), "still seen");

    let (_, v) = d
        .call("GET", "/v1/ops/signals", Some(&reader.token), &[], None)
        .await;
    assert!(!v["operator_rights"].to_string().contains("did:"), "{v}");
}

/// A log written row by row, with the core's replies.
struct Log(MemStore, u64);

impl Log {
    fn new() -> Log {
        Log(MemStore::new(std::time::Duration::from_secs(1)), 0)
    }

    async fn append(&mut self, surface: Surface, body: Vec<u8>) -> InputKey {
        self.1 += 1;
        let mut key = [0; 16];
        key[..8].copy_from_slice(&self.1.to_be_bytes());
        let row = NewRow {
            op_ref: InputKey(key),
            kind: InputKind::Command,
            caller: Some(RowCaller {
                principal: "operator".into(),
                credential: "c".into(),
                on_behalf_of: None,
            }),
            surface,
            client_key: Some(self.1.to_string()),
            key_domain: Some("operator".into()),
            key_derived: false,
            body_digest: [0; 32],
            body,
            pass_through: None,
            reserves: false,
            overtakes: false,
            synchronous: false,
            received_at: 0,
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

    async fn granted(&mut self, id: &str, kinds: Value, expires: Option<u64>, at: u64) {
        let key = self
            .append(Surface::Operator, grant_body(kinds, expires))
            .await;
        self.decide(key, self.1, gives(id), at).await;
    }
}

fn grant_body(kinds: Value, expires: Option<u64>) -> Vec<u8> {
    let mut body = json!({ "principal": "p", "kinds": kinds, "justification": "j" });
    if let Some(t) = expires {
        body["expires"] = json!(t);
    }
    let g = serde_json::from_value(body).unwrap();
    serde_json::to_vec(&CommandBody::Operator(OperatorCommand::GrantOperator(g))).unwrap()
}

fn gives(id: &str) -> Outcome {
    Outcome::Decided {
        operation_reference: "o".into(),
        state: None,
        result: CommandResult {
            grant: Some(id.into()),
            ..CommandResult::default()
        },
    }
}

fn taken() -> Outcome {
    Outcome::Decided {
        operation_reference: "o".into(),
        state: None,
        result: CommandResult::default(),
    }
}

/// How many grants give the right to resolve operations at `now`; `None` without a count.
async fn resolves(r: &OperatorRights, log: &Log, now: u64) -> Option<u64> {
    r.read(&log.0, now).await.map(|v| v[0].grants)
}

/// A grant counts while it can be used, and for a day after it was given: revoked or lapsed, it stops
/// counting then, and not before.
#[tokio::test]
async fn t_018_15_a_grant_counts_while_usable_and_for_a_day_after_it_was_given() {
    let (mut log, r) = (Log::new(), OperatorRights::default());
    let day = KEPT;
    log.granted("lapses", json!(["resolve_operation"]), Some(10), 5)
        .await;
    assert_eq!(resolves(&r, &log, 11).await, Some(1), "lapsed, and recent");
    assert_eq!(resolves(&r, &log, 5 + day).await, Some(0));
    log.granted("stays", json!(["resolve_operation"]), None, day)
        .await;
    assert_eq!(resolves(&r, &log, 9 * day).await, Some(1), "it can be used");
    let revoke = CommandBody::Operator(OperatorCommand::RevokeOperator {
        grant: "stays".into(),
        justification: "j".into(),
    });
    let key = log
        .append(Surface::Operator, serde_json::to_vec(&revoke).unwrap())
        .await;
    assert_eq!(resolves(&r, &log, 9 * day).await, Some(1), "not decided");
    log.decide(key, 3, taken(), 9 * day).await;
    assert_eq!(resolves(&r, &log, 9 * day).await, Some(0));
}

/// A grant the core decides long after it was logged is still found, however many rows came after it;
/// so is one after more rows than are read again. A refused one never counts.
#[tokio::test]
async fn t_018_15_a_grant_decided_late_is_not_missed() {
    let (mut log, r) = (Log::new(), OperatorRights::default());
    let grant = || grant_body(json!(["resolve_operation"]), None);
    let late = log.append(Surface::Operator, grant()).await;
    let refused = log.append(Surface::Operator, grant()).await;
    for _ in 0..(2 * OVERLAP) {
        log.append(Surface::Command, b"{}".to_vec()).await;
    }
    assert_eq!(resolves(&r, &log, 1).await, Some(0));
    assert_eq!(resolves(&r, &log, 1).await, Some(0));
    log.decide(late, 1, gives("late"), 1).await;
    let error = Outcome::Refused {
        operation_reference: "o".into(),
        error: Refusal::NotAuthorised,
    };
    log.decide(refused, 2, error, 1).await;
    assert_eq!(resolves(&r, &log, 1).await, Some(1));
    for _ in 0..(2 * OVERLAP) {
        log.append(Surface::Command, b"{}".to_vec()).await;
    }
    log.granted("new", json!(["resolve_operation"]), None, 1)
        .await;
    assert_eq!(resolves(&r, &log, 1).await, Some(2));
}

/// Another operator command, even one this version does not know, does not stop the count.
#[tokio::test]
async fn t_018_15_another_operator_command_does_not_stop_the_count() {
    let (mut log, r) = (Log::new(), OperatorRights::default());
    let other = json!({ "command": "operator", "op": "something_older", "field": 1 });
    let key = log
        .append(Surface::Operator, other.to_string().into_bytes())
        .await;
    log.decide(key, 1, gives("g"), 1).await;
    log.granted("one", json!(["resolve_operation"]), None, 1)
        .await;
    assert_eq!(resolves(&r, &log, 1).await, Some(1));
}

/// A row that cannot be read gives no count, never a lower one.
#[tokio::test]
async fn t_018_15_a_row_that_cannot_be_read_gives_no_count() {
    let (mut log, r) = (Log::new(), OperatorRights::default());
    assert_eq!(resolves(&r, &log, 1).await, Some(0), "an empty log");
    let key = log
        .append(Surface::Operator, b"not a command".to_vec())
        .await;
    log.decide(key, 1, gives("g"), 1).await;
    assert_eq!(resolves(&r, &log, 1).await, None);
    assert_eq!(resolves(&r, &log, 1).await, None, "nor on the next read");
}
