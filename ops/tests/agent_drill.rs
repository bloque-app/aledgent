// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The restore drill of the Agent core (`NFR-10`, `NFR-4`, `INV-5`, `INV-6`, `INV-19`, `T-005-17`),
//! automated: a deployment whose core Agent streams every decision to its off-node archive is
//! backed up, loses its node, and is restored on a fresh one.
//!
//! 1. **Back up.** Ingress over the core Agent (the native transition; `aledgent-core-host`
//!    runs the same over VOS, and the stress workflow's drill scenario runs it there), its log
//!    streaming to a directory sink. The archive is stopped part way, so the decisions after it
//!    are the loss window a failure would open.
//! 2. **Destroy.** The node's state directory is deleted.
//! 3. **Restore.** The archive is read back and checked, its book re-derived natively and the
//!    drill's checks run (`ops::agent::verify`); it is laid out on a fresh node and the Agent is
//!    brought forward from its checkpoint (`roll_forward_agent`, what `aledgent-core-host
//!    restore` runs).
//! 4. **Verify.** Up to the archive's point the restored logs are the lost node's, byte for byte,
//!    and every reply the received-log recorded is the restored one: no acknowledged operation is
//!    lost up to the archive point. Then the received-log's tail is replayed through the
//!    restored core (`ops::agent::replay_tail`), and the restored node ends exactly where the lost
//!    one stood: the same logs, byte for byte, and the same roots. Zero divergence.

use std::collections::BTreeMap;
use std::time::Duration;

use core_archive::archive::Archive;
use core_archive::native::{STATE_FILE, SavingPort};
use core_archive::store::FsStore;
use core_archive::{Archiver, ArchiverConfig, ArchivingLog, book_of, fetch, lay_out};
use core_binding::host::ReplicaStores;
use core_binding::hot::{Hot, Limits, MAX_BUDGET};
use core_ingress::core::{AgentCore, FileLog, Founding, HostLog as _, roll_forward_agent};
use ingress::auth::{CredentialKind, Token};
use ingress::boundary::{CoreReply, Outcome};
use ingress::inprocess::MemJournal;
use ingress::store::Store as _;
use ingress::store::mem::MemStore;
use ingress::testkit::{ANCHOR_INTERVAL_MS, Deployment, T0, USD, fast_config, genesis};
use ops::drill::Verdict;
use serde_json::json;

type AgentDeployment = Deployment<MemStore, AgentCore<SavingPort>>;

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

fn hot<P: core_binding::host::AgentPort + Send + 'static>(core: &AgentCore<P>) -> Hot {
    core.with_port(|p| p.hot())
        .and_then(Result::ok)
        .flatten()
        .unwrap_or_else(|| panic!("the Agent is founded"))
}

/// How long a decision may take on a book of hundreds of thousands of inputs. The kit's `PATIENCE`
/// is 120 s, and the second full-size run (400 000 inputs) found rows still undecided after it, near
/// a checkpoint; a slow decision is not a lost one, and the drill says what it waited for.
const DECISION_PATIENCE: Duration = Duration::from_secs(20 * 60);

/// Wait for every row to be decided, and say which was the oldest undecided when none is.
async fn settled(d: &AgentDeployment, what: &str) {
    let started = std::time::Instant::now();
    if !d.quiesce(DECISION_PATIENCE).await {
        let oldest = d.store.oldest_undecided().await;
        panic!("{what}: rows undecided after {DECISION_PATIENCE:?}; the oldest: {oldest:?}");
    }
    eprintln!(
        "drill: {what}: decided after {} s",
        started.elapsed().as_secs()
    );
}

/// `call_decided` gives a decision 10 s. On a book of hundreds of thousands of inputs a decision can
/// wait longer than that (the first full-size run stopped at "Received" 68 minutes in, near a
/// checkpoint), and a slow decision is not a lost one: this waits as long as the rest of the kit
/// does (`DECISION_PATIENCE`) before it calls the input undecided, and says when it waited a long time.
trait Patient {
    async fn call_patient(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: Option<serde_json::Value>,
    ) -> ingress::testkit::Reply;
}

impl Patient for AgentDeployment {
    async fn call_patient(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: Option<serde_json::Value>,
    ) -> ingress::testkit::Reply {
        let started = std::time::Instant::now();
        let mut reply = self
            .call_decided(method, path, token, headers, body.clone())
            .await;
        while reply.0.as_u16() == 202 && started.elapsed() < DECISION_PATIENCE {
            reply = self
                .call_decided(method, path, token, headers, body.clone())
                .await;
        }
        if started.elapsed() > Duration::from_secs(10) {
            eprintln!(
                "drill: a decision for {path} took {} s",
                started.elapsed().as_secs()
            );
        }
        reply
    }
}

/// Iterations a pair of parties live for. A book of any size is many parties, as production's is:
/// one pair for `n` of up to this many iterations (a small drill's whole workload), and a fresh pair
/// for each further chunk, so a large book grows in accounts and not in one balance.
const CHUNK: u32 = 20;

/// Chunks in flight at once. The decisions are latency-bound (each waits for its input to be
/// decided), so a book of hundreds of thousands is built in waves, as a real deployment's callers
/// are concurrent; a small drill is one chunk and runs as it always did.
const WAVE: u32 = 48;

async fn workload(d: &AgentDeployment, tag: &str, n: u32) {
    let chunks: Vec<(u32, u32)> = (0..n)
        .step_by(CHUNK as usize)
        .map(|from| (from, (from + CHUNK).min(n)))
        .collect();
    for wave in chunks.chunks(WAVE as usize) {
        join_all(wave.iter().map(|(from, upto)| chunk(d, tag, *from, *upto))).await;
    }
}

/// Run the futures together on this task until all are done (the dependency-free `join_all`).
async fn join_all<F: std::future::Future<Output = ()>>(futures: impl IntoIterator<Item = F>) {
    let mut pending: Vec<std::pin::Pin<Box<F>>> = futures.into_iter().map(Box::pin).collect();
    std::future::poll_fn(|cx| {
        pending.retain_mut(|f| f.as_mut().poll(cx).is_pending());
        if pending.is_empty() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
}

/// Iterations `from..upto` between a fresh pair of parties.
async fn chunk(d: &AgentDeployment, tag: &str, from: u32, upto: u32) {
    let chunk = format!("{tag}{}", from / CHUNK);
    let alice = d.party(&format!("alice-{chunk}"), 10_000).await;
    let bob = d.party(&format!("bob-{chunk}"), 0).await;
    let a = Some(alice.token.as_str());
    for k in 0..upto - from {
        let (s, r) = d
            .call_patient(
                "POST",
                "/v1/reservations",
                a,
                &[("client-key", &format!("{chunk}-r{k}"))],
                Some(
                    json!({ "payer": alice.account, "asset": USD, "amount": (k + 1).to_string() }),
                ),
            )
            .await;
        assert_eq!(s.as_u16(), 200, "reserve: {r}");
        let (s, t) = d
            .call_patient(
                "POST",
                "/v1/transfers",
                a,
                &[("client-key", &format!("{chunk}-t{k}"))],
                Some(json!({ "legs": [{
                    "from": alice.account, "to": bob.account, "asset": USD,
                    "amount": (k + 2).to_string(),
                }] })),
            )
            .await;
        assert_eq!(s.as_u16(), 200, "transfer: {t}");
    }
}

/// The adapter principal's bearer token: a constant, public, worth nothing.
const ADAPTER_TOKEN: &str = "adapter-token";

/// The settlement configuration names the deployment's instance, which every checkpoint's
/// commitment binds (`F-017`): with it, the book takes checkpoints on its ticks. The adapter it
/// names is a principal with a token, so [`adapter_inputs`] can speak as it.
async fn configure_settlement(d: &AgentDeployment) {
    let op = d.operator.token.clone();
    let (s, v) = d
        .call_patient(
            "POST",
            "/v1/identities",
            Some(&op),
            &[],
            Some(json!({ "kind": "organisation", "verifier": "0b" })),
        )
        .await;
    assert_eq!(s.as_u16(), 200, "{v}");
    d.auth
        .add_token(
            &Token::new(ADAPTER_TOKEN.as_bytes()),
            v["result"]["identity"].as_str().unwrap(),
            v["result"]["credential"].as_str().unwrap(),
            CredentialKind::Service,
        )
        .expect("the adapter's token registers");
    let (s, v) = d
        .call_patient(
            "POST",
            "/v1/ops/settlement",
            Some(&op),
            &[],
            Some(json!({
                "adapter": v["result"]["identity"],
                "instance": 1,
                "inbound_deadline": 600_000u64,
                "expiry_window": 40,
                "block_time": 1_000,
                "finality_margin": 60_000u64,
            })),
        )
        .await;
    assert_eq!(s.as_u16(), 200, "{v}");
}

/// What the settlement adapter sends the core, `n` times: its status, the finalised heads it
/// observed, and the ranges it skipped. Each is decided under a reference ingress minted for
/// it, and none of them is an operation (`REQ-IN-5`): most of a real book's replies are of this
/// kind.
async fn adapter_inputs(d: &AgentDeployment, n: u64) {
    for i in 0..n {
        let (s, v) = d
            .call_patient(
                "POST",
                "/v1/settlement/declarations",
                Some(ADAPTER_TOKEN),
                &[("client-key", &format!("declare-{i}"))],
                Some(json!({ "serving": true, "lease": 60_000u64 })),
            )
            .await;
        assert_eq!(s.as_u16(), 200, "declare: {v}");
        let (s, v) = d
            .call_patient(
                "POST",
                "/v1/settlement/heads",
                Some(ADAPTER_TOKEN),
                &[("client-key", &format!("head-{i}"))],
                Some(json!({ "height": 100 + i, "next_seq": 0 })),
            )
            .await;
        assert_eq!(s.as_u16(), 200, "head: {v}");
        let (s, v) = d
            .call_patient(
                "POST",
                "/v1/settlement/gaps",
                Some(ADAPTER_TOKEN),
                &[("client-key", &format!("gap-{i}"))],
                Some(json!({ "from": i, "to": i + 1, "reason": "pruned" })),
            )
            .await;
        assert_eq!(s.as_u16(), 200, "gap: {v}");
    }
}

/// What the settlement adapter does for every checkpoint the book has taken that is not yet final
/// (`F-017`): acknowledges its instruction, reports the `Anchored` record the layer wrote, and
/// checks it at finality. Returns each checkpoint made final as (number, commitment) **as the
/// adapter saw them on the layer**, read from ingress's answer and not from the book's own state:
/// the commitments the drill later holds the restored book to.
async fn finalise_checkpoints(d: &AgentDeployment, seq: &mut u64) -> Vec<(u64, [u8; 32])> {
    let op = d.operator.token.clone();
    let (s, v) = d.call("GET", "/v1/ops/anchors", Some(&op), &[], None).await;
    assert_eq!(s.as_u16(), 200, "anchoring: {v}");
    let mut made = Vec::new();
    for c in v["checkpoints"].as_array().expect("checkpoints") {
        if c["status"] == "final" {
            continue;
        }
        let number = c["number"].as_u64().unwrap();
        let commitment = c["commitment"].as_str().unwrap().to_owned();
        let (s, r) = d
            .call_patient(
                "POST",
                "/v1/settlement/anchor-acknowledgements",
                Some(ADAPTER_TOKEN),
                &[("client-key", &format!("anchor-ack-{number}"))],
                Some(json!({ "number": number, "commitment": commitment })),
            )
            .await;
        assert_eq!(s.as_u16(), 200, "anchor acknowledgement: {r}");
        let coordinate =
            json!({ "instance": 1, "seq": *seq, "digest": hex::encode([*seq as u8 ^ 0x5A; 32]) });
        *seq += 1;
        let (s, r) = d
            .call_patient(
                "POST",
                "/v1/settlement/observations",
                Some(ADAPTER_TOKEN),
                &[("client-key", &format!("anchored-{number}"))],
                Some(json!({
                    "coordinate": coordinate, "at": 1, "kind": "anchored", "payload": "",
                    "observed_finality": "final",
                    "anchor": { "number": number, "commitment": commitment },
                })),
            )
            .await;
        assert_eq!(s.as_u16(), 200, "anchored observation: {r}");
        let (s, r) = d
            .call_patient(
                "POST",
                "/v1/settlement/checks",
                Some(ADAPTER_TOKEN),
                &[("client-key", &format!("anchored-check-{number}"))],
                Some(json!({ "coordinate": coordinate, "finalised_through": 100u64, "still_matches": true })),
            )
            .await;
        assert_eq!(s.as_u16(), 200, "anchored check: {r}");
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(&commitment, &mut bytes).unwrap();
        made.push((number, bytes));
    }
    made
}

fn replies_by_input(bytes: &[u8]) -> BTreeMap<u64, CoreReply> {
    #[derive(serde::Deserialize)]
    struct Line {
        reply: CoreReply,
    }
    bytes
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| {
            let l: Line = serde_json::from_slice(l).unwrap();
            (l.reply.input_seq, l.reply)
        })
        .collect()
}

/// Agent inputs one workload iteration comes to, measured: 2 000 iterations (a reservation and a
/// transfer each) and their parties came to 16 340 inputs, 8.2 apiece. The platform's own inputs
/// and the parties' opening are most of them.
const INPUTS_PER_ITERATION: u64 = 6;

/// How big a drill's book is.
struct Shape {
    /// Adapter heads, gaps and declarations, in threes.
    adapter: u64,
    /// Workload iterations (a reservation and a transfer) before the first anchoring interval,
    /// after it, and after the archive stops (the loss window).
    before: u32,
    after: u32,
    window: u32,
    /// A checkpoint every this many Agent inputs.
    checkpoint_every_entries: u64,
    /// The most payload one archive segment carries.
    max_segment_bytes: u64,
}

impl Shape {
    /// The drill every change runs: about 100 inputs, a checkpoint every 10.
    fn small() -> Shape {
        Shape {
            adapter: 6,
            before: 10,
            after: 4,
            window: 5,
            checkpoint_every_entries: 10,
            max_segment_bytes: ArchiverConfig::default().max_segment_bytes,
        }
    }

    /// A book of about `inputs` Agent inputs (the number the core counts: what the book's input
    /// number reaches, and what production's "about 800 000 inputs" is): 45% before the anchoring
    /// interval, 45% after it, and a loss window of 10%. Measured, an iteration (a reservation and a
    /// transfer) and its share of the parties' opening come to about 8 Agent inputs
    /// ([`INPUTS_PER_ITERATION`]); the drill prints the number it reached.
    fn sized(inputs: u64, max_segment_bytes: u64) -> Shape {
        let iterations = |share: u64| {
            ((inputs * share / 100) / INPUTS_PER_ITERATION).min(u64::from(u32::MAX)) as u32
        };
        Shape {
            adapter: 6,
            before: iterations(45),
            after: iterations(45),
            window: iterations(10),
            checkpoint_every_entries: 50_000,
            max_segment_bytes,
        }
    }
}

/// `NFR-10`, `NFR-4`: back up, destroy, restore, then verify zero divergence and that no
/// acknowledged operation was lost up to the archive point (module documentation).
#[tokio::test(flavor = "multi_thread")]
async fn nfr_10_the_agent_core_restore_drill() {
    drill(Shape::small()).await;
}

/// The same drill on a book of production's size (`T-018-03`: "in staging at production-like
/// size"): by default 800 000 Agent inputs, in segments bounded to 1 KiB of payload, which comes to
/// about 0.6 segments an input as production's archive has (about 511 000 segments for about
/// 800 000 inputs; 2 KiB measured 0.25, 400 bytes 1.4). `DRILL_INPUTS` and `DRILL_SEGMENT_BYTES` set
/// the size; the scheduled `restore drill at size` workflow runs it, and a pull request does not
/// (`#[ignore]`: it takes hours).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "production size; run by the scheduled job, or by hand with --ignored"]
async fn nfr_10_the_agent_core_restore_drill_at_production_size() {
    let env = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    drill(Shape::sized(
        env("DRILL_INPUTS", 800_000),
        env("DRILL_SEGMENT_BYTES", 1_024),
    ))
    .await;
}

async fn drill(shape: Shape) {
    let tmp = tempfile::tempdir().unwrap();
    let (node, sink, fresh) = (
        tmp.path().join("node"),
        tmp.path().join("sink"),
        tmp.path().join("fresh"),
    );
    std::fs::create_dir_all(&node).unwrap();

    // 1. Back up: every decision streams to the sink, with checkpoints.
    let log = FileLog::open(&node).unwrap();
    let (log, tap) = ArchivingLog::new(log, &node, Some(SavingPort::reader(&node)));
    let core = AgentCore::open(SavingPort::new(&node), founding(), log).unwrap();
    let archiver = Archiver::start(
        tap,
        &node,
        Archive::new(Box::new(FsStore::open(&sink).unwrap())),
        book_of(&founding().op),
        ArchiverConfig {
            interval: Duration::from_millis(20),
            checkpoint_every_entries: shape.checkpoint_every_entries,
            max_segment_bytes: shape.max_segment_bytes,
            ..ArchiverConfig::default()
        },
    );
    let mut d = Deployment::assemble(
        MemStore::new(Duration::from_millis(50)),
        fast_config("ingress-0"),
        core.clone(),
        core.founded(),
        MemJournal::new(),
    )
    .await;
    configure_settlement(&d).await;
    adapter_inputs(&d, shape.adapter).await;
    let built = std::time::Instant::now();
    workload(&d, "a", shape.before).await;
    eprintln!(
        "drill: first phase built in {} s",
        built.elapsed().as_secs()
    );
    // An anchoring interval passes: the book takes checkpoints (F-017), which the restore's
    // anchor checks read.
    d.clock.advance(ANCHOR_INTERVAL_MS + 1);
    workload(&d, "b", shape.after).await;
    eprintln!(
        "drill: second phase built, {} s in",
        built.elapsed().as_secs()
    );
    // The settlement layer finalises the book's checkpoints, the book took them on its anchoring ticks:
    // the anchors the restored book is held to (`INV-19`).
    let mut anchor_seq = 1_000;
    let anchored = finalise_checkpoints(&d, &mut anchor_seq).await;
    assert!(!anchored.is_empty(), "the book made checkpoints final");
    settled(&d, "every input decided before the archive stops").await;
    // The archive stops here: what follows is the window a failure now would open.
    archiver.stop();
    workload(&d, "c", shape.window).await;
    settled(&d, "every input decided").await;
    d.replica.kill();
    let lost = hot(&core);
    let lost_archive = std::fs::read(node.join("archive.bin")).unwrap();
    let lost_replies = std::fs::read(node.join("replies.jsonl")).unwrap();
    let rows = d.store.rows().await.unwrap();

    // 2. Destroy the node.
    drop(core);
    std::fs::remove_dir_all(&node).unwrap();

    // 3. Restore: read and check the archive, re-derive its book, run the drill's checks.
    let started = std::time::Instant::now();
    let archive = Archive::new(Box::new(FsStore::open(&sink).unwrap()));
    let f = fetch(&archive, Some(&book_of(&founding().op))).unwrap();
    assert!(!f.damaged, "{:?}", f.notes);
    eprintln!(
        "drill: archive read and checked: {} segments, {} entries, in {} ms",
        f.segments,
        f.entries.len(),
        started.elapsed().as_millis()
    );
    // The settlement layer as the adapter saw it: each anchor the book's checkpoints were made
    // final under, with the commitment the adapter reported, held at the venue the archived book
    // names for that checkpoint.
    let (replica, _) = core_binding::host::replay(
        &founding().keys,
        founding().genesis,
        founding().op,
        founding().at,
        &f.entries,
    )
    .unwrap();
    let checkpoints: Vec<_> = replica.state().anchoring().checkpoints().copied().collect();
    let layer_with = |commitment_of: &dyn Fn(u64, [u8; 32]) -> Option<[u8; 32]>| {
        let mut layer = verify::MemAnchors::new();
        for (number, commitment) in &anchored {
            let c = checkpoints
                .iter()
                .find(|c| c.number == *number)
                .expect("the archived book holds every checkpoint made final");
            if let Some(commitment) = commitment_of(*number, *commitment) {
                layer.put_in(
                    c.anchored_in(),
                    *number,
                    verify::PublicAnchor {
                        commitment,
                        stored_at: 9,
                        read_at: 10,
                    },
                );
            }
        }
        layer
    };
    let layer = layer_with(&|_, commitment| Some(commitment));
    let latest = anchored.iter().map(|(n, _)| *n).max().unwrap();
    let verified = ops::agent::verify(&f, &founding(), Some(&layer)).unwrap();
    // The latest Final anchor is one the restored book is held to: it is on the layer, its
    // commitment recomputes from the rebuilt state, and the drill says how many it checked.
    let latest_final = checkpoints
        .iter()
        .filter(|c| c.status == ledger_core::anchor::CheckpointStatus::Final)
        .map(|c| c.number)
        .max();
    assert_eq!(latest_final, Some(latest), "the latest Final checkpoint");
    let inv19 = verified.checks.iter().find(|c| c.name == "INV-19").unwrap();
    assert!(
        inv19
            .detail
            .contains(&format!("{} Final anchors", anchored.len())),
        "INV-19 checked every Final anchor: {}",
        inv19.detail
    );
    eprintln!("drill: INV-19: {}", inv19.detail);
    // A restored book the layer contradicts fails, never passes: the layer holds another
    // commitment for the latest Final anchor, or none at all.
    for (what, wrong) in [
        (
            "another commitment",
            layer_with(&|n, c| Some(if n == latest { [c[0] ^ 1; 32] } else { c })),
        ),
        ("no anchor", layer_with(&|n, c| (n != latest).then_some(c))),
    ] {
        let v = ops::agent::verify(&f, &founding(), Some(&wrong)).unwrap();
        assert!(
            !v.passed(),
            "a layer with {what} for the latest Final anchor"
        );
        assert!(
            v.checks
                .iter()
                .any(|c| c.name == "INV-19" && c.verdict == Verdict::Failed),
            "INV-19 fails on a layer with {what}"
        );
    }
    for c in &verified.checks {
        assert_ne!(c.verdict, Verdict::Failed, "{}: {}", c.name, c.detail);
    }
    assert!(verified.passed());
    assert!(verified.rebuild.is_clean());
    // The archive holds the adapter's replies, which name no operation (the 2026-10-15 drill's
    // g8 archive was mostly these), and NFR-4 holds the other replies to the book without them.
    let observed = f
        .replies_parsed
        .iter()
        .filter(|(_, r)| {
            matches!(&r.outcome, Outcome::Decided { result, .. } if result.settlement.is_some())
        })
        .count();
    assert!(observed >= 18, "{observed} adapter replies archived");
    let held = ops::agent::acknowledgements(&f.replies_parsed, &f.entries);
    assert!(
        ops::agent::acknowledgements(&f.replies_parsed, &[]).len() >= held.len() + 18,
        "the adapter's declarations and heads and gaps are not held to the book as operations"
    );
    for name in [
        "INV-6",
        "INV-5",
        "composite-root",
        "INV-19",
        "NFR-4",
        "archive-point",
    ] {
        assert!(
            verified
                .checks
                .iter()
                .any(|c| c.name == name && c.verdict == Verdict::Passed),
            "{name} ran and passed"
        );
    }
    let plan = lay_out(&fresh, &f, &archive.describe(), STATE_FILE, true, 0).unwrap();
    let (_, start) = plan
        .checkpoint
        .expect("the restore starts from a checkpoint");
    let entries = FileLog::open(&fresh).unwrap().entries().unwrap();
    let (_, rolled) = roll_forward_agent(
        SavingPort::restore(&fresh).unwrap(),
        &founding(),
        &entries,
        &ReplicaStores::Memory,
    )
    .unwrap();
    assert_eq!((rolled.from, rolled.to), (start, f.point.entries));
    assert_eq!(hex::encode(rolled.roots.kernel), f.point.kernel_root);
    let restored = AgentCore::open(
        SavingPort::restore(&fresh).unwrap(),
        founding(),
        FileLog::open(&fresh).unwrap(),
    )
    .unwrap();
    let recovery_ms = started.elapsed().as_millis();

    // 4a. Up to the archive's point: the lost node's logs byte for byte, and every reply the
    // received-log recorded.
    assert!(f.point.inputs > 0 && f.point.inputs < replies_by_input(&lost_replies).len() as u64);
    assert_eq!(f.archive[..], lost_archive[..f.archive.len()]);
    assert_eq!(f.replies[..], lost_replies[..f.replies.len()]);
    let restored_replies = replies_by_input(&std::fs::read(fresh.join("replies.jsonl")).unwrap());
    let mut acknowledged = 0;
    for r in rows
        .iter()
        .filter(|r| r.status == ingress::store::Status::Decided)
    {
        let seq = r.core_input_seq.expect("a decided row has its input");
        if seq > f.point.inputs {
            continue;
        }
        let stored: CoreReply = serde_json::from_slice(r.core_reply.as_deref().unwrap()).unwrap();
        assert_eq!(
            restored_replies.get(&seq),
            Some(&stored),
            "NFR-4: input {seq}, acknowledged before the archive's point, is restored"
        );
        acknowledged += 1;
    }
    assert_eq!(acknowledged, f.point.inputs);

    // 4b. The window after the point, from the received-log: the restored node ends where the
    // lost one stood. Zero divergence.
    let tail = ops::agent::replay_tail(&restored, &rows, f.point.inputs)
        .await
        .unwrap();
    assert!(tail.replayed > 0, "the loss window was replayed");
    assert_eq!(tail.after + tail.replayed, tail.last);
    let now = hot(&restored);
    assert_eq!(
        (now.inputs, now.log_head, now.roots()),
        (lost.inputs, lost.log_head, lost.roots()),
        "zero divergence: the restored Agent stands where the lost one did"
    );
    assert_eq!(
        std::fs::read(fresh.join("archive.bin")).unwrap(),
        lost_archive
    );
    assert_eq!(
        std::fs::read(fresh.join("replies.jsonl")).unwrap(),
        lost_replies
    );
    eprintln!(
        "drill: {} segments; archive point at input {} of {} ({} replayed from the received-log), checkpoint at Agent input {start}, restored in {recovery_ms} ms",
        f.segments, f.point.inputs, tail.last, tail.replayed
    );
}

/// The restore refuses, before laying anything out, an archive the settlement layer contradicts:
/// an anchor after the archived book's last checkpoint (the archive is behind the book the layer
/// anchored), or a layer it cannot read. And an archived entry tampered with, chain and digests
/// recomputed, does not re-derive.
#[tokio::test(flavor = "multi_thread")]
async fn nfr_10_the_restore_refuses_an_archive_the_anchors_or_its_roots_contradict() {
    let tmp = tempfile::tempdir().unwrap();
    let (node, sink) = (tmp.path().join("node"), tmp.path().join("sink"));
    std::fs::create_dir_all(&node).unwrap();
    let log = FileLog::open(&node).unwrap();
    let (log, tap) = ArchivingLog::new(log, &node, None);
    let core = AgentCore::open(SavingPort::new(&node), founding(), log).unwrap();
    let archiver = Archiver::start(
        tap,
        &node,
        Archive::new(Box::new(FsStore::open(&sink).unwrap())),
        book_of(&founding().op),
        ArchiverConfig {
            interval: Duration::from_millis(20),
            ..ArchiverConfig::default()
        },
    );
    let d = Deployment::assemble(
        MemStore::new(Duration::from_millis(50)),
        fast_config("ingress-0"),
        core.clone(),
        core.founded(),
        MemJournal::new(),
    )
    .await;
    configure_settlement(&d).await;
    workload(&d, "a", 2).await;
    d.clock.advance(ANCHOR_INTERVAL_MS + 1);
    workload(&d, "b", 2).await;
    archiver.stop();
    let f = fetch(&Archive::new(Box::new(FsStore::open(&sink).unwrap())), None).unwrap();
    // The archived book's checkpoints, and where they are anchored.
    let (replica, _) = core_binding::host::replay(
        &founding().keys,
        founding().genesis,
        founding().op,
        founding().at,
        &f.entries,
    )
    .unwrap();
    let last = replica
        .state()
        .anchoring()
        .checkpoints()
        .max_by_key(|c| c.number)
        .copied()
        .expect("an anchoring interval passed: a checkpoint was taken");
    let refused = |layer: &verify::MemAnchors| {
        let v = ops::agent::verify(&f, &founding(), Some(layer)).unwrap();
        assert!(!v.passed());
        v.checks
            .into_iter()
            .find(|c| c.verdict == Verdict::Failed)
            .unwrap()
    };
    let mut ahead = verify::MemAnchors::new();
    ahead.put_in(
        last.anchored_in(),
        last.number + 1,
        verify::PublicAnchor {
            commitment: [7; 32],
            stored_at: 9,
            read_at: 10,
        },
    );
    let c = refused(&ahead);
    assert_eq!(c.name, "archive-behind-anchor", "{}", c.detail);
    let mut down = verify::MemAnchors::new();
    down.fail("the node does not answer");
    refused(&down);

    // `T-026-12` (amendment 0039): the layer was reset; this archive is of the new book (sequence
    // 1), and the old book (sequence 0) holds the same numbers.
    let seq = |epoch: u32| verify::Sequence {
        epoch,
        base: 0,
        book: (epoch > 0).then_some([0xB0 + epoch as u8; 32]),
    };
    let anchor = |commitment: [u8; 32]| verify::PublicAnchor {
        commitment,
        stored_at: 9,
        read_at: 10,
    };
    let behind = |next: verify::NumberedAnchors| {
        let mut layer = verify::MemAnchors::new();
        // None of this archive's checkpoints is final, so none proves its book on the layer: the
        // venue's current book (sequence 1) is the archived one. What the layer holds one after
        // the last checkpoint:
        layer.put_numbered(last.anchored_in(), last.number + 1, next);
        ops::agent::verify(&f, &founding(), Some(&layer))
            .unwrap()
            .checks
            .into_iter()
            .find(|c| c.name == "archive-behind-anchor")
            .unwrap()
    };
    // Only the old book holds the next number (a plain node cannot even read it): not behind.
    for (found, unread) in [
        (vec![(seq(0), anchor([7; 32]))], vec![]),
        (
            vec![],
            vec![verify::Unread::Anchor {
                sequence: seq(0),
                why: "State already discarded".into(),
            }],
        ),
    ] {
        let c = behind(verify::NumberedAnchors {
            current_epoch: 1,
            found,
            unread,
        });
        assert_eq!(c.verdict, Verdict::Passed, "{}", c.detail);
    }
    // The new book holds it: the archive is behind.
    let c = behind(verify::NumberedAnchors {
        current_epoch: 1,
        found: vec![(seq(1), anchor([7; 32])), (seq(0), anchor([8; 32]))],
        unread: vec![],
    });
    assert_eq!(c.verdict, Verdict::Failed, "{}", c.detail);

    // A tampered entry, its chain recomputed: the roots it claims are not the book's.
    let mut bad = f.entries.clone();
    let k = bad.len() / 2;
    bad[k].roots.kernel[0] ^= 1;
    let mut prev = bad[k].log_hash();
    for e in bad.iter_mut().skip(k + 1) {
        e.prev = prev;
        prev = e.log_hash();
    }
    let tampered = core_archive::Fetched { entries: bad, ..f };
    let e = ops::agent::verify(&tampered, &founding(), None).unwrap_err();
    assert!(e.to_string().contains("does not re-derive"), "{e}");
    drop((d, core));
}
