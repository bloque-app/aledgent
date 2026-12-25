// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The adapter reports a new sequence of the settlement layer's record to the core (amendment
//! 0041, `T-043-15`, `[PENDING AMENDMENT 0041]`, `REQ-SA-10` as proposed): when it finds the reset
//! live with nothing of the chain before it left unreported, and once per sequence it moved to on
//! its own (a first start). It reports nothing of the new chain to a core that refused to follow
//! it; a refusal or a core that cannot take the input yet is reported again every ten minutes.

use ingress::testkit::ANCHOR_INTERVAL_MS;
use ledger_core::settlement::{FinalisedHead, SETTLEMENT_EPOCHS};
use serde_json::Value;
use settle::CrashPoint;
use settle::adapter::{EPOCH_ALERT, EPOCH_RETRY, EPOCH_UNSUPPORTED_ALERT};
use settle::chain::Chain;
use settle::chain::fake::ReaderFault;
use settle::store::Store;
use settle::testkit::{INSTANCE, Kit, KitOptions, chain_usd};

/// A kit whose book is named, its core at `generation`, after its first step.
async fn kit(generation: u64) -> Kit {
    kit_with(generation, true).await
}

/// [`kit`], with `report_resets` as given.
async fn kit_with(generation: u64, report_resets: bool) -> Kit {
    let mut k = Kit::start_with(KitOptions {
        named_book: true,
        core_generation: generation,
        report_resets,
        ..KitOptions::default()
    })
    .await;
    assert_ne!(k.book(), [0; 32], "the book is named");
    assert!(k.step().await.unwrap().serving, "{:?}", k.adapter.status());
    k
}

async fn open(k: &Kit, prefix: &str) -> usize {
    k.store
        .alerts()
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.key.starts_with(prefix) && a.cleared_at.is_none())
        .count()
}

async fn sent(k: &Kit, kind: &str) -> usize {
    k.store
        .reports()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.kind == kind)
        .count()
}

/// The core's answer the adapter keeps for the instance's latest sequence.
async fn kept(k: &Kit) -> Option<String> {
    k.store
        .report(&format!("settle/epoch/{INSTANCE}"))
        .await
        .unwrap()
        .and_then(|r| r.verdict)
}

fn deposits(k: &Kit, n: usize, amount: u128) {
    let from = [0x77; 32];
    k.chain.mint(from, &chain_usd(), 1_000);
    for _ in 0..n {
        k.chain
            .deposit(from, INSTANCE, [0x42; 32], &chain_usd(), amount);
        k.chain.produce();
    }
}

/// The amounts of the deposits the core took in.
fn core_amounts(k: &Kit) -> Vec<u64> {
    k.core_settlement(|s| {
        s.all_ingested()
            .filter_map(|i| i.observation.movement.as_ref().map(|m| m.amount.get()))
            .collect()
    })
    .unwrap()
}

/// A withdrawal of 250 by a new party, through ingress: its status and reply, and if it was taken,
/// the reply to its `submit_outbound` and the expiry of the instruction built.
async fn try_withdrawal(k: &Kit, label: &str) -> (u16, Value, Option<u64>) {
    let alice = k.d.party(&format!("alice-{label}"), 10_000).await;
    let (s, v) = k.withdraw(&alice, 250, &format!("w-{label}")).await;
    if s != 200 {
        return (s, v, None);
    }
    let reference = v["operation_reference"].as_str().unwrap().to_owned();
    let (s, v) = k.submit(&alice, &reference).await;
    let expiry = k
        .core_settlement(|st| st.pending().map(|i| i.expiry()).max())
        .flatten();
    (s, v, expiry)
}

/// The adapter's last declaration to the core: whether it serves, now.
fn declared_available(k: &Kit) -> bool {
    k.core_settlement(|s| s.status().copied())
        .flatten()
        .is_some_and(|st| st.available(k.now()))
}

/// The block of the instance's last reset.
async fn reset_block(k: &Kit) -> u64 {
    let fin = k.chain.finalized().await.unwrap();
    k.chain
        .chain_epoch(&fin, INSTANCE)
        .await
        .unwrap()
        .unwrap()
        .at
}

/// `REQ-SA-10` (amendment 0041): a reset of the running adapter's instance, for its own book,
/// with nothing of the chain before it unreported, is reported; the core takes it (its head
/// restarts at the reset's block and position 0); the adapter moves to the new chain with no
/// alert, and its entries and heads reach the core from position 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_live_reset_is_followed() {
    let mut k = kit(SETTLEMENT_EPOCHS).await;
    k.chain.advance(1);
    k.step().await.unwrap();
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.advance(1);
    k.step().await.unwrap();
    let at = reset_block(&k).await;
    assert_eq!(kept(&k).await.as_deref(), Some("started"));
    assert_eq!(
        k.core_settlement(|s| s.epoch().map(|e| (e.epoch, e.at)))
            .unwrap(),
        Some((1, at))
    );
    assert!(
        k.core_head()
            .is_some_and(|h| h.height >= at && h.next_seq == 0),
        "{:?}",
        k.core_head()
    );
    assert_eq!(open(&k, "reset:").await, 0);
    assert_eq!(open(&k, EPOCH_ALERT).await, 0);
    deposits(&k, 2, 5);
    k.chain.finalize_all();
    assert_eq!(k.step().await.unwrap().observed, 2);
    assert_eq!(core_amounts(&k), vec![5, 5]);
    let fin = k.chain.finalized().await.unwrap();
    assert_eq!(
        k.core_head(),
        Some(FinalisedHead {
            height: fin.number,
            next_seq: 2
        })
    );
    // Reported once: the confirmation is kept.
    let epochs = sent(&k, "epoch").await;
    for _ in 0..3 {
        k.chain.advance(1);
        k.step().await.unwrap();
    }
    assert_eq!(sent(&k, "epoch").await, epochs);
}

/// `REQ-SA-10`: a core that refuses the start (it holds final records of the chain before at the
/// positions the new one reuses) gets nothing of the new chain: `epoch:` (pages) and `reset:`.
/// The start is reported again every ten minutes, not every step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_refused_start_stops_the_adapter() {
    let mut k = kit(SETTLEMENT_EPOCHS).await;
    deposits(&k, 2, 1);
    k.chain.finalize_all();
    assert_eq!(k.step().await.unwrap().observed, 2);
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.produce();
    deposits(&k, 1, 7);
    k.chain.finalize_all();
    assert_eq!(k.step().await.unwrap().observed, 0);
    assert_eq!(kept(&k).await.as_deref(), Some("refused:earlier_final"));
    assert_eq!(open(&k, &format!("{EPOCH_ALERT}:{INSTANCE}:1")).await, 1);
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
    let attempts = k
        .store
        .report(&format!("settle/epoch/{INSTANCE}"))
        .await
        .unwrap()
        .unwrap()
        .sent_at;
    for _ in 0..3 {
        k.chain.advance(1);
        assert_eq!(k.step().await.unwrap().observed, 0);
    }
    assert_eq!(core_amounts(&k), vec![1, 1], "nothing of the new chain");
    let r = k.store.report(&format!("settle/epoch/{INSTANCE}")).await;
    assert_eq!(r.unwrap().unwrap().sent_at, attempts, "not asked again yet");
    k.d.clock.advance(EPOCH_RETRY);
    k.chain.advance(1);
    k.step().await.unwrap();
    let r = k.store.report(&format!("settle/epoch/{INSTANCE}")).await;
    assert!(r.unwrap().unwrap().sent_at > attempts, "asked again");
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
}

/// A core before amendment 0041's generation cannot take the start: on a live reset the adapter
/// stops as before (`reset:`), with a non-paging `epoch-unsupported:`; once the core is upgraded,
/// the start is reported again when due, taken, the stop lifted, and the new chain reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_core_upgraded_later_follows_the_reset() {
    let mut k = kit(0).await;
    k.chain.advance(1);
    k.step().await.unwrap();
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.produce();
    deposits(&k, 1, 3);
    k.chain.finalize_all();
    assert_eq!(k.step().await.unwrap().observed, 0);
    assert_eq!(
        kept(&k).await.as_deref(),
        Some("refused:ERR-MalformedCommand")
    );
    assert_eq!(open(&k, EPOCH_UNSUPPORTED_ALERT).await, 1);
    assert_eq!(open(&k, &format!("{EPOCH_ALERT}:")).await, 0);
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
    // Held: the adapter declares that it does not serve, so a withdrawal is refused rather than
    // built from the chain before's head.
    assert!(!declared_available(&k));
    let (s, v, _) = try_withdrawal(&k, "held").await;
    assert_eq!(v["error"], "ERR-SettlementLayerUnavailable", "{s} {v}");
    // The core's in-place upgrade, then the next attempt.
    k.d.core
        .checkpoint(|l, _| l.set_generation(SETTLEMENT_EPOCHS, false))
        .unwrap();
    k.d.clock.advance(EPOCH_RETRY);
    k.chain.advance(1);
    k.step().await.unwrap();
    assert_eq!(kept(&k).await.as_deref(), Some("started"));
    assert_eq!(open(&k, "reset:").await, 0);
    assert_eq!(open(&k, EPOCH_UNSUPPORTED_ALERT).await, 0);
    k.chain.advance(1);
    let step = k.step().await.unwrap();
    assert_eq!(step.observed, 1);
    assert_eq!(core_amounts(&k), vec![3]);
    // The hold is lifted: declared serving again, and a withdrawal is built from the new chain's
    // head, its expiry above the finalised height.
    assert!(!step.held);
    assert!(declared_available(&k));
    let (s, v, expiry) = try_withdrawal(&k, "lifted").await;
    assert_eq!(s, 200, "{v}");
    let fin = k.chain.finalized().await.unwrap();
    assert!(
        expiry.is_some_and(|e| e > fin.number),
        "{expiry:?} at {}",
        fin.number
    );
}

/// `report_resets` off (the default, until the core runs a build that knows the input): nothing
/// is reported, and a live reset stops the adapter as before amendment 0041, even for a core that
/// would follow it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_off_by_default_nothing_is_reported() {
    let mut k = Kit::start_with(KitOptions {
        named_book: true,
        core_generation: SETTLEMENT_EPOCHS,
        ..KitOptions::default()
    })
    .await;
    assert!(!k.adapter.config().report_resets);
    assert!(k.step().await.unwrap().serving);
    k.chain.advance(1);
    k.step().await.unwrap();
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.advance(1);
    k.step().await.unwrap();
    k.d.clock.advance(EPOCH_RETRY);
    k.chain.advance(1);
    k.step().await.unwrap();
    assert_eq!(sent(&k, "epoch").await, 0);
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
    assert_eq!(k.core_settlement(|s| s.epoch()).unwrap(), None);
}

/// A reset that names another book: the core refuses it, and the adapter stops until `refound`
/// (the book was re-founded), with no `epoch:` alert.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_another_book_s_reset_stops_until_refound() {
    let mut k = kit(SETTLEMENT_EPOCHS).await;
    k.chain.advance(1);
    k.step().await.unwrap();
    k.chain.reset_for(INSTANCE, 0, [0xEE; 32]);
    k.chain.advance(1);
    k.step().await.unwrap();
    assert_eq!(kept(&k).await.as_deref(), Some("refused:other_book"));
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
    assert_eq!(open(&k, &format!("{EPOCH_ALERT}:")).await, 0);
    assert_eq!(k.core_settlement(|s| s.epoch()).unwrap(), None);
    // While it is open, nothing is retried.
    let r = k.store.report(&format!("settle/epoch/{INSTANCE}")).await;
    let at = r.unwrap().unwrap().sent_at;
    k.d.clock.advance(EPOCH_RETRY);
    k.chain.advance(1);
    k.step().await.unwrap();
    let r = k.store.report(&format!("settle/epoch/{INSTANCE}")).await;
    assert_eq!(r.unwrap().unwrap().sent_at, at);
}

/// Amendment 0041: entries of the chain before the reset past the verified head, never reported,
/// keep the reset from being followed (`reset:`, as before); the start is not reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_reset_with_unreported_entries_is_not_followed() {
    let mut k = kit(SETTLEMENT_EPOCHS).await;
    k.chain.advance(1);
    k.step().await.unwrap();
    deposits(&k, 1, 4);
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.produce();
    k.chain.finalize_all();
    assert_eq!(k.step().await.unwrap().observed, 0);
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
    assert_eq!(sent(&k, "epoch").await, 0);
    assert_eq!(k.core_settlement(|s| s.epoch()).unwrap(), None);
}

/// Test's case on 28 Oct (amendment 0041): the instance was reset before the adapter's first start,
/// which moved itself to the new chain (a cursor of 13 back to 0) while the core, before the
/// amendment's generation, could not take the start (`epoch-unsupported:`, not paging) and the
/// adapter went on. Once the core is upgraded the start is reported when due and taken; the core's
/// head restarts on the new chain and takes the adapter's next head; it is not reported again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_first_start_reports_the_sequence_once() {
    let mut k = Kit::start_with(KitOptions {
        named_book: true,
        anchoring: true,
        report_resets: true,
        ..KitOptions::default()
    })
    .await;
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.advance(1);
    k.store.advance_cursor(INSTANCE, 13).await.unwrap();
    assert!(k.step().await.unwrap().serving);
    assert_eq!(k.store.cursor(INSTANCE).await.unwrap(), 0);
    assert_eq!(
        kept(&k).await.as_deref(),
        Some("refused:ERR-MalformedCommand")
    );
    assert_eq!(open(&k, EPOCH_UNSUPPORTED_ALERT).await, 1);
    assert_eq!(open(&k, "reset:").await, 0);
    // It goes on: the new chain's entries reach the core. The adapter is held by
    // `epoch-unsupported:` alone (no `reset:`), so withdrawals are refused meanwhile.
    deposits(&k, 1, 9);
    k.chain.finalize_all();
    let step = k.step().await.unwrap();
    assert_eq!(step.observed, 1);
    assert!(step.held);
    assert!(!declared_available(&k));
    let (_, v, _) = try_withdrawal(&k, "unsupported").await;
    assert_eq!(v["error"], "ERR-SettlementLayerUnavailable");
    // The core's in-place upgrade.
    k.d.core
        .checkpoint(|l, _| l.set_generation(SETTLEMENT_EPOCHS, false))
        .unwrap();
    k.d.clock.advance(EPOCH_RETRY);
    k.chain.advance(1);
    k.step().await.unwrap();
    assert_eq!(kept(&k).await.as_deref(), Some("started"));
    assert_eq!(open(&k, EPOCH_UNSUPPORTED_ALERT).await, 0);
    let fin = k.chain.finalized().await.unwrap();
    assert_eq!(
        k.core_head(),
        Some(FinalisedHead {
            height: fin.number,
            next_seq: 1
        })
    );
    let epochs = sent(&k, "epoch").await;
    let reads = k.chain.reads();
    k.d.clock.advance(EPOCH_RETRY);
    k.chain.advance(1);
    k.step().await.unwrap();
    assert_eq!(sent(&k, "epoch").await, epochs);
    assert_eq!(
        k.chain.reads().epochs,
        reads.epochs,
        "no epoch read once confirmed"
    );
}

/// Review of #97, M1: entries the adapter verified before a reset but the core had not taken in
/// (a crash between the two) reach the core before the reset is followed; `reset_chain` would
/// drop them. Here the deposit, once final in the core at position 0, makes the start refused
/// (`earlier_final`, decision 3): the adapter stops with `epoch:` and `reset:`, held.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_verified_entries_reach_the_core_before_a_reset() {
    let mut k = kit(SETTLEMENT_EPOCHS).await;
    k.chain.advance(1);
    k.step().await.unwrap();
    deposits(&k, 1, 4);
    k.chain.finalize_all();
    k.adapter.crash_at(CrashPoint::AfterObserve);
    assert!(k.step().await.is_err());
    let v = k.store.verified_head(INSTANCE).await.unwrap().unwrap();
    assert!(
        k.store.cursor(INSTANCE).await.unwrap() < v.position,
        "verified and not reported"
    );
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.advance(1);
    k.restart();
    k.step().await.unwrap();
    k.chain.advance(1);
    let step = k.step().await.unwrap();
    assert_eq!(
        core_amounts(&k),
        vec![4],
        "the verified entry reached the core"
    );
    assert_eq!(kept(&k).await.as_deref(), Some("refused:earlier_final"));
    assert_eq!(open(&k, &format!("{EPOCH_ALERT}:{INSTANCE}:1")).await, 1);
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
    assert!(step.held);
    let (_, v, _) = try_withdrawal(&k, "m1").await;
    assert_eq!(v["error"], "ERR-SettlementLayerUnavailable");
}

/// Review of #99, M1 (the default configuration, prod's planned reset): with `report_resets` off a
/// live reset stops the adapter (`reset:`) and it sends no head of the new chain; it declares that
/// it does not serve, so a withdrawal through ingress is refused rather than built from the
/// chain before's head and born expired.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_live_reset_with_the_switch_off_holds_withdrawals() {
    let mut k = kit_with(SETTLEMENT_EPOCHS, false).await;
    deposits(&k, 1, 1);
    k.chain.finalize_all();
    k.step().await.unwrap();
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.advance(3);
    k.step().await.unwrap();
    k.chain.advance(30);
    let step = k.step().await.unwrap();
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
    assert!(step.serving && step.held);
    assert!(!declared_available(&k));
    let (s, v, expiry) = try_withdrawal(&k, "off").await;
    assert_eq!(v["error"], "ERR-SettlementLayerUnavailable", "{s} {v}");
    assert_eq!(expiry, None, "no instruction built");
}

/// Review of #99, M1: a start the core refused (`earlier_final`) holds the adapter: no head of the
/// new chain is sent, and it declares that it does not serve, so a withdrawal is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_refused_start_holds_withdrawals() {
    let mut k = kit(SETTLEMENT_EPOCHS).await;
    deposits(&k, 2, 1);
    k.chain.finalize_all();
    k.step().await.unwrap();
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.advance(2);
    k.step().await.unwrap();
    k.chain.advance(30);
    let step = k.step().await.unwrap();
    assert_eq!(open(&k, &format!("{EPOCH_ALERT}:{INSTANCE}:1")).await, 1);
    assert!(step.held);
    assert!(!declared_available(&k));
    let (s, v, expiry) = try_withdrawal(&k, "refused").await;
    assert_eq!(v["error"], "ERR-SettlementLayerUnavailable", "{s} {v}");
    assert_eq!(expiry, None);
}

/// Review of #97, S1: the anchor sequence moved on an empty chain and the reader missed the
/// `AnchorHeadSet` event. The sync stops as a reset, as before amendment 0041, rather than go on
/// idle with the old sequence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_reset_the_reader_missed_still_stops() {
    let mut k = kit_with(SETTLEMENT_EPOCHS, false).await;
    k.chain.advance(1);
    k.step().await.unwrap();
    k.chain.hide_resets(true);
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.advance(1);
    k.step().await.unwrap();
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
}

/// The same with `report_resets` on and entries on the chain before the reset: the new chain is
/// empty like the head last verified, so nothing but the anchor sequence shows the reset. It is not
/// followed while no read shows it, since a reader that missed it may have missed entries too, and
/// the entries it did read are the old chain's. Once a read shows it, it takes its normal path:
/// stopped for good with entries never reported, followed with none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_missed_reset_of_an_empty_chain_loses_no_entry() {
    for (report, landed) in [(true, 2), (true, 0), (false, 2)] {
        let case = format!("report {report}, {landed} deposits");
        let mut k = kit_with(SETTLEMENT_EPOCHS, report).await;
        k.chain.advance(1);
        k.step().await.unwrap();
        deposits(&k, landed, 5);
        k.chain.hide_resets(true);
        k.chain.reset_for(INSTANCE, 0, k.book());
        k.chain.finalize_all();
        for i in 0..3 {
            k.chain.advance(1);
            let held = k.step().await.unwrap().held;
            assert_eq!(kept(&k).await, None, "{case}, step {i}: a start reported");
            assert_eq!(open(&k, "reset:").await, 1, "{case}, step {i}");
            assert!(held, "{case}, step {i}");
            assert!(!declared_available(&k), "{case}, step {i}");
        }
        k.chain.hide_resets(false);
        for _ in 0..2 {
            k.chain.advance(1);
            k.step().await.unwrap();
        }
        let followed = report && landed == 0;
        assert_eq!(
            kept(&k).await.as_deref(),
            followed.then_some("started"),
            "{case}"
        );
        assert_eq!(
            open(&k, "reset:").await,
            usize::from(!followed),
            "{case}, shown"
        );
        assert_eq!(core_amounts(&k), Vec::<u64>::new(), "{case}");
    }
}

/// Review of #97, S2: once a start is taken, every epoch alert of the instance is cleared, an
/// earlier sequence's page included (the core follows the latest). (S3, which codes page, is
/// `adapter::tests::t043_15_only_a_malformed_command_is_unsupported`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_taken_start_clears_every_epoch_alert() {
    let mut k = kit(SETTLEMENT_EPOCHS).await;
    // A stale page of an earlier sequence, and a warning.
    let now = k.now();
    k.store
        .raise(&format!("{EPOCH_ALERT}:{INSTANCE}:7"), "old", now)
        .await
        .unwrap();
    k.store
        .raise(
            &format!("{EPOCH_UNSUPPORTED_ALERT}:{INSTANCE}:6"),
            "old",
            now,
        )
        .await
        .unwrap();
    k.chain.advance(1);
    k.step().await.unwrap();
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.advance(1);
    k.step().await.unwrap();
    assert_eq!(kept(&k).await.as_deref(), Some("started"));
    assert_eq!(open(&k, &format!("{EPOCH_ALERT}:")).await, 0);
    assert_eq!(open(&k, EPOCH_UNSUPPORTED_ALERT).await, 0);
}

/// Decision 6 made exact: with `report_resets` on, the operator's gap names the sequence of the
/// chain it is of (the instance's at the head), so a start of that sequence keeps it; off, it
/// names none, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_the_operators_gap_names_its_sequence() {
    for report in [true, false] {
        let mut k = kit_with(SETTLEMENT_EPOCHS, report).await;
        k.chain.reset_for(INSTANCE, 0, k.book());
        k.chain.advance(1);
        let _ = k.step().await;
        if !report {
            k.adapter.refound().await.unwrap();
            k.step().await.unwrap();
        }
        deposits(&k, 3, 1);
        k.chain.advance(300);
        k.step().await.unwrap();
        assert_eq!(open(&k, "unreadable:").await, 1, "report_resets {report}");
        let (from, to) = k.adapter.record_operator_gap(0, 3).await.unwrap();
        let body = k
            .store
            .report(&format!("settle/gap/{INSTANCE}/{from}/{to}"))
            .await
            .unwrap()
            .unwrap()
            .body;
        let sequence = reset_sequence(&k).await;
        if report {
            assert_eq!(body["sequence"], sequence, "{body}");
        } else {
            assert!(body.get("sequence").is_none(), "{body}");
        }
        // The core holds it (here under the sequence it took, so as the untagged end).
        assert_eq!(k.core_settlement(|s| s.gap_end()).unwrap(), to);
    }
}

/// The sequence of the instance's last reset.
async fn reset_sequence(k: &Kit) -> u32 {
    let fin = k.chain.finalized().await.unwrap();
    k.chain
        .chain_epoch(&fin, INSTANCE)
        .await
        .unwrap()
        .unwrap()
        .epoch
}

/// The delta review's finding 1: a reset found only after the adapter fell behind the node's
/// events (no history endpoint) is not a range to record as a gap, which would take the new chain's
/// head as the old one's and drop the new chain's entries below it. The sync stops as a reset that
/// is never followed (`reset:`, held), the operator's gap is refused, and nothing of the new chain
/// reaches the core, with either switch position.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_reset_found_too_late_is_not_a_gap() {
    for report in [true, false] {
        let mut k = kit_with(SETTLEMENT_EPOCHS, report).await;
        deposits(&k, 2, 1);
        k.chain.finalize_all();
        k.step().await.unwrap();
        // The reset, and the new chain's own deposits, while the adapter is not stepping.
        k.chain.reset_for(INSTANCE, 0, k.book());
        deposits(&k, 5, 7);
        k.chain.advance(300);
        k.chain.finalize_all();
        let step = k.step().await.unwrap();
        assert_eq!(
            open(&k, &format!("reset:{INSTANCE}")).await,
            1,
            "[{report}]"
        );
        assert_eq!(open(&k, "unreadable:").await, 0, "[{report}]");
        let reset = k
            .store
            .alerts()
            .await
            .unwrap()
            .into_iter()
            .find(|a| a.key == format!("reset:{INSTANCE}"))
            .unwrap();
        assert!(
            reset.detail.contains("could not be read"),
            "{}",
            reset.detail
        );
        assert!(
            k.adapter.record_operator_gap(2, 5).await.is_err(),
            "[{report}]"
        );
        for _ in 0..3 {
            k.d.clock.advance(EPOCH_RETRY);
            k.chain.advance(1);
            k.step().await.unwrap();
        }
        assert!(step.held || k.step().await.unwrap().held);
        assert_eq!(
            core_amounts(&k),
            vec![1, 1],
            "[{report}] nothing of the new chain"
        );
        assert_eq!(
            k.core_settlement(|s| s.epoch()).unwrap(),
            None,
            "[{report}] not followed"
        );
        assert_eq!(sent(&k, "epoch").await, 0, "[{report}] never reported");
        let (_, v, _) = try_withdrawal(&k, &format!("late-{report}")).await;
        assert_eq!(v["error"], "ERR-SettlementLayerUnavailable");
    }
}

/// The delta review's finding 2: a gap that names its sequence, refused by a core before the
/// amendment's generation (`ERR-MalformedCommand`), is sent again without it and recorded; at the
/// generation it is recorded as sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_tagged_gap_a_core_cannot_take_is_sent_plain() {
    for generation in [0, SETTLEMENT_EPOCHS] {
        let mut k = kit_with(generation, true).await;
        k.chain.reset_for(INSTANCE, 0, k.book());
        k.chain.advance(1);
        let _ = k.step().await;
        if open(&k, "reset:").await > 0 {
            k.adapter.refound().await.unwrap();
        }
        k.step().await.unwrap();
        deposits(&k, 3, 1);
        k.chain.advance(300);
        k.step().await.unwrap();
        assert_eq!(open(&k, "unreadable:").await, 1, "gen {generation}");
        let (from, to) = k.adapter.record_operator_gap(0, 3).await.unwrap();
        let verdict = |key: String| {
            let s = k.store.clone();
            async move { s.report(&key).await.unwrap().and_then(|r| r.verdict) }
        };
        let tagged = verdict(format!("settle/gap/{INSTANCE}/{from}/{to}")).await;
        let plain = verdict(format!("settle/gap/{INSTANCE}/{from}/{to}/untagged")).await;
        let recorded = k
            .core_settlement(|s| s.gaps().len() as u64 + s.gap_end())
            .unwrap();
        if generation == 0 {
            assert_eq!(tagged.as_deref(), Some("refused:ERR-MalformedCommand"));
            assert!(plain.is_some_and(|v| !v.starts_with("refused")));
            assert_eq!(
                k.core_settlement(|s| s.gaps().len()).unwrap(),
                1,
                "recorded"
            );
        } else {
            assert!(tagged.is_some_and(|v| !v.starts_with("refused")));
            assert_eq!(plain, None);
            assert!(recorded >= to);
        }
        assert_eq!(open(&k, "gap:").await, 0);
    }
}

/// The delta review's finding 7: a reset stopped for verified entries the core had not taken in
/// is retried (`retry_epoch`) once the switch is on: they are reported first. Here the switch is
/// off when the reset is found, so it stops; turned on, the retry reports the entry (and the start
/// is then refused `earlier_final`, decision 3).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_reset_stopped_for_unreported_entries_is_retried() {
    let mut k = kit_with(SETTLEMENT_EPOCHS, false).await;
    k.chain.advance(1);
    k.step().await.unwrap();
    deposits(&k, 1, 4);
    k.chain.finalize_all();
    k.adapter.crash_at(CrashPoint::AfterObserve);
    assert!(k.step().await.is_err());
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.advance(1);
    k.restart();
    k.step().await.unwrap();
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
    assert!(core_amounts(&k).is_empty(), "not reported yet");
    k.reconfigure(|c| c.report_resets = true);
    k.chain.advance(1);
    k.step().await.unwrap();
    assert_eq!(core_amounts(&k), vec![4], "reported by the retry");
    assert_eq!(kept(&k).await.as_deref(), Some("refused:earlier_final"));
}

/// The delta review's finding 6: the retry follows only a stop the core may still lift. A reset
/// found too late to read the chain before it is never followed, even with an epoch alert open
/// that would otherwise send it to the retry (here a stale page of an earlier sequence, on a book
/// with no final record a start would be refused for).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_the_retry_never_follows_a_reset_it_could_not_read() {
    let mut k = kit(SETTLEMENT_EPOCHS).await;
    k.chain.advance(1);
    k.step().await.unwrap();
    let now = k.now();
    k.store
        .raise(
            &format!("{EPOCH_ALERT}:{INSTANCE}:9"),
            "an earlier page",
            now,
        )
        .await
        .unwrap();
    k.chain.reset_for(INSTANCE, 0, k.book());
    deposits(&k, 2, 7);
    k.chain.advance(300);
    k.chain.finalize_all();
    k.step().await.unwrap();
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
    for _ in 0..3 {
        k.d.clock.advance(EPOCH_RETRY);
        k.chain.advance(1);
        k.step().await.unwrap();
    }
    assert_eq!(
        k.core_settlement(|s| s.epoch()).unwrap(),
        None,
        "not followed"
    );
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
}

/// The fixes review: one failed events read (no history endpoint) at the step that sees a live
/// reset is not a latch. The adapter stops and is held while the range cannot be read, reads it
/// again each step, and once it reads follows the reset as a live one: the stop closes, and the
/// core takes the start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_transient_read_error_at_a_live_reset_heals() {
    let mut k = kit(SETTLEMENT_EPOCHS).await;
    k.chain.advance(1);
    k.step().await.unwrap();
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.advance(3);
    k.chain.finalize_all();
    // The node cannot serve the blocks for one step.
    k.chain.keep_events(0);
    let _ = k.step().await;
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 1);
    let step = k.step().await;
    assert!(step.is_ok_and(|s| s.held), "held while unreadable");
    assert_eq!(k.core_settlement(|s| s.epoch()).unwrap(), None);
    // It serves again.
    k.chain.keep_events(256);
    for _ in 0..2 {
        k.d.clock.advance(EPOCH_RETRY);
        k.chain.advance(1);
        k.chain.finalize_all();
        k.step().await.unwrap();
    }
    assert_eq!(open(&k, &format!("reset:{INSTANCE}")).await, 0, "healed");
    assert_eq!(
        k.core_settlement(|s| s.epoch().map(|e| e.epoch)).unwrap(),
        Some(1)
    );
    assert!(!k.step().await.unwrap().held);
}

/// The fixes review: the operator's gap asked for before the adapter has stepped past a reset (so
/// no `reset:` refuses it first) is refused by its own check that the chain's sequence is the
/// verified head's, with either switch position; nothing of either chain is skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_no_operator_gap_spans_a_reset_not_yet_stepped() {
    for report in [true, false] {
        let mut k = kit_with(SETTLEMENT_EPOCHS, report).await;
        deposits(&k, 2, 1);
        k.chain.finalize_all();
        k.step().await.unwrap();
        k.chain.reset_for(INSTANCE, 0, k.book());
        deposits(&k, 5, 7);
        k.chain.advance(300);
        k.chain.finalize_all();
        assert_eq!(open(&k, "reset:").await, 0, "not stepped yet");
        let r = k.adapter.record_operator_gap(2, 5).await;
        assert!(
            matches!(&r, Err(settle::AdapterError::Refused(why)) if why.contains("reset under the verified head")),
            "[{report}] {r:?}"
        );
        assert_eq!(core_amounts(&k), vec![1, 1]);
        assert!(k.store.gaps().await.unwrap().is_empty());
    }
}

/// The fixes review: a gap refused for any reason but `ERR-MalformedCommand` (here a link whose
/// token ingress does not know, so the command is refused before the core) is not recorded. The
/// operator's command fails, `gap:` stays open, and neither the cursor nor the accepted head moves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_refused_gap_is_not_recorded() {
    let mut k = kit_with(SETTLEMENT_EPOCHS, false).await;
    deposits(&k, 3, 1);
    k.chain.advance(300);
    k.step().await.unwrap();
    assert_eq!(open(&k, "unreadable:").await, 1);
    let cursor = k.store.cursor(INSTANCE).await.unwrap();
    let accepted = k.store.accepted_head(INSTANCE).await.unwrap();
    let mut refused = settle::Adapter::new(
        k.adapter.config().clone(),
        k.chain.clone(),
        k.store.clone(),
        settle::link::RouterTransport::new(k.d.router.clone(), "not-the-adapters-token"),
        k.lanes.clone(),
        std::sync::Arc::new(k.d.clock.clone()),
    );
    let r = refused.record_operator_gap(0, 3).await;
    assert!(
        matches!(&r, Err(settle::AdapterError::Refused(why)) if why.contains("refused the gap")),
        "{r:?}"
    );
    assert_eq!(open(&k, "gap:").await, 1, "gap: stays open");
    assert_eq!(k.store.cursor(INSTANCE).await.unwrap(), cursor);
    assert_eq!(k.store.accepted_head(INSTANCE).await.unwrap(), accepted);
    assert!(k.store.gaps().await.unwrap().is_empty());
    assert!(
        k.core_settlement(|s| s.gaps().is_empty() && s.gap_end() == 0)
            .unwrap()
    );
}

async fn read(k: &Kit, token: &str) -> ingress::testkit::Reply {
    k.d.call("GET", "/v1/ops/settlement/head", Some(token), &[], None)
        .await
}

/// `T-043-16`: `GET /v1/ops/settlement/head` shows the operator the core's head and the sequence
/// it follows, before and after a reset it follows; the adapter's principal cannot read it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_16_the_head_route_shows_the_sequence() {
    let mut k = kit(SETTLEMENT_EPOCHS).await;
    let op = k.d.operator.token.clone();
    let (status, v) = read(&k, &op).await;
    assert!(status.is_success(), "{status} {v}");
    assert_eq!(v["instance"], INSTANCE);
    assert!(v.get("epoch").is_none(), "{v}");
    k.chain.advance(1);
    k.step().await.unwrap();
    k.chain.reset_for(INSTANCE, 0, k.book());
    k.chain.advance(1);
    k.step().await.unwrap();
    let at = reset_block(&k).await;
    let (_, v) = read(&k, &op).await;
    assert_eq!(v["epoch"]["epoch"], 1);
    assert_eq!(v["epoch"]["at"], at);
    assert_eq!(v["epoch"]["book"], hex::encode(k.book()));
    assert_eq!(v["head"]["next_seq"], 0);
    let (status, v) = read(&k, settle::testkit::ADAPTER_TOKEN).await;
    assert!(!status.is_success(), "{status} {v}");
    assert_eq!(v["error"], "ERR-NotAuthorised");
    // A customer is refused; a principal holding the anchoring authority reads it (decision 8, as
    // `GET /v1/ops/anchors`).
    let alice = k.d.party("alice", 0).await;
    let (status, v) = read(&k, &alice.token).await;
    assert_eq!(status.as_u16(), 403, "{v}");
    assert_eq!(v["error"], "ERR-NotAuthorised");
    let auditor = k.d.party("auditor", 0).await;
    let (status, v) =
        k.d.call(
            "POST",
            "/v1/ops/operator-grants",
            Some(&op),
            &[("client-key", "t043-16-auditor")],
            Some(serde_json::json!({
                "principal": auditor.identity,
                "kinds": ["anchor_checkpoint"],
                "justification": "the auditor anchors on request",
            })),
        )
        .await;
    assert!(status.is_success(), "{status} {v}");
    let (status, v) = read(&k, &auditor.token).await;
    assert!(status.is_success(), "{status} {v}");
    assert_eq!(v["epoch"]["epoch"], 1);
}

/// A start over a pruned node, the light client's only peer (the zombienet suite's "prune node
/// state"): the first read of the blocks since the verified head fails, and the anchor sequence
/// cannot be read right after it either. The step must still stop at the unreadable range and
/// raise `unreadable:`, not end in an error that raises nothing and starts the adapter over for
/// ever (amendment 0041, `T-043-15`; `T-043-04`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_an_unreadable_range_is_raised_when_the_sequence_cannot_be_read_either() {
    for report in [true, false] {
        let mut k = kit_with(SETTLEMENT_EPOCHS, report).await;
        k.chain.reset_for(INSTANCE, 0, k.book());
        k.chain.advance(1);
        let _ = k.step().await;
        if open(&k, "reset:").await > 0 {
            k.adapter.refound().await.unwrap();
        }
        k.step().await.unwrap();
        deposits(&k, 3, 1);
        k.chain.light_client_errors(true);
        k.chain.epoch_blips(1_000);
        k.chain.advance(300);
        let step = k.step().await;
        assert!(step.is_ok(), "[{report}] the step ended in {step:?}");
        assert_eq!(open(&k, "unreadable:").await, 1, "[{report}]");
        assert_eq!(open(&k, "reset:").await, 0, "[{report}] no reset was seen");
    }
}

/// A serving adapter that also anchors, with two deposits taken in, a payout asked for and an anchor
/// due: the next step would sign both.
async fn about_to_sign(report_resets: bool) -> Kit {
    let mut k = Kit::start_with(KitOptions {
        named_book: true,
        core_generation: SETTLEMENT_EPOCHS,
        report_resets,
        anchoring: true,
        ..KitOptions::default()
    })
    .await;
    assert!(k.step().await.unwrap().serving, "{:?}", k.adapter.status());
    deposits(&k, 2, 1);
    k.chain.finalize_all();
    k.step().await.unwrap();
    let alice = k.d.party("alice", 10_000).await;
    k.withdrawal(&alice, 250, "w1").await;
    k.pass(ANCHOR_INTERVAL_MS).await;
    assert_eq!(signed(&k).await, (0, 0), "nothing is signed yet");
    k
}

/// The payouts signed, and the anchors sent.
async fn signed(k: &Kit) -> (usize, usize) {
    (
        k.store.extrinsics().await.unwrap().len(),
        k.chain.anchor_submissions(),
    )
}

/// Steps with neither the range nor the anchor sequence readable: each ends well, the page is open,
/// and nothing is signed or reported.
async fn held_steps(k: &mut Kit, n: usize) {
    let head = k.core_head();
    let heads = sent(k, "head").await;
    for i in 0..n {
        k.chain.advance(1);
        let step = k.step().await;
        assert!(step.is_ok(), "step {i}: {step:?}");
        assert_eq!(open(k, "unreadable:").await, 1, "step {i}");
        assert_eq!(open(k, "reset:").await, 0, "step {i}: no reset was seen");
        assert_eq!(
            (signed(k).await, k.core_head(), sent(k, "head").await),
            ((0, 0), head, heads),
            "step {i}: payouts and anchors signed, the core's head, heads sent"
        );
        assert!(step.is_ok_and(|s| s.held), "step {i}");
        assert!(
            !declared_available(k),
            "step {i}: it declares that it serves"
        );
    }
}

/// `REQ-SA-10`, `REQ-SL-9` (amendment 0041): the instance was reset, and neither the blocks since
/// the verified head nor the anchor sequence can be read. The adapter cannot tell, so it pages and
/// holds: no payout or anchor is signed against the new chain, and no head of it reaches the core.
/// Once the sequence reads, the stop is the reset's, and the page whose way out is a gap closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_nothing_is_signed_while_a_reset_cannot_be_ruled_out() {
    for report in [true, false] {
        let mut k = about_to_sign(report).await;
        k.chain.reset_for(INSTANCE, 0, k.book());
        deposits(&k, 5, 7);
        k.chain.finalize_all();
        k.chain.keep_events(0);
        k.chain.epoch_blips(1_000);
        held_steps(&mut k, 3).await;
        k.chain.epoch_blips(0);
        for _ in 0..2 {
            k.chain.advance(1);
            assert!(k.step().await.unwrap().held, "[{report}]");
            assert_eq!(open(&k, "reset:").await, 1, "[{report}]");
            assert_eq!(open(&k, "unreadable:").await, 0, "[{report}]");
            assert_eq!(signed(&k).await, (0, 0), "[{report}]");
        }
        assert_eq!(core_amounts(&k), vec![1, 1], "[{report}]");
    }
}

/// The same without a reset: held, and once the sequence reads and has not moved, the payout and
/// the anchor go out by themselves, with the range still unreadable and its page open (`REQ-PR-9`).
/// Once the range reads, the page closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_signing_resumes_once_a_reset_is_ruled_out() {
    for report in [true, false] {
        let mut k = about_to_sign(report).await;
        deposits(&k, 3, 7);
        k.chain.finalize_all();
        k.chain.keep_events(0);
        k.chain.epoch_blips(1_000);
        held_steps(&mut k, 3).await;
        k.chain.epoch_blips(0);
        k.chain.advance(1);
        assert!(!k.step().await.unwrap().held, "[{report}]");
        assert_eq!(signed(&k).await, (1, 1), "[{report}]");
        assert_eq!(open(&k, "unreadable:").await, 1, "[{report}]");
        assert!(declared_available(&k), "[{report}]");
        k.chain.keep_events(256);
        k.chain.advance(1);
        k.step().await.unwrap();
        assert_eq!(open(&k, "unreadable:").await, 0, "[{report}]");
        assert_eq!(open(&k, "reset:").await, 0, "[{report}]");
        assert_eq!(core_amounts(&k)[..5], [1, 1, 7, 7, 7], "[{report}]");
    }
}

/// A reset already seen, whose chain before cannot be read, stays a reset when the anchor sequence
/// stops reading: the hold is not lifted, and nothing is signed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_an_unread_sequence_does_not_undo_a_reset_already_seen() {
    for report in [true, false] {
        let mut k = about_to_sign(report).await;
        k.chain.reset_for(INSTANCE, 0, k.book());
        deposits(&k, 5, 7);
        k.chain.finalize_all();
        k.chain.keep_events(0);
        assert!(k.step().await.unwrap().held, "[{report}]");
        assert_eq!(open(&k, "reset:").await, 1, "[{report}]");
        k.chain.epoch_blips(1_000);
        for _ in 0..3 {
            k.chain.advance(1);
            let held = k.step().await.unwrap().held;
            assert_eq!(
                (open(&k, "reset:").await, signed(&k).await),
                (1, (0, 0)),
                "[{report}] the reset's stop, payouts and anchors signed"
            );
            assert_eq!(open(&k, "unreadable:").await, 0, "[{report}]");
            assert!(held, "[{report}]");
        }
    }
}

/// `REQ-SA-10`, `REQ-SL-9`: the instance was reset, the reader missed the reset's event, and the
/// new chain's entries do not lead from the head last verified. The anchor sequence moved, so it
/// is the reset's stop and not a chain mismatch's: held, nothing signed, no head of the new chain
/// to the core, and not followed (what the chain before it held is not known).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_mismatch_under_a_moved_sequence_is_a_reset() {
    for report in [true, false] {
        let mut k = about_to_sign(report).await;
        let (head, heads) = (k.core_head(), sent(&k, "head").await);
        k.chain.hide_resets(true);
        k.chain.reset_for(INSTANCE, 0, k.book());
        deposits(&k, 5, 7);
        k.chain.finalize_all();
        for i in 0..3 {
            k.chain.advance(1);
            let held = k.step().await.unwrap().held;
            assert_eq!(
                (signed(&k).await, k.core_head(), sent(&k, "head").await),
                ((0, 0), head, heads),
                "[{report}] step {i}: payouts and anchors signed, the core's head, heads sent"
            );
            assert_eq!(open(&k, "reset:").await, 1, "[{report}] step {i}");
            assert_eq!(open(&k, "chain:").await, 0, "[{report}] step {i}");
            assert!(held, "[{report}] step {i}");
            assert!(!declared_available(&k), "[{report}] step {i}");
        }
        assert_eq!(core_amounts(&k), vec![1, 1], "[{report}]");
    }
}

/// The same with the anchor sequence unreadable: the mismatch's page stays open, and the adapter
/// holds until the sequence reads. Then the stop is the reset's, and the mismatch's page closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_mismatch_with_the_sequence_unread_holds() {
    for report in [true, false] {
        let mut k = about_to_sign(report).await;
        let (head, heads) = (k.core_head(), sent(&k, "head").await);
        k.chain.hide_resets(true);
        k.chain.reset_for(INSTANCE, 0, k.book());
        deposits(&k, 5, 7);
        k.chain.finalize_all();
        k.chain.epoch_blips(1_000);
        for i in 0..3 {
            k.chain.advance(1);
            let held = k.step().await.unwrap().held;
            assert_eq!(
                (signed(&k).await, k.core_head(), sent(&k, "head").await),
                ((0, 0), head, heads),
                "[{report}] step {i}: payouts and anchors signed, the core's head, heads sent"
            );
            assert_eq!(open(&k, "chain:").await, 1, "[{report}] step {i}");
            assert_eq!(open(&k, "reset:").await, 0, "[{report}] step {i}");
            assert!(held, "[{report}] step {i}");
            assert!(!declared_available(&k), "[{report}] step {i}");
        }
        k.chain.epoch_blips(0);
        k.chain.advance(1);
        assert!(k.step().await.unwrap().held, "[{report}]");
        assert_eq!(open(&k, "reset:").await, 1, "[{report}]");
        assert_eq!(open(&k, "chain:").await, 0, "[{report}]");
        assert_eq!(signed(&k).await, (0, 0), "[{report}]");
    }
}

/// A mismatch without a reset: with the anchor sequence read and unmoved, the payout and the anchor
/// go out with the mismatch's page open (`REQ-PR-9`), at once or, when the sequence could not be
/// read, as soon as it reads. The page closes once the range reads as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t043_15_a_mismatch_under_an_unmoved_sequence_holds_nothing() {
    for (report, unread_first) in [(true, false), (true, true), (false, false), (false, true)] {
        let case = format!("report {report}, unread first {unread_first}");
        let mut k = about_to_sign(report).await;
        deposits(&k, 3, 7);
        k.chain.finalize_all();
        // Misread twice a step: in the steps below, up to the last but one.
        let steps = if unread_first { 2 } else { 1 };
        k.chain.fault_reads(3, ReaderFault::Hide, 2 * steps);
        if unread_first {
            k.chain.epoch_blips(1_000);
            k.chain.advance(1);
            assert!(k.step().await.unwrap().held, "{case}");
            assert_eq!(signed(&k).await, (0, 0), "{case}");
            assert_eq!(open(&k, "chain:").await, 1, "{case}");
            k.chain.epoch_blips(0);
        }
        k.chain.advance(1);
        assert!(!k.step().await.unwrap().held, "{case}");
        assert_eq!(signed(&k).await, (1, 1), "{case}");
        assert_eq!(open(&k, "chain:").await, 1, "{case}");
        assert_eq!(open(&k, "reset:").await, 0, "{case}");
        assert!(declared_available(&k), "{case}");
        assert_eq!(core_amounts(&k), vec![1, 1], "{case}");
        k.chain.advance(1);
        k.step().await.unwrap();
        assert_eq!(open(&k, "chain:").await, 0, "{case}");
        assert_eq!(core_amounts(&k)[..5], [1, 1, 7, 7, 7], "{case}");
    }
}
