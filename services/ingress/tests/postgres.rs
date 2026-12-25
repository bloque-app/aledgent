// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The PostgreSQL received-log (`T-009-02`, `T-009-03`, `T-009-06`), against a real server in a
//! container (testcontainers; Docker on the CI runner).
//!
//! Without Docker these tests say so and pass, except under CI (`CI` set), where a missing Docker
//! fails them: the proposal's store must be exercised on every change.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use ingress::boundary::{Core, InputKey};
use ingress::config::{Profile, SyncStandby};
use ingress::store::mem::MemStore;
use ingress::store::pg::{PgOptions, PgStore};
use ingress::store::{
    Answering, Appended, Attempt, DecidedRow, DoorError, HoldAppend, HoldKind, HoldRefusal,
    HoldRefused, HoldsClosed, HoldsDoor, HoldsLearnt, InputKind, NewRow, OpenHold,
    REFUSALS_PERIOD_MS, Recipient, RowCaller, SUBMISSION, Status, Store, SubmissionsLogged,
    UNSUBMITTED_ANSWER_MS,
};
use ingress::testkit::{Deployment, T0, USD, call, fast_config};
use ingress::wire::PassThrough;
use ledger_core::lifecycle::keys::Surface;
use serde_json::json;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::{ContainerAsync, ContainerRequest, ImageExt as _};

/// The PostgreSQL the tests start: `ALEDGENT_TEST_PG_TAG`, a tag of the official image, or 11.
fn image() -> ContainerRequest<Postgres> {
    let tag = std::env::var("ALEDGENT_TEST_PG_TAG").unwrap_or_else(|_| "11-alpine".into());
    Postgres::default().with_tag(tag)
}

async fn server() -> Option<(Option<ContainerAsync<Postgres>>, String)> {
    // A local server instead of a container, for a developer without Docker.
    if let Ok(url) = std::env::var("INGRESS_TEST_PG_URL") {
        return Some((None, url));
    }
    match image().start().await {
        Ok(c) => {
            let port = c.get_host_port_ipv4(5432).await.ok()?;
            let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
            Some((Some(c), url))
        }
        Err(e) => {
            assert!(
                std::env::var_os("CI").is_none(),
                "Docker is required under CI: {e}"
            );
            eprintln!("skipped: no Docker ({e})");
            None
        }
    }
}

async fn store(url: &str) -> PgStore {
    PgStore::connect(PgOptions {
        url: url.to_owned(),
        sealing_key: [7; 32],
        require_sync_standby: SyncStandby::NotRequired,
        profile: Profile::Development,
        pool_size: 8,
    })
    .await
    .expect("the store connects")
}

fn command(n: u8, principal: &str, key: &str, reserves: bool) -> NewRow {
    NewRow {
        op_ref: InputKey([n; 16]),
        kind: InputKind::Command,
        caller: Some(RowCaller {
            principal: principal.into(),
            credential: "c".into(),
            on_behalf_of: None,
        }),
        surface: Surface::Command,
        client_key: Some(key.into()),
        key_domain: Some(principal.into()),
        key_derived: false,
        body_digest: [n; 32],
        body: b"{}".to_vec(),
        pass_through: None,
        reserves,
        overtakes: false,
        synchronous: reserves,
        received_at: 1_000 + u64::from(n),
        arrived_at: Some(999 + u64::from(n)),
    }
}

/// `T-037-04` (`REQ-RT-20`, amendment 0035) against the real column and ordering: a row that
/// overtakes goes before reservations and the rest, after the rows already in flight (given a feed
/// sequence), and the flag survives a round trip through the table.
#[tokio::test(flavor = "multi_thread")]
async fn t_037_04_a_row_that_overtakes_is_read_first_by_the_forwarder() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let s = store(&url).await;
    for (n, reserves, overtakes) in [
        (1, false, false),
        (2, true, false),
        (3, false, false),
        (4, false, true),
        (5, false, true),
    ] {
        let mut r = command(n, "alice", &format!("k{n}"), reserves);
        r.overtakes = overtakes;
        let Appended::New(stored) = s.append(r).await.unwrap() else {
            panic!("a new row");
        };
        assert_eq!(stored.new.overtakes, overtakes);
    }
    let refs = |rows: Vec<ingress::store::Row>| {
        rows.into_iter()
            .map(|r| r.new.op_ref.0[0])
            .collect::<Vec<_>>()
    };
    assert_eq!(
        refs(s.next_undecided_batch(10).await.unwrap()),
        vec![4, 5, 2, 1, 3]
    );
    assert_eq!(
        s.next_undecided().await.unwrap().unwrap().new.op_ref,
        InputKey([4; 16])
    );
    assert!(
        s.get(InputKey([4; 16]))
            .await
            .unwrap()
            .unwrap()
            .new
            .overtakes
    );
    assert!(
        !s.get(InputKey([2; 16]))
            .await
            .unwrap()
            .unwrap()
            .new
            .overtakes
    );
}

/// `T-009-02`: dedup on (principal, surface, client key), commit settings, the forwarder's
/// order, decisions recorded once per core input number, delivery attempts, sealed secrets.
#[tokio::test(flavor = "multi_thread")]
async fn t_009_02_the_postgres_received_log_keeps_its_rules() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let s = store(&url).await;
    // Every connection commits synchronously; a second connect migrates nothing twice.
    let (commit, _) = s.commit_settings().await.unwrap();
    assert_eq!(commit, "on");
    let again = store(&url).await;
    // A repeat of a client key returns the first row.
    let Appended::New(first) = s.append(command(1, "alice", "k", false)).await.unwrap() else {
        panic!("a new row");
    };
    let Appended::Existing(same) = again.append(command(2, "alice", "k", false)).await.unwrap()
    else {
        panic!("the client key is taken");
    };
    assert_eq!(same, first);
    assert!(matches!(
        s.append(command(3, "bob", "k", false)).await.unwrap(),
        Appended::New(_)
    ));
    assert!(matches!(
        s.append(command(4, "alice", "r", true)).await.unwrap(),
        Appended::New(_)
    ));
    // Reservations first, then arrival order.
    assert_eq!(
        s.next_undecided().await.unwrap().unwrap().new.op_ref,
        InputKey([4; 16])
    );
    // T-031-04: a batch in the same order, bounded.
    let refs = |rows: Vec<ingress::store::Row>| {
        rows.into_iter()
            .map(|r| r.new.op_ref.0[0])
            .collect::<Vec<_>>()
    };
    assert_eq!(
        refs(s.next_undecided_batch(10).await.unwrap()),
        vec![4, 1, 3]
    );
    assert_eq!(refs(s.next_undecided_batch(2).await.unwrap()), vec![4, 1]);
    // Forwarded once: the forward time is fixed on the first attempt.
    let f1 = s.mark_forwarded(InputKey([1; 16]), 50).await.unwrap();
    let f2 = s.mark_forwarded(InputKey([1; 16]), 99).await.unwrap();
    assert_eq!((f1.forwarded_at, f2.forwarded_at), (Some(50), Some(50)));
    assert_eq!(f2.status, Status::Forwarded);
    // Decided once; one core input number, one row.
    s.mark_decided(InputKey([1; 16]), 1, b"r".to_vec(), 60)
        .await
        .unwrap();
    s.mark_decided(InputKey([1; 16]), 9, b"x".to_vec(), 61)
        .await
        .unwrap();
    let d = s.get(InputKey([1; 16])).await.unwrap().unwrap();
    assert_eq!(
        (d.core_input_seq, d.core_reply.as_deref()),
        (Some(1), Some(&b"r"[..]))
    );
    assert!(
        s.mark_decided(InputKey([3; 16]), 1, b"y".to_vec(), 62)
            .await
            .is_err()
    );
    assert_eq!(s.oldest_undecided().await.unwrap(), Some(1_003));
    // T-009-16: the key's domain, not its principal, is what is unique. Two principals of one
    // integrating party share it: the second gets the first's row (and ingress refuses it, its
    // digest naming another principal). Ties are kept once, for good.
    let mut carol = command(20, "carol", "k2", false);
    carol.key_domain = Some(ingress::store::party_domain("x"));
    let mut dave = command(21, "dave", "k2", false);
    dave.key_domain = Some(ingress::store::party_domain("x"));
    let Appended::New(c) = s.append(carol).await.unwrap() else {
        panic!("a new row");
    };
    let Appended::Existing(d2) = s.append(dave).await.unwrap() else {
        panic!("the party's key is taken");
    };
    assert_eq!(d2, c);
    assert_eq!(
        s.find(&ingress::store::party_domain("x"), Surface::Command, "k2")
            .await
            .unwrap(),
        Some(c)
    );
    assert_eq!(s.tie_of("dave").await.unwrap(), None);
    s.put_tie("dave", "x").await.unwrap();
    s.put_tie("dave", "y").await.unwrap();
    assert_eq!(again.tie_of("dave").await.unwrap(), Some("x".into()));
    // Pending ticks and deliveries.
    assert!(!s.tick_pending().await.unwrap());
    let mut tick = command(5, "", "", false);
    tick.kind = InputKind::Tick;
    tick.caller = None;
    tick.client_key = None;
    tick.key_domain = None;
    s.append(tick).await.unwrap();
    assert!(s.tick_pending().await.unwrap());
    let mut delivery = command(6, "", "", false);
    delivery.kind = InputKind::Delivery;
    delivery.caller = None;
    delivery.client_key = Some("n1".into());
    delivery.key_domain = None;
    s.append(delivery).await.unwrap();
    assert!(s.delivery_pending("n1").await.unwrap());
    assert!(!s.delivery_pending("n2").await.unwrap());
    // Attempts, and the latest.
    for (at, next_at) in [(10, 20), (30, 70)] {
        s.record_attempt(Attempt {
            notification: "n1".into(),
            at,
            outcome: "503".into(),
            next_at,
        })
        .await
        .unwrap();
    }
    assert_eq!(s.attempts("n1").await.unwrap(), 2);
    assert_eq!(s.last_attempt("n1").await.unwrap().unwrap().next_at, 70);
    // Secrets are sealed at rest and open again.
    s.put_recipient(Recipient {
        principal: "alice".into(),
        endpoint: "https://a.example/hook".into(),
        secret: Some(b"plain-secret".to_vec()),
    })
    .await
    .unwrap();
    let r = again.recipient("alice").await.unwrap().unwrap();
    assert_eq!(r.secret.as_deref(), Some(&b"plain-secret"[..]));
    let (client, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let raw: Vec<u8> = client
        .query_one(
            "SELECT secret_sealed FROM recipient WHERE principal = 'alice'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(!raw.windows(12).any(|w| w == b"plain-secret"));
    // A store that requires a synchronous standby refuses to start without one.
    assert!(
        PgStore::connect(PgOptions {
            url: url.clone(),
            sealing_key: [7; 32],
            require_sync_standby: SyncStandby::Required,
            profile: Profile::Development,
            pool_size: 1,
        })
        .await
        .is_err()
    );
    // F-031 (stress finding F13): a batch's marks, one statement each, in the order asked; a
    // row is forwarded and decided once.
    for n in [30u8, 31] {
        s.append(command(n, "erin", &format!("k{n}"), false))
            .await
            .unwrap();
    }
    let both = [InputKey([31; 16]), InputKey([30; 16])];
    let rows = s.mark_forwarded_many(&both, 80).await.unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| (r.new.op_ref.0[0], r.status, r.forwarded_at))
            .collect::<Vec<_>>(),
        vec![
            (31, Status::Forwarded, Some(80)),
            (30, Status::Forwarded, Some(80))
        ]
    );
    let again_rows = s.mark_forwarded_many(&both, 99).await.unwrap();
    assert!(again_rows.iter().all(|r| r.forwarded_at == Some(80)));
    let decided = |op_ref, input_seq, reply: &[u8]| DecidedRow {
        op_ref,
        input_seq,
        reply: reply.to_vec(),
        completes: false,
    };
    s.mark_decided_many(
        &[decided(both[0], 40, b"a"), decided(both[1], 41, b"b")],
        81,
    )
    .await
    .unwrap();
    s.mark_decided_many(&[decided(both[0], 50, b"z")], 82)
        .await
        .unwrap();
    let d31 = s.get(both[0]).await.unwrap().unwrap();
    let d30 = s.get(both[1]).await.unwrap().unwrap();
    assert_eq!(
        (d31.status, d31.core_input_seq, d31.core_reply.as_deref()),
        (Status::Decided, Some(40), Some(&b"a"[..]))
    );
    assert_eq!(
        (d30.core_input_seq, d30.core_reply.as_deref()),
        (Some(41), Some(&b"b"[..]))
    );
}

/// `T-009-14`: `rds-multi-az` trusts an RDS instance's Multi-AZ setting, and so starts only on an
/// RDS instance: a plain PostgreSQL server, which defines no `rds.*` parameter, is refused.
#[tokio::test(flavor = "multi_thread")]
async fn t_009_14_rds_multi_az_is_refused_on_a_server_that_is_not_rds() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let refused = PgStore::connect(PgOptions {
        url: url.clone(),
        sealing_key: [7; 32],
        require_sync_standby: SyncStandby::RdsMultiAz,
        profile: Profile::Development,
        pool_size: 1,
    })
    .await;
    let Err(e) = refused else {
        panic!("rds-multi-az started on a server that is not RDS")
    };
    assert!(e.0.contains("not an Amazon RDS instance"), "{}", e.0);
    // The same server without TLS: refused in production before it is reached.
    let Err(e) = PgStore::connect(PgOptions {
        url,
        sealing_key: [7; 32],
        require_sync_standby: SyncStandby::NotRequired,
        profile: Profile::Production,
        pool_size: 1,
    })
    .await
    else {
        panic!("a production store without TLS started")
    };
    assert!(e.0.contains("sslmode=require"), "{}", e.0);
}

/// `T-009-06` on PostgreSQL: one leader at a time; a leader whose connection dies is replaced
/// at the next attempt.
#[tokio::test(flavor = "multi_thread")]
async fn t_009_06_one_leader_and_a_dead_leader_is_replaced() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let a = store(&url).await;
    let b = store(&url).await;
    assert!(a.try_lead("a").await.unwrap());
    assert!(a.try_lead("a").await.unwrap(), "renewed");
    assert!(!b.try_lead("b").await.unwrap());
    drop(a);
    let until = Instant::now() + Duration::from_secs(5);
    while !b.try_lead("b").await.unwrap() {
        assert!(
            Instant::now() < until,
            "the lock is released with the connection"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `T-038-03` on PostgreSQL (`DEC-27` (d)): one holder of the book's feed lease at a time, on the
/// database's clock; the epoch rises on a change of holder, never on a renewal; a stale holder's
/// mark is fenced and marks nothing; sequences are gapless and kept by a resend, and the rows in
/// flight come back first. The verifier copy keeps and forgets (`T-038-10`). The roster lists the
/// live instances (`T-038-21`).
#[tokio::test(flavor = "multi_thread")]
async fn t_038_03_the_feed_lease_on_postgres() {
    use ingress::feed::BOOK;
    let Some((_pg, url)) = server().await else {
        return;
    };
    let a = store(&url).await;
    let b = store(&url).await;
    let long = Duration::from_secs(60);
    assert_eq!(a.try_feed(BOOK, "a", long).await.unwrap(), Some(1));
    assert_eq!(
        a.try_feed(BOOK, "a", long).await.unwrap(),
        Some(1),
        "renewed"
    );
    assert_eq!(b.try_feed(BOOK, "b", long).await.unwrap(), None);
    assert!(b.feed_live(BOOK).await.unwrap());
    let mut keys = Vec::new();
    for n in 1..=4u8 {
        let row = command(n, "did:aledgent:id:feed", &format!("f-{n}"), n % 2 == 0);
        keys.push(row.op_ref);
        a.append(row).await.unwrap();
    }
    let seqs = |rows: &[ingress::store::Row]| rows.iter().map(|r| r.feed_seq).collect::<Vec<_>>();
    let fed = a
        .mark_fed(BOOK, "a", 1, &[keys[1], keys[3], keys[0]], 7)
        .await
        .unwrap();
    assert_eq!(seqs(&fed), vec![Some(1), Some(2), Some(3)]);
    assert!(
        b.mark_fed(BOOK, "b", 1, &[keys[2]], 8)
            .await
            .unwrap_err()
            .is_fenced()
    );
    assert!(
        a.mark_fed(BOOK, "a", 2, &[keys[2]], 8)
            .await
            .unwrap_err()
            .is_fenced()
    );
    a.release_feed(BOOK, "a").await.unwrap();
    assert!(!b.feed_live(BOOK).await.unwrap());
    assert_eq!(b.try_feed(BOOK, "b", long).await.unwrap(), Some(2));
    assert!(
        a.mark_fed(BOOK, "a", 1, &[keys[2]], 9)
            .await
            .unwrap_err()
            .is_fenced()
    );
    let next: Vec<InputKey> = b
        .next_undecided_batch(10)
        .await
        .unwrap()
        .iter()
        .map(|r| r.new.op_ref)
        .collect();
    assert_eq!(
        next,
        vec![keys[1], keys[3], keys[0], keys[2]],
        "in flight first"
    );
    let fed = b.mark_fed(BOOK, "b", 2, &next, 9).await.unwrap();
    assert_eq!(seqs(&fed), vec![Some(1), Some(2), Some(3), Some(4)]);
    // Rows that certainly did not run give their sequences back, the holder only.
    assert!(a.unfeed(BOOK, "a", 1, 3).await.unwrap_err().is_fenced());
    b.unfeed(BOOK, "b", 2, 3).await.unwrap();
    assert_eq!(b.get(keys[0]).await.unwrap().unwrap().feed_seq, None);
    assert_eq!(b.get(keys[3]).await.unwrap().unwrap().feed_seq, Some(2));
    let fed = b.mark_fed(BOOK, "b", 2, &[keys[2]], 10).await.unwrap();
    assert_eq!(seqs(&fed), vec![Some(3)]);

    let body = ingress::boundary::CredentialBody {
        identity: "did:aledgent:id:x".into(),
        kind: "person".into(),
        scheme: "api-key".into(),
        verifier: "ab".repeat(32),
    };
    a.copy_verifier("c", Some(&body), 1).await.unwrap();
    assert_eq!(b.copied_verifier("c").await.unwrap(), Some(body));
    b.copy_verifier("c", None, 2).await.unwrap();
    assert_eq!(a.copied_verifier("c").await.unwrap(), None);

    // T-038-21: the roster on the database's clock: both instances listed; one withdrawn on
    // drain; one whose entry lapses leaves it.
    let ttl = Duration::from_millis(300);
    a.advertise("a", "tls:10.0.0.1:7443", ttl).await.unwrap();
    let roster = b.advertise("b", "tls:10.0.0.2:7443", ttl).await.unwrap();
    let names: Vec<&str> = roster.iter().map(|e| e.instance.as_str()).collect();
    assert_eq!(names, ["a", "b"]);
    assert_eq!(roster[1].address, "tls:10.0.0.2:7443");
    b.withdraw("b").await.unwrap();
    let roster = a.advertise("a", "tls:10.0.0.1:7443", ttl).await.unwrap();
    assert_eq!(roster.len(), 1);
    b.advertise("b", "tls:10.0.0.2:7443", Duration::from_millis(1))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let roster = a.advertise("a", "tls:10.0.0.1:7443", ttl).await.unwrap();
    assert_eq!(roster.len(), 1, "a lapsed entry leaves the roster");
}

/// `T-037-18` (amendment 0036, `F-038` §3) on PostgreSQL: giving back the sequences of rows that
/// were in flight raises the epoch by one in the same transaction and returns it; a stale holder
/// or epoch is refused and nothing changes; the rows before the position keep their sequences; the
/// way out, read first, takes the first sequence returned and the rows released follow it; the old
/// epoch can no longer mark; the plain give back and a renewal leave the epoch alone.
#[tokio::test(flavor = "multi_thread")]
async fn t_037_18_a_release_of_rows_in_flight_raises_the_epoch_on_postgres() {
    use ingress::feed::BOOK;
    let Some((_pg, url)) = server().await else {
        return;
    };
    let a = store(&url).await;
    let b = store(&url).await;
    let long = Duration::from_secs(60);
    assert_eq!(a.try_feed(BOOK, "a", long).await.unwrap(), Some(1));
    let mut keys = Vec::new();
    for n in 1..=4u8 {
        let row = command(n, "did:aledgent:id:feed", &format!("f-{n}"), false);
        keys.push(row.op_ref);
        a.append(row).await.unwrap();
    }
    let seqs = |rows: &[ingress::store::Row]| rows.iter().map(|r| r.feed_seq).collect::<Vec<_>>();
    let fed = a.mark_fed(BOOK, "a", 1, &keys, 7).await.unwrap();
    assert_eq!(seqs(&fed), vec![Some(1), Some(2), Some(3), Some(4)]);
    // Not the holder, or not at that epoch: refused, nothing changes.
    assert!(
        b.unfeed_in_flight(BOOK, "b", 1, 2)
            .await
            .unwrap_err()
            .is_fenced()
    );
    assert!(
        a.unfeed_in_flight(BOOK, "a", 2, 2)
            .await
            .unwrap_err()
            .is_fenced()
    );
    assert_eq!(a.get(keys[1]).await.unwrap().unwrap().feed_seq, Some(2));
    // Rows 3 and 4 were answered not run: given back, the epoch rises to 2 with them.
    assert_eq!(a.unfeed_in_flight(BOOK, "a", 1, 3).await.unwrap(), 2);
    assert_eq!(a.get(keys[0]).await.unwrap().unwrap().feed_seq, Some(1));
    assert_eq!(a.get(keys[1]).await.unwrap().unwrap().feed_seq, Some(2));
    assert_eq!(a.get(keys[2]).await.unwrap().unwrap().feed_seq, None);
    assert_eq!(a.get(keys[3]).await.unwrap().unwrap().feed_seq, None);
    // The old epoch can no longer mark; the renewal keeps the new one.
    assert!(
        a.mark_fed(BOOK, "a", 1, &keys[2..], 8)
            .await
            .unwrap_err()
            .is_fenced()
    );
    assert_eq!(a.try_feed(BOOK, "a", long).await.unwrap(), Some(2));
    // A way out logged now overtakes the rows given back and takes the first sequence returned.
    let mut way_out = command(9, "did:aledgent:id:operator", "way-out", false);
    way_out.overtakes = true;
    let way_out_key = way_out.op_ref;
    a.append(way_out).await.unwrap();
    let queue = a.next_undecided_batch(10).await.unwrap();
    let order: Vec<InputKey> = queue.iter().map(|r| r.new.op_ref).collect();
    assert_eq!(
        order,
        vec![keys[0], keys[1], way_out_key, keys[2], keys[3]],
        "in flight first, then the way out, then the rest"
    );
    // Rows 1 and 2 are decided by the core meanwhile; then the way out takes sequence 3.
    for (i, k) in keys[..2].iter().enumerate() {
        a.mark_decided(*k, 1 + i as u64, b"{}".to_vec(), 9)
            .await
            .unwrap();
    }
    let next: Vec<InputKey> = a
        .next_undecided_batch(10)
        .await
        .unwrap()
        .iter()
        .map(|r| r.new.op_ref)
        .collect();
    assert_eq!(next, vec![way_out_key, keys[2], keys[3]]);
    let fed = a.mark_fed(BOOK, "a", 2, &next, 10).await.unwrap();
    assert_eq!(seqs(&fed), vec![Some(3), Some(4), Some(5)]);
    assert_eq!(fed[0].new.op_ref, way_out_key);
    // The plain give back leaves the epoch alone.
    a.unfeed(BOOK, "a", 2, 5).await.unwrap();
    assert_eq!(a.try_feed(BOOK, "a", long).await.unwrap(), Some(2));
}

/// `T-009-03`, `REQ-AR-7` end to end on PostgreSQL: two replicas share the log; transfers are
/// acknowledged while the core is down; the leading replica is dropped; the other decides every
/// row, with gapless input numbers.
#[tokio::test(flavor = "multi_thread")]
async fn req_ar_7_two_replicas_on_postgres_lose_nothing() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let mut d = Deployment::start_on(store(&url).await, fast_config("pg-0")).await;
    let alice = d.party("alice", 1_000).await;
    let bob = d.party("bob", 0).await;
    let (second, surface) = d.replica_on(store(&url).await, fast_config("pg-1"));
    d.core.stop();
    for i in 0..6 {
        let (s, r) = d
            .call(
                "POST",
                "/v1/transfers",
                Some(&alice.token),
                &[("client-key", &format!("pg-{i}"))],
                Some(json!({ "legs": [{ "from": alice.account, "to": bob.account, "asset": USD, "amount": "3" }] })),
            )
            .await;
        assert_eq!(s, StatusCode::ACCEPTED, "{r}");
    }
    // The first replica goes away with its leader connection.
    d.replica.kill();
    d.replica.shared.store.resign("pg-0").await.unwrap();
    d.core.start().unwrap();
    assert!(
        d.quiesce(Duration::from_secs(20)).await,
        "every row decided"
    );
    assert!(second.leads());
    // Gapless, read at one consistent instant: the surviving replica keeps ticking (issue #48).
    if let Err((numbers, n)) = d
        .gapless_inputs(|| d.core.inputs(), Duration::from_secs(10))
        .await
    {
        panic!("rows hold {numbers:?} against the core's {n} inputs");
    }
    let (s, r) = ingress::testkit::call(
        &surface,
        "POST",
        "/v1/transfers",
        Some(&alice.token),
        &[("client-key", "pg-0")],
        Some(json!({ "legs": [{ "from": alice.account, "to": bob.account, "asset": USD, "amount": "3" }] })),
    )
    .await;
    assert_eq!((s, r["state"].clone()), (StatusCode::OK, json!("Settled")));
}

/// `F-028`, `REQ-OP-10`: a credential command looks its client key up before it verifies a
/// single-use proof. `find` returns the row that took (principal, surface, client key), and
/// nothing for another principal, surface or key.
#[tokio::test(flavor = "multi_thread")]
async fn req_op_10_a_command_row_is_found_by_its_client_key() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let s = store(&url).await;
    assert!(matches!(
        s.append(command(1, "alice", "k1", false)).await.unwrap(),
        Appended::New(_)
    ));
    let found = s.find("alice", Surface::Command, "k1").await.unwrap();
    assert_eq!(found.map(|r| r.new.op_ref), Some(InputKey([1; 16])));
    for (p, surface, k) in [
        ("bob", Surface::Command, "k1"),
        ("alice", Surface::Operator, "k1"),
        ("alice", Surface::Command, "k2"),
    ] {
        assert!(s.find(p, surface, k).await.unwrap().is_none(), "{p} {k}");
    }
}

/// `T-018-15`: the operator's rows of a range, in order, decided or not, and the log's head: what the
/// count of the rights that page reads.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_15_the_operator_rows_of_a_range_are_read_on_postgres() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let s = store(&url).await;
    let before = s.log_head().await.unwrap();
    let operator = |n: u8, key: &str| NewRow {
        surface: Surface::Operator,
        ..command(n, "op-15", key, false)
    };
    for row in [
        operator(151, "a"),
        command(152, "op-15", "b", false),
        operator(153, "c"),
    ] {
        assert!(matches!(s.append(row).await.unwrap(), Appended::New(_)));
    }
    s.mark_forwarded(InputKey([151; 16]), 5).await.unwrap();
    s.mark_decided(InputKey([151; 16]), 15_001, b"{\"r\":1}".to_vec(), 7)
        .await
        .unwrap();
    let head = s.log_head().await.unwrap();
    assert!(head >= before + 3);
    let rows = s.operator_rows(before, head).await.unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows[0].seq < rows[1].seq);
    assert_eq!(rows[0].body, b"{}");
    assert_eq!(rows[0].decided, Some((b"{\"r\":1}".to_vec(), 7)));
    assert_eq!(rows[1].decided, None);
    let above = s.operator_rows(rows[0].seq, head).await.unwrap();
    assert_eq!(above, rows[1..], "the lower bound is excluded");
    let upto = s.operator_rows(before, rows[0].seq).await.unwrap();
    assert_eq!(upto, rows[..1], "the upper bound is included");
}

/// Finding `ingress-1` (`REQ-OP-10`, migration `0010`): on PostgreSQL a principal holds one command
/// row per surface and client key whatever its domain, and an append that conflicts on either index
/// takes the row already logged, the principal's own first; a retried append whose first try
/// committed is its own new row. Version 10 refuses a log that already holds two such rows, naming
/// the problem and changing nothing.
#[tokio::test(flavor = "multi_thread")]
async fn req_op_10_one_command_row_per_principal_and_key_on_postgres() {
    use ingress::store::migrate::{self, MIGRATIONS};
    let Some((_pg, url)) = server().await else {
        return;
    };
    let s = store(&url).await;
    let in_party = |n: u8, principal: &str| {
        let mut r = command(n, principal, "k1", false);
        r.key_domain = Some("party:x".into());
        r
    };
    let existing = |a: Appended| match a {
        Appended::Existing(r) => r.new.op_ref,
        Appended::New(r) => panic!("a second row: {:?}", r.new.op_ref),
    };
    assert!(matches!(
        s.append(command(1, "alice", "k1", false)).await.unwrap(),
        Appended::New(_)
    ));
    // Alice's key again, in her party's domain: her own row.
    assert_eq!(
        existing(s.append(in_party(2, "alice")).await.unwrap()),
        InputKey([1; 16])
    );
    // Bob's, in the party's domain: a row of its own; carol's then takes bob's.
    assert!(matches!(
        s.append(in_party(3, "bob")).await.unwrap(),
        Appended::New(_)
    ));
    assert_eq!(
        existing(s.append(in_party(4, "carol")).await.unwrap()),
        InputKey([3; 16])
    );
    // A retry of an append that committed: its own row, still new (an API key is shown on its
    // reply), not an error to retry for ever.
    match s.append(command(1, "alice", "k1", false)).await.unwrap() {
        Appended::New(r) => assert_eq!(r.new.op_ref, InputKey([1; 16])),
        other => panic!("an earlier try's row is this append's: {other:?}"),
    }
    // Bob's party row, then alice's own-domain row, then alice in the party: both indexes
    // conflict, and the row taken is alice's own.
    let mut b = command(10, "bob", "k2", false);
    b.key_domain = Some("party:x".into());
    assert!(matches!(s.append(b).await.unwrap(), Appended::New(_)));
    assert!(matches!(
        s.append(command(11, "alice", "k2", false)).await.unwrap(),
        Appended::New(_)
    ));
    let mut a = command(12, "alice", "k2", false);
    a.key_domain = Some("party:x".into());
    assert_eq!(
        existing(s.append(a).await.unwrap()),
        InputKey([11; 16]),
        "alice's own row"
    );

    let (_, mut c) = database(&url, "ingress_0010_duplicates").await;
    migrate::apply(&mut c, &MIGRATIONS[..9], Duration::from_secs(5))
        .await
        .unwrap();
    for (n, domain) in [(1u8, "alice"), (2, "party:x")] {
        c.execute(
            "INSERT INTO received_log (op_ref, input_kind, principal, credential, surface, \
             client_key, key_derived, body_digest, body, reserves, synchronous, received_at, \
             status, client_key_domain) VALUES ($1, 'command', 'alice', 'c', 1, 'k1', false, \
             $2, '\\x7b7d', false, false, 1000, 'Received', $3)",
            &[&vec![n; 16], &vec![n; 32], &domain],
        )
        .await
        .unwrap();
    }
    let e = migrate::apply(&mut c, MIGRATIONS, Duration::from_secs(5))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("migration 0010"), "{e}");
    let index: i64 = c
        .query_one(
            "SELECT count(*) FROM pg_indexes WHERE indexname = 'received_log_principal_client_key'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(index, 0, "nothing changed");
    let at: i32 = c
        .query_one("SELECT max(version) FROM ingress_schema", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(at, 9);
}

/// `REQ-OP-10`, `REQ-OP-11`, `INV-18`: the same command under one client key, sent at the same
/// moment to two replicas on PostgreSQL, is one operation: every caller gets the same reference,
/// one row is logged and value moves once. With no client key, the derived one does the same. Two
/// different commands racing under one key: one is taken, and every copy of the other is
/// `ERR-ClientKeyReused`.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn req_op_10_identical_commands_at_the_same_moment_are_one_operation() {
    const COPIES: usize = 16;
    const ROUNDS: usize = 10;
    let Some((_pg, url)) = server().await else {
        return;
    };
    let d = Deployment::start_on(store(&url).await, fast_config("race-0")).await;
    let alice = d.party("alice", 1_000).await;
    let bob = d.party("bob", 0).await;
    let (_second, surface) = d.replica_on(store(&url).await, fast_config("race-1"));
    let surfaces = [d.router.clone(), surface];
    let transfer = |amount: usize| json!({ "legs": [{ "from": alice.account, "to": bob.account, "asset": USD, "amount": amount.to_string() }] });
    // Every request waits at one barrier, then goes to one replica or the other.
    let race = |key: Option<String>, bodies: Vec<serde_json::Value>| {
        let barrier = Arc::new(tokio::sync::Barrier::new(bodies.len()));
        let tasks: Vec<_> = bodies
            .into_iter()
            .enumerate()
            .map(|(i, body)| {
                let (barrier, key) = (Arc::clone(&barrier), key.clone());
                let (surface, token) = (surfaces[i / 2 % 2].clone(), alice.token.clone());
                tokio::spawn(async move {
                    let headers: Vec<_> = key.iter().map(|k| ("client-key", k.as_str())).collect();
                    barrier.wait().await;
                    let path = "/v1/transfers";
                    call(&surface, "POST", path, Some(&token), &headers, Some(body)).await
                })
            })
            .collect();
        async move {
            let mut replies = Vec::new();
            for t in tasks {
                replies.push(t.await.unwrap());
            }
            replies
        }
    };
    let taken = |(s, _): &&(StatusCode, serde_json::Value)| s.is_success();
    let references = |replies: &[(StatusCode, serde_json::Value)]| -> BTreeSet<String> {
        replies
            .iter()
            .filter(taken)
            .map(|(_, r)| r["operation_reference"].as_str().unwrap().to_owned())
            .collect()
    };
    let mut moved = 0;
    let mut operations = BTreeSet::new();
    for round in 0..ROUNDS {
        // One key, one request. Then no key: the amount is this round's own, so the derived key is.
        for (key, amount) in [(Some(format!("same-{round}")), 1), (None, 10 + round)] {
            let replies = race(key, vec![transfer(amount); COPIES]).await;
            assert_eq!(replies.iter().filter(taken).count(), COPIES, "{replies:?}");
            let refs = references(&replies);
            assert_eq!(refs.len(), 1, "round {round}: {replies:?}");
            operations.extend(refs);
            moved += amount;
        }
        // One key, two requests.
        let bodies = (0..COPIES).map(|i| transfer(1 + i % 2)).collect();
        let replies = race(Some(format!("differ-{round}")), bodies).await;
        let refs = references(&replies);
        assert_eq!(refs.len(), 1, "round {round}: {replies:?}");
        operations.extend(refs);
        let winner = replies.iter().position(|(s, _)| s.is_success()).unwrap() % 2;
        for (i, (s, r)) in replies.iter().enumerate() {
            if i % 2 == winner {
                assert!(s.is_success(), "round {round}: {r}");
            } else {
                assert_eq!(*s, StatusCode::CONFLICT, "round {round}: {r}");
                assert_eq!(r["error"], "ERR-ClientKeyReused");
            }
        }
        moved += 1 + winner;
    }
    assert_eq!(operations.len(), 3 * ROUNDS);
    assert!(
        d.quiesce(Duration::from_secs(20)).await,
        "every row decided"
    );
    let transfers = d
        .store
        .rows()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| {
            r.new.caller.as_ref().map(|c| c.principal.as_str()) == Some(alice.identity.as_str())
        })
        .count();
    assert_eq!(transfers, 3 * ROUNDS, "one row for each operation");
    let account = bob.account.as_deref().unwrap();
    let path = format!("/v1/balances?account={account}&asset=USD");
    let (s, b) = d.call("GET", &path, Some(&bob.token), &[], None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        b["rows"][0]["available"],
        moved.to_string(),
        "value moved once each: {b}"
    );
}

/// `F-028`: on PostgreSQL, a passkey's sign count only rises, and a challenge is used once, for
/// every replica sharing the store.
#[tokio::test(flavor = "multi_thread")]
async fn f_028_sign_counts_and_challenges_are_shared_and_durable() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let a = store(&url).await;
    let b = store(&url).await;
    assert_eq!(a.sign_count("cred").await.unwrap(), None);
    assert!(a.raise_sign_count("cred", 3).await.unwrap());
    assert!(!b.raise_sign_count("cred", 3).await.unwrap());
    assert!(b.raise_sign_count("cred", 4).await.unwrap());
    assert_eq!(a.sign_count("cred").await.unwrap(), Some(4));
    assert!(a.use_challenge([9; 16], 1_000, 10).await.unwrap());
    assert!(!b.use_challenge([9; 16], 1_000, 20).await.unwrap());
}

/// `T-040-03` (amendment 0037, `AC-A10.4`): on PostgreSQL, an approval's number is spent once
/// across instances sharing the database, under a race, and after a restart; it is kept past its
/// expiry for the margin that covers clock skew between instances, and dropped after it.
#[tokio::test(flavor = "multi_thread")]
async fn t_040_03_an_approval_number_is_spent_once_everywhere() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (a, b) = (store(&url).await, store(&url).await);
    let mut tasks = Vec::new();
    for i in 0..16u64 {
        let s = if i % 2 == 0 { a.clone() } else { b.clone() };
        tasks.push(tokio::spawn(async move {
            s.use_challenge([3; 16], 1_000, 10 + i).await.unwrap()
        }));
    }
    let mut wins = 0;
    for t in tasks {
        wins += usize::from(t.await.unwrap());
    }
    assert_eq!(
        wins, 1,
        "two instances racing on one number accept exactly one"
    );
    // A restart: a new connection still refuses it.
    let again = store(&url).await;
    assert!(!again.use_challenge([3; 16], 1_000, 500).await.unwrap());
    // An instance whose clock runs ahead by less than the margin does not forget it.
    let margin = ingress::store::SPENT_MARGIN_MS;
    assert!(
        !again
            .use_challenge([3; 16], 1_000, 1_000 + margin - 1)
            .await
            .unwrap()
    );
    // Past the margin it is dropped (the challenge itself expired long before, so the seal check
    // refuses it anyway).
    assert!(
        again
            .use_challenge([3; 16], 1_000, 1_000 + margin + 1)
            .await
            .unwrap()
    );
}

/// `T-009-18` (amendment 0013, `REQ-CS-9`): on PostgreSQL, a principal's answering setting is
/// absent by default, kept with who set it and when, replaced in place, and shared by every replica
/// on the store.
#[tokio::test(flavor = "multi_thread")]
async fn t_009_18_the_answering_setting_is_durable_and_shared() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let s = store(&url).await;
    let again = store(&url).await;
    assert_eq!(s.answering("alice").await.unwrap(), None);
    let set = Answering {
        principal: "alice".into(),
        decided: true,
        wait_ms: 800,
        set_by: "alice".into(),
        set_at: 42,
    };
    s.put_answering(set.clone()).await.unwrap();
    assert_eq!(again.answering("alice").await.unwrap(), Some(set.clone()));
    let back = Answering {
        decided: false,
        wait_ms: 1_000,
        set_at: 43,
        ..set
    };
    again.put_answering(back.clone()).await.unwrap();
    assert_eq!(s.answering("alice").await.unwrap(), Some(back));
    assert_eq!(s.answering("bob").await.unwrap(), None);
}

/// `T-009-21` (amendment 0020 R1, `REQ-PO-5`): on PostgreSQL, a command's pass-through data is
/// kept with its row exactly as sent, read back by a store that connects afterwards (a restart),
/// and found in one read for the rows that carry it; the rows that carry none are left out.
#[tokio::test(flavor = "multi_thread")]
async fn req_po_5_pass_through_data_is_kept_with_its_row() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let sent = r#"{"order": "o-1", "n": 123456789012345678901234567890.5, "a":[1 ,2]}"#;
    let s = store(&url).await;
    let mut with = command(1, "alice", "k1", false);
    with.pass_through = PassThrough::parse(sent);
    assert!(with.pass_through.is_some());
    s.append(with).await.unwrap();
    s.append(command(2, "alice", "k2", false)).await.unwrap();
    let restarted = store(&url).await;
    let row = restarted.get(InputKey([1; 16])).await.unwrap().unwrap();
    assert_eq!(
        row.new.pass_through.as_ref().map(PassThrough::get),
        Some(sent)
    );
    let none = restarted.get(InputKey([2; 16])).await.unwrap().unwrap();
    assert_eq!(none.new.pass_through, None);
    let found = restarted
        .pass_through_of(&[InputKey([1; 16]), InputKey([2; 16]), InputKey([3; 16])])
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].op_ref, InputKey([1; 16]));
    assert_eq!(found[0].principal, "alice");
    assert_eq!(found[0].pass_through.get(), sent);
    assert!(restarted.pass_through_of(&[]).await.unwrap().is_empty());
}

/// `T-009-25` (`NFR-1`, `NFR-15`, `NFR-16`): on PostgreSQL, a command row keeps its arrival from
/// the `INSERT`; its first reply stamp is kept and a later one ignored; a decision that completes
/// it sets `completed_at` in the decision's statement, and one that does not leaves it NULL; a
/// later completion is set once, only on a command row, only for the principal named.
#[tokio::test(flavor = "multi_thread")]
async fn t_009_25_the_latency_columns_are_kept_on_postgres() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let s = store(&url).await;
    let (acked, withdrawn) = (InputKey([60; 16]), InputKey([61; 16]));
    s.append(command(60, "lat", "k60", false)).await.unwrap();
    s.append(command(61, "lat", "k61", true)).await.unwrap();
    let row = s.get(acked).await.unwrap().unwrap();
    assert_eq!(row.new.arrived_at, Some(1_059));
    assert_eq!((row.replied_at, row.completed_at), (None, None));
    s.mark_replied_many(&[(acked, 1_070), (withdrawn, 1_071)])
        .await
        .unwrap();
    s.mark_replied_many(&[(acked, 9_999)]).await.unwrap();
    assert_eq!(s.get(acked).await.unwrap().unwrap().replied_at, Some(1_070));
    // A row another writer holds is skipped, never waited on, and handed back to try again.
    s.append(command(64, "lat", "k64", false)).await.unwrap();
    let held = InputKey([64; 16]);
    let (mut raw, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let tx = raw.transaction().await.unwrap();
    tx.execute(
        "SELECT 1 FROM received_log WHERE op_ref = $1 FOR UPDATE",
        &[&held.0.as_slice()],
    )
    .await
    .unwrap();
    let skipped = tokio::time::timeout(
        Duration::from_secs(5),
        s.mark_replied_many(&[(held, 1_064), (withdrawn, 1_071)]),
    )
    .await
    .expect("a stamp never waits on a row lock")
    .unwrap();
    assert_eq!(skipped, vec![(held, 1_064)]);
    assert_eq!(s.get(held).await.unwrap().unwrap().replied_at, None);
    tx.commit().await.unwrap();
    assert!(
        s.mark_replied_many(&[(held, 1_064)])
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(s.get(held).await.unwrap().unwrap().replied_at, Some(1_064));
    s.mark_forwarded_many(&[acked, withdrawn], 1_080)
        .await
        .unwrap();
    s.mark_decided_many(
        &[
            DecidedRow {
                op_ref: acked,
                input_seq: 600,
                reply: b"a".to_vec(),
                completes: true,
            },
            DecidedRow {
                op_ref: withdrawn,
                input_seq: 601,
                reply: b"w".to_vec(),
                completes: false,
            },
        ],
        1_090,
    )
    .await
    .unwrap();
    let a = s.get(acked).await.unwrap().unwrap();
    assert_eq!((a.decided_at, a.completed_at), (Some(1_090), Some(1_090)));
    let w = s.get(withdrawn).await.unwrap().unwrap();
    assert_eq!((w.decided_at, w.completed_at), (Some(1_090), None));
    // Relayed to another principal: nothing. To its requester: once.
    assert_eq!(
        s.mark_completed(withdrawn, 1_200, Some("other"))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        s.mark_completed(withdrawn, 1_300, Some("lat"))
            .await
            .unwrap(),
        Some(1_061)
    );
    assert_eq!(
        s.mark_completed(withdrawn, 1_400, Some("lat"))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        s.get(withdrawn).await.unwrap().unwrap().completed_at,
        Some(1_300)
    );
    // Only a withdrawal's row takes a submission, once; its completion then reports it as the
    // start of its clock.
    assert!(
        !s.mark_submitted(acked, 1_250).await.unwrap(),
        "not a withdrawal"
    );
    let mut w = command(63, "lat", "k63", true);
    w.body = br#"{"command":"withdraw"}"#.to_vec();
    s.append(w).await.unwrap();
    let w63 = InputKey([63; 16]);
    assert!(s.mark_submitted(w63, 1_150).await.unwrap());
    assert!(!s.mark_submitted(w63, 1_160).await.unwrap(), "set once");
    assert_eq!(s.get(w63).await.unwrap().unwrap().submitted_at, Some(1_150));
    assert_eq!(
        s.mark_completed(w63, 1_900, Some("lat")).await.unwrap(),
        Some(1_150)
    );
    // A row that is not a command is never completed.
    let mut tick = command(62, "", "", false);
    tick.kind = InputKind::Tick;
    tick.caller = None;
    tick.client_key = None;
    tick.key_domain = None;
    tick.arrived_at = None;
    s.append(tick).await.unwrap();
    assert_eq!(
        s.mark_completed(InputKey([62; 16]), 1_500, None)
            .await
            .unwrap(),
        None
    );
}

/// Migrations 1–5, as a received-log deployed before `T-009-25` holds them.
const BEFORE_0006: &[(i32, &str)] = &[
    (1, include_str!("../migrations/0001_received_log.sql")),
    (2, include_str!("../migrations/0002_passkeys.sql")),
    (3, include_str!("../migrations/0003_client_key_domain.sql")),
    (4, include_str!("../migrations/0004_answering.sql")),
    (5, include_str!("../migrations/0005_pass_through.sql")),
];

/// `T-009-25`: migration 6 on a live received-log. On an empty database every migration applies
/// in order. On one at version 5 with rows, 6 adds its four columns without touching a row (each
/// is NULL on the rows already there) and the store works on. Behind a transaction that holds the
/// table, 6 fails within its `lock_timeout` instead of queuing every append behind it, records
/// nothing, and applies on the next start once the table is free.
#[tokio::test(flavor = "multi_thread")]
async fn t_009_25_migration_6_applies_on_a_live_log_and_fails_fast_behind_a_lock() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (raw, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let version = |db: &'static str| {
        let url = format!("{}/{db}", url.rsplit_once('/').unwrap().0);
        async move {
            let (c, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
                .await
                .unwrap();
            tokio::spawn(conn);
            (url, c)
        }
    };
    // An empty database: 1 to 6, in order.
    raw.batch_execute("CREATE DATABASE fresh").await.unwrap();
    let (fresh_url, fresh) = version("fresh").await;
    store(&fresh_url).await;
    let applied: Vec<i32> = fresh
        .query("SELECT version FROM ingress_schema ORDER BY version", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    // And every later one (7, F-038).
    let latest = ingress::store::migrate::MIGRATIONS.len() as i32;
    assert_eq!(applied, (1..=latest).collect::<Vec<_>>());

    // A database at version 5, with rows, as a deployment is before the upgrade.
    raw.batch_execute("CREATE DATABASE live").await.unwrap();
    let (live_url, mut live) = version("live").await;
    live.batch_execute(
        "CREATE TABLE ingress_schema (version INTEGER PRIMARY KEY, \
         applied_at TIMESTAMPTZ NOT NULL DEFAULT now())",
    )
    .await
    .unwrap();
    for (v, sql) in BEFORE_0006 {
        let tx = live.transaction().await.unwrap();
        tx.batch_execute(sql).await.unwrap();
        tx.execute("INSERT INTO ingress_schema (version) VALUES ($1)", &[v])
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    live.batch_execute(
        "INSERT INTO received_log (op_ref, input_kind, principal, credential, surface, \
         client_key, key_derived, body_digest, body, reserves, synchronous, received_at, status, \
         client_key_domain) \
         SELECT decode(lpad(to_hex(g), 32, '0'), 'hex'), 'command', 'p', 'c', 1, 'k' || g, \
         false, decode(repeat('00', 32), 'hex'), '\\x7b7d', false, false, 1000 + g, \
         'Received', 'p' FROM generate_series(1, 500) g",
    )
    .await
    .unwrap();

    // A reader holds the table: 6 gives up within its lock_timeout, and records nothing.
    let mut holder = version("live").await.1;
    let held = holder.transaction().await.unwrap();
    held.batch_execute("LOCK TABLE received_log IN ACCESS SHARE MODE")
        .await
        .unwrap();
    let started = Instant::now();
    let blocked = PgStore::connect(PgOptions {
        url: live_url.clone(),
        sealing_key: [7; 32],
        require_sync_standby: SyncStandby::NotRequired,
        profile: Profile::Development,
        pool_size: 2,
    })
    .await;
    assert!(blocked.is_err(), "the migration waited out the lock");
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "it failed fast: {:?}",
        started.elapsed()
    );
    let at: i32 = live
        .query_one("SELECT max(version) FROM ingress_schema", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(at, 5, "a failed migration records nothing");
    held.commit().await.unwrap();

    // The table free, the next start applies 6; every row is kept, its new columns NULL.
    let s = store(&live_url).await;
    let at: i32 = live
        .query_one("SELECT max(version) FROM ingress_schema", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(at, latest, "6 and every later one");
    let columns: Vec<(String, String, Option<String>)> = live
        .query(
            "SELECT column_name, is_nullable, column_default FROM information_schema.columns \
             WHERE table_name = 'received_log' AND column_name IN \
             ('arrived_at', 'replied_at', 'completed_at', 'submitted_at') ORDER BY column_name",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    assert_eq!(columns.len(), 4);
    assert!(
        columns.iter().all(|(_, n, d)| n == "YES" && d.is_none()),
        "nullable, no default: {columns:?}"
    );
    let rows = s.rows().await.unwrap();
    assert_eq!(rows.len(), 500);
    assert!(rows.iter().all(|r| r.new.arrived_at.is_none()
        && r.replied_at.is_none()
        && r.completed_at.is_none()
        && r.submitted_at.is_none()));
    s.append(command(70, "after", "k70", false)).await.unwrap();
    assert_eq!(
        s.get(InputKey([70; 16]))
            .await
            .unwrap()
            .unwrap()
            .new
            .arrived_at,
        Some(1_069)
    );
}

// --- T-009-26: the migration runner, hardened (owner ruling `v0w-ingress-migrations`) ---

/// Migrations 1–6, as a deployment holds them when they were applied before checksums were kept.
const BEFORE_0007: &[(i32, &str)] = &[
    (1, include_str!("../migrations/0001_received_log.sql")),
    (2, include_str!("../migrations/0002_passkeys.sql")),
    (3, include_str!("../migrations/0003_client_key_domain.sql")),
    (4, include_str!("../migrations/0004_answering.sql")),
    (5, include_str!("../migrations/0005_pass_through.sql")),
    (6, include_str!("../migrations/0006_latency_columns.sql")),
];

/// A new, empty database on the test server: its URL and a raw client.
async fn database(url: &str, name: &str) -> (String, tokio_postgres::Client) {
    let (raw, conn) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    raw.batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let url = format!("{}/{name}", url.rsplit_once('/').unwrap().0);
    let (c, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    (url, c)
}

/// Bring a database to `upto` the way a build before `T-009-26` did: `ingress_schema` without a
/// checksum column, one row per version.
async fn at_version_without_checksums(c: &mut tokio_postgres::Client, upto: i32) {
    c.batch_execute(
        "CREATE TABLE ingress_schema (version INTEGER PRIMARY KEY, \
         applied_at TIMESTAMPTZ NOT NULL DEFAULT now())",
    )
    .await
    .unwrap();
    for (v, sql) in BEFORE_0007.iter().filter(|(v, _)| *v <= upto) {
        let tx = c.transaction().await.unwrap();
        tx.batch_execute(sql).await.unwrap();
        tx.execute("INSERT INTO ingress_schema (version) VALUES ($1)", &[v])
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
}

fn options(url: &str) -> PgOptions {
    PgOptions {
        url: url.to_owned(),
        sealing_key: [7; 32],
        require_sync_standby: SyncStandby::NotRequired,
        profile: Profile::Development,
        pool_size: 2,
    }
}

async fn recorded(c: &tokio_postgres::Client) -> Vec<(i32, String, Option<String>)> {
    c.query(
        // The checksum column may not exist yet: read it through the row's JSON.
        "SELECT version, applied_at::text, to_jsonb(s) ->> 'checksum' FROM ingress_schema s \
         ORDER BY version",
        &[],
    )
    .await
    .unwrap()
    .iter()
    .map(|r| (r.get(0), r.get(1), r.get(2)))
    .collect()
}

/// This build's versions above `after`: what a database at `after` has pending. Derived from the
/// embedded set, so a new migration does not break these tests.
fn versions_after(after: i32) -> Vec<i32> {
    ingress::store::migrate::MIGRATIONS
        .iter()
        .map(|m| m.version)
        .filter(|v| *v > after)
        .collect()
}

fn sha256_hex(text: &str) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(text.as_bytes()))
}

/// `T-009-26`: a database at version 6 with no checksums, as an earlier deployment has, gains the checksum
/// column on the first start and every version's checksum is backfilled from the embedded file,
/// its `applied_at` untouched; `--status` reads each state; an applied migration whose recorded
/// checksum differs from the file refuses the start, naming the version, and so does a synthetic
/// migration edited after it was applied.
#[tokio::test(flavor = "multi_thread")]
async fn t_009_26_checksums_backfill_at_6_and_a_mismatch_refuses_to_start() {
    use ingress::store::migrate::{self, MIGRATIONS, Migration, State};
    let Some((_pg, url)) = server().await else {
        return;
    };
    // The embedded set is the files on disk, byte for byte.
    assert!(MIGRATIONS.len() >= BEFORE_0007.len());
    for (m, (v, sql)) in MIGRATIONS.iter().zip(BEFORE_0007) {
        assert_eq!((m.version, m.checksum()), (*v, sha256_hex(sql)));
    }

    let (prod_url, mut prod) = database(&url, "prod_like").await;
    at_version_without_checksums(&mut prod, 6).await;
    let before = recorded(&prod).await;
    let status = migrate::status(&prod, MIGRATIONS).await.unwrap();
    assert_eq!(status.backfillable(), vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(status.pending(), versions_after(6));
    assert!(status.mismatched().is_empty());

    // First start: backfill, nothing applied, applied_at kept.
    PgStore::connect(options(&prod_url)).await.unwrap();
    let after = recorded(&prod).await;
    assert_eq!(after.len(), MIGRATIONS.len());
    for ((v, at, sum), (v0, at0, _)) in after.iter().zip(&before) {
        assert_eq!((v, at), (v0, at0), "applied_at is kept");
        assert_eq!(
            sum.as_deref(),
            Some(sha256_hex(BEFORE_0007[(*v - 1) as usize].1).as_str())
        );
    }
    let status = migrate::status(&prod, MIGRATIONS).await.unwrap();
    assert!(status.entries.iter().all(|e| e.state == State::Ok));
    // Every later start compares, and passes.
    PgStore::connect(options(&prod_url)).await.unwrap();
    assert_eq!(recorded(&prod).await, after);

    // An applied migration edited: a hard error naming it, and nothing changes.
    prod.execute(
        "UPDATE ingress_schema SET checksum = repeat('0', 64) WHERE version = 3",
        &[],
    )
    .await
    .unwrap();
    let e = PgStore::connect(options(&prod_url))
        .await
        .err()
        .expect("a mismatch refuses the start")
        .to_string();
    assert!(
        e.contains("migration 3 (0003_client_key_domain.sql)") && e.contains("edited"),
        "{e}"
    );
    let e = PgStore::connect_with(
        options(&prod_url),
        &ingress::config::MigrationsConfig {
            on_start: ingress::config::OnStart::Verify,
            ..Default::default()
        },
    )
    .await
    .err()
    .expect("verify refuses a mismatch too")
    .to_string();
    assert!(e.contains("migration 3"), "{e}");
    let status = migrate::status(&prod, MIGRATIONS).await.unwrap();
    assert_eq!(status.mismatched(), vec![3]);
    assert!(matches!(
        &status.entries[2].state,
        State::Mismatch { recorded } if recorded == &"0".repeat(64)
    ));

    // A file edited after it was applied, through the runner itself.
    let (_, mut syn) = database(&url, "synthetic").await;
    let first = [Migration {
        version: 1,
        name: "0001_t.sql",
        sql: "CREATE TABLE t (x INTEGER);",
    }];
    let applied = migrate::apply(&mut syn, &first, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(applied.applied, vec![1]);
    let edited = [Migration {
        sql: "CREATE TABLE t (x BIGINT);",
        ..first[0]
    }];
    let e = migrate::apply(&mut syn, &edited, Duration::from_secs(5))
        .await
        .expect_err("an edited migration never passes")
        .to_string();
    assert!(e.contains("migration 1 (0001_t.sql)"), "{e}");
    // The previous build's runner on the new table: it reads by version and inserts without a
    // checksum; the next migrator backfills what it inserted.
    let second = Migration {
        version: 2,
        name: "0002_t.sql",
        sql: "CREATE TABLE u (x INTEGER);",
    };
    {
        let tx = syn.transaction().await.unwrap();
        tx.execute("LOCK TABLE ingress_schema IN EXCLUSIVE MODE", &[])
            .await
            .unwrap();
        assert!(
            tx.query_opt("SELECT 1 FROM ingress_schema WHERE version = $1", &[&1i32])
                .await
                .unwrap()
                .is_some()
        );
        tx.batch_execute(second.sql).await.unwrap();
        tx.execute("INSERT INTO ingress_schema (version) VALUES ($1)", &[&2i32])
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let both = [first[0], second];
    let done = migrate::apply(&mut syn, &both, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!((done.applied, done.backfilled), (vec![], vec![2]));
    // A migration the build does not have (a later build's) is reported, never refused.
    syn.execute(
        "INSERT INTO ingress_schema (version, checksum) VALUES (3, 'x')",
        &[],
    )
    .await
    .unwrap();
    let status = migrate::status(&syn, &both).await.unwrap();
    assert_eq!(status.unknown(), vec![3]);
    migrate::apply(&mut syn, &both, Duration::from_secs(5))
        .await
        .unwrap();
}

/// `T-009-26`: the runner's own lock timeout bounds a migration that sets none. Migration 5 sets
/// no `lock_timeout`; behind a reader holding `received_log`, with `lock_timeout_ms` at 300, it
/// gives up well within 0006's own 5 s, says why, and records nothing; the versions before it
/// keep their backfilled checksums; the next start, the table free, applies 5 and 6.
#[tokio::test(flavor = "multi_thread")]
async fn t_009_26_the_runner_bounds_every_migration_with_its_lock_timeout() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (db_url, mut db) = database(&url, "at_four").await;
    at_version_without_checksums(&mut db, 4).await;
    let (mut holder, conn) = tokio_postgres::connect(&db_url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let held = holder.transaction().await.unwrap();
    held.batch_execute("LOCK TABLE received_log IN ACCESS SHARE MODE")
        .await
        .unwrap();
    let started = Instant::now();
    // An outer bound, so a runner that sets no timeout fails this test instead of hanging it.
    let e = tokio::time::timeout(
        Duration::from_secs(15),
        PgStore::connect_with(
            options(&db_url),
            &ingress::config::MigrationsConfig {
                lock_timeout_ms: 300,
                ..Default::default()
            },
        ),
    )
    .await
    .expect("the runner bounded the wait")
    .err()
    .expect("the migration gives up behind the lock")
    .to_string();
    let took = started.elapsed();
    assert!(
        took < Duration::from_secs(3),
        "bounded by the runner's 300 ms, not left to wait: {took:?}"
    );
    assert!(
        e.contains("migration 5 (0005_pass_through.sql)")
            && e.contains("gave up waiting for a lock")
            && e.contains("300 ms")
            && e.contains("the next start retries"),
        "{e}"
    );
    let rows = recorded(&db).await;
    assert_eq!(
        rows.iter().map(|r| r.0).collect::<Vec<_>>(),
        vec![1, 2, 3, 4],
        "a migration that gave up records nothing"
    );
    assert!(rows.iter().all(|r| r.2.is_some()), "1–4 were backfilled");
    let column: Option<i32> = db
        .query_opt(
            "SELECT 1 FROM information_schema.columns WHERE table_name = 'received_log' AND \
             column_name = 'pass_through'",
            &[],
        )
        .await
        .unwrap()
        .map(|r| r.get(0));
    assert_eq!(column, None, "nothing of 5 was applied");
    held.commit().await.unwrap();
    PgStore::connect(options(&db_url)).await.unwrap();
    assert_eq!(
        recorded(&db).await.len(),
        ingress::store::migrate::MIGRATIONS.len()
    );
}

/// `T-009-26`: `migrations.on_start = "verify"` changes nothing and refuses to start while a
/// migration is pending, on an empty database and on one at 4; `aledgent-ingress migrate
/// --status` lists each version's state and `--apply` applies the pending ones and exits, with
/// `serve`'s configuration and database URL; verify then starts.
#[tokio::test(flavor = "multi_thread")]
async fn t_009_26_verify_refuses_pending_and_migrate_status_and_apply() {
    use ingress::config::{MigrationsConfig, OnStart};
    let Some((_pg, url)) = server().await else {
        return;
    };
    let verify = MigrationsConfig {
        on_start: OnStart::Verify,
        ..Default::default()
    };
    let (empty_url, empty) = database(&url, "empty").await;
    let e = PgStore::connect_with(options(&empty_url), &verify)
        .await
        .err()
        .expect("verify refuses an empty database")
        .to_string();
    assert!(
        e.contains(&format!("{:?} are pending", versions_after(0))),
        "{e}"
    );
    let exists: bool = empty
        .query_one("SELECT to_regclass('ingress_schema') IS NOT NULL", &[])
        .await
        .unwrap()
        .get(0);
    assert!(!exists, "verify changes nothing");

    let (db_url, mut db) = database(&url, "at_four").await;
    at_version_without_checksums(&mut db, 4).await;
    let before = recorded(&db).await;
    let e = PgStore::connect_with(options(&db_url), &verify)
        .await
        .err()
        .expect("verify refuses pending migrations")
        .to_string();
    assert!(
        e.contains(&format!("{:?} are pending", versions_after(4)))
            && e.contains("migrate --apply"),
        "{e}"
    );
    assert_eq!(recorded(&db).await, before, "verify writes nothing");

    // The binary, with a configuration as `serve` reads it.
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("ingress.json");
    std::fs::write(
        &config,
        json!({
            "listen": "127.0.0.1:0",
            "replica": "r0",
            "profile": "development",
            "require_sync_standby": false,
            "tokens": [],
            "tick_interval_ms": 1000,
            "decision_bound_ms": 60000,
            "core_journal": "unused",
            "genesis": {
                "assets": [],
                "operator_verifier": "00",
                "deployment": "test",
                "decision_bound_ms": 60000,
                "review_service_level_ms": 60000,
                "genesis_op": "00",
                "genesis_at": 0
            },
            "migrations": { "on_start": "verify", "lock_timeout_ms": 2000 }
        })
        .to_string(),
    )
    .unwrap();
    let run = |flag: &str| {
        std::process::Command::new(env!("CARGO_BIN_EXE_aledgent-ingress"))
            .args(["migrate", "--config", config.to_str().unwrap(), flag])
            .env("ALEDGENT_INGRESS_DATABASE_URL", &db_url)
            .env_remove("ALEDGENT_INGRESS_SEALING_KEY")
            .output()
            .unwrap()
    };
    let out = run("--status");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let state = |text: &str, v: &str| {
        text.lines()
            .find(|l| l.split_whitespace().next() == Some(v))
            .and_then(|l| l.split_whitespace().nth(2))
            .unwrap_or_else(|| panic!("no line for {v}: {text}"))
            .to_owned()
    };
    for v in ["1", "2", "3", "4"] {
        assert_eq!(state(&text, v), "applied/backfillable", "{text}");
    }
    for v in ["5", "6"] {
        assert_eq!(state(&text, v), "pending", "{text}");
    }
    assert!(
        text.contains(&format!(
            "0 applied/ok, 4 applied/backfillable, {} pending, 0 mismatch",
            versions_after(4).len()
        )),
        "{text}"
    );
    assert_eq!(recorded(&db).await, before, "--status writes nothing");

    let out = run("--apply");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains(&format!(
            "applied {:?}, checksums backfilled [1, 2, 3, 4]",
            versions_after(4)
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "{} applied/ok, 0 applied/backfillable, 0 pending",
            versions_after(0).len()
        )),
        "{text}"
    );

    // An edited applied migration shows as such, and `--apply` refuses it.
    db.execute(
        "UPDATE ingress_schema SET checksum = repeat('f', 64) WHERE version = 2",
        &[],
    )
    .await
    .unwrap();
    let out = run("--status");
    assert!(!out.status.success(), "a mismatch fails --status");
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(state(&text, "2"), "mismatch", "{text}");
    let out = run("--apply");
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("migration 2 (0002_passkeys.sql)"), "{err}");
    db.execute(
        "UPDATE ingress_schema SET checksum = $1 WHERE version = 2",
        &[&sha256_hex(BEFORE_0007[1].1)],
    )
    .await
    .unwrap();

    // Everything applied: verify starts, and changes nothing.
    let before = recorded(&db).await;
    PgStore::connect_with(options(&db_url), &verify)
        .await
        .expect("verify starts on an up-to-date schema");
    assert_eq!(recorded(&db).await, before);
}

/// `T-009-26`: migrators that start together on an empty database all succeed (creating
/// `ingress_schema` is serialised), and a serving role
/// (rows only, `SELECT` on `ingress_schema`) starts in `"verify"`, passes `apply` when there is
/// nothing to do, and is refused a pending migration with the server's own reason.
#[tokio::test(flavor = "multi_thread")]
async fn t_009_26_concurrent_migrators_and_a_row_only_role() {
    use ingress::config::{MigrationsConfig, OnStart};
    use ingress::store::migrate::{self, MIGRATIONS, Migration};
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (db_url, db) = database(&url, "together").await;
    let runners: Vec<_> = (0..4)
        .map(|_| {
            let url = db_url.clone();
            tokio::spawn(async move {
                let mut c = migrate::connect(&url, Profile::Development).await?;
                migrate::apply(&mut c, MIGRATIONS, Duration::from_secs(5)).await
            })
        })
        .collect();
    let mut applied = Vec::new();
    for r in runners {
        let done = r.await.unwrap().expect("every migrator succeeds");
        applied.extend(done.applied);
    }
    applied.sort();
    assert_eq!(applied, versions_after(0), "each version applied once");
    assert_eq!(recorded(&db).await.len(), MIGRATIONS.len());

    // The serving role, granted as the operations page says.
    db.batch_execute(
        "CREATE ROLE ingress_app LOGIN PASSWORD 'app'; \
         GRANT CONNECT ON DATABASE together TO ingress_app; \
         GRANT USAGE ON SCHEMA public TO ingress_app; \
         GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO ingress_app; \
         REVOKE INSERT, UPDATE, DELETE ON ingress_schema FROM ingress_app; \
         GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO ingress_app; \
         REVOKE CREATE ON SCHEMA public FROM PUBLIC;",
    )
    .await
    .unwrap();
    let app_url = db_url.replacen("postgres:postgres@", "ingress_app:app@", 1);
    assert_ne!(app_url, db_url);
    let verify = MigrationsConfig {
        on_start: OnStart::Verify,
        ..Default::default()
    };
    let s = PgStore::connect_with(options(&app_url), &verify)
        .await
        .expect("the serving role starts in verify");
    s.append(command(80, "app", "k80", false)).await.unwrap();
    PgStore::connect(options(&app_url))
        .await
        .expect("apply with nothing to do only reads");
    let mut c = migrate::connect(&app_url, Profile::Development)
        .await
        .unwrap();
    let mut with_next: Vec<Migration> = MIGRATIONS.to_vec();
    with_next.push(Migration {
        version: 1_000,
        name: "1000_next.sql",
        sql: "CREATE TABLE next_one (x INTEGER);",
    });
    let e = migrate::apply(&mut c, &with_next, Duration::from_secs(5))
        .await
        .expect_err("the serving role cannot change the schema")
        .to_string();
    assert!(
        e.contains("permission denied") && e.contains("SQLSTATE 42501"),
        "{e}"
    );
    assert_eq!(
        recorded(&db).await.len(),
        MIGRATIONS.len(),
        "nothing recorded"
    );
}

/// `T-018-16`: the issue and redeem rows of a range, and the refusals' table: one entry per row
/// or per open door refusal, listed oldest first with the full count, confirmed once; and a scan
/// position that only goes back to the head of a shorter log.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_refusals_are_kept_and_confirmed_on_postgres() {
    use ingress::store::NewRefusal;
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, _) = database(&url, "ingress_0012_refusals").await;
    let s = store(&url).await;
    assert_eq!(s.refusal_scan().await.unwrap(), 0);
    for row in [
        command(161, "p", "a", false),
        NewRow {
            surface: Surface::Operator,
            ..command(162, "p", "b", false)
        },
        command(163, "p", "c", false),
    ] {
        assert!(matches!(s.append(row).await.unwrap(), Appended::New(_)));
    }
    s.mark_forwarded(InputKey([161; 16]), 5).await.unwrap();
    s.mark_decided(InputKey([161; 16]), 16_001, b"{\"r\":1}".to_vec(), 7)
        .await
        .unwrap();
    let head = s.log_head().await.unwrap();
    let rows = s.command_rows(0, head).await.unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].op_ref, InputKey([161; 16]));
    assert_eq!(rows[0].principal, "p");
    assert_eq!(
        (rows[0].received_at, rows[0].forwarded_at),
        (1_161, Some(5))
    );
    assert_eq!(rows[0].decided, Some((b"{\"r\":1}".to_vec(), 7)));
    assert_eq!(
        (rows[1].forwarded_at, rows[1].decided.clone()),
        (None, None)
    );
    assert_eq!(s.command_rows(rows[0].seq, head).await.unwrap(), rows[1..]);
    assert_eq!(s.command_rows(0, rows[0].seq).await.unwrap(), rows[..1]);

    let of_row = |n: u8| NewRefusal {
        op_ref: Some(InputKey([n; 16])),
        door_key: None,
        operation: "issue".into(),
        asset: "USD".into(),
        amount: "5".into(),
        code: "ERR-BoundExceeded".into(),
        refused_at: 9,
    };
    let at_the_door = NewRefusal {
        op_ref: None,
        door_key: Some([3; 32]),
        operation: "redeem".into(),
        asset: String::new(),
        amount: String::new(),
        code: "ERR-CredentialInvalid".into(),
        refused_at: 10,
    };
    for r in [
        of_row(161),
        of_row(161),
        at_the_door.clone(),
        at_the_door.clone(),
    ] {
        s.add_refusal(&r).await.unwrap();
    }
    s.add_refusal(&of_row(163)).await.unwrap();
    let open = s.open_refusals(2).await.unwrap();
    assert_eq!((open.total, open.oldest.len()), (3, 2), "{open:?}");
    assert_eq!(open.oldest[0].code, "ERR-BoundExceeded");
    assert_eq!(open.oldest[1].operation, "redeem");
    let (first, door) = (open.oldest[0].refusal, open.oldest[1].refusal);
    assert!(s.confirm_refusal(first, "one", 11).await.unwrap());
    assert!(!s.confirm_refusal(first, "two", 12).await.unwrap());
    assert!(!s.confirm_refusal(9_999, "two", 12).await.unwrap());
    // A confirmed row's refusal is not added again; a door refusal that happens again is.
    assert!(s.confirm_refusal(door, "one", 11).await.unwrap());
    s.add_refusal(&of_row(161)).await.unwrap();
    s.add_refusal(&at_the_door).await.unwrap();
    assert_eq!(s.open_refusals(u64::MAX).await.unwrap().total, 2);

    s.set_refusal_scan(head, head).await.unwrap();
    s.set_refusal_scan(head - 1, head).await.unwrap();
    assert_eq!(s.refusal_scan().await.unwrap(), head, "never back");
    s.set_refusal_scan(head - 1, head - 1).await.unwrap();
    assert_eq!(s.refusal_scan().await.unwrap(), head - 1, "a shorter log");
}

/// `T-018-16`, migration `0012`: the scan starts before the oldest undecided row, or at the head,
/// so that no refusal given before the upgrade is raised again.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_the_migration_leaves_old_refusals_alone_on_postgres() {
    use ingress::store::migrate::{self, MIGRATIONS};
    let Some((_pg, url)) = server().await else {
        return;
    };
    for (name, statuses, behind) in [
        ("ingress_0012_decided", ["Decided", "Decided", "Decided"], 0),
        (
            "ingress_0012_pending",
            ["Decided", "Received", "Decided"],
            2,
        ),
    ] {
        let (_, mut c) = database(&url, name).await;
        migrate::apply(&mut c, &MIGRATIONS[..11], Duration::from_secs(5))
            .await
            .unwrap();
        for (n, status) in (1u8..).zip(statuses) {
            c.execute(
                "INSERT INTO received_log (op_ref, input_kind, principal, credential, surface, \
                 client_key, key_derived, body_digest, body, reserves, synchronous, received_at, \
                 status, client_key_domain) VALUES ($1, 'command', 'p', 'c', 1, $2, false, $3, \
                 '\\x7b7d', false, false, 1000, 'Received', 'p')",
                &[&vec![n; 16], &n.to_string(), &vec![n; 32]],
            )
            .await
            .unwrap();
            if status == "Decided" {
                c.execute(
                    "UPDATE received_log SET status = 'Decided', core_input_seq = $2, \
                     core_reply = '\\x7b7d' WHERE op_ref = $1",
                    &[&vec![n; 16], &i64::from(n)],
                )
                .await
                .unwrap();
            }
        }
        migrate::apply(&mut c, MIGRATIONS, Duration::from_secs(5))
            .await
            .unwrap();
        let row = c
            .query_one(
                "SELECT s.position, (SELECT max(seq) FROM received_log) \
                 FROM issuance_refusal_scan s",
                &[],
            )
            .await
            .unwrap();
        let (position, head): (i64, i64) = (row.get(0), row.get(1));
        assert_eq!(position, head - behind, "{name}");
    }
}

/// `T-018-16`: the grant rows are the same from PostgreSQL and from memory: the issuance grants
/// and every revocation, whose bodies alone leave the store, within the range asked.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_the_issuance_grant_rows_agree_with_memory_on_postgres() {
    use ingress::store::mem::MemStore;
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, _) = database(&url, "ingress_grant_rows").await;
    let pg = store(&url).await;
    let mem = MemStore::new(Duration::from_secs(1));
    let operator = |op: &str| format!(r#"{{"command":"operator","op":"{op}"}}"#);
    let grant = |kind: &str| format!(r#"{{"command":"grant_authority","kind":"{kind}"}}"#);
    let bodies = [
        (Surface::Operator, operator("grant_issuance")),
        (Surface::Operator, operator("revoke_issuance")),
        (Surface::Operator, operator("freeze_account")),
        (Surface::Command, grant("issuance")),
        (Surface::Command, grant("delegated")),
        (
            Surface::Command,
            r#"{"command":"revoke_authority"}"#.to_owned(),
        ),
        (
            Surface::Command,
            r#"{"command":"transfer","kind":"issuance"}"#.to_owned(),
        ),
        // The words of one surface on the other.
        (Surface::Command, operator("grant_issuance")),
        (Surface::Operator, grant("issuance")),
    ];
    for (n, (surface, body)) in (1u8..).zip(bodies) {
        let row = NewRow {
            surface,
            body: body.into_bytes(),
            ..command(n, "p", &n.to_string(), false)
        };
        pg.append(row.clone()).await.unwrap();
        mem.append(row).await.unwrap();
    }
    pg.mark_forwarded(InputKey([1; 16]), 5).await.unwrap();
    mem.mark_forwarded(InputKey([1; 16]), 5).await.unwrap();
    pg.mark_decided(InputKey([1; 16]), 1, b"{}".to_vec(), 7)
        .await
        .unwrap();
    mem.mark_decided(InputKey([1; 16]), 1, b"{}".to_vec(), 7)
        .await
        .unwrap();
    let head = pg.log_head().await.unwrap();
    let all = pg.issuance_grant_rows(0, head).await.unwrap();
    let bodies = |rows: &[ingress::store::OperatorRow]| {
        rows.iter()
            .map(|r| (r.body.clone(), r.decided.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(all.len(), 4, "{all:?}");
    assert_eq!(
        bodies(&all),
        bodies(&mem.issuance_grant_rows(0, head).await.unwrap())
    );
    assert_eq!(all[0].decided, Some((b"{}".to_vec(), 7)));
    assert_eq!(
        pg.issuance_grant_rows(all[0].seq, head).await.unwrap(),
        all[1..]
    );
    assert_eq!(
        pg.issuance_grant_rows(0, all[0].seq).await.unwrap(),
        all[..1]
    );
}

/// When a [`relay`] stops passing anything.
#[derive(Default)]
struct Cut {
    /// From now on.
    now: AtomicBool,
    /// Right after the feed lease's row is next locked, inside the transaction that locks it.
    holding_the_lease: AtomicBool,
}

/// A TCP relay to the database of `url`, and the URL through it. Once `cut`, it passes nothing in
/// either direction and closes nothing: neither side is told that the other has gone.
async fn relay(url: &str, cut: Arc<Cut>) -> String {
    let (head, rest) = url.rsplit_once('@').expect("a user in the URL");
    let (host, tail) = rest.split_once('/').expect("a database in the URL");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let through = format!("{head}@127.0.0.1:{port}/{tail}");
    let host = host.to_owned();
    tokio::spawn(async move {
        while let Ok((near, _)) = listener.accept().await {
            let Ok(far) = tokio::net::TcpStream::connect(&host).await else {
                return;
            };
            let (near_in, near_out) = near.into_split();
            let (far_in, far_out) = far.into_split();
            tokio::spawn(pass(near_in, far_out, Arc::clone(&cut), true));
            tokio::spawn(pass(far_in, near_out, Arc::clone(&cut), false));
        }
    });
    through
}

/// Pass what is read from `from` on to `to`, until `cut`; then hold both, open and silent. What goes
/// `to_the_server` is looked at for the statement that locks the lease: it is prepared in one message
/// and run in the next, which is the last one passed on.
async fn pass(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    cut: Arc<Cut>,
    to_the_server: bool,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    const LOCKS: &[u8] = b"SELECT next_seq FROM feed_lease";
    let mut buf = vec![0u8; 16 * 1024];
    let mut prepared = false;
    loop {
        let Ok(n) = from.read(&mut buf).await else {
            return;
        };
        if cut.now.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if prepared {
            cut.now.store(true, Ordering::SeqCst);
        }
        if n == 0 || to.write_all(&buf[..n]).await.is_err() {
            return;
        }
        prepared = to_the_server
            && cut.holding_the_lease.load(Ordering::SeqCst)
            && buf[..n].windows(LOCKS.len()).any(|w| w == LOCKS);
    }
}

/// `T-009-31`, `REQ-AR-7`, `DEC-6` on PostgreSQL: the replica that feeds the core and leads loses
/// its connections without one being closed, so the database keeps its session, and leadership with
/// it. The other replica takes the feed when the lease expires, and logs the ticks from then on,
/// though it does not lead.
#[tokio::test(flavor = "multi_thread")]
async fn t_009_31_a_connection_cut_without_closing_stops_no_tick() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    cut_off_while_feeding(&url, false).await;
}

/// `T-009-31`: the same, with the connection cut inside the transaction that holds the lease's row.
/// The server ends that session itself, or the row would stay locked and the feed would not move.
#[tokio::test(flavor = "multi_thread")]
async fn t_009_31_a_connection_cut_while_it_holds_the_lease_stops_no_tick() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    cut_off_while_feeding(&url, true).await;
}

/// Two replicas, the first of which feeds and leads through a [`relay`] that is then cut, at once or
/// while the first is `holding_the_lease`: the second takes the feed and ticks.
async fn cut_off_while_feeding(url: &str, holding_the_lease: bool) {
    let cut = Arc::new(Cut::default());
    let through = relay(url, Arc::clone(&cut)).await;
    // A lease longer than the tests' usual one: every renewal here is a round trip to a database.
    let config = |replica: &str| {
        let mut c = fast_config(replica);
        c.lease = Duration::from_millis(500);
        c
    };
    let d = Deployment::start_on(store(&through).await, config("pg-0")).await;
    let until = Instant::now() + Duration::from_secs(10);
    while !(d.replica.leads() && d.replica.shared.feeds().is_some()) {
        assert!(Instant::now() < until, "the first replica leads and feeds");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (second, _) = d.replica_on(store(url).await, config("pg-1"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!second.leads() && second.shared.feeds().is_none());
    if holding_the_lease {
        let (watch, conn) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        cut.holding_the_lease.store(true, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(4);
        loop {
            let held: i64 = watch
                .query_one(
                    "SELECT COUNT(*) FROM pg_stat_activity WHERE state = 'idle in transaction' \
                     AND query LIKE 'SELECT next_seq FROM feed_lease%'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if cut.now.load(Ordering::SeqCst) && held == 1 {
                break;
            }
            assert!(
                Instant::now() < until,
                "the cut leaves the lease's row locked"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    } else {
        cut.now.store(true, Ordering::SeqCst);
    }
    let until = Instant::now() + Duration::from_secs(10);
    while second.shared.feeds().is_none() {
        assert!(
            Instant::now() < until,
            "the feed moves when the lease expires"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    d.clock.set(T0 + 50_000);
    let until = Instant::now() + Duration::from_secs(5);
    while d.core.last_tick().await.unwrap() != Some(T0 + 50_000) {
        assert!(Instant::now() < until, "the replica that feeds ticks");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The database still holds the first one's session: nothing here waited for it to notice.
    assert!(!second.leads(), "leadership is still the first replica's");
}

fn door(closed: HoldsClosed) -> HoldsDoor {
    HoldsDoor {
        closed,
        changed_at: 1,
        changed_by: "who".into(),
        reason: "why".into(),
    }
}

/// `REQ-CS-11`: the append itself reads the door. A row that holds the key is answered whether
/// open or closed, and every change is recorded.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_11_the_postgres_append_reads_the_door() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, _) = database(&url, "ingress_holds_append").await;
    let s = store(&url).await;
    let wait = Duration::from_secs(10);
    assert_eq!(s.new_holds().await.unwrap().closed, HoldsClosed::None);
    let first = command(1, "alice", "a", true);
    let HoldAppend::Appended(Appended::New(row)) = s
        .append_hold(first.clone(), HoldKind::Reserve, None)
        .await
        .unwrap()
    else {
        panic!("open: a new row");
    };
    s.set_new_holds(door(HoldsClosed::All), wait).await.unwrap();
    for (n, kind) in [(2, HoldKind::Reserve), (3, HoldKind::Withdraw)] {
        let row = command(n, "alice", &format!("new-{n}"), true);
        assert_eq!(
            s.append_hold(row, kind, None).await.unwrap(),
            HoldAppend::Closed
        );
    }
    let repeat = command(4, "alice", "a", true);
    assert_eq!(
        s.append_hold(repeat, HoldKind::Reserve, None)
            .await
            .unwrap(),
        HoldAppend::Appended(Appended::Existing(row.clone()))
    );
    assert_eq!(
        s.append_hold(first, HoldKind::Reserve, None).await.unwrap(),
        HoldAppend::Appended(Appended::New(row))
    );
    // Rows that are not holds do not read the door.
    assert!(matches!(
        s.append(command(5, "alice", "t", false)).await.unwrap(),
        Appended::New(_)
    ));
    s.set_new_holds(door(HoldsClosed::Withdrawals), wait)
        .await
        .unwrap();
    let w = command(6, "alice", "w", true);
    assert_eq!(
        s.append_hold(w, HoldKind::Withdraw, None).await.unwrap(),
        HoldAppend::Closed
    );
    let r = command(7, "alice", "r", true);
    assert!(matches!(
        s.append_hold(r, HoldKind::Reserve, None).await.unwrap(),
        HoldAppend::Appended(Appended::New(_))
    ));
    assert_eq!(s.undecided_holds().await.unwrap(), 2);
    let changes: Vec<HoldsClosed> = s
        .new_holds_changes()
        .await
        .unwrap()
        .iter()
        .map(|c| c.closed)
        .collect();
    assert_eq!(changes, [HoldsClosed::All, HoldsClosed::Withdrawals]);
}

/// `REQ-CS-11`: an error of the commit itself is not taken as "unchanged". The commit is made to
/// fail by a check that the database leaves to the commit.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_11_the_postgres_commit_error_is_not_known() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, c) = database(&url, "ingress_holds_commit").await;
    let s = store(&url).await;
    c.batch_execute(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused at commit'; END $$; \
         CREATE CONSTRAINT TRIGGER refuse AFTER INSERT ON new_holds_door_change \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse()",
    )
    .await
    .unwrap();
    let e = ingress::holds::close(
        &s,
        HoldsClosed::All,
        "a person",
        "a test",
        door(HoldsClosed::All).changed_at,
        Duration::from_secs(10),
    )
    .await
    .expect_err("the commit fails");
    assert!(
        e.starts_with("it is not known whether the door changed: run `holds status`"),
        "{e}"
    );
}

/// A change waits for an append in flight, and changes nothing if that takes longer than its
/// wait. The append here is held up by another transaction that has taken its client key.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_11_a_closing_waits_for_an_append_in_flight() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, c) = database(&url, "ingress_holds_in_flight").await;
    let s = store(&url).await;
    c.batch_execute(&format!(
        "BEGIN; INSERT INTO received_log (op_ref, input_kind, principal, credential, surface, \
         client_key, key_derived, body_digest, body, reserves, synchronous, received_at, status, \
         client_key_domain) VALUES (decode(repeat('ee', 16), 'hex'), 'command', 'alice', 'c', {}, \
         'k', false, decode(repeat('00', 32), 'hex'), ''::bytea, true, false, 1, 'Received', \
         'alice')",
        Surface::Command.code()
    ))
    .await
    .unwrap();
    let appending = s.clone();
    let held = tokio::spawn(async move {
        appending
            .append_hold(command(1, "alice", "k", true), HoldKind::Reserve, None)
            .await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!held.is_finished(), "the append is in flight");
    let e = s
        .set_new_holds(door(HoldsClosed::All), Duration::from_millis(500))
        .await
        .expect_err("an append is in flight");
    assert!(matches!(e, DoorError::Unchanged(_)), "{e:?}");
    assert_eq!(s.new_holds().await.unwrap().closed, HoldsClosed::None);
    c.batch_execute("ROLLBACK").await.unwrap();
    assert!(matches!(
        held.await.unwrap().unwrap(),
        HoldAppend::Appended(Appended::New(_))
    ));
    s.set_new_holds(door(HoldsClosed::All), Duration::from_secs(10))
        .await
        .unwrap();
}

/// Many appends while it closes: once the closing has returned, no new hold is logged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn req_cs_11_no_hold_is_logged_after_the_closing_returns() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, c) = database(&url, "ingress_holds_race").await;
    let s = store(&url).await;
    let mut tasks = Vec::new();
    for task in 0..8u8 {
        let s = s.clone();
        tasks.push(tokio::spawn(async move {
            for i in 0..100_000u32 {
                let mut row = command(task, "alice", &format!("{task}-{i}"), true);
                row.op_ref.0[1..5].copy_from_slice(&i.to_be_bytes());
                if s.append_hold(row, HoldKind::Reserve, None).await.unwrap() == HoldAppend::Closed
                {
                    return i;
                }
            }
            panic!("the door never closed");
        }));
    }
    let logged = || async {
        c.query_one("SELECT count(*) FROM received_log WHERE reserves", &[])
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    store(&url)
        .await
        .set_new_holds(door(HoldsClosed::All), Duration::from_secs(10))
        .await
        .unwrap();
    let at_return = logged().await;
    let mut taken = 0;
    for t in tasks {
        taken += i64::from(t.await.unwrap());
    }
    assert!(at_return > 0);
    assert_eq!(logged().await, at_return);
    assert_eq!(taken, at_return);
}

/// `REQ-CS-12` through the surface, on one database: the first read, a hold let in, the next one refused, the first
/// ended, and its place taken. Then a second copy starts, reads the log from where it was read, and both keep to
/// the one ceiling.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_the_ceiling_from_a_start_to_the_next_copy() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, _) = database(&url, "ingress_ceiling_surface").await;
    let with_ceiling = |replica| ingress::service::Config {
        open_holds_ceiling: Some(1),
        ..fast_config(replica)
    };
    let d = Deployment::start_on(store(&url).await, with_ceiling("pg-0")).await;
    let alice = d.party("alice", 1_000).await;
    let first = d.router.clone();
    let post = async |copy: &axum::Router, path: &str, key: &str, body| {
        let headers = [("client-key", key)];
        ingress::testkit::call(copy, "POST", path, Some(&alice.token), &headers, Some(body)).await
    };
    let hold = json!({ "payer": alice.account, "asset": USD, "amount": "3" });
    let reserve = async |copy, key| post(copy, "/v1/reservations", key, hold.clone()).await;
    let taken = |(s, v): (StatusCode, serde_json::Value)| {
        assert!(s.is_success(), "{s} {v}");
        v["operation_reference"].as_str().unwrap().to_owned()
    };
    let refused = |(s, v): (StatusCode, serde_json::Value)| {
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
        assert_eq!(v["error"], "ERR-NewHoldsClosed");
    };
    let end = async |copy, op: &str, key| {
        let path = format!("/v1/reservations/{op}/release");
        let (s, v) = post(copy, &path, key, json!({})).await;
        assert!(s.is_success(), "{s} {v}");
        assert!(
            d.quiesce(Duration::from_secs(20)).await,
            "every row decided"
        );
    };

    let one = taken(reserve(&first, "k-1").await);
    refused(reserve(&first, "k-2").await);
    end(&first, &one, "k-3").await;
    let two = taken(reserve(&first, "k-2").await);

    let (_second, second) = d.replica_on(store(&url).await, with_ceiling("pg-1"));
    refused(reserve(&second, "k-4").await);
    refused(reserve(&first, "k-4").await);
    end(&first, &two, "k-5").await;
    taken(reserve(&second, "k-4").await);
    refused(reserve(&first, "k-6").await);
    assert_eq!(open_of(&d.store).await.len(), 1);
}

/// Two copies of ingress on one database: closed through one, refused by the other at once, and
/// open again for both.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_11_closed_through_one_copy_is_refused_by_the_other() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, _) = database(&url, "ingress_holds_copies").await;
    let d = Deployment::start_on(store(&url).await, fast_config("pg-0")).await;
    let alice = d.party("alice", 1_000).await;
    let (_second, surface) = d.replica_on(store(&url).await, fast_config("pg-1"));
    let body = json!({ "payer": alice.account, "asset": USD, "amount": "3" });
    let reserve = async |key: &str| {
        ingress::testkit::call(
            &surface,
            "POST",
            "/v1/reservations",
            Some(&alice.token),
            &[("client-key", key)],
            Some(body.clone()),
        )
        .await
    };
    let (s, v) = reserve("before").await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let wait = Duration::from_secs(20);
    ingress::holds::close(&d.store, HoldsClosed::All, "who", "why", 1, wait)
        .await
        .unwrap();
    let (s, v) = reserve("during").await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["error"], "ERR-NewHoldsClosed");
    ingress::holds::open(&d.store, "who", "why", 2, wait)
        .await
        .unwrap();
    let (s, v) = reserve("during").await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
}

/// `REQ-CS-12`: two copies append at the same moment with one place left, many times over: one hold is
/// logged, and has a row. The turn is not taken here: the append alone keeps to the ceiling.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn req_cs_12_two_copies_with_one_place_log_one_hold() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, _) = database(&url, "ingress_ceiling_append").await;
    let copies = [store(&url).await, store(&url).await];
    for round in 0..20u8 {
        let ceiling = Some(u32::from(round) + 1);
        let mut tasks = Vec::new();
        for task in 0..8u8 {
            let s = copies[usize::from(task % 2)].clone();
            tasks.push(tokio::spawn(async move {
                let row = command(round * 8 + task, "alice", &format!("{round}-{task}"), true);
                let appended = s.append_hold(row, HoldKind::Withdraw, ceiling).await;
                appended.unwrap()
            }));
        }
        let mut new = 0;
        for t in tasks {
            match t.await.unwrap() {
                HoldAppend::Appended(Appended::New(_)) => new += 1,
                HoldAppend::Full => {}
                other => panic!("round {round}: {other:?}"),
            }
        }
        assert_eq!(new, 1, "round {round}");
    }
    let s = &copies[1];
    let logged = s.holds_logged().await.unwrap();
    assert_eq!(logged.undecided.len(), 20);
    let mut kept: Vec<_> = s.open_holds().await.unwrap();
    kept.sort_by_key(|h| h.op_ref.0);
    let mut undecided = logged.undecided;
    undecided.sort_by_key(|(op, _)| op.0);
    let of = kept.iter().map(|h| (h.op_ref, h.since));
    assert_eq!(of.collect::<Vec<_>>(), undecided);
    // Other rows take no place; a repeat of a logged key is answered with every place taken, and adds
    // nothing; and the closed door says so.
    copies[0]
        .append(command(200, "alice", "t", false))
        .await
        .unwrap();
    let row = command(201, "alice", "last", true);
    assert!(matches!(
        s.append_hold(row.clone(), HoldKind::Reserve, Some(21))
            .await,
        Ok(HoldAppend::Appended(Appended::New(_)))
    ));
    let mut repeat = row;
    repeat.op_ref.0[0] = 202;
    assert!(matches!(
        s.append_hold(repeat, HoldKind::Reserve, Some(21)).await,
        Ok(HoldAppend::Appended(Appended::Existing(_)))
    ));
    assert_eq!(s.open_holds().await.unwrap().len(), 21);
    s.set_new_holds(door(HoldsClosed::All), Duration::from_secs(10))
        .await
        .unwrap();
    let late = command(203, "alice", "late", true);
    let late = s.append_hold(late, HoldKind::Reserve, Some(30)).await;
    assert_eq!(late.unwrap(), HoldAppend::Closed);
}

/// The holds a store has as open, by the byte their reference repeats.
async fn open_of(s: &impl Store) -> Vec<u8> {
    let mut open: Vec<u8> = s
        .open_holds()
        .await
        .unwrap()
        .iter()
        .map(|h| h.op_ref.0[0])
        .collect();
    open.sort_unstable();
    open
}

/// `REQ-CS-12`: the log is read from the point where it was last read, in the core's order, and no hold
/// is missed: not one saved before a read and decided after it, nor one whose decision is written
/// after that of a higher number.
async fn the_log_is_read_from_a_point(s: &impl Store) {
    // As a version without the ceiling logs them: no row of the open ones.
    let log = async |n: u8, reserves| {
        let row = command(n, "alice", &format!("k{n}"), reserves);
        s.append(row).await.unwrap();
    };
    let decide = async |n: u8, at| {
        let reply = b"{}".to_vec();
        s.mark_decided(InputKey([n; 16]), at, reply, 5)
            .await
            .unwrap();
    };
    log(1, true).await;
    decide(1, 9).await;
    assert!(!s.read_open_holds(50).await.unwrap(), "it was never read");
    assert!(open_of(s).await.is_empty());
    let logged = s.holds_logged().await.unwrap();
    assert_eq!((logged.through, logged.undecided.len()), (9, 0));
    let learnt = HoldsLearnt {
        through: Some(9),
        ..HoldsLearnt::default()
    };
    s.update_open_holds(learnt, 50).await.unwrap();
    // The core decided 2 before 3; at this read only the decision of 3 is written.
    for (n, reserves) in [(2, true), (3, true), (4, false), (5, true)] {
        log(n, reserves).await;
    }
    decide(3, 11).await;
    assert!(s.read_open_holds(60).await.unwrap());
    assert_eq!(
        open_of(s).await,
        [2, 3, 5],
        "1 is before the point, 4 is no hold"
    );
    decide(2, 10).await;
    assert!(s.read_open_holds(70).await.unwrap());
    assert_eq!(open_of(s).await, [2, 3, 5]);
    // 3 ended. The point is past it: it does not come back. 5 was logged before the last read and is
    // decided after it.
    let ended = HoldsLearnt {
        ended: vec![InputKey([3; 16])],
        answered: vec![(InputKey([2; 16]), false)],
        ..HoldsLearnt::default()
    };
    s.update_open_holds(ended, 80).await.unwrap();
    decide(5, 12).await;
    decide(4, 13).await;
    log(6, true).await;
    assert!(s.read_open_holds(90).await.unwrap());
    assert_eq!(open_of(s).await, [2, 5, 6]);
    assert_eq!(s.holds_logged().await.unwrap().through, 13);
    let of = |n: u8, h: &[OpenHold]| *h.iter().find(|h| h.op_ref.0[0] == n).unwrap();
    let kept = s.open_holds().await.unwrap();
    assert_eq!((of(2, &kept).since, of(2, &kept).answered_at), (1_002, 80));
    assert_eq!((of(6, &kept).since, of(6, &kept).answered_at), (1_006, 90));
}

#[tokio::test]
async fn req_cs_12_the_log_is_read_from_a_point_in_memory() {
    the_log_is_read_from_a_point(&MemStore::new(Duration::from_secs(1))).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_the_log_is_read_from_a_point() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, _) = database(&url, "ingress_ceiling_point").await;
    the_log_is_read_from_a_point(&store(&url).await).await;
}

/// `REQ-CS-12`: the append leaves out three of the holds shown never to have been submitted, while the core's last
/// answer about them is recent, and counts the next; what the log has of the submissions of one.
async fn never_submitted_take_no_place(s: &impl Store) {
    let key = |n: u8| InputKey([n; 16]);
    let hold = async |n: u8, ceiling| {
        let row = command(n, "alice", &format!("k{n}"), true);
        s.append_hold(row, HoldKind::Withdraw, Some(ceiling))
            .await
            .unwrap()
    };
    let full = |a: HoldAppend| a == HoldAppend::Full;
    for n in 1..=4 {
        assert!(!full(hold(n, 4).await));
    }
    assert!(full(hold(5, 4).await));
    let review = |ops: &[u8]| HoldsLearnt {
        answered: ops.iter().map(|n| (key(*n), true)).collect(),
        unsubmitted: ops.iter().map(|n| key(*n)).collect(),
        ..HoldsLearnt::default()
    };
    s.update_open_holds(review(&[1, 2, 3, 4]), 2_000)
        .await
        .unwrap();
    assert!(full(hold(5, 1).await), "the fourth takes a place");
    assert!(!full(hold(5, 2).await), "three do not");
    // One is no longer in review: it takes its place, and the fourth has what it left.
    let moved = HoldsLearnt {
        answered: vec![(key(1), false)],
        ..HoldsLearnt::default()
    };
    s.update_open_holds(moved, 2_000).await.unwrap();
    let marked = s.open_holds().await.unwrap();
    let marked = marked.iter().filter(|h| h.unsubmitted);
    assert_eq!(marked.map(|h| h.op_ref.0[0]).collect::<Vec<_>>(), [2, 3, 4]);
    assert!(full(hold(6, 2).await));
    assert!(!full(hold(6, 3).await));
    // The answer is too old for a hold that comes later.
    let late = |n: u8, at| NewRow {
        received_at: at,
        ..command(n, "alice", &format!("k{n}"), true)
    };
    let good = 2_000 + UNSUBMITTED_ANSWER_MS;
    let append = async |row, ceiling| {
        s.append_hold(row, HoldKind::Withdraw, Some(ceiling))
            .await
            .unwrap()
    };
    assert!(full(append(late(7, good), 6).await));
    assert!(!full(append(late(7, good - 1), 4).await));
    s.forget_open_holds_read().await.unwrap();
    assert!(!s.open_holds().await.unwrap().iter().any(|h| h.unsubmitted));

    let decide = async |n: u8, at| {
        s.mark_decided(key(n), at, vec![n], 5).await.unwrap();
    };
    let none = SubmissionsLogged::default();
    assert_eq!(s.submissions_logged(key(1)).await.unwrap(), none);
    assert_eq!(s.submissions_logged(key(99)).await.unwrap(), none);
    decide(1, 10).await;
    let submission = |n: u8| NewRow {
        body: format!("{{\"command\":\"{SUBMISSION}\",\"n\":{n}}}").into_bytes(),
        ..command(n, "alice", &format!("k{n}"), false)
    };
    s.append(submission(20)).await.unwrap();
    s.append(submission(21)).await.unwrap();
    decide(20, 11).await;
    decide(2, 13).await;
    let logged = s.submissions_logged(key(1)).await.unwrap();
    assert!(!logged.complete, "12 is missing");
    decide(3, 12).await;
    let mut logged = s.submissions_logged(key(1)).await.unwrap();
    logged.maybe.sort();
    let expected = SubmissionsLogged {
        complete: true,
        last: 1_002,
        maybe: vec![
            (submission(20).body, Some(vec![20])),
            (submission(21).body, None),
        ],
    };
    assert_eq!(logged, expected);
    // Those before it are not its own.
    let after = s.submissions_logged(key(2)).await.unwrap();
    assert_eq!(after.maybe, [(submission(21).body, None)]);
}

#[tokio::test]
async fn req_cs_12_never_submitted_take_no_place_in_memory() {
    never_submitted_take_no_place(&MemStore::new(Duration::from_secs(1))).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_never_submitted_take_no_place() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, _) = database(&url, "ingress_ceiling_unsubmitted").await;
    never_submitted_take_no_place(&store(&url).await).await;
}

/// `REQ-CS-12`: the read of the log waits for a hold being let in, and has it.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_the_read_waits_for_an_append_in_flight() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, c) = database(&url, "ingress_ceiling_in_flight").await;
    let s = store(&url).await;
    let learnt = HoldsLearnt {
        through: Some(0),
        ..HoldsLearnt::default()
    };
    s.update_open_holds(learnt, 1).await.unwrap();
    c.batch_execute(&format!(
        "BEGIN; SELECT 1 FROM new_holds_door FOR UPDATE; \
         INSERT INTO received_log (op_ref, input_kind, principal, credential, surface, \
         client_key, key_derived, body_digest, body, reserves, synchronous, received_at, status, \
         client_key_domain) VALUES (decode(repeat('ee', 16), 'hex'), 'command', 'alice', 'c', {}, \
         'k', false, decode(repeat('00', 32), 'hex'), ''::bytea, true, false, 7, 'Received', \
         'alice')",
        Surface::Command.code()
    ))
    .await
    .unwrap();
    let reading = s.clone();
    let read = tokio::spawn(async move { reading.read_open_holds(9).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!read.is_finished(), "it waits for the append");
    c.batch_execute("COMMIT").await.unwrap();
    assert!(read.await.unwrap().unwrap());
    let expected = OpenHold {
        op_ref: InputKey([0xee; 16]),
        since: 7,
        answered_at: 9,
        unsubmitted: false,
    };
    assert_eq!(s.open_holds().await.unwrap(), [expected]);
}

/// `REQ-CS-12`: one request at a time has the turn, over two copies; one whose request goes away
/// gives it back, and nobody waits for it past the bound.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_one_turn_over_two_copies() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, _) = database(&url, "ingress_ceiling_turn").await;
    let (a, b) = (store(&url).await, store(&url).await);
    let short = Duration::from_millis(400);
    let long = Duration::from_secs(10);
    let held = a.holds_turn(long).await.unwrap();
    assert!(b.holds_turn(short).await.is_err(), "the other copy waits");
    assert!(a.holds_turn(short).await.is_err(), "and so does this one");
    drop(held);
    let held = b.holds_turn(long).await.unwrap();
    let waiting = tokio::spawn({
        let a = a.clone();
        async move { a.holds_turn(long).await.map(drop) }
    });
    tokio::time::sleep(short).await;
    assert!(!waiting.is_finished());
    drop(held);
    waiting.await.unwrap().unwrap();
}

/// `REQ-CS-12`: the refusals are one counter for each hour, reason and whether a hold in review was
/// among the open ones: insisting adds no row.
#[tokio::test(flavor = "multi_thread")]
async fn req_cs_12_refusals_are_counted_by_the_hour() {
    let Some((_pg, url)) = server().await else {
        return;
    };
    let (url, c) = database(&url, "ingress_ceiling_refusals").await;
    let (a, b) = (store(&url).await, store(&url).await);
    let full = |in_review, open_for| HoldRefusal {
        why: HoldRefused::Full,
        in_review,
        open_for: Some(open_for),
    };
    let hour = 10 * REFUSALS_PERIOD_MS;
    for i in 0..50 {
        a.count_hold_refused(full(false, 100 - i), hour + i)
            .await
            .unwrap();
        b.count_hold_refused(full(true, i), hour + i).await.unwrap();
    }
    a.count_hold_refused(full(true, 5), hour + REFUSALS_PERIOD_MS)
        .await
        .unwrap();
    a.count_hold_refused(HoldRefusal::of(HoldRefused::NotCounted), hour)
        .await
        .unwrap();
    let rows: Vec<(i64, String, bool, i64, Option<i64>)> = c
        .query(
            "SELECT hour, why, in_review, refused, open_for_ms FROM new_holds_refused ORDER BY 1, 2, 3",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
        .collect();
    assert_eq!(
        rows,
        [
            (10, "full".to_owned(), false, 50, Some(100)),
            (10, "full".to_owned(), true, 50, Some(49)),
            (10, "not_counted".to_owned(), false, 1, None),
            (11, "full".to_owned(), true, 1, Some(5)),
        ]
    );
    let total = b.holds_refused(HoldRefused::Full).await.unwrap();
    assert_eq!(
        (total.refused, total.last_at),
        (101, Some(hour + REFUSALS_PERIOD_MS))
    );
    let none = b.holds_refused(HoldRefused::Closed).await.unwrap();
    assert_eq!((none.refused, none.last_at), (0, None));
}
