// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! A node replaced, or lost with all it stored, while commands keep arriving (`T-032-31`): the
//! core's node, and an ingress copy. No operation acknowledged or answered is missing, none runs
//! twice, and the core's new node answers reads from its first moment.
//!
//! This is what one core node can show of `US-K6`. The book's archive outlives the node here, and
//! commands wait while there is none. A second core node that takes over, its admission online and
//! the bounds on each command's time are the replicated core's (`F-021`, `NFR-21`).

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use core_binding::host::{AgentPort as _, NativePort, ReplicaStores};
use core_binding::hot::{Limits, MAX_BUDGET};
use core_ingress::core::{AgentCore, Founding, HostLog as _, MemLog, roll_forward_agent};
use ingress::boundary::{
    CallerBody, Core, CoreError, CoreInput, CoreReply, CredentialBody, InputBody, OutboxPage,
    Query, QueryReply,
};
use ingress::inprocess::MemJournal;
use ingress::store::mem::MemStore;
use ingress::testkit::{Deployment, Party, T0, USD, call, fast_config, genesis};
use ledger_core::account::Time;
use serde_json::{Value, json};

type NodeCore = AgentCore<NativePort>;
type Dep = Deployment<MemStore, Node>;

const PATIENCE: Duration = Duration::from_secs(30);

fn founding() -> Founding {
    let g = genesis(T0);
    Founding {
        genesis: g.genesis,
        op: g.op,
        at: g.at,
        keys: core_binding::host::HostKeys::local(g.root, None),
        limits: Limits {
            budget: MAX_BUDGET,
            ..Limits::DEFAULT
        },
        genesis_roots: None,
    }
}

/// The core as ingress reaches it: a node that can disappear, and another put in its place.
#[derive(Clone, Default)]
struct Node {
    core: Arc<RwLock<Option<NodeCore>>>,
    /// Set by the test: the node dies once it has committed and archived the next command, before
    /// its answer leaves.
    dies: Arc<AtomicBool>,
    /// Set by the test: an answer that holds a new command waits here, committed and unsent.
    holds: Arc<AtomicBool>,
    held: Arc<AtomicBool>,
    /// Commands committed, each counted once: a repeat is answered under its first input number.
    committed: Arc<AtomicUsize>,
    last: Arc<AtomicU64>,
    /// Commands committed whose answer was lost with their node.
    unanswered: Arc<AtomicUsize>,
    /// How many nodes there have been, the one that runs included.
    nodes: Arc<AtomicUsize>,
}

impl Node {
    fn now(&self) -> Result<NodeCore, CoreError> {
        self.core
            .read()
            .unwrap()
            .clone()
            .ok_or(CoreError::Unavailable)
    }

    fn put(&self, core: NodeCore) {
        let mut held = self.core.write().unwrap();
        self.nodes.fetch_add(1, Ordering::SeqCst);
        *held = Some(core);
    }
}

impl Core for Node {
    async fn apply(&self, input: &CoreInput) -> Result<CoreReply, CoreError> {
        self.apply_batch(std::slice::from_ref(input))
            .await
            .remove(0)
    }

    async fn apply_batch(&self, inputs: &[CoreInput]) -> Vec<Result<CoreReply, CoreError>> {
        let (node, core) = {
            let held = self.core.read().unwrap();
            let Some(core) = held.clone() else {
                return vec![Err(CoreError::Unavailable); inputs.len()];
            };
            (self.nodes.load(Ordering::SeqCst), core)
        };
        let answers = core.apply_batch(inputs).await;
        // One forwarder calls at a time, so the numbers only grow from one call to the next.
        let last = self.last.load(Ordering::SeqCst);
        let seqs = || answers.iter().flatten().map(|r| r.input_seq);
        self.last
            .fetch_max(seqs().max().unwrap_or(0), Ordering::SeqCst);
        let decided = inputs
            .iter()
            .zip(&answers)
            .filter(|(i, a)| {
                matches!(i.body, InputBody::Command { .. })
                    && a.as_ref().is_ok_and(|r| r.input_seq > last)
            })
            .count();
        self.committed.fetch_add(decided, Ordering::SeqCst);
        if decided > 0 && self.dies.swap(false, Ordering::SeqCst) {
            *self.core.write().unwrap() = None;
            self.unanswered.fetch_add(decided, Ordering::SeqCst);
        }
        if decided > 0 && self.holds.load(Ordering::SeqCst) {
            self.held.store(true, Ordering::SeqCst);
            while self.holds.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        // Whatever a node answers after it is gone reaches nobody, also when another is already in
        // its place; and nobody knows which of the inputs ran.
        if self.now().is_err() || self.nodes.load(Ordering::SeqCst) != node {
            return vec![Err(CoreError::Ambiguous); inputs.len()];
        }
        answers
    }

    async fn outbox(
        &self,
        cursor: Option<&str>,
        undelivered: bool,
        now: Time,
    ) -> Result<OutboxPage, CoreError> {
        self.now()?.outbox(cursor, undelivered, now).await
    }

    async fn last_tick(&self) -> Result<Option<Time>, CoreError> {
        self.now()?.last_tick().await
    }

    async fn next_due(&self) -> Result<Option<Time>, CoreError> {
        self.now()?.next_due().await
    }

    async fn query(
        &self,
        caller: &CallerBody,
        query: &Query,
        now: Time,
    ) -> Result<QueryReply, CoreError> {
        self.now()?.query(caller, query, now).await
    }

    async fn credential(&self, credential: &str) -> Result<Option<CredentialBody>, CoreError> {
        self.now()?.credential(credential).await
    }

    async fn party_of(&self, principal: &str) -> Result<Option<String>, CoreError> {
        self.now()?.party_of(principal).await
    }
}

fn disk(dir: &Path) -> ReplicaStores {
    ReplicaStores::Disk {
        dir: dir.join("replica"),
        cache_bytes: 1024 * 1024,
    }
}

/// A node that starts with nothing of its own, brought forward from the archive alone: the inputs
/// and their replies, which the archive keeps together.
fn new_node(dir: &Path, archive: &MemLog) -> (NodeCore, MemLog) {
    assert!(!dir.exists(), "the new node starts with no local state");
    let entries = archive.entries().unwrap();
    let (port, rolled) = roll_forward_agent(
        NativePort::new(),
        &founding(),
        &entries,
        &ReplicaStores::Memory,
    )
    .unwrap_or_else(|e| panic!("the new node is brought forward: {e}"));
    assert!(rolled.founded);
    let mut log = MemLog::default();
    for e in &entries {
        log.push_entry(e).unwrap();
    }
    log.push_replies(&archive.replies().unwrap()).unwrap();
    let core = AgentCore::open_in(port, founding(), log.clone(), disk(dir))
        .unwrap_or_else(|e| panic!("the new node opens: {e}"));
    (core, log)
}

/// One request, under one party's token.
struct Ask {
    method: &'static str,
    path: String,
    token: String,
    key: Option<String>,
    body: Option<Value>,
}

type Answer = Pin<Box<dyn Future<Output = (u16, Value)> + Send>>;
/// An ingress copy's surface.
type Surface = Arc<dyn Fn(Ask) -> Answer + Send + Sync>;

/// The [`Surface`] of a router.
macro_rules! surface {
    ($router:expr) => {{
        let router = $router.clone();
        let s: Surface = Arc::new(move |a: Ask| {
            let router = router.clone();
            Box::pin(async move {
                let headers: Vec<(&str, &str)> =
                    a.key.iter().map(|k| ("client-key", k.as_str())).collect();
                let (status, v) =
                    call(&router, a.method, &a.path, Some(&a.token), &headers, a.body).await;
                (status.as_u16(), v)
            })
        });
        s
    }};
}

/// Commands that keep arriving until [`Load::stop`], each sent again under its key until it is
/// acknowledged.
struct Load {
    copies: Arc<Mutex<Vec<Surface>>>,
    acknowledged: Arc<AtomicUsize>,
    ends: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<usize>>,
}

impl Load {
    /// No new command: the ones on their way are seen acknowledged. How many each sender sent.
    async fn stop(self) -> Vec<usize> {
        self.ends.store(true, Ordering::SeqCst);
        let mut sent = Vec::new();
        for t in self.tasks {
            sent.push(t.await.unwrap());
        }
        sent
    }
}

const SENDERS: usize = 4;
/// Between a sender's commands: a transfer is acknowledged once logged, so what paces the load is
/// this, kept under what a debug build decides.
const PACE: Duration = Duration::from_millis(80);
/// What the payer starts with: more than the load can spend.
const FUNDS: u64 = 1_000_000;

/// The command `key` names: one unit from `from` to `to`.
fn sent(key: &str, from: &Party, to: &Party) -> Ask {
    Ask {
        method: "POST",
        path: "/v1/transfers".into(),
        token: from.token.clone(),
        key: Some(key.to_owned()),
        body: Some(json!({ "legs": [{
            "from": from.account, "to": to.account, "asset": USD, "amount": "1",
        }] })),
    }
}

fn load(copy: &Surface, from: &Party, to: &Party) -> Load {
    let copies = Arc::new(Mutex::new(vec![copy.clone()]));
    let acknowledged = Arc::new(AtomicUsize::new(0));
    let ends = Arc::new(AtomicBool::new(false));
    let tasks = (0..SENDERS)
        .map(|s| {
            let (copies, acknowledged) = (copies.clone(), acknowledged.clone());
            let ends = ends.clone();
            let (from, to) = (from.clone(), to.clone());
            tokio::spawn(async move {
                let mut n = 0;
                while !ends.load(Ordering::SeqCst) {
                    let key = format!("k{s}-{n}");
                    let since = Instant::now();
                    loop {
                        let copy = {
                            let c = copies.lock().unwrap();
                            c[(s + n) % c.len()].clone()
                        };
                        let (status, v) = copy(sent(&key, &from, &to)).await;
                        match status {
                            200 | 202 => break,
                            503 => assert!(since.elapsed() < PATIENCE, "{key}: {v}"),
                            other => panic!("{key}: {other} {v}"),
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    acknowledged.fetch_add(1, Ordering::SeqCst);
                    n += 1;
                    tokio::time::sleep(PACE).await;
                }
                n
            })
        })
        .collect();
    Load {
        copies,
        acknowledged,
        ends,
        tasks,
    }
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let since = Instant::now();
    while !done() {
        assert!(since.elapsed() < PATIENCE, "never: {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

async fn balance(copy: &Surface, p: &Party) -> (u16, Value) {
    copy(Ask {
        method: "GET",
        path: format!("/v1/balances?account={}", p.account.as_deref().unwrap()),
        token: p.token.clone(),
        key: None,
        body: None,
    })
    .await
}

/// Every command acknowledged was decided, once: each key answers its own settled operation, and
/// the two balances moved by exactly as many as were sent.
async fn nothing_missing_nothing_twice(
    d: &Dep,
    copy: &Surface,
    each: &[usize],
    alice: &Party,
    bob: &Party,
) {
    assert!(d.quiesce(PATIENCE).await, "commands left undecided");
    let mut operations = BTreeSet::new();
    for (s, sent_by) in each.iter().enumerate() {
        for n in 0..*sent_by {
            // Every row is decided, so a repeat is answered with the decision.
            let (status, v) = copy(sent(&format!("k{s}-{n}"), alice, bob)).await;
            assert_eq!(status, 200, "k{s}-{n}: {v}");
            assert_eq!(v["state"], "Settled", "k{s}-{n}: {v}");
            let r = v["operation_reference"].as_str().expect("a reference");
            assert!(operations.insert(r.to_owned()), "two keys, one operation");
        }
    }
    let sent = each.iter().sum::<usize>() as u64;
    for (p, held) in [(alice, FUNDS - sent), (bob, sent)] {
        let (s, v) = balance(copy, p).await;
        assert_eq!(s, 200, "{v}");
        assert!(
            v.to_string().contains(&format!("\"{held}\"")),
            "{held}: {v}"
        );
    }
}

async fn deployment(node: &Node, founded: ledger_core::ledger::Founded) -> Dep {
    Deployment::assemble(
        MemStore::new(Duration::from_millis(50)),
        fast_config("ingress-0"),
        node.clone(),
        founded,
        MemJournal::new(),
    )
    .await
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("aledgent-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// `NFR-4`, `REQ-RT-3`, `DEC-4`, `INV-6`: under load, the core's node is lost with all it stored just after
/// it committed a command and before it answered it, three times. While there is none, reads are
/// refused and no balance is invented; its replacement answers them from its first moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nfr_4_a_core_node_lost_under_load_is_replaced_and_no_operation_is_missing() {
    let root = scratch("node-loss");
    let mut dir = root.join("node-0");
    let mut archive = MemLog::default();
    let oldest =
        AgentCore::open_in(NativePort::new(), founding(), archive.clone(), disk(&dir)).unwrap();
    let node = Node::default();
    let founded = oldest.founded();
    node.put(oldest);
    let mut d = deployment(&node, founded).await;
    let first = surface!(d.router);
    let alice = d.party("alice", FUNDS).await;
    let bob = d.party("bob", 0).await;
    let load = load(&first, &alice, &bob);

    for lost in 1..=3 {
        let before = node.committed.load(Ordering::SeqCst);
        until("the load goes on", || {
            node.committed.load(Ordering::SeqCst) >= before + 15
        })
        .await;
        node.dies.store(true, Ordering::SeqCst);
        until("the node dies", || node.now().is_err()).await;
        let (s, v) = balance(&first, &bob).await;
        assert_eq!(s, 503, "with no node, a read is refused: {v}");
        // Its storage goes with it: only the archive is left.
        let _ = std::fs::remove_dir_all(&dir);

        dir = root.join(format!("node-{lost}"));
        let (core, log) = new_node(&dir, &archive);
        archive = log;
        // Asked before it takes any input: what it was brought forward to is committed.
        assert!(
            matches!(core.credential(&bob.credential).await, Ok(Some(_))),
            "the new node answers reads before its first input"
        );
        node.put(core.clone());
        let (s, v) = balance(&first, &bob).await;
        assert_eq!(s, 200, "the new node answers reads at once: {v}");
        assert_eq!(core.stopped(), None);
    }
    assert!(node.unanswered.load(Ordering::SeqCst) >= 3);
    let each = load.stop().await;
    nothing_missing_nothing_twice(&d, &first, &each, &alice, &bob).await;

    // Every balance derives from the entries alone: what the archive gives is what the node holds.
    d.replica.kill();
    let held = node.now().unwrap();
    let hot = held.with_port(|p| p.hot()).unwrap().unwrap().unwrap();
    let (_, rolled) = roll_forward_agent(
        NativePort::new(),
        &founding(),
        &archive.entries().unwrap(),
        &ReplicaStores::Memory,
    )
    .unwrap();
    assert_eq!((rolled.to, rolled.roots), (hot.inputs, hot.roots()));
    let _ = std::fs::remove_dir_all(&root);
}

/// `REQ-AR-7`, `INV-18`: under load, a copy with no state of its own is added, then the one that
/// feeds the core is stopped with commands in hand and a third takes its place. Each command is one
/// operation whichever copy took it, and adding or replacing a copy moves no balance.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn req_ar_7_ingress_copies_are_added_and_replaced_under_load() {
    let node = Node::default();
    let core = AgentCore::open(NativePort::new(), founding(), MemLog::default()).unwrap();
    let founded = core.founded();
    node.put(core);
    let mut d = deployment(&node, founded).await;
    let first = surface!(d.router);
    let alice = d.party("alice", FUNDS).await;
    let bob = d.party("bob", 0).await;
    let load = load(&first, &alice, &bob);
    let taken = |n: usize| {
        let a = load.acknowledged.clone();
        move || a.load(Ordering::SeqCst) >= n
    };
    until("the first copy serves", taken(15)).await;

    let (mut other, router) = d.replica_on(d.store.clone(), fast_config("ingress-1"));
    let second = surface!(router);
    load.copies.lock().unwrap().push(second.clone());
    until("two copies serve", taken(45)).await;

    // The copy that feeds the core is stopped with commands in hand: sent and committed, their
    // answer not in.
    node.holds.store(true, Ordering::SeqCst);
    until("an answer waits", || node.held.load(Ordering::SeqCst)).await;
    let left = if d.replica.shared.feeds().is_some() {
        d.replica.kill();
        second
    } else {
        other.kill();
        first
    };
    node.holds.store(false, Ordering::SeqCst);
    let (_third, router) = d.replica_on(d.store.clone(), fast_config("ingress-2"));
    let third = surface!(router);
    *load.copies.lock().unwrap() = vec![left, third.clone()];
    let served = load.acknowledged.load(Ordering::SeqCst);
    until("the two copies left serve", taken(served + 30)).await;
    let each = load.stop().await;
    nothing_missing_nothing_twice(&d, &third, &each, &alice, &bob).await;
}
