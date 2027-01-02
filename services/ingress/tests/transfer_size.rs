// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The most legs of a transfer (`REQ-CS-10`, `AC-B3.3`), through the surface.

use axum::http::StatusCode;
use ingress::command::TransferSize;
use ingress::service::Config;
use ingress::store::{InputKind, Store as _};
use ingress::testkit::{Deployment, Party, USD, call, fast_config};
use serde_json::{Value, json};

const MOST: TransferSize = TransferSize::MOST;

/// `legs` legs of 1 from `from` to `to`, each side taking its accounts in turn.
fn transfer(from: &[Party], to: &[Party], legs: usize) -> Value {
    let legs: Vec<Value> = (0..legs)
        .map(|n| {
            let (from, to) = (&from[n % from.len()], &to[n % to.len()]);
            json!({ "from": from.account, "to": to.account, "asset": USD, "amount": "1" })
        })
        .collect();
    json!({ "legs": legs })
}

async fn send(d: &Deployment, by: &str, key: &str, body: &Value) -> (StatusCode, Value) {
    let headers = [("client-key", key)];
    d.call_decided(
        "POST",
        "/v1/transfers",
        Some(by),
        &headers,
        Some(body.clone()),
    )
    .await
}

fn too_large(r: &(StatusCode, Value)) {
    assert_eq!(r.0, StatusCode::PAYLOAD_TOO_LARGE, "{}", r.1);
    assert_eq!(r.1["error"], "ERR-BatchTooLarge", "{}", r.1);
}

async fn rows(d: &Deployment) -> usize {
    let rows = d.store.rows().await.unwrap();
    rows.iter()
        .filter(|r| r.new.kind == InputKind::Command)
        .count()
}

/// Someone who may pay from every one of `n` accounts with funds, those, and `n` more to pay.
async fn parties(d: &Deployment, n: usize) -> (Party, Vec<Party>, Vec<Party>) {
    let payer = d.party("payer", 0).await;
    let (mut from, mut to) = (Vec::new(), Vec::new());
    for i in 0..n {
        to.push(d.party(&format!("to{i}"), 0).await);
        let owner = d.party(&format!("owner{i}"), 100).await;
        let grant = json!({
            "kind": "delegated",
            "principal": payer.identity,
            "subject": { "account": owner.account },
            "ops": ["transfer"],
            "per_window": { "length": 86_400_000u64, "limit": "50" },
        });
        let headers = [("client-key", "grant")];
        let (s, v) = d
            .call(
                "POST",
                "/v1/grants",
                Some(&owner.token),
                &headers,
                Some(grant),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        from.push(owner);
    }
    (payer, from, to)
}

/// `AC-B3.3`: for each shape exactly the most is taken in, and one leg more is refused,
/// whoever asks, with nothing logged and its key free.
#[tokio::test(flavor = "multi_thread")]
async fn ac_b3_3_one_leg_more_than_the_most_is_not_taken_in() {
    let d = Deployment::start().await;
    let n = MOST.sharing + 1;
    let (payer, from, to) = parties(&d, n).await;
    let shapes: [(&str, &[Party], &[Party], usize); 5] = [
        ("one to many", &from[..1], &to, MOST.sharing),
        ("many to one", &from, &to[..1], MOST.sharing),
        ("one to one", &from[..1], &to[..1], MOST.sharing),
        ("many to many", &from, &to, MOST.apart),
        ("two to two", &from[..2], &to[..2], MOST.apart),
    ];
    for (key, from, to, most) in shapes {
        let logged = rows(&d).await;
        let over = transfer(from, to, most + 1);
        for by in [&payer.token, &to[0].token] {
            too_large(&send(&d, by, key, &over).await);
        }
        assert_eq!(rows(&d).await, logged, "{key}");
        let (s, v) = send(&d, &payer.token, key, &transfer(from, to, most)).await;
        assert_eq!(s, StatusCode::OK, "{key}: {v}");
        assert_eq!(v["state"], "Settled", "{key}: {v}");
    }
}

/// A transfer already taken in keeps its first answer under a smaller maximum: the refusal would say
/// that nothing moved. While the log cannot be read the answer says so.
#[tokio::test(flavor = "multi_thread")]
async fn ac_b3_3_a_repeat_keeps_its_first_answer_when_the_maximum_is_smaller() {
    let d = Deployment::start().await;
    let (payer, from, to) = parties(&d, 2).await;
    let body = transfer(&from, &to, 2);
    let first = send(&d, &payer.token, "pay", &body).await;
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);

    let config = Config {
        transfer_size: TransferSize {
            sharing: 1,
            apart: 1,
        },
        ..fast_config("ingress-1")
    };
    let (_replica, router) = d.another_replica(config);
    let again = async |key: &str, body: &Value| {
        let headers = [("client-key", key)];
        let (token, body) = (Some(payer.token.as_str()), Some(body.clone()));
        call(&router, "POST", "/v1/transfers", token, &headers, body).await
    };
    assert_eq!(again("pay", &body).await, first);
    // Another one under that key is told so, and a new one is over the maximum.
    let other = again("pay", &transfer(&from, &to, 3)).await;
    assert_eq!(other.1["error"], "ERR-ClientKeyReused", "{}", other.1);
    too_large(&again("new", &body).await);
    // A log that cannot be read is not "nothing moved".
    d.store.fail(&["find"]);
    let unknown = again("pay", &body).await;
    d.store.fail(&[]);
    assert_eq!(
        unknown.1["error"], "ERR-DecisionUnavailable",
        "{}",
        unknown.1
    );
}
