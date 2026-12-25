// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! A comparison the replica holds back before [`BOUNDED_POSITIONS`] (`REQ-PR-5`, `REQ-RT-1`,
//! `F-032`): refused before anything is called, so the Agent is sent nothing and the log holds
//! nothing of it; the same report is taken once the count has come on; and the log replays from
//! genesis.

#[path = "../../core-binding/tests/common/mod.rs"]
mod common;
// Shared with the late payment's own tests, which use the rest of it.
#[allow(dead_code)]
mod late_payment;

use common::*;
use late_payment::*;

use core_binding::host::{AgentPort, NativePort, ReplicaStores};
use core_binding::hot::Limits;
use core_ingress::core::{Founding, claimed_code_map, roll_forward_agent};
use ledger_core::anchor::PositionCut;
use ledger_core::asset::Minor;
use ledger_core::identity::IdentityKind;
use ledger_core::ledger::settle_adapter::{AdapterInput, AdapterReply};
use ledger_core::principal::{Caller, Verifier};
use ledger_core::refusal::Refusal;
use ledger_core::settlement::{BOUNDED_POSITIONS, EventKind, SettlementConfig, SourceId};

/// The most positions between the count and the cut with which the replica compares.
const FEW: u64 = 8;

fn upgrade(fx: &mut Fx<NativePort>) {
    let source = HeldCode::default();
    let g = fx.driver.writer().generation;
    let h = source.version(g + 1);
    let checked = core_binding::staging::fetch(&source, &h, g).unwrap();
    fx.driver.port_mut().stage_code(checked).unwrap();
    let n = fx.driver.seq() + 2;
    let c = fx.ctx(fx.operator());
    fx.replica.upgrade(&c, h, n, b"the next version").unwrap();
    fx.synced();
    let _ = fx.person();
    assert_eq!(fx.driver.writer().generation, g + 1);
}

fn adapter_of(fx: &mut Fx<NativePort>) -> Caller {
    let ctx = fx.ctx(fx.operator());
    let kind = IdentityKind::Organisation;
    let o = fx
        .replica
        .open_identity(&ctx, kind, None, Verifier::new(vec![9]))
        .unwrap()
        .value;
    fx.synced();
    let adapter = Caller::new(o.identity, o.credential);
    let ctx = fx.ctx(fx.operator());
    let config = SettlementConfig {
        authoritative: SourceId::of_identity(&adapter.principal),
        instance: 1,
        suspense: None,
        inbound_deadline: 1_000_000,
        expiry_window: 1_000,
        block_time: 1,
        finality_margin: 1,
    };
    fx.replica.configure_settlement(&ctx, config).unwrap();
    fx.synced();
    supporting(fx, adapter);
    adapter
}

fn counted(fx: &Fx<NativePort>) -> u64 {
    fx.replica.state().settlement().tally().0
}

#[test]
fn req_pr_5_a_comparison_held_back_leaves_nothing_in_the_log_and_is_taken_later() {
    // The rules one input of the package may still read sixteen positions under, and the first
    // that lower it: there the refusal is the package's own, and is recorded.
    for generation in [0, BOUNDED_POSITIONS - 1, BOUNDED_POSITIONS] {
        for waiting in [1, FEW, FEW + 1, 16, 17] {
            let case = format!("rules version {generation}, {waiting} waiting");
            let mut fx = Fx::native();
            let who = adapter_of(&mut fx);
            while fx.driver.writer().generation < generation {
                upgrade(&mut fx);
            }
            let owner = fx.person();
            let account = fx.account(&owner);
            for seq in 0..waiting {
                let to = (None, Some(account));
                shown(&mut fx, who, seq, EventKind::Deposited, to, 1);
            }
            assert_eq!(counted(&fx), 0, "{case}");
            // The layer holds one unit more than the deposits made.
            let cut = AdapterInput::Positions(PositionCut {
                next_seq: waiting,
                height: 60,
                positions: vec![(usd(), Minor::new(waiting + 1))],
            });

            // Not the adapter: refused as every other caller is, whatever waits.
            let stranger = fx.ctx(owner);
            let r = fx.replica.adapter(&stranger, cut.clone());
            assert_eq!(r, Err(Refusal::NotAuthorised), "{case}");
            fx.synced();

            let report = fx.ctx(who);
            let (seq, entries) = (fx.driver.seq(), fx.archive.len());
            let mut r = fx.replica.adapter(&report, cut.clone());
            if waiting > FEW {
                assert_eq!(r, Err(Refusal::EvidenceInsufficient), "{case}");
                assert_eq!(counted(&fx), 0, "{case}: nothing was counted");
                if generation < BOUNDED_POSITIONS {
                    assert!(fx.sync().unwrap().is_none(), "{case}: nothing to send");
                    assert_eq!((fx.driver.seq(), fx.archive.len()), (seq, entries));
                } else {
                    fx.synced();
                }
                while counted(&fx) < waiting {
                    fx.now += 1;
                    let now = fx.now;
                    fx.replica.tick(now).unwrap();
                    fx.synced();
                }
                // Reported again, under the reference of the report that was held back where the
                // book never saw it, or a new one.
                let again = if generation < BOUNDED_POSITIONS {
                    report
                } else {
                    fx.ctx(who)
                };
                r = fx.replica.adapter(&again, cut);
            }
            let Ok(AdapterReply::Compared(c)) = r else {
                panic!("{case}: {r:?}")
            };
            fx.synced();
            assert_eq!(c.cut, waiting, "{case}");
            assert!(c.differs(), "{case}: the difference is found");
            assert_eq!(counted(&fx), waiting, "{case}");

            let founding = Founding {
                genesis: genesis(),
                op: op(0),
                at: 1,
                keys: keys(),
                limits: Limits::DEFAULT,
                genesis_roots: None,
            };
            let map = claimed_code_map(&mut NativePort::new(), &founding, &fx.archive).unwrap();
            let mut port = NativePort::new();
            port.code_map = map.versions();
            let (_, rolled) =
                roll_forward_agent(port, &founding, &fx.archive, &ReplicaStores::Memory)
                    .unwrap_or_else(|e| panic!("{case}: the history replays: {e}"));
            assert_eq!(rolled.log_head, fx.archive.last().unwrap().log_hash());
        }
    }
}
