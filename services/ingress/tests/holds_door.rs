// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The door for new holds (`REQ-CS-11`, amendment 0049), through the surface: closed, it refuses
//! every new `reserve` and `withdraw`, whoever asks, and touches nothing else.

use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use ingress::auth::{CredentialKind, Token};
use ingress::clock::Clock as _;
use ingress::holds;
use ingress::store::{HoldsClosed, InputKind, Store as _};
use ingress::testkit::{Deployment, Party, USD};
use serde_json::{Value, json};
use settle::testkit::{INSTANCE, Kit, KitOptions, chain_usd};
use tower::util::ServiceExt as _;

const CLOSED: &str = "ERR-NewHoldsClosed";

async fn close(d: &Deployment, what: HoldsClosed) {
    holds::close(
        &d.store,
        what,
        "a person",
        "a test",
        d.clock.now(),
        Duration::from_secs(10),
    )
    .await
    .expect("the door closes");
}

async fn open(d: &Deployment) {
    holds::open(
        &d.store,
        "a person",
        "a test",
        d.clock.now(),
        Duration::from_secs(10),
    )
    .await
    .expect("the door opens");
}

fn hold(payer: &Party, amount: u64) -> Value {
    json!({ "payer": payer.account, "asset": USD, "amount": amount.to_string() })
}

async fn post(
    d: &Deployment,
    token: &str,
    path: &str,
    key: &str,
    body: Value,
) -> (StatusCode, Value) {
    d.call(
        "POST",
        path,
        Some(token),
        &[("client-key", key)],
        Some(body),
    )
    .await
}

async fn decided(
    d: &Deployment,
    token: &str,
    path: &str,
    key: &str,
    body: Value,
) -> (StatusCode, Value) {
    d.call_decided(
        "POST",
        path,
        Some(token),
        &[("client-key", key)],
        Some(body),
    )
    .await
}

/// The commands in the log: ingress logs rows of its own too, ticks among them.
async fn command_rows(d: &Deployment) -> usize {
    d.store
        .rows()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.new.kind == InputKind::Command)
        .count()
}

/// The balances of `party`, as the book has them, without the moment they were read.
async fn balances(d: &Deployment, party: &Party) -> Value {
    let (s, v) = d
        .call(
            "GET",
            &format!(
                "/v1/balances?account={}&asset={USD}",
                party.account.as_deref().unwrap()
            ),
            Some(&party.token),
            &[],
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["rows"].is_array(), "{v}");
    v["rows"].clone()
}

fn refused(reply: &(StatusCode, Value)) {
    assert_eq!(reply.0, StatusCode::SERVICE_UNAVAILABLE, "{}", reply.1);
    assert_eq!(
        reply.1,
        json!({
            "error": CLOSED,
            "description": "The ledger is not taking new holds at the moment",
        })
    );
}

/// `REQ-CS-11`: a commit that fails may or may not have saved the change, and the command says
/// that it does not know. A failure before the commit changed nothing.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_11_a_failed_commit_says_the_change_is_not_known() {
    let d = Deployment::start().await;
    for (call, stands) in [
        ("set_new_holds.commit", HoldsClosed::None),
        ("set_new_holds.committed", HoldsClosed::All),
    ] {
        d.store.fail(&[call]);
        let e = holds::close(
            &d.store,
            HoldsClosed::All,
            "a person",
            "a test",
            d.clock.now(),
            Duration::from_secs(10),
        )
        .await
        .expect_err("the commit fails");
        assert!(
            e.starts_with("it is not known whether the door changed: run `holds status`"),
            "{e}"
        );
        d.store.fail(&[]);
        assert_eq!(d.store.new_holds().await.unwrap().closed, stands);
    }
    d.store.fail(&["set_new_holds"]);
    let e = holds::open(
        &d.store,
        "a person",
        "a test",
        d.clock.now(),
        Duration::from_secs(10),
    )
    .await
    .expect_err("the change fails");
    assert!(e.starts_with("the door is unchanged: "), "{e}");
}

/// `REQ-CS-11`: closed to all, a holder, a service and the operator get 503 with the code and
/// `Retry-After: 60`; nothing is reserved and nothing is logged, so the same key goes in as new
/// once the door is open.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_11_closed_to_all_every_new_hold_is_refused_and_nothing_is_logged() {
    let d = Deployment::start().await;
    let alice = d.party("alice", 1_000).await;
    d.auth
        .add_token(
            &Token::new(b"service-token".to_vec()),
            &alice.identity,
            &alice.credential,
            CredentialKind::Service,
        )
        .unwrap();
    assert!(d.quiesce(Duration::from_secs(10)).await);
    let before = balances(&d, &alice).await;
    close(&d, HoldsClosed::All).await;
    let rows = command_rows(&d).await;
    let callers = [
        ("holder", alice.token.clone()),
        ("service", "service-token".to_owned()),
        ("operator", d.operator.token.clone()),
    ];
    for (who, token) in &callers {
        for path in ["/v1/reservations", "/v1/withdrawals"] {
            let key = format!("{who}-{path}");
            refused(&post(&d, token, path, &key, hold(&alice, 5)).await);
        }
    }
    let resp = d
        .router
        .clone()
        .oneshot(
            Request::post("/v1/reservations")
                .header("authorization", format!("Bearer {}", alice.token))
                .header("content-type", "application/json")
                .body(Body::from(hold(&alice, 5).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(resp.headers()["retry-after"], "60");
    to_bytes(resp.into_body(), 4096).await.unwrap();
    assert_eq!(command_rows(&d).await, rows);
    assert_eq!(balances(&d, &alice).await, before);
    open(&d).await;
    for path in ["/v1/reservations", "/v1/withdrawals"] {
        let (s, v) = post(
            &d,
            &alice.token,
            path,
            &format!("holder-{path}"),
            hold(&alice, 5),
        )
        .await;
        assert_eq!(s, StatusCode::ACCEPTED, "new after the opening: {v}");
    }
}

/// Closed to withdrawals only, a reservation goes in and a withdrawal does not; lack of funds is
/// still `ERR-InsufficientAvailable`, open or closed.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_11_closed_to_withdrawals_reservations_go_on() {
    let d = Deployment::start().await;
    let alice = d.party("alice", 1_000).await;
    let short = |key: &'static str| {
        decided(
            &d,
            &alice.token,
            "/v1/reservations",
            key,
            hold(&alice, 5_000),
        )
    };
    let (s, v) = short("short-open").await;
    assert_eq!(v["error"], "ERR-InsufficientAvailable", "{s} {v}");
    close(&d, HoldsClosed::Withdrawals).await;
    refused(&post(&d, &alice.token, "/v1/withdrawals", "w", hold(&alice, 5)).await);
    let (s, v) = decided(&d, &alice.token, "/v1/reservations", "r", hold(&alice, 5)).await;
    assert_eq!(
        (s, &v["state"]),
        (StatusCode::OK, &json!("Reserved")),
        "{v}"
    );
    let (status, v) = short("short-closed").await;
    assert_eq!(v["error"], "ERR-InsufficientAvailable", "{status} {v}");
    assert_eq!(s, StatusCode::OK);
}

/// A key logged before the closing is answered with its own result while closed, and another
/// command under it is still `ERR-ClientKeyReused`; a key refused while closed goes in as new.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_11_a_logged_key_is_answered_while_closed() {
    // With a settlement layer behind it, so that a withdrawal is held too.
    let mut k = Kit::start_with(KitOptions::default()).await;
    assert!(k.step().await.unwrap().serving);
    let d = &k.d;
    let alice = d.party("alice", 1_000).await;
    for path in ["/v1/reservations", "/v1/withdrawals"] {
        let before = format!("before-{path}");
        let (s, first) = decided(d, &alice.token, path, &before, hold(&alice, 5)).await;
        assert_eq!(s, StatusCode::OK, "{first}");
        close(d, HoldsClosed::All).await;
        let (s, again) = post(d, &alice.token, path, &before, hold(&alice, 5)).await;
        assert_eq!(s, StatusCode::OK, "{again}");
        assert_eq!(again["operation_reference"], first["operation_reference"]);
        let (_, v) = post(d, &alice.token, path, &before, hold(&alice, 6)).await;
        assert_eq!(v["error"], "ERR-ClientKeyReused", "{v}");
        let during = format!("during-{path}");
        refused(&post(d, &alice.token, path, &during, hold(&alice, 5)).await);
        open(d).await;
        let (s, v) = decided(d, &alice.token, path, &during, hold(&alice, 5)).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_ne!(v["operation_reference"], first["operation_reference"]);
    }
}

/// The append decides: when the door cannot be read beforehand, a new hold is still refused and a
/// logged key is still answered.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_11_the_append_refuses_when_the_earlier_read_fails() {
    let d = Deployment::start().await;
    let alice = d.party("alice", 1_000).await;
    let (s, first) = decided(&d, &alice.token, "/v1/reservations", "k", hold(&alice, 5)).await;
    assert_eq!(s, StatusCode::OK, "{first}");
    close(&d, HoldsClosed::All).await;
    d.store.fail(&["new_holds"]);
    refused(&post(&d, &alice.token, "/v1/reservations", "new", hold(&alice, 5)).await);
    refused(
        &post(
            &d,
            &alice.token,
            "/v1/withdrawals",
            "new-w",
            hold(&alice, 5),
        )
        .await,
    );
    let (s, again) = post(&d, &alice.token, "/v1/reservations", "k", hold(&alice, 5)).await;
    assert_eq!(s, StatusCode::OK, "{again}");
    d.store.fail(&[]);
}

/// The closing waits for the holds logged before it to be decided, and says how many there were
/// and how many are left. `--by` and `--reason` are required, and every change is recorded.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_11_the_closing_says_what_is_still_undecided() {
    let d = Deployment::start().await;
    let alice = d.party("alice", 1_000).await;
    assert!(d.quiesce(Duration::from_secs(10)).await);
    d.core.stop();
    for key in ["a", "b"] {
        let (s, v) = post(&d, &alice.token, "/v1/reservations", key, hold(&alice, 5)).await;
        assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    }
    let now = d.clock.now();
    for (by, reason) in [(" ", "why"), ("who", "")] {
        let e = holds::close(
            &d.store,
            HoldsClosed::All,
            by,
            reason,
            now,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(e.ends_with("is required"), "{e}");
    }
    assert_eq!(d.store.new_holds().await.unwrap().closed, HoldsClosed::None);
    let seen = holds::close(
        &d.store,
        HoldsClosed::All,
        "who",
        "why",
        now,
        Duration::from_millis(300),
    )
    .await
    .unwrap();
    assert_eq!((seen.undecided_at_close, seen.still_undecided), (2, 2));
    open(&d).await;
    let start = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        d.core.start().unwrap();
    };
    let closing = holds::close(
        &d.store,
        HoldsClosed::Withdrawals,
        "who",
        "why again",
        now,
        Duration::from_secs(30),
    );
    let (seen, ()) = tokio::join!(closing, start);
    let seen = seen.unwrap();
    assert_eq!((seen.undecided_at_close, seen.still_undecided), (2, 0));
    let changes: Vec<_> = d
        .store
        .new_holds_changes()
        .await
        .unwrap()
        .into_iter()
        .map(|c| (c.closed, c.changed_by, c.reason))
        .collect();
    assert_eq!(changes.len(), 3);
    assert_eq!(changes[0], (HoldsClosed::All, "who".into(), "why".into()));
    assert_eq!(changes[2].0, HoldsClosed::Withdrawals);
}

/// The door on the signals and `/metrics`, and the refusals counted by kind; a store that does not
/// say gives no figure, never a zero. A refused withdrawal leaves nothing for the watch on refused
/// issues and redemptions (`T-018-16`), then or later.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_11_the_door_is_signalled_and_leaves_no_issuance_refusal() {
    let d = Deployment::start().await;
    let alice = d.party("alice", 1_000).await;
    let op = d.operator.token.clone();
    let reader = d.party("reader", 0).await;
    let (s, v) = d
        .call(
            "POST",
            "/v1/ops/operator-grants",
            Some(&op),
            &[],
            Some(json!({
                "principal": reader.identity,
                "kinds": ["read_signals"],
                "justification": "a test",
            })),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let signals = || async {
        let (s, v) = d
            .call("GET", "/v1/ops/signals", Some(&reader.token), &[], None)
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v
    };
    let metrics = || async {
        let resp = d
            .router
            .clone()
            .oneshot(
                Request::get("/metrics")
                    .header("authorization", format!("Bearer {op}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    };
    assert_eq!(
        signals().await["new_holds_closed"],
        json!({ "reserve": false, "withdraw": false })
    );
    let text = metrics().await;
    assert!(text.contains("aledgent_ingress_new_holds_closed{kind=\"withdraw\"} 0\n"));
    close(&d, HoldsClosed::Withdrawals).await;
    for key in ["w1", "w2", "w3"] {
        refused(&post(&d, &alice.token, "/v1/withdrawals", key, hold(&alice, 5)).await);
    }
    assert_eq!(
        signals().await["new_holds_closed"],
        json!({ "reserve": false, "withdraw": true })
    );
    let text = metrics().await;
    for line in [
        "aledgent_ingress_new_holds_closed{kind=\"reserve\"} 0\n",
        "aledgent_ingress_new_holds_closed{kind=\"withdraw\"} 1\n",
        "aledgent_ingress_new_holds_refused_total{kind=\"reserve\"} 0\n",
        "aledgent_ingress_new_holds_refused_total{kind=\"withdraw\"} 3\n",
    ] {
        assert!(text.contains(line), "{line}: {text}");
    }
    d.store.fail(&["new_holds"]);
    assert!(signals().await.get("new_holds_closed").is_none());
    assert!(
        !metrics()
            .await
            .contains("aledgent_ingress_new_holds_closed")
    );
    d.store.fail(&[]);
}

/// Everything but new holds goes on as before with the door closed, over holds made before it:
/// capture, release, submit, the adapter's acknowledgement, signing and observations of the
/// withdrawal, a deposit, a transfer, an issue and ticks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_cs_11_everything_else_goes_on_while_closed() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    assert!(k.step().await.unwrap().serving);
    let alice = k.d.party("alice", 10_000).await;
    let bob = k.d.party("bob", 0).await;
    let mut reserved = Vec::new();
    for key in ["r1", "r2"] {
        let (s, v) = decided(
            &k.d,
            &alice.token,
            "/v1/reservations",
            key,
            hold(&alice, 100),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        reserved.push(v["operation_reference"].as_str().unwrap().to_owned());
    }
    let (s, v) = k.withdraw(&alice, 250, "w").await;
    assert_eq!(s, 200, "{v}");
    let out = v["operation_reference"].as_str().unwrap().to_owned();
    close(&k.d, HoldsClosed::All).await;

    let (s, v) = post(
        &k.d,
        &alice.token,
        &format!("/v1/reservations/{}/capture", reserved[0]),
        "c",
        json!({ "destination": bob.account, "cleared": "100" }),
    )
    .await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &json!("Settled")), "{v}");
    let (s, v) =
        k.d.call(
            "POST",
            &format!("/v1/reservations/{}/release", reserved[1]),
            Some(&alice.token),
            &[],
            None,
        )
        .await;
    assert_eq!(
        (s, &v["state"]),
        (StatusCode::OK, &json!("Released")),
        "{v}"
    );
    let (s, v) = decided(
        &k.d,
        &alice.token,
        "/v1/transfers",
        "t",
        json!({ "legs": [{ "from": alice.account, "to": bob.account, "asset": USD, "amount": "3" }] }),
    )
    .await;
    assert_eq!((s, &v["state"]), (StatusCode::OK, &json!("Settled")), "{v}");
    k.d.fund(bob.account.as_deref().unwrap(), 7).await;

    let (s, v) = k.submit(&alice, &out).await;
    assert_eq!(s, 200, "submit: {v}");
    let r = k.step().await.unwrap();
    assert_eq!((r.acknowledged, r.signed), (1, 1));
    k.chain.produce();
    k.step().await.unwrap();
    assert_eq!(k.state(&alice, &out).await, "Observed");
    k.chain.finalize_all();
    k.step().await.unwrap();
    assert_eq!(k.state(&alice, &out).await, "Settled");

    let account = ledger_core::id::AccountId::parse(alice.account.as_deref().unwrap()).unwrap();
    let from = [0x77; 32];
    k.chain.mint(from, &chain_usd(), 5_000);
    k.chain.deposit(
        from,
        INSTANCE,
        ledger_core::id::account_reference(&account),
        &chain_usd(),
        1_200,
    );
    let had = k.balances(&alice).await;
    k.chain.produce();
    k.chain.finalize_all();
    k.step().await.unwrap();
    assert_eq!(k.balances(&alice).await, (had.0 + 1_200, had.1));
    k.d.tick_to_now(Duration::from_secs(10)).await.unwrap();

    refused(
        &post(
            &k.d,
            &alice.token,
            "/v1/reservations",
            "late",
            hold(&alice, 1),
        )
        .await,
    );
    refused(
        &post(
            &k.d,
            &alice.token,
            "/v1/withdrawals",
            "late-w",
            hold(&alice, 1),
        )
        .await,
    );
}
