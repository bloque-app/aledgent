// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The most holds open at once (`REQ-CS-12`, amendment 0049), through the surface: what the core has
//! open takes a place, whoever opened it, until the core says that it ended; a hold over the ceiling is
//! refused and leaves nothing.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use ingress::boundary::{
    CallerBody, Core, CoreError, CoreInput, CoreReply, CredentialBody, OutboxPage, Query,
    QueryReply,
};
use ingress::ceiling::{self, Reader};
use ingress::clock::Clock as _;
use ingress::holds;
use ingress::inprocess::{InProcessCore, MemJournal};
use ingress::pass_through::key_of;
use ingress::service::{Config, LeastDeadlines};
use ingress::store::mem::MemStore;
use ingress::store::{
    DecidedRow, HoldRefused, HoldsClosed, HoldsLearnt, InputKind, Row, Status, Store,
    UNSUBMITTED_ANSWER_MS, places,
};
use ingress::testkit::{
    Deployment, Party, T0, TestCore, USD, call, decided, fast_config, genesis, test_clerk,
};
use ledger_core::Refusal;
use ledger_core::account::Time;
use ledger_core::id::OperationId;
use ledger_kernel::posting::OperationRef;
use serde_json::{Value, json};
use settle::testkit::{INSTANCE, Kit, KitOptions, chain_usd};
use tokio::sync::watch;

fn with_ceiling(replica: &str, ceiling: u32) -> Config {
    Config {
        open_holds_ceiling: Some(ceiling),
        ..fast_config(replica)
    }
}

fn hold(payer: &str, amount: u64) -> Value {
    json!({ "payer": payer, "asset": USD, "amount": amount.to_string() })
}

async fn post<S: Store, C: Core + Clone>(
    d: &Deployment<S, C>,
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

#[track_caller]
fn refused(reply: &(StatusCode, Value)) {
    assert_eq!(reply.0, StatusCode::SERVICE_UNAVAILABLE, "{}", reply.1);
    assert_eq!(reply.1["error"], "ERR-NewHoldsClosed", "{}", reply.1);
}

#[track_caller]
fn taken(reply: &(StatusCode, Value)) -> String {
    assert!(reply.0.is_success(), "{} {}", reply.0, reply.1);
    assert_eq!(reply.1["state"], "Reserved", "{}", reply.1);
    reply.1["operation_reference"].as_str().unwrap().to_owned()
}

async fn hold_rows<S: Store>(s: &S) -> usize {
    let rows = s.rows().await.unwrap();
    rows.iter()
        .filter(|r| r.new.kind == InputKind::Command && r.new.reserves)
        .count()
}

/// The operations the store has as open.
async fn open<S: Store>(s: &S) -> Vec<String> {
    let open = s.open_holds().await.unwrap().into_iter();
    open.map(|h| OperationId::from_ref(OperationRef(h.op_ref.0)).to_did())
        .collect()
}

/// A deployment whose core is a [`Mute`].
async fn mute(ceiling: u32) -> (Deployment<MemStore, Mute>, Mute) {
    let config = with_ceiling("ingress-0", ceiling);
    let store = MemStore::new(config.lease);
    let journal = MemJournal::new();
    let core = InProcessCore::in_memory(genesis(T0), journal.clone()).with_clerk(test_clerk());
    core.start().unwrap();
    let founded = core.founded().unwrap();
    let core = Mute::over(core);
    let d = Deployment::assemble(store, config, core.clone(), founded, journal).await;
    (d, core)
}

/// `REQ-CS-12`: with a ceiling of 1, a second hold is refused, whatever its kind and its payer, and
/// leaves nothing: no row, no money held. The place comes back when the first one ends, with no
/// clock moved: the next request asks the core again. Refusals and repeats add nothing to what is open.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_one_over_the_ceiling_is_refused_and_an_ended_one_frees_its_place() {
    let d = Deployment::start_with(with_ceiling("ingress-0", 1)).await;
    let alice = d.party("alice", 100).await;
    let bob = d.party("bob", 100).await;
    let (a, b) = (alice.account.clone().unwrap(), bob.account.clone().unwrap());
    let first = taken(&post(&d, &alice.token, "/v1/reservations", "k-1", hold(&a, 10)).await);
    let logged = hold_rows(&d.store).await;
    refused(&post(&d, &bob.token, "/v1/reservations", "k-2", hold(&b, 10)).await);
    refused(&post(&d, &bob.token, "/v1/withdrawals", "k-3", hold(&b, 10)).await);
    assert_eq!(hold_rows(&d.store).await, logged, "nothing was logged");
    assert_eq!(open(&d.store).await, std::slice::from_ref(&first));
    assert_eq!(
        d.store
            .holds_refused(HoldRefused::Full)
            .await
            .unwrap()
            .refused,
        2
    );
    // A repeat of the first, with the ceiling reached, gets its first answer; another command
    // under its key is refused as ever.
    let again = post(&d, &alice.token, "/v1/reservations", "k-1", hold(&a, 10)).await;
    assert_eq!(taken(&again), first);
    let other = post(&d, &alice.token, "/v1/reservations", "k-1", hold(&a, 11)).await;
    assert_eq!(other.1["error"], "ERR-ClientKeyReused", "{}", other.1);
    assert_eq!(open(&d.store).await, std::slice::from_ref(&first));
    // Everything that is not a new hold goes on.
    let path = format!("/v1/reservations/{first}/release");
    let (s, v) = post(&d, &alice.token, &path, "k-4", json!({})).await;
    assert!(s.is_success(), "{v}");
    // The refused one, sent again under the same key, is new.
    taken(&post(&d, &bob.token, "/v1/reservations", "k-2", hold(&b, 10)).await);
}

/// `REQ-CS-12`: two copies of ingress, many requests at once, a ceiling of 1: one gets in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn req_cs_12_two_copies_at_once_let_one_in() {
    let d = Arc::new(Deployment::start_with(with_ceiling("ingress-0", 1)).await);
    let (_other, router) = d.another_replica(with_ceiling("ingress-1", 1));
    let alice = d.party("alice", 100).await;
    let a = alice.account.clone().unwrap();
    let mut tries = tokio::task::JoinSet::new();
    for i in 0..12u32 {
        let (d, token, a, router) = (
            Arc::clone(&d),
            alice.token.clone(),
            a.clone(),
            router.clone(),
        );
        tries.spawn(async move {
            let key = format!("k-{i}");
            let headers = [("client-key", key.as_str())];
            let path = "/v1/reservations";
            if i % 2 == 0 {
                d.call("POST", path, Some(&token), &headers, Some(hold(&a, 1)))
                    .await
            } else {
                call(
                    &router,
                    "POST",
                    path,
                    Some(&token),
                    &headers,
                    Some(hold(&a, 1)),
                )
                .await
            }
        });
    }
    let mut got_in = 0;
    while let Some(r) = tries.join_next().await {
        let r = r.unwrap();
        if r.0.is_success() {
            got_in += 1;
        } else {
            refused(&r);
        }
    }
    assert_eq!((got_in, hold_rows(&d.store).await), (1, 1));
}

/// `REQ-CS-12`: what the core has open counts although this store never logged it: opened before
/// this version, by another route, or before a store that was restored to an earlier point.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_a_hold_this_store_never_saw_takes_a_place() {
    let before = Deployment::start().await;
    let alice = before.party("alice", 100).await;
    let a = alice.account.clone().unwrap();
    let first = taken(
        &post(
            &before,
            &alice.token,
            "/v1/reservations",
            "k-1",
            hold(&a, 10),
        )
        .await,
    );
    let config = with_ceiling("ingress-1", 1);
    let empty = MemStore::new(config.lease);
    let (_replica, router) = before.replica_on(empty.clone(), config);
    let headers = [("client-key", "k-2")];
    let ask = || {
        call(
            &router,
            "POST",
            "/v1/reservations",
            Some(&alice.token),
            &headers,
            Some(hold(&a, 10)),
        )
    };
    refused(&ask().await);
    assert_eq!(hold_rows(&empty).await, 0);
    assert_eq!(open(&empty).await, std::slice::from_ref(&first));
    let path = format!("/v1/reservations/{first}/release");
    let (s, v) = post(&before, &alice.token, &path, "k-3", json!({})).await;
    assert!(s.is_success(), "{v}");
    // This store does not know who opened it, so nobody can ask for it: the notifications tell.
    refused(&ask().await);
    let (known, _) = watch::channel(false);
    let pass = Reader::default()
        .pass(&empty, &before.core, T0, &known)
        .await;
    assert_eq!((pass, open(&empty).await.len()), (Ok(()), 0));
    assert!(ask().await.0.is_success(), "its place is free");
}

/// A core that can stop answering, or answer late, or stop half way, or no longer take a caller.
#[derive(Clone)]
struct Mute {
    core: TestCore,
    silent: Arc<AtomicBool>,
    hangs: Arc<AtomicBool>,
    /// While it is up, whoever asks about an operation is refused, as a revoked credential is.
    revoked: Arc<AtomicBool>,
    /// The notifications were asked for this many times, whole.
    walks: Arc<AtomicUsize>,
    pages: Arc<AtomicUsize>,
    /// While it is up, an input waits before the core takes it.
    held_back: Arc<AtomicBool>,
    /// Lets the inputs through once a page of the walk is read, and waits here for this store to
    /// show every hold decided before the page is given.
    between: Arc<std::sync::Mutex<Option<MemStore>>>,
    /// What it answers, while there is one, to how much a command's proof reads.
    proof: Arc<std::sync::Mutex<Option<Result<u64, CoreError>>>>,
}

impl Mute {
    fn over(core: TestCore) -> Mute {
        Mute {
            core,
            silent: Arc::default(),
            hangs: Arc::default(),
            revoked: Arc::default(),
            walks: Arc::default(),
            pages: Arc::default(),
            held_back: Arc::default(),
            between: Arc::default(),
            proof: Arc::default(),
        }
    }
}

impl Core for Mute {
    async fn apply(&self, i: &CoreInput) -> Result<CoreReply, CoreError> {
        while self.held_back.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        self.core.apply(i).await
    }
    async fn outbox(&self, c: Option<&str>, u: bool, n: Time) -> Result<OutboxPage, CoreError> {
        if !u && c.is_none() {
            self.walks.fetch_add(1, Ordering::Relaxed);
        }
        if !u && self.hangs.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        if !u && self.silent.load(Ordering::Relaxed) {
            // It answers the first pages and then stops: half a count is no count.
            if self.pages.fetch_add(1, Ordering::Relaxed) > 0 || c.is_some() {
                return Err(CoreError::Unavailable);
            }
            let page = self.core.outbox(c, u, n).await?;
            return Ok(OutboxPage {
                next: Some(match page.items.last() {
                    Some(i) => i.notification.id.clone(),
                    None => "00".repeat(32),
                }),
                ..page
            });
        }
        let page = self.core.outbox(c, u, n).await;
        let between = if u {
            None
        } else {
            self.between.lock().unwrap().take()
        };
        if let Some(store) = between {
            self.held_back.store(false, Ordering::Relaxed);
            while !store.holds_logged().await.unwrap().undecided.is_empty() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        page
    }
    async fn last_tick(&self) -> Result<Option<Time>, CoreError> {
        self.core.last_tick().await
    }
    async fn next_due(&self) -> Result<Option<Time>, CoreError> {
        self.core.next_due().await
    }
    async fn query(&self, c: &CallerBody, q: &Query, n: Time) -> Result<QueryReply, CoreError> {
        let proof = self.proof.lock().unwrap().clone();
        if let (Query::ProofReads { .. }, Some(answer)) = (q, proof) {
            return answer.map(|positions| QueryReply::ProofReads { positions });
        }
        if matches!(q, Query::Operation { .. }) {
            if self.hangs.load(Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
            if self.silent.load(Ordering::Relaxed) {
                return Err(CoreError::Unavailable);
            }
            if self.revoked.load(Ordering::Relaxed) {
                return Ok(QueryReply::Refused {
                    error: Refusal::CredentialInvalid,
                });
            }
        }
        Core::query(&self.core, c, q, n).await
    }
    async fn credential(&self, c: &str) -> Result<Option<CredentialBody>, CoreError> {
        self.core.credential(c).await
    }
    async fn party_of(&self, p: &str) -> Result<Option<String>, CoreError> {
        self.core.party_of(p).await
    }
}

/// `REQ-CS-12`: with the ceiling reached and a core that does not answer, or hangs, or a store that does
/// not answer, no hold gets in, though the one that had the place has ended. Nothing is logged, and the
/// same key goes in as new once they answer.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_an_ended_hold_keeps_its_place_until_the_core_says_so() {
    let (d, core) = mute(1).await;
    let alice = d.party("alice", 100).await;
    let a = alice.account.clone().unwrap();
    let first = taken(&post(&d, &alice.token, "/v1/reservations", "k-0", hold(&a, 10)).await);
    let path = format!("/v1/reservations/{first}/release");
    let (s, v) = post(&d, &alice.token, &path, "k-r", json!({})).await;
    assert!(s.is_success(), "{v}");
    let ask = || post(&d, &alice.token, "/v1/reservations", "k-1", hold(&a, 10));
    core.silent.store(true, Ordering::Relaxed);
    refused(&ask().await);
    core.silent.store(false, Ordering::Relaxed);
    core.hangs.store(true, Ordering::Relaxed);
    let asked = std::time::Instant::now();
    refused(&ask().await);
    assert!(asked.elapsed() >= ceiling::WAIT - Duration::from_millis(50));
    core.hangs.store(false, Ordering::Relaxed);
    let calls = [
        "holds_turn",
        "read_open_holds",
        "open_holds",
        "update_open_holds",
    ];
    for call in calls {
        d.store.fail(&[call]);
        refused(&ask().await);
    }
    d.store.fail(&[]);
    assert_eq!(hold_rows(&d.store).await, 1);
    let counted = d.store.holds_refused(HoldRefused::NotCounted).await;
    assert_eq!(counted.unwrap().refused, 6);
    taken(&ask().await);
}

/// `REQ-CS-12`: a copy that has not read what is open since it started lets nobody in, though every
/// place looks free; and it lets them in once it has.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_no_hold_gets_in_before_the_first_read() {
    let (d, core) = mute(1).await;
    let alice = d.party("alice", 100).await;
    let a = alice.account.clone().unwrap();
    core.silent.store(true, Ordering::Relaxed);
    let config = with_ceiling("ingress-1", 1);
    let (_replica, router) = d.replica_on(MemStore::new(config.lease), config);
    let headers = [("client-key", "k-1")];
    let ask = || {
        call(
            &router,
            "POST",
            "/v1/reservations",
            Some(&alice.token),
            &headers,
            Some(hold(&a, 10)),
        )
    };
    refused(&ask().await);
    core.silent.store(false, Ordering::Relaxed);
    let reply = ask().await;
    assert!(reply.0.is_success(), "{}", reply.1);
}

/// `REQ-CS-12`: a version without the ceiling runs in between, over the same store, and lets a hold in.
/// At the next start the new version knows it, and reads the log only from where it was: no
/// notification is read. While the log cannot be read, nobody gets in.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_a_hold_an_earlier_version_let_in_between_takes_a_place() {
    let (mut d, core) = mute(1).await;
    let alice = d.party("alice", 100).await;
    let a = alice.account.clone().unwrap();
    let ask = |router: &axum::Router, key: &'static str| {
        let (router, token, body) = (router.clone(), alice.token.clone(), hold(&a, 10));
        async move {
            let headers = [("client-key", key)];
            decided(
                &router,
                "POST",
                "/v1/reservations",
                Some(&token),
                &headers,
                Some(body),
            )
            .await
        }
    };
    d.replica.kill();
    let (mut old, router) = d.replica_on(d.store.clone(), fast_config("ingress-old"));
    let first = taken(&ask(&router, "k-1").await);
    old.kill();
    assert!(open(&d.store).await.is_empty(), "it adds no row of its own");
    let walks = core.walks.load(Ordering::Relaxed);
    d.store.fail(&["read_open_holds"]);
    let (_new, router) = d.replica_on(d.store.clone(), with_ceiling("ingress-new", 1));
    refused(&ask(&router, "k-2").await);
    assert!(open(&d.store).await.is_empty());
    d.store.fail(&[]);
    refused(&ask(&router, "k-2").await);
    assert_eq!(open(&d.store).await, [first]);
    assert_eq!(core.walks.load(Ordering::Relaxed), walks);
}

/// `REQ-CS-12`: the core no longer takes who opened a hold, so nobody can ask for it. It counts as open,
/// also once it ended, until the notifications tell; they are not read whole at every pass.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_a_hold_nobody_can_ask_for_keeps_its_place() {
    let (d, core) = mute(1).await;
    let alice = d.party("alice", 100).await;
    let a = alice.account.clone().unwrap();
    let first = taken(&post(&d, &alice.token, "/v1/reservations", "k-0", hold(&a, 10)).await);
    core.revoked.store(true, Ordering::Relaxed);
    let ask = || post(&d, &alice.token, "/v1/reservations", "k-1", hold(&a, 10));
    let mut reader = Reader::default();
    let (known, _) = watch::channel(false);
    let walks = core.walks.load(Ordering::Relaxed);
    d.clock.advance(5_000);
    for _ in 0..3 {
        let now = d.clock.now();
        reader.pass(&d.store, &core, now, &known).await.unwrap();
        refused(&ask().await);
    }
    assert_eq!(core.walks.load(Ordering::Relaxed), walks + 1);
    // The time of the last answer does not move: the page for it is `AledgentOpenHoldUnanswered`.
    let kept = d.store.open_holds().await.unwrap();
    assert_eq!((kept.len(), kept[0].answered_at), (1, kept[0].since));
    let path = format!("/v1/reservations/{first}/release");
    let (s, v) = post(&d, &alice.token, &path, "k-r", json!({})).await;
    assert!(s.is_success(), "{v}");
    refused(&ask().await);
    let now = d.clock.now();
    let pass = Reader::default().pass(&d.store, &core, now, &known).await;
    assert_eq!((pass, open(&d.store).await.len()), (Ok(()), 0));
    let next = ask().await;
    assert!(next.0.is_success(), "{}", next.1);
}

/// `REQ-CS-12`: the store is restored to a point before a hold: neither its row nor its log are there, and
/// the point it is read from is. Once told to forget the point, the next read finds the hold.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_a_restored_store_reads_the_open_holds_whole() {
    let (d, core) = mute(1).await;
    let alice = d.party("alice", 100).await;
    let a = alice.account.clone().unwrap();
    let first = taken(&post(&d, &alice.token, "/v1/reservations", "k-0", hold(&a, 10)).await);
    let restored = MemStore::new(Duration::from_secs(1));
    let learnt = HoldsLearnt {
        through: Some(0),
        ..HoldsLearnt::default()
    };
    restored.update_open_holds(learnt, T0).await.unwrap();
    assert_eq!(ceiling::read(&restored, &core, T0).await, Ok(false));
    assert!(open(&restored).await.is_empty());
    restored.forget_open_holds_read().await.unwrap();
    assert_eq!(ceiling::read(&restored, &core, T0).await, Ok(true));
    assert_eq!(open(&restored).await, [first]);
    assert_eq!(ceiling::read(&restored, &core, T0).await, Ok(false));
}

/// `REQ-CS-12`: with no request, a pass takes out what ended and says when the core answered last.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_a_pass_asks_about_every_open_hold() {
    let d = Deployment::start_with(with_ceiling("ingress-0", 5)).await;
    let alice = d.party("alice", 100).await;
    let a = alice.account.clone().unwrap();
    let first = taken(&post(&d, &alice.token, "/v1/reservations", "k-0", hold(&a, 10)).await);
    let second = taken(&post(&d, &alice.token, "/v1/reservations", "k-1", hold(&a, 10)).await);
    let path = format!("/v1/reservations/{first}/release");
    let (s, v) = post(&d, &alice.token, &path, "k-r", json!({})).await;
    assert!(s.is_success(), "{v}");
    d.clock.advance(5_000);
    let now = d.clock.now();
    let (known, _) = watch::channel(false);
    let pass = Reader::default().pass(&d.store, &d.core, now, &known).await;
    assert_eq!(pass, Ok(()));
    assert!(*known.borrow());
    assert_eq!(open(&d.store).await, [second]);
    let kept = d.store.open_holds().await.unwrap()[0];
    assert_eq!(kept.answered_at, now);
    assert!(kept.since <= now - 5_000);
    let token = Some(d.operator.token.as_str());
    let grant = json!({
        "principal": d.operator.identity,
        "kinds": ["read_signals"],
        "justification": "a test",
    });
    let path = "/v1/ops/operator-grants";
    let (s, v) = d.call("POST", path, token, &[], Some(grant)).await;
    assert!(s.is_success(), "{v}");
    let path = "/v1/ops/signals";
    let (_, v) = d.call("GET", path, token, &[], None).await;
    let h = &v["open_holds"];
    assert_eq!((&h["ceiling"], &h["open"]), (&json!(5), &json!(1)), "{v}");
    assert_eq!(h["unanswered_age"], json!(0), "{v}");
    assert!(h["oldest_age"].as_u64() >= Some(5_000), "{v}");
}

/// `REQ-CS-12`, `INV-21`: a payment that leaves the chain and comes back keeps its place all along. It is
/// free once the payment is final and settled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_cs_12_a_payment_that_leaves_the_chain_and_returns_keeps_its_place() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    assert!(k.step().await.unwrap().serving);
    let alice = k.d.party("alice", 1_000).await;
    let op = k.withdrawal(&alice, 40, "w").await;
    k.d.store
        .update_open_holds(from_the_log(&k.d.store).await, 0)
        .await
        .unwrap();
    let place = async |k: &Kit| {
        let by = tokio::time::Instant::now() + ceiling::WAIT;
        ceiling::place(&k.d.store, &k.d.core, 1, k.d.clock.now(), by).await
    };
    let mut seen = Vec::new();
    let mut left = false;
    for _ in 0..80 {
        let state = k.state(&alice, &op).await;
        if seen.last() != Some(&state) {
            seen.push(state.clone());
        }
        if state == "Settled" {
            break;
        }
        assert!(place(&k).await.is_err(), "{state}");
        assert_eq!(open(&k.d.store).await, std::slice::from_ref(&op), "{state}");
        if state == "Observed" && !left {
            // Its block is replaced, and the transaction goes back to the pool.
            left = k.chain.reorg(8, false) > 0;
            // Another record takes its position, as `req_in_4_*` of `settle` does.
            let from = [0x77; 32];
            k.chain.mint(from, &chain_usd(), 100);
            k.chain.deposit(from, INSTANCE, [0x42; 32], &chain_usd(), 1);
            k.chain.produce();
        } else if left {
            k.chain.advance(1);
        } else {
            k.chain.produce();
        }
        k.step().await.unwrap();
    }
    assert!(left, "{seen:?}");
    let told = notified(&k, &op).await;
    assert!(told.contains(&"Orphaned".to_owned()), "{told:?}");
    assert_eq!(seen.last().map(String::as_str), Some("Settled"), "{seen:?}");
    assert_eq!(place(&k).await, Ok(()));
    assert!(open(&k.d.store).await.is_empty());
}

/// Every state of `op` that the core's notifications tell.
async fn notified(k: &Kit, op: &str) -> Vec<String> {
    let page = k.d.core.outbox(None, false, k.d.clock.now()).await.unwrap();
    assert_eq!(page.next, None, "one page has them all");
    let of = page.items.into_iter().map(|i| i.notification);
    of.filter(|n| n.operation_reference == op)
        .map(|n| n.state.to_string())
        .collect()
}

/// What the notifications and the log say is open, for a store whose copy has no ceiling.
async fn from_the_log(s: &MemStore) -> HoldsLearnt {
    let rows = s.rows().await.unwrap();
    let holds = rows.iter().filter(|r| r.new.reserves);
    HoldsLearnt {
        open: holds.map(|r| (r.new.op_ref, r.new.received_at)).collect(),
        through: Some(0),
        ..HoldsLearnt::default()
    }
}

/// `REQ-CS-12`, `INV-11`: a hold in review is open, and keeps its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_cs_12_one_in_review_is_open() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    assert!(k.step().await.unwrap().serving);
    let alice = k.d.party("alice", 1_000).await;
    let op = k.withdrawal(&alice, 40, "w").await;
    k.chain.misread_reference_of(Kit::chain_ref(&op));
    for _ in 0..80 {
        if k.state(&alice, &op).await == "Needs-Review" {
            break;
        }
        k.rounds(1).await.unwrap();
    }
    assert_eq!(k.state(&alice, &op).await, "Needs-Review");
    // What a refusal carries: that one is in review, and how long the oldest has been open.
    k.d.clock.advance(5_000);
    let by = tokio::time::Instant::now() + ceiling::WAIT;
    let now = k.d.clock.now();
    let why = ceiling::place(&k.d.store, &k.d.core, 1, now, by)
        .await
        .unwrap_err();
    assert_eq!(why.why, HoldRefused::Full);
    assert!(why.in_review);
    let kept = k.d.store.open_holds().await.unwrap();
    assert_eq!(open(&k.d.store).await, [op]);
    assert_eq!(why.open_for, Some(now - kept[0].since));
    assert!(why.open_for >= Some(5_000));
    let (_replica, router) = k.d.another_replica(with_ceiling("ingress-1", 1));
    let again = call(
        &router,
        "POST",
        "/v1/reservations",
        Some(&alice.token),
        &[("client-key", "k-2")],
        Some(hold(alice.account.as_deref().unwrap(), 1)),
    )
    .await;
    refused(&again);
}

/// `REQ-CS-11`, `REQ-CS-12`: the closed door refuses with places free, and is not the ceiling's
/// refusal in the count.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_the_closed_door_refuses_with_places_free() {
    let d = Deployment::start_with(with_ceiling("ingress-0", 5)).await;
    let alice = d.party("alice", 100).await;
    let a = alice.account.clone().unwrap();
    let wait = Duration::from_secs(10);
    holds::close(&d.store, HoldsClosed::All, "a person", "a test", T0, wait)
        .await
        .unwrap();
    refused(&post(&d, &alice.token, "/v1/reservations", "k-1", hold(&a, 10)).await);
    let of = |why| d.store.holds_refused(why);
    assert_eq!(of(HoldRefused::Closed).await.unwrap().refused, 1);
    assert_eq!(of(HoldRefused::Full).await.unwrap().refused, 0);
}

/// `REQ-RT-1`, `REQ-CS-11`, `REQ-CS-12`: a command refused for what its proof reads takes no place and
/// frees none, and nobody waits for its turn. With the door closed the same command goes in once its
/// proof can be read: it ends its hold and opens nothing.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_a_refused_proof_takes_no_place_and_a_closed_door_stops_no_proof() {
    use ledger_core::settlement::MAX_CHOSEN_BOOK_POSITIONS;
    let (d, core) = mute(2).await;
    let alice = d.party("alice", 100).await;
    let bob = d.party("bob", 100).await;
    let (a, b) = (alice.account.clone().unwrap(), bob.account.clone().unwrap());
    let first = taken(&post(&d, &alice.token, "/v1/reservations", "k-1", hold(&a, 10)).await);
    let release = format!("/v1/reservations/{first}/release");
    // Ticks are logged meanwhile: only the commands are counted.
    let commands = async || {
        let rows = d.store.rows().await.unwrap();
        rows.iter()
            .filter(|r| r.new.kind == InputKind::Command)
            .count()
    };
    let logged = commands().await;
    let refusals = async || {
        let mut n = 0;
        for why in [HoldRefused::Full, HoldRefused::Closed] {
            n += d.store.holds_refused(why).await.unwrap().refused;
        }
        n
    };

    // Too much to read, and a core that does not say.
    for answer in [Ok(MAX_CHOSEN_BOOK_POSITIONS), Err(CoreError::Unavailable)] {
        *core.proof.lock().unwrap() = Some(answer);
        let (s, v) = post(&d, &alice.token, &release, "k-r", json!({})).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
        assert_eq!(v["error"], "ERR-DecisionUnavailable", "{v}");
        assert_eq!(commands().await, logged);
        assert_eq!(open(&d.store).await, std::slice::from_ref(&first));
        assert_eq!(refusals().await, 0, "it is no refusal of a hold");
    }
    // The second place is still there, at once, and there is no third: the first keeps its own.
    let started = std::time::Instant::now();
    let second = taken(&post(&d, &bob.token, "/v1/reservations", "k-2", hold(&b, 10)).await);
    assert!(started.elapsed() < ceiling::WAIT);
    refused(&post(&d, &bob.token, "/v1/reservations", "k-3", hold(&b, 10)).await);
    assert_eq!(refusals().await, 1);

    // The door closed: the release goes in under its own key, and no hold does.
    let wait = Duration::from_secs(10);
    holds::close(&d.store, HoldsClosed::All, "a person", "a test", T0, wait)
        .await
        .unwrap();
    *core.proof.lock().unwrap() = None;
    let held = hold_rows(&d.store).await;
    let (s, v) = post(&d, &alice.token, &release, "k-r", json!({})).await;
    assert!(s.is_success(), "{v}");
    refused(&post(&d, &bob.token, "/v1/reservations", "k-3", hold(&b, 10)).await);
    assert_eq!(hold_rows(&d.store).await, held, "no hold was logged");
    let (known, _) = watch::channel(false);
    let now = d.clock.now();
    let pass = Reader::default().pass(&d.store, &d.core, now, &known).await;
    assert_eq!(pass, Ok(()));
    assert_eq!(open(&d.store).await, [second], "only the released one left");
}

/// `REQ-CS-12`: a hold logged and not decided takes its place: the core does not have it yet.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_a_logged_hold_not_decided_takes_a_place() {
    let mut d = Deployment::start_with(with_ceiling("ingress-0", 1)).await;
    let alice = d.party("alice", 100).await;
    let a = alice.account.clone().unwrap();
    d.replica.kill();
    let headers = |k| [("client-key", k)];
    let first = d
        .call(
            "POST",
            "/v1/reservations",
            Some(&alice.token),
            &headers("k-1"),
            Some(hold(&a, 1)),
        )
        .await;
    assert!(first.0.is_success(), "{}", first.1);
    let rows = d.store.rows().await.unwrap();
    assert!(
        rows.iter()
            .any(|r| r.new.reserves && r.status != Status::Decided)
    );
    refused(
        &d.call(
            "POST",
            "/v1/reservations",
            Some(&alice.token),
            &headers("k-2"),
            Some(hold(&a, 1)),
        )
        .await,
    );
}

/// `REQ-CS-12`: the core decides a hold after a page of its notifications was read and before the read
/// ends: those read do not have it, and the log no longer shows it undecided. It takes its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn req_cs_12_a_hold_decided_during_the_read_takes_its_place() {
    let (d, core) = mute(1).await;
    let alice = d.party("alice", 100).await;
    let a = alice.account.clone().unwrap();
    core.held_back.store(true, Ordering::Relaxed);
    let ask = |key| {
        let headers = [("client-key", key)];
        let (d, alice, a) = (&d, &alice, &a);
        async move {
            let path = "/v1/reservations";
            d.call("POST", path, Some(&alice.token), &headers, Some(hold(a, 1)))
                .await
        }
    };
    assert!(ask("k-1").await.0.is_success());
    assert_eq!(d.store.holds_logged().await.unwrap().undecided.len(), 1);
    // As a store that never read them.
    let ended = d.store.open_holds().await.unwrap();
    let ended = ended.into_iter().map(|h| h.op_ref).collect();
    let learnt = HoldsLearnt {
        ended,
        ..HoldsLearnt::default()
    };
    d.store.update_open_holds(learnt, T0).await.unwrap();
    *core.between.lock().unwrap() = Some(d.store.clone());
    ceiling::whole(&d.store, &core, T0, &[]).await.unwrap();
    assert_eq!(d.store.open_holds().await.unwrap().len(), 1);
    refused(&ask("k-2").await);
    assert!(
        core.between.lock().unwrap().is_none(),
        "it was decided in between"
    );
    assert_eq!(hold_rows(&d.store).await, 1);
}

/// `REQ-CS-13`: a hold's own deadline leaves it at least the deployment's default for its kind, less a
/// minute, or it is refused with nothing logged. A repeat of a logged one gets its first answer, whatever
/// time is left by then.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_13_a_deadline_too_short_is_refused() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    assert!(k.step().await.unwrap().serving);
    let config = Config {
        least_deadlines: LeastDeadlines::under(Some(600_000), Some(900_000)),
        ..fast_config("ingress-1")
    };
    let (_replica, router) = k.d.another_replica(config);
    let alice = k.d.party("alice", 1_000).await;
    let a = alice.account.clone().unwrap();
    let post = |path: &'static str, key: &str, body: Value| {
        let (router, token, key) = (router.clone(), alice.token.clone(), key.to_owned());
        async move {
            let headers = [("client-key", key.as_str())];
            decided(&router, "POST", path, Some(&token), &headers, Some(body)).await
        }
    };
    let with = |left: i64| {
        let mut body = hold(&a, 1);
        body["deadline"] = json!(k.d.clock.now().saturating_add_signed(left));
        body
    };
    for (path, least) in [
        ("/v1/reservations", 540_000i64),
        ("/v1/withdrawals", 840_000),
    ] {
        let logged = hold_rows(&k.d.store).await;
        for left in [-1, 0, 120_000, least - 1] {
            let (s, v) = post(path, path, with(left)).await;
            assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{left}: {v}");
            assert_eq!(v["error"], "ERR-DeadlineTooShort", "{left}: {v}");
            assert_eq!(v["minimum_ms"], json!(least), "{left}: {v}");
        }
        let after = hold_rows(&k.d.store).await;
        assert_eq!(after, logged, "nothing was logged");
        // With the least it is taken, and with one more. None stated takes the default.
        let body = with(least);
        let first = taken(&post(path, path, body.clone()).await);
        taken(&post(path, &format!("{path}-1"), with(least + 1)).await);
        taken(&post(path, &format!("{path}-2"), hold(&a, 1)).await);
        // The same command later, when its deadline leaves less: its first answer.
        k.d.clock.advance(60_000);
        assert_eq!(taken(&post(path, path, body.clone()).await), first);
        let mut other = body;
        other["amount"] = json!("2");
        let other = post(path, path, other).await;
        assert_eq!(other.1["error"], "ERR-ClientKeyReused", "{}", other.1);
    }
}

/// How a withdrawal gets past its deadline, in [`after_review`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Late {
    /// Its payment is on its way, and is final afterwards.
    Paid,
    /// The settlement layer refuses its payment afterwards.
    Rejected,
    /// Submitted while the adapter is down, which comes back afterwards. The settlement layer went on.
    AdapterDown,
    /// The same, and the settlement layer stood still too.
    BothDown,
    /// Never submitted.
    NotSubmitted,
}

/// A copy's reader, pass by pass, and what a new hold finds under a ceiling of 1.
struct Watch {
    reader: Reader,
    known: watch::Sender<bool>,
}

impl Watch {
    fn new() -> Watch {
        Watch {
            reader: Reader::default(),
            known: watch::channel(false).0,
        }
    }

    /// Whether a place is left under `ceiling` after one more pass, with an input decided before it.
    async fn free(&mut self, k: &Kit, ceiling: u32) -> bool {
        k.pass(5_000).await;
        let (s, c, now) = (&k.d.store, &k.d.core, k.d.clock.now());
        assert_eq!(self.reader.pass(s, c, now, &self.known).await, Ok(()));
        let by = tokio::time::Instant::now() + ceiling::WAIT;
        ceiling::place(s, c, ceiling, now, by).await.is_ok()
    }
}

/// The operations shown never to have been submitted.
async fn unsubmitted(s: &MemStore) -> Vec<String> {
    let open = s.open_holds().await.unwrap().into_iter();
    open.filter(|h| h.unsubmitted)
        .map(|h| OperationId::from_ref(OperationRef(h.op_ref.0)).to_did())
        .collect()
}

/// A withdrawal that went to review by its deadline, as `late` says, before a copy with a ceiling starts;
/// and what it is, and whether it still takes its place, once the settlement layer has gone on for a while
/// with nobody resolving anything.
async fn after_review(late: Late) -> (String, bool) {
    let mut k = Kit::start_with(KitOptions::default()).await;
    assert!(k.step().await.unwrap().serving);
    let alice = k.d.party("alice", 1_000).await;
    let op = if late == Late::NotSubmitted {
        let (_, v) = k.withdraw(&alice, 40, "w").await;
        v["operation_reference"].as_str().unwrap().to_owned()
    } else {
        k.withdrawal(&alice, 40, "w").await
    };
    if matches!(late, Late::Paid | Late::Rejected) {
        k.step().await.unwrap();
        assert_eq!(k.chain.pool_len(), 1, "sent, and in no block yet");
    }
    k.pass(600_000).await;
    assert_eq!(k.state(&alice, &op).await, "Needs-Review", "{late:?}");
    if late == Late::Rejected {
        k.chain.set_position(INSTANCE, &chain_usd(), 0);
    }
    if late == Late::AdapterDown {
        // Past the instruction's expiry, which is before the deadline by the layer's own pace.
        k.chain.advance(60);
    }
    let mut copy = Watch::new();
    assert!(!copy.free(&k, 1).await, "{late:?}: open at the start");
    assert_eq!(open(&k.d.store).await, std::slice::from_ref(&op));
    for _ in 0..80 {
        let free = copy.free(&k, 1).await;
        let state = k.state(&alice, &op).await;
        let ended = matches!(state.as_str(), "Settled" | "Released");
        let without = !unsubmitted(&k.d.store).await.is_empty();
        assert_eq!(free, ended || without, "{late:?}: {state}");
        assert!(!without || late == Late::NotSubmitted, "{late:?}: {state}");
        if ended {
            return (state, true);
        }
        k.rounds(1).await.unwrap();
    }
    (k.state(&alice, &op).await, copy.free(&k, 1).await)
}

/// `REQ-CS-12`, `REQ-RC-5`: which withdrawals already in review when a copy starts take a place with nobody
/// resolving them. One whose outcome is proved ends. One that was never submitted stays in review and takes
/// none. One the settlement adapter took in and no proof can decide keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_cs_12_a_withdrawal_in_review_at_a_start_frees_its_place_on_proof() {
    let mut seen = Vec::new();
    for late in [
        Late::Paid,
        Late::Rejected,
        Late::AdapterDown,
        Late::BothDown,
        Late::NotSubmitted,
    ] {
        let (state, free) = after_review(late).await;
        seen.push((late, state, free));
    }
    let expected = [
        (Late::Paid, "Settled", true),
        (Late::Rejected, "Released", true),
        (Late::AdapterDown, "Released", true),
        (Late::BothDown, "Needs-Review", false),
        (Late::NotSubmitted, "Needs-Review", true),
    ];
    assert_eq!(seen, expected.map(|(l, s, f)| (l, s.to_owned(), f)));
}

/// A withdrawal of `amount` under `key` whose submission the core refused, because the adapter had said
/// nothing for longer than its declaration is good for, and which its owner's release sent to review.
async fn never_submitted(k: &mut Kit, alice: &Party, key: &str) -> String {
    k.step().await.unwrap();
    let (_, v) = k.withdraw(alice, 40, key).await;
    let op = v["operation_reference"].as_str().unwrap().to_owned();
    k.pass(150_000).await;
    let (s, v) = k.submit(alice, &op).await;
    assert_eq!(s, 422, "{v}");
    assert_eq!(v["error"], "ERR-SettlementLayerUnavailable", "{v}");
    assert_eq!(k.state(alice, &op).await, "Reserved");
    let path = format!("/v1/reservations/{op}/release");
    let (_, v) = post(&k.d, &alice.token, &path, &format!("r-{key}"), json!({})).await;
    assert_eq!(v["error"], "ERR-ReleaseUnsafe", "{v}");
    assert_eq!(k.state(alice, &op).await, "Needs-Review");
    op
}

/// `REQ-CS-12`: withdrawals in review that were never submitted take no place, three of them at most; the
/// next one takes it. Each stays open, and is told by its operation. A submission of one afterwards is
/// refused and changes no count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_cs_12_three_never_submitted_take_no_place_and_the_fourth_does() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    let alice = k.d.party("alice", 1_000).await;
    let mut copy = Watch::new();
    let mut ops = Vec::new();
    for n in 1..=4 {
        ops.push(never_submitted(&mut k, &alice, &format!("w-{n}")).await);
        assert!(
            !copy.free(&k, 1).await,
            "{n}: seen in review for the first time"
        );
        assert_eq!(copy.free(&k, 1).await, n <= 3, "{n}");
        assert_eq!(open(&k.d.store).await.len(), n);
        assert_eq!(unsubmitted(&k.d.store).await.len(), n);
    }
    assert!(
        copy.free(&k, 2).await,
        "the fourth takes one place, not four"
    );
    // The adapter serves again, and a submission is refused all the same.
    k.rounds(80).await.unwrap();
    assert!(k.step().await.unwrap().serving);
    let path = format!("/v1/withdrawals/{}/submit", ops[0]);
    let to = json!({ "destination": { "account": "09".repeat(32) } });
    let (s, v) = post(&k.d, &alice.token, &path, "again", to).await;
    let refused = (s, v["error"].as_str());
    assert_eq!(
        refused,
        (StatusCode::CONFLICT, Some("ERR-InvalidTransition"))
    );
    assert_eq!(k.state(&alice, &ops[0]).await, "Needs-Review");
    assert!(!copy.free(&k, 1).await);
    assert!(copy.free(&k, 2).await);
    assert_eq!(unsubmitted(&k.d.store).await.len(), 4);
    // One leaves review: what it had is free for the fourth.
    let ended = HoldsLearnt {
        ended: vec![key_of(&ops[1]).unwrap()],
        ..HoldsLearnt::default()
    };
    k.d.store.update_open_holds(ended, 0).await.unwrap();
    assert!(copy.free(&k, 1).await);
    // The core said it too long ago: each takes its place again.
    let held = k.d.store.open_holds().await.unwrap();
    let late = k.d.clock.now() + UNSUBMITTED_ANSWER_MS;
    assert_eq!((places(&held, late - 1), places(&held, late)), (0, 3));
}

/// A store with the rows of `s` that `keep` returns, each decided if it says so.
async fn copied(s: &MemStore, keep: impl Fn(&Row) -> Option<bool>) -> MemStore {
    let copy = MemStore::new(Duration::from_secs(5));
    for r in s.rows().await.unwrap() {
        let Some(decided) = keep(&r) else { continue };
        copy.append(r.new.clone()).await.unwrap();
        if let (true, Some(n), Some(reply)) = (decided, r.core_input_seq, r.core_reply) {
            let row = DecidedRow {
                op_ref: r.new.op_ref,
                input_seq: n,
                reply,
                completes: false,
            };
            copy.mark_decided_many(&[row], 0).await.unwrap();
        }
    }
    copy
}

/// `REQ-CS-12`: the log shows that a withdrawal was never submitted only if it is whole from the withdrawal
/// to an input after its review: not with a submission undecided, with a number missing, or restored to an
/// earlier point, before and after it goes on. And no notice of the core may say otherwise.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_cs_12_only_a_whole_log_shows_that_none_was_submitted() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    let alice = k.d.party("alice", 1_000).await;
    let op = key_of(&never_submitted(&mut k, &alice, "w").await).unwrap();
    let since = k.d.clock.now();
    let shown = async |s: &MemStore| ceiling::never_submitted(s, op, since).await.unwrap();
    assert!(!shown(&k.d.store).await, "nothing was decided after it yet");
    k.pass(5_000).await;
    k.pass(5_000).await;
    assert!(shown(&k.d.store).await);
    let submits = |r: &Row| {
        let body = String::from_utf8_lossy(&r.new.body);
        r.new.kind == InputKind::Command && body.contains("submit_outbound")
    };
    let rows = k.d.store.rows().await.unwrap();
    let seq =
        |f: &dyn Fn(&Row) -> bool| rows.iter().filter(|r| f(r)).find_map(|r| r.core_input_seq);
    let submission = seq(&submits).unwrap();
    let last = rows.iter().filter_map(|r| r.core_input_seq).max().unwrap();
    let at = |r: &Row| r.core_input_seq.unwrap_or(u64::MAX);
    let all = copied(&k.d.store, |_| Some(true)).await;
    assert!(shown(&all).await, "the copy itself changes nothing");
    let undecided = copied(&k.d.store, |r| Some(!submits(r))).await;
    assert!(!shown(&undecided).await, "a submission not decided");
    let gap = copied(&k.d.store, |r| (!submits(r)).then_some(true)).await;
    assert!(!shown(&gap).await, "a number missing");
    let restored = copied(&k.d.store, |r| (at(r) < submission).then_some(true)).await;
    assert!(!shown(&restored).await, "restored to an earlier point");
    let went_on = |r: &Row| (at(r) < submission || at(r) == last).then_some(true);
    let went_on = copied(&k.d.store, went_on).await;
    assert!(!shown(&went_on).await, "restored, and gone on since");

    // One submitted that the adapter took in, whatever is said of the log, and one it did not.
    k.step().await.unwrap();
    let sent = k.withdrawal(&alice, 40, "sent").await;
    k.step().await.unwrap();
    assert_eq!(k.state(&alice, &sent).await, "Submitted");
    let sent = key_of(&sent).unwrap();
    let kept = key_of(&k.withdrawal(&alice, 40, "kept").await).unwrap();
    k.pass(600_000).await;
    let since = k.d.clock.now();
    k.pass(5_000).await;
    let now = k.d.clock.now();
    ceiling::read(&k.d.store, &k.d.core, now).await.unwrap();
    ceiling::whole(&k.d.store, &k.d.core, now, &[op, sent])
        .await
        .unwrap();
    let marked = k.d.store.open_holds().await.unwrap();
    let marked = marked.iter().map(|h| (h.op_ref, h.unsubmitted));
    assert_eq!(
        marked.collect::<BTreeMap<_, _>>(),
        BTreeMap::from([(op, true), (sent, false), (kept, false)])
    );
    for submitted in [sent, kept] {
        let of = ceiling::never_submitted(&k.d.store, submitted, since);
        assert!(!of.await.unwrap());
    }
}

/// `REQ-OP-10`, `REQ-SO-2`: a refused submission is answered with that refusal under its client key for good;
/// under a new key it is tried again, and once taken a third key gets the same submission.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_op_10_a_refused_submission_is_tried_again_under_a_new_key() {
    let mut k = Kit::start_with(KitOptions::default()).await;
    k.step().await.unwrap();
    let alice = k.d.party("alice", 1_000).await;
    let (_, v) = k.withdraw(&alice, 40, "w").await;
    let op = v["operation_reference"].as_str().unwrap().to_owned();
    let path = format!("/v1/withdrawals/{op}/submit");
    let to = json!({ "destination": { "account": "09".repeat(32) } });
    k.pass(150_000).await;
    let submit = async |k: &Kit, key: &str| post(&k.d, &alice.token, &path, key, to.clone()).await;
    let first = submit(&k, "s-1").await;
    assert_eq!(first.1["error"], "ERR-SettlementLayerUnavailable");
    k.step().await.unwrap();
    assert_eq!(submit(&k, "s-1").await, first, "the first answer");
    assert_eq!(k.state(&alice, &op).await, "Reserved");
    for key in ["s-2", "s-3"] {
        let (s, v) = submit(&k, key).await;
        assert!(s.is_success(), "{key}: {v}");
    }
    assert_eq!(submit(&k, "s-1").await, first, "still");
    k.step().await.unwrap();
    assert_eq!(k.state(&alice, &op).await, "Submitted");
    assert_eq!(k.chain.pool_len(), 1, "one payment");
    let told = notified(&k, &op).await;
    assert_eq!(
        told.iter().filter(|s| *s == "Submitted").count(),
        1,
        "{told:?}"
    );
}

/// `REQ-CS-12`, `REQ-OP-10`: a new hold whose client key cannot be looked for in the log is not told that
/// nothing was taken in: an earlier try may be there.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_a_log_that_cannot_be_read_is_not_a_refusal() {
    let d = Deployment::start_with(with_ceiling("ingress-0", 1)).await;
    let alice = d.party("alice", 100).await;
    let a = alice.account.clone().unwrap();
    let first = taken(&post(&d, &alice.token, "/v1/reservations", "k-1", hold(&a, 10)).await);
    d.store.fail(&["find"]);
    let headers = [("client-key", "k-1")];
    let path = "/v1/reservations";
    let token = Some(alice.token.as_str());
    let (s, v) = d
        .call("POST", path, token, &headers, Some(hold(&a, 10)))
        .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["error"], "ERR-DecisionUnavailable", "{v}");
    d.store.fail(&[]);
    let again = post(&d, &alice.token, path, "k-1", hold(&a, 10)).await;
    assert_eq!(taken(&again), first);
}
