// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! How often the core is made to record a comparison (`REQ-PR-5`, `AC-J3.1`, `AC-J3.2`): every
//! twelve hours, and a new difference at once but no oftener than once a day, so no more than three
//! a day, through a restart too; while the adapter works the difference out on every pass, and its
//! alert rings when it grows and each time it falls. The real adapter over the fake settlement
//! layer, ingress and the in-process core (`settle::testkit`).

use ingress::testkit::Party;
use ledger_core::id::{AccountId, account_reference};
use settle::CrashPoint;
use settle::testkit::{INSTANCE, Kit, KitOptions, chain_usd};

const FROM: [u8; 32] = [0x77; 32];
const SIX_HOURS: u64 = 6 * 60 * 60 * 1_000;
const DAY: u64 = 4 * SIX_HOURS;

async fn comparing() -> (Kit, Party) {
    let mut k = Kit::start_with(KitOptions {
        anchoring: true,
        position: 0,
        ..KitOptions::default()
    })
    .await;
    k.drive_ticks();
    assert!(k.step().await.unwrap().serving, "{:?}", k.adapter.status());
    let alice = k.d.party("alice", 0).await;
    k.chain.mint(FROM, &chain_usd(), 1_000_000_000);
    k.pass(1_000).await;
    k.rounds(1).await.unwrap();
    assert_eq!(recorded(&k), (0, 0), "nothing differs yet");
    (k, alice)
}

/// The comparisons that differ and the incidents the book holds.
fn recorded(k: &Kit) -> (usize, usize) {
    k.d.core
        .with_ledger(|l| {
            let a = l.state().anchoring();
            let differ = a.comparisons().iter().filter(|c| c.differs()).count();
            (differ, a.incidents().len())
        })
        .unwrap()
}

/// The layer's position moves by `amount` with no credit in the book.
fn uncredited(k: &Kit, amount: u128) {
    k.chain
        .deposit(FROM, INSTANCE, [0xee; 32], &chain_usd(), amount);
}

async fn next(k: &mut Kit) {
    k.chain.advance(1);
    k.pass(2_000).await;
    k.step().await.unwrap();
}

/// The layer's position changes, and its inbox does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_changes_within_an_interval_share_one_comparison() {
    let (mut k, _) = comparing().await;
    for _ in 0..100 {
        k.chain.fund_position(INSTANCE, &chain_usd(), 1);
        next(&mut k).await;
    }
    assert_eq!(recorded(&k), (1, 1));
}

/// The same when the inbox moves too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_inbox_changes_within_an_interval_share_one_comparison() {
    let (mut k, _) = comparing().await;
    for _ in 0..100 {
        uncredited(&k, 1);
        next(&mut k).await;
    }
    assert_eq!(recorded(&k), (1, 1));
}

/// A restart does not start the twelve hours again; when they have passed, one more is made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_a_restart_keeps_the_interval_and_it_ends() {
    let (mut k, _) = comparing().await;
    for _ in 0..5 {
        k.chain.fund_position(INSTANCE, &chain_usd(), 1);
        next(&mut k).await;
        k.restart();
    }
    assert_eq!(recorded(&k), (1, 1));
    k.pass(SIX_HOURS).await;
    k.chain.fund_position(INSTANCE, &chain_usd(), 1);
    next(&mut k).await;
    assert_eq!(recorded(&k), (1, 1), "six hours are not enough");
    k.pass(SIX_HOURS).await;
    k.chain.fund_position(INSTANCE, &chain_usd(), 1);
    next(&mut k).await;
    next(&mut k).await;
    assert_eq!(recorded(&k), (2, 2));
}

/// A restart loop adds nothing: sixty starts, each with something new to record and each stopped
/// right after the comparison it sends, before its answer is kept. Each asks for the same one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_a_restart_loop_records_no_more() {
    let (mut k, alice) = comparing().await;
    let account = AccountId::parse(alice.account.as_deref().unwrap()).unwrap();
    let to = account_reference(&account);
    let mut stopped = 0;
    for _ in 0..60 {
        k.chain.deposit(FROM, INSTANCE, to, &chain_usd(), 10);
        k.chain.fund_position(INSTANCE, &chain_usd(), 1);
        k.restart();
        k.adapter.crash_at(CrashPoint::AfterCompared);
        k.chain.advance(1);
        k.pass(60_000).await;
        stopped += u32::from(k.step().await.is_err());
    }
    let at = all_recorded(&k);
    assert!((1..=2).contains(&at.len()), "{at:?}");
    assert!(stopped >= 1, "no start was stopped there");
}

/// A comparison whose answer was lost is asked again under its own key, not as another one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_a_lost_answer_records_no_second_comparison() {
    let (mut k, _) = comparing().await;
    k.adapter.crash_at(CrashPoint::AfterCompared);
    k.chain.fund_position(INSTANCE, &chain_usd(), 1);
    k.chain.advance(1);
    assert!(k.step().await.is_err());
    assert_eq!(recorded(&k).0, 1, "the core took it");
    k.restart();
    for _ in 0..3 {
        k.chain.fund_position(INSTANCE, &chain_usd(), 1);
        next(&mut k).await;
    }
    assert_eq!(recorded(&k), (1, 1));
}

/// What the core credits while an answer is lost is not in that answer: it is no difference.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_a_deposit_credited_before_a_lost_answer_returns_rings_nothing() {
    let (mut k, alice) = comparing().await;
    k.adapter.crash_at(CrashPoint::AfterCompared);
    k.chain.fund_position(INSTANCE, &chain_usd(), 1);
    k.chain.advance(1);
    assert!(k.step().await.is_err());
    k.restart();
    let account = AccountId::parse(alice.account.as_deref().unwrap()).unwrap();
    let to = account_reference(&account);
    k.chain.deposit(FROM, INSTANCE, to, &chain_usd(), 700);
    for _ in 0..2 {
        next(&mut k).await;
    }
    assert_eq!(k.balances(&alice).await, (700, 0));
    assert_eq!(figure(&k).await, (Some(1), vec![more(1, 1)]));
    assert_eq!(recorded(&k), (1, 1));
}

/// A small one, then a large one within the interval. The figure follows
/// both, deposits the book credits do not count as a difference, and the alert rings again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_a_large_difference_after_a_small_one_rings_again() {
    let (mut k, alice) = comparing().await;
    k.chain.fund_position(INSTANCE, &chain_usd(), 1);
    next(&mut k).await;
    assert_eq!(figure(&k).await, (Some(1), vec![more(1, 1)]));

    let account = AccountId::parse(alice.account.as_deref().unwrap()).unwrap();
    let to = account_reference(&account);
    k.chain.deposit(FROM, INSTANCE, to, &chain_usd(), 700);
    next(&mut k).await;
    assert_eq!(k.balances(&alice).await, (700, 0));
    assert_eq!(figure(&k).await, (Some(1), vec![more(1, 1)]), "credited");

    uncredited(&k, 5_000);
    next(&mut k).await;
    assert_eq!(figure(&k).await, (Some(5_001), vec![more(2, 5_001)]));
    k.chain.fund_position(INSTANCE, &chain_usd(), 10);
    next(&mut k).await;
    assert_eq!(
        figure(&k).await,
        (Some(5_011), vec![more(2, 5_001)]),
        "it less than doubled"
    );
    k.pass(SIX_HOURS).await;
    k.chain.fund_position(INSTANCE, &chain_usd(), 1);
    next(&mut k).await;
    assert_eq!(
        figure(&k).await,
        (Some(5_012), vec![more(3, 5_012)]),
        "it grew for six hours"
    );
}

/// A surplus hides nothing that goes missing under it: each fall rings at once, whatever is left,
/// and it still shows when the figure is back at zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_what_goes_missing_under_a_surplus_rings_every_time() {
    let (mut k, _) = comparing().await;
    k.chain.fund_position(INSTANCE, &chain_usd(), 100);
    next(&mut k).await;
    assert_eq!(figure(&k).await, (Some(100), vec![more(1, 100)]));
    for (held, ring, fell) in [(50, 1, 50), (49, 2, 1)] {
        k.chain.set_position(INSTANCE, &chain_usd(), held);
        next(&mut k).await;
        let d = i128::try_from(held).unwrap();
        assert_eq!(
            figure(&k).await,
            (Some(d), vec![more(1, d), less(ring, fell)])
        );
        k.restart();
        next(&mut k).await;
        assert_eq!(figure(&k).await.1.len(), 2, "no ring of its own");
    }
    k.chain.set_position(INSTANCE, &chain_usd(), 0);
    next(&mut k).await;
    assert_eq!(figure(&k).await, (Some(0), vec![less(3, 49)]));
    assert_eq!(recorded(&k), (1, 1), "and the core records no more for it");
    k.pass(4 * SIX_HOURS).await;
    next(&mut k).await;
    assert_eq!(figure(&k).await, (Some(0), vec![]));
}

/// Less on the layer than in the book: it rings, and shows for as long as it lasts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_less_than_the_book_shows_while_it_lasts() {
    let (mut k, alice) = comparing().await;
    let account = AccountId::parse(alice.account.as_deref().unwrap()).unwrap();
    let to = account_reference(&account);
    k.chain.deposit(FROM, INSTANCE, to, &chain_usd(), 700);
    next(&mut k).await;
    assert_eq!(figure(&k).await, (Some(0), vec![]));
    k.chain.set_position(INSTANCE, &chain_usd(), 600);
    next(&mut k).await;
    assert_eq!(figure(&k).await, (Some(-100), vec![less(1, 100)]));
    k.pass(8 * SIX_HOURS).await;
    next(&mut k).await;
    assert_eq!(figure(&k).await, (Some(-100), vec![less(1, 100)]));
}

/// A withdrawal the book settles is no fall.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_a_settled_withdrawal_rings_nothing() {
    let (mut k, alice) = comparing().await;
    let account = AccountId::parse(alice.account.as_deref().unwrap()).unwrap();
    let to = account_reference(&account);
    k.chain.deposit(FROM, INSTANCE, to, &chain_usd(), 700);
    next(&mut k).await;
    let op = k.withdrawal(&alice, 250, "w1").await;
    for _ in 0..6 {
        next(&mut k).await;
        assert_eq!(figure(&k).await, (Some(0), vec![]));
    }
    assert_eq!(k.state(&alice, &op).await, "Settled");
    assert_eq!(k.balances(&alice).await, (450, 0));
}

/// A difference that appears and ends again and again: the limits hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_a_repeated_difference_keeps_to_the_interval() {
    let (mut k, _) = comparing().await;
    for n in 0..50 {
        uncredited(&k, 1);
        next(&mut k).await;
        k.chain.set_position(INSTANCE, &chain_usd(), 0);
        next(&mut k).await;
        if n % 7 == 0 {
            k.restart();
        }
    }
    let (differ, _) = recorded(&k);
    assert!((1..=2).contains(&differ), "{differ}");
    assert_eq!(all_recorded(&k).len(), differ);
}

/// The most a day: two days with a checkpoint every hour, and a difference that
/// comes and goes all the while, through restarts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ac_j3_1_never_more_than_three_are_recorded_in_a_day() {
    let (mut k, alice) = comparing().await;
    let account = AccountId::parse(alice.account.as_deref().unwrap()).unwrap();
    let to = account_reference(&account);
    let mut held = 0;
    for n in 0..192u32 {
        k.chain.deposit(FROM, INSTANCE, to, &chain_usd(), 10);
        held += 10;
        next(&mut k).await;
        k.chain.set_position(INSTANCE, &chain_usd(), held + 1);
        next(&mut k).await;
        k.chain.set_position(INSTANCE, &chain_usd(), held);
        k.pass(SIX_HOURS / 24).await;
        next(&mut k).await;
        if n % 5 == 0 {
            k.restart();
        }
    }
    let at = all_recorded(&k);
    for (i, from) in at.iter().enumerate() {
        let day = at[i..].iter().filter(|t| **t < from + DAY);
        assert!(day.count() <= 3, "{at:?}");
    }
    assert!(at.len() >= 3, "they are still compared: {}", at.len());
    let anchors =
        k.d.core
            .with_ledger(|l| l.state().anchoring().checkpoints().count())
            .unwrap();
    assert!(anchors > 40, "{anchors}");
}

/// A new difference recorded between two regular comparisons does not make a checkpoint wait longer
/// than the interval, also on the first day, which still counts the eight an earlier version may have
/// recorded: one every six hours, and as many new differences.
#[test]
fn ac_j3_1_a_checkpoint_never_waits_longer_than_the_interval() {
    use settle::difference::{EVERY, MOST_A_DAY, Slot, Watch};
    const STEP: u64 = 10 * 60 * 1_000;
    const START: u64 = 10 * DAY;
    for hours in 0..12u64 {
        let mut w = Watch {
            next_seq: Some(1),
            recorded: (0..8).map(|i| START - SIX_HOURS / 2 * i).collect(),
            regular_at: Some(START),
            immediate_at: Some(START - SIX_HOURS / 2),
            ..Watch::default()
        };
        let mut waits_from = START;
        for i in 1..=6 * 24 * 4 {
            let now = START + STEP * i;
            // A surplus that appears `hours` after each comparison and is gone by the next.
            let held = u64::from(now - waits_from >= hours * 6 * STEP);
            w.seen(&[("USD".to_owned(), held)], now);
            assert!(now - waits_from <= EVERY, "{hours} h: {}", now - waits_from);
            if let Some(slot) = w.may_ask(true, true, now) {
                if waits_from == START {
                    assert_eq!((now, slot), (START + EVERY, Slot::Regular), "{hours} h");
                    let day = w.recorded.iter().filter(|at| **at > now - DAY).count();
                    assert!(day >= MOST_A_DAY, "the day's are used up: {day}");
                }
                w.recorded.retain(|at| *at > now - DAY);
                w.recorded.push(now);
                match slot {
                    Slot::Regular => w.regular_at = Some(now),
                    _ => w.immediate_at = Some(now),
                }
                w.differed = held > 0;
                waits_from = now;
                // The first day still counts what the earlier version recorded.
                assert!(i <= 6 * 24 || w.recorded.len() <= MOST_A_DAY, "{hours} h");
            }
        }
    }
}

/// Restarts do not free either limit: after a regular comparison and a new difference's, a start
/// every half hour, each with a difference that is new, records only the regular one that is due.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ac_j3_1_restarts_give_no_more_comparisons_of_either_kind() {
    let (mut k, _) = comparing().await;
    for _ in 0..2 {
        k.chain.fund_position(INSTANCE, &chain_usd(), 1);
        next(&mut k).await;
        k.chain.set_position(INSTANCE, &chain_usd(), 0);
        next(&mut k).await;
    }
    assert_eq!(
        all_recorded(&k).len(),
        2,
        "a regular one and a new difference"
    );
    for made in [2, 3] {
        for _ in 0..22 {
            k.restart();
            k.pass(SIX_HOURS / 12).await;
            k.chain.fund_position(INSTANCE, &chain_usd(), 1);
            next(&mut k).await;
            k.chain.set_position(INSTANCE, &chain_usd(), 0);
            next(&mut k).await;
            assert_eq!(all_recorded(&k).len(), made, "{:?}", all_recorded(&k));
        }
        k.restart();
        if made == 2 {
            k.pass(SIX_HOURS / 6).await;
            k.chain.fund_position(INSTANCE, &chain_usd(), 1);
            next(&mut k).await;
            k.chain.set_position(INSTANCE, &chain_usd(), 0);
            next(&mut k).await;
            assert_eq!(
                all_recorded(&k).len(),
                3,
                "the regular one, twelve hours on"
            );
        }
    }
}

/// With the day's comparisons used up, a new difference is not recorded until one may be; it rings
/// on the next pass all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_a_difference_rings_at_once_with_the_days_comparisons_used_up() {
    let (mut k, _) = comparing().await;
    for wait in [0, 2 * SIX_HOURS] {
        k.pass(wait).await;
        k.chain.fund_position(INSTANCE, &chain_usd(), 1);
        next(&mut k).await;
        k.chain.set_position(INSTANCE, &chain_usd(), 0);
        next(&mut k).await;
    }
    k.chain.fund_position(INSTANCE, &chain_usd(), 1);
    next(&mut k).await;
    k.chain.set_position(INSTANCE, &chain_usd(), 0);
    next(&mut k).await;
    let used = recorded(&k).0;
    assert_eq!(used, 3, "the day's: two regular ones and a new difference");
    let rings = figure(&k).await.1;
    k.chain.set_position(INSTANCE, &chain_usd(), 900);
    next(&mut k).await;
    let (now, after) = figure(&k).await;
    assert_eq!(now, Some(900));
    assert!(
        after.iter().any(|r| r.0 == "more" && r.2 == 900),
        "{after:?}"
    );
    assert_ne!(after, rings);
    k.chain.set_position(INSTANCE, &chain_usd(), 899);
    next(&mut k).await;
    let after = figure(&k).await.1;
    assert!(after.iter().any(|r| r.0 == "less" && r.2 == 1), "{after:?}");
    assert_eq!(recorded(&k).0, used, "not recorded yet");
    for _ in 0..4 {
        k.pass(SIX_HOURS).await;
        next(&mut k).await;
    }
    assert!(recorded(&k).0 > used, "recorded when one may be");
}

/// With nothing that differs, the checkpoints of twelve hours share one comparison.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ac_j3_1_checkpoints_of_twelve_hours_share_a_comparison() {
    let (mut k, alice) = comparing().await;
    let account = AccountId::parse(alice.account.as_deref().unwrap()).unwrap();
    let to = account_reference(&account);
    for _ in 0..48 {
        k.chain.deposit(FROM, INSTANCE, to, &chain_usd(), 10);
        next(&mut k).await;
        k.pass(SIX_HOURS / 12).await;
        next(&mut k).await;
        assert_eq!(figure(&k).await, (Some(0), vec![]));
    }
    k.pass(2 * SIX_HOURS).await;
    for _ in 0..4 {
        next(&mut k).await;
    }
    let (named, most) =
        k.d.core
            .with_ledger(|l| {
                let c = l.state().anchoring().comparisons();
                let named: usize = c.iter().map(|c| c.anchors.len()).sum();
                (named, c.len())
            })
            .unwrap();
    assert!(named >= 20, "{named}");
    assert!(most <= 4, "{most}");
}

/// An anchor's comparison waits with the others, is asked for once, and is made when they are.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ac_j3_1_an_anchors_comparison_waits_while_it_differs_and_is_then_made() {
    let (mut k, alice) = comparing().await;
    k.chain.fund_position(INSTANCE, &chain_usd(), 1);
    next(&mut k).await;
    let account = AccountId::parse(alice.account.as_deref().unwrap()).unwrap();
    let to = account_reference(&account);
    k.chain.deposit(FROM, INSTANCE, to, &chain_usd(), 700);
    for _ in 0..4 {
        k.pass(SIX_HOURS / 6).await;
        next(&mut k).await;
        next(&mut k).await;
    }
    let due = |k: &Kit| {
        k.d.core
            .with_ledger(|l| l.anchor_outbox().comparison_due)
            .unwrap()
    };
    assert!(due(&k), "an anchor waits for its comparison");
    assert_eq!(recorded(&k).0, 1);
    let sent = comparisons_sent(&k).await;
    for _ in 0..20 {
        next(&mut k).await;
    }
    assert_eq!(
        comparisons_sent(&k).await,
        sent,
        "it is not asked for meanwhile"
    );
    k.pass(2 * SIX_HOURS).await;
    next(&mut k).await;
    next(&mut k).await;
    assert!(!due(&k), "made");
    assert_eq!(recorded(&k).0, 2);
}

async fn comparisons_sent(k: &Kit) -> usize {
    use settle::store::Store;
    let reports = k.store.reports().await.unwrap();
    reports.iter().filter(|r| r.kind == "positions").count()
}

/// When the core recorded each comparison, differing or not.
fn all_recorded(k: &Kit) -> Vec<u64> {
    k.d.core
        .with_ledger(|l| {
            let c = l.state().anchoring().comparisons();
            c.iter().map(|c| c.at).collect()
        })
        .unwrap()
}

/// A ring that shows: its direction, its number and its amount.
type Shown = (String, u64, i128);

fn more(ring: u64, amount: i128) -> Shown {
    ("more".to_owned(), ring, amount)
}

fn less(ring: u64, amount: i128) -> Shown {
    ("less".to_owned(), ring, amount)
}

/// The difference the adapter exports, and the rings that show.
async fn figure(k: &Kit) -> (Option<i128>, Vec<Shown>) {
    let s = k.adapter.signals(k.now()).await.unwrap();
    let p = &s.positions[0];
    let rings = p.rings.iter();
    (
        p.difference.as_ref().map(|d| d.parse().unwrap()),
        rings
            .map(|r| (r.direction.clone(), r.ring, r.amount.parse().unwrap()))
            .collect(),
    )
}
