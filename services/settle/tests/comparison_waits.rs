// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! A comparison waits while many final positions are still to be counted (`REQ-PR-5`, `F-032`):
//! the replica answers the adapter's report with the refusal the adapter already takes, and the
//! adapter reports again at its next finalised head. The real adapter over the fake settlement
//! layer, ingress and the in-process core (`settle::testkit`); every tick is the test's own.

use ingress::testkit::Party;
use ledger_core::anchor::Comparison;
use ledger_core::id::{AccountId, account_reference};
use settle::store::Store;
use settle::testkit::{INSTANCE, Kit, KitOptions, chain_usd};

const FROM: [u8; 32] = [0x77; 32];
/// The most final positions waiting with which a comparison is made.
const FEW: u64 = 8;
/// The final positions one tick counts under these rules.
const A_TICK: u64 = 16;

/// A kit whose adapter compares, over a layer that holds nothing yet, and a party with an account.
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
    k.chain.mint(FROM, &chain_usd(), 1_000_000);
    (k, alice)
}

/// `n` deposits of 1 to `party`, in one finalized block.
fn deposit(k: &Kit, party: &Party, n: u64) {
    let account = AccountId::parse(party.account.as_deref().unwrap()).unwrap();
    for _ in 0..n {
        let to = account_reference(&account);
        k.chain.deposit(FROM, INSTANCE, to, &chain_usd(), 1);
    }
    k.chain.advance(1);
}

fn counted(k: &Kit) -> u64 {
    k.core_settlement(|s| s.tally().0).unwrap()
}

/// The final positions the core holds: the deposits, and the anchors the adapter stored.
fn held(k: &Kit) -> u64 {
    k.core_settlement(|s| s.finals_in(INSTANCE, 0, u64::MAX))
        .unwrap()
}

fn latest(k: &Kit) -> Option<Comparison> {
    let read = |s: &ledger_core::anchor::AnchorStore| s.latest_comparison().cloned();
    k.d.core
        .with_ledger(|l| read(l.state().anchoring()))
        .unwrap()
}

/// The verdicts of the adapter's reports so far: those of its comparisons, and every refusal
/// among the others.
async fn verdicts(k: &Kit) -> (Vec<String>, Vec<String>) {
    let mut reports = k.store.reports().await.unwrap();
    reports.sort_by_key(|r| r.sent_at);
    let (compared, others): (Vec<_>, Vec<_>) =
        reports.into_iter().partition(|r| r.kind == "positions");
    let of = |r: Vec<settle::store::ReportRow>| r.into_iter().map(|r| r.verdict.unwrap());
    let refused = of(others).filter(|v| v.starts_with("refused")).collect();
    (of(compared).collect(), refused)
}

/// With eight waiting the comparison is made. With nine it is refused as one the count is far
/// from, the adapter goes on serving, and after the next tick it is made, and still finds a
/// difference that is there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_a_comparison_with_nine_waiting_is_made_after_the_next_tick() {
    let (mut k, alice) = comparing().await;
    deposit(&k, &alice, FEW);
    k.step().await.unwrap();
    assert_eq!(latest(&k).map(|c| (c.cut, c.differs())), Some((FEW, false)));
    assert_eq!(counted(&k), FEW, "the comparison counted them");

    deposit(&k, &alice, FEW + 1);
    let r = k.step().await.unwrap();
    assert!(r.serving && !r.held, "{:?}", k.adapter.status());
    assert_eq!(latest(&k).unwrap().cut, FEW, "none was made");
    assert_eq!(counted(&k), FEW, "and nothing was counted");
    assert_eq!(k.balances(&alice).await, (2 * FEW + 1, 0), "all credited");
    let (compared, refused) = verdicts(&k).await;
    let last = compared.last().unwrap();
    assert_eq!(last, "refused:ERR-EvidenceInsufficient");
    assert_eq!(refused, Vec::<String>::new());

    // The layer holds one unit the book does not, and the tick counts what waits.
    k.chain.fund_position(INSTANCE, &chain_usd(), 1);
    k.pass(1_000).await;
    assert_eq!(counted(&k), 2 * FEW + 1);
    k.rounds(1).await.unwrap();
    let c = latest(&k).unwrap();
    assert_eq!((c.cut, c.differs()), (2 * FEW + 1, true));
}

/// Deposits arrive for five minutes as fast as the ticks count them, and never fewer than nine
/// wait: no comparison is made, and nothing else stops. Every deposit is credited, the adapter
/// serves, and no other report is refused. Once they stop, one tick later the comparison is made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_under_a_long_run_of_inputs_only_the_comparison_waits() {
    const ROUND_MS: u64 = 2_000;
    const ROUNDS: u64 = 150;
    let (mut k, alice) = comparing().await;
    let first = latest(&k);
    let (at_start, _) = verdicts(&k).await;
    deposit(&k, &alice, FEW + 1);
    let mut made = FEW + 1;
    for round in 0..ROUNDS {
        let case = format!("round {round}");
        deposit(&k, &alice, A_TICK);
        made += A_TICK;
        let r = k.step().await.unwrap();
        assert!(r.serving && !r.held, "{case}: {:?}", k.adapter.status());
        assert_eq!(k.balances(&alice).await, (made, 0), "{case}");
        assert_eq!(latest(&k), first, "{case}");
        k.pass(ROUND_MS).await;
        let left = held(&k) - counted(&k);
        assert!((FEW + 1..=A_TICK).contains(&left), "{case}: {left} left");
    }
    let (compared, refused) = verdicts(&k).await;
    let waited = |v: &&String| *v == "refused:ERR-EvidenceInsufficient";
    let refusals = compared.iter().filter(waited).count();
    assert_eq!(refusals as u64, ROUNDS, "one a round: {compared:?}");
    assert_eq!(compared.len(), at_start.len() + refusals, "{compared:?}");
    assert_eq!(refused, Vec::<String>::new());

    k.pass(ROUND_MS).await;
    k.rounds(1).await.unwrap();
    let c = latest(&k).unwrap();
    assert_eq!((c.cut, c.differs()), (held(&k), false));
}
