// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Deposits decided at rules version 3 (`REQ-RT-16`, `REQ-RT-20`, `T-010-14`): the same inputs come
//! to the same log, input by input, as in the release that decided that version first (e1d3f7cf).

mod common;
use common::*;

use core_binding::host::{AgentPort, NativePort};
use core_binding::hot::Limits;
use ledger_core::asset::Minor;
use ledger_core::authority::OperationKind;
use ledger_core::id::{AccountId, account_reference};
use ledger_core::identity::IdentityKind;
use ledger_core::ledger::settle_adapter::AdapterInput;
use ledger_core::lifecycle::keys::inbound_reference;
use ledger_core::operator::OperatorOpKind;
use ledger_core::principal::{Caller, Verifier};
use ledger_core::set::NonEmptySet;
use ledger_core::settlement::{
    Coordinate, EventKind, Movement, Observation, ObservedFinality, Payload, SettlementConfig,
    SourceId, SupportDeclaration,
};

/// The head of this log as release e1d3f7cf writes it: the roots are part of it.
#[cfg(not(feature = "smt-v1"))]
const HEAD: &str = "111db1fade8d7db57ce2d7841ab0cf42f48c982eb1b7d9734771de2b0278d006";

/// [`HEAD`] under v1 roots (`DEC-25`, the supported opt-in), from the same release.
#[cfg(feature = "smt-v1")]
const HEAD: &str = "3b17d280694673f98c26fa431929b411fbe200e8d75939ad4e1648200e6c47c0";

type Book = Fx<NativePort>;

fn upgrade(fx: &mut Book) {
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

fn settlement(fx: &mut Book) -> Caller {
    let ctx = fx.ctx(fx.operator());
    let kind = IdentityKind::Organisation;
    let o = fx
        .replica
        .open_identity(&ctx, kind, None, Verifier::new(vec![9]))
        .unwrap()
        .value;
    fx.synced();
    let adapter = Caller::new(o.identity, o.credential);
    let source = SourceId::of_identity(&adapter.principal);
    let ctx = fx.ctx(fx.operator());
    let config = SettlementConfig {
        authoritative: source,
        instance: 1,
        suspense: None,
        inbound_deadline: 100,
        expiry_window: 20,
        block_time: 1,
        finality_margin: 1,
    };
    fx.replica.configure_settlement(&ctx, config).unwrap();
    fx.synced();
    let support = SupportDeclaration {
        legs: [(OperationKind::Issue, usd())].into(),
    };
    fx.replica.declare_support(source, support).unwrap();
    fx.synced();
    adapter
}

fn coordinate(seq: u64) -> Coordinate {
    let mut digest = [0xA5; 32];
    digest[..8].copy_from_slice(&seq.to_be_bytes());
    Coordinate {
        instance: 1,
        seq,
        digest,
    }
}

fn deposit(fx: &mut Book, who: Caller, seq: u64, to: AccountId, amount: u64) {
    let record = Observation {
        source: SourceId::of_identity(&who.principal),
        coordinate: coordinate(seq),
        at: 5 + seq,
        kind: EventKind::Deposited,
        payload: Payload::default(),
        observed_finality: ObservedFinality::Provisional,
        operation_ref: None,
        account_ref: Some(account_reference(&to)),
        movement: Some(Movement {
            asset: usd(),
            amount: Minor::new(amount),
        }),
        anchor: None,
    };
    let check = AdapterInput::Check {
        coordinate: coordinate(seq),
        finalised_through: 50,
        still_matches: true,
    };
    for input in [AdapterInput::Observe(record), check] {
        let ctx = fx.ctx(who);
        fx.replica.adapter(&ctx, input).unwrap();
        fx.synced();
    }
}

/// Three deposits: to an open account, to one frozen, to one closed; the frozen one resumed, which
/// that version refuses; then a tick past their deadline.
#[test]
fn req_rt_16_deposits_of_version_3_come_to_the_log_its_release_wrote() {
    let mut fx = Fx::new(NativePort::new(), Limits::DEFAULT);
    let who = settlement(&mut fx);
    fx.issuer();
    while fx.driver.writer().generation < 3 {
        upgrade(&mut fx);
    }
    let staff = fx.person();
    let ctx = fx.ctx(fx.operator());
    let kinds = [OperatorOpKind::FreezeAccount, OperatorOpKind::Resume];
    let kinds = NonEmptySet::new(kinds.into()).unwrap();
    fx.replica
        .grant_operator(&ctx, staff.principal, kinds, None, b"rota")
        .unwrap();
    fx.synced();
    let owner = fx.person();
    let (open, frozen, closed) = (fx.account(&owner), fx.account(&owner), fx.account(&owner));
    let ctx = fx.ctx(staff);
    fx.replica.freeze_account(&ctx, frozen, b"order 7").unwrap();
    fx.synced();
    let ctx = fx.ctx(owner);
    fx.replica.close_account(&ctx, closed).unwrap();
    fx.synced();
    for (seq, (to, held)) in (0..).zip([(open, 40), (frozen, 0), (closed, 0)]) {
        deposit(&mut fx, who, seq, to, 40);
        let view = fx.replica.balance_view(&to, &usd()).unwrap();
        assert_eq!(view.available, held);
    }
    let ctx = fx.ctx(staff);
    let op = inbound_reference(&coordinate(1).bytes());
    assert!(fx.replica.resume(&ctx, op, b"ticket 1").is_err());
    fx.synced();
    fx.replica.tick(10_000).unwrap();
    fx.synced();
    let head: String = fx
        .archive
        .last()
        .unwrap()
        .log_hash()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!((fx.archive.len(), head.as_str()), (ENTRIES, HEAD));
}

/// How many inputs that log holds.
const ENTRIES: usize = 26;
