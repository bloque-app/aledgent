// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The match of a late payment with its correction through the core Agent (amendment 0047,
//! `REQ-RC-8`; `REQ-RT-1`, `REQ-RT-16`, `REQ-RT-17`, `REQ-RT-20`): a log whose late payment and
//! correction are from before the rules version that takes the match, and whose match is from
//! after it. The Agent and the replica commit the same roots at every input, the whole log
//! replays from genesis, and the command makes no input before its rules version.

#[path = "../../core-binding/tests/common/mod.rs"]
mod common;
mod late_payment;

use common::*;
use late_payment::*;

use std::collections::BTreeSet;

use core_binding::envelope::{BlobKey, Envelope, decode};
use core_binding::host::{AgentPort, NativePort, PortError, ReplicaStores};
use core_binding::hot::{Hot, Limits, RingEntry};
use core_binding::service::ServiceWitness;
use core_ingress::core::{Founding, claimed_code_map, roll_forward_agent};
use ledger_core::anchor::PositionCut;
use ledger_core::asset::{ASSET_RETIREMENT, AssetId, AssetKind, Minor};
use ledger_core::id::{AccountId, OperationId};
use ledger_core::identity::IdentityKind;
use ledger_core::leaves::kind::since;
use ledger_core::ledger::operator::{RegisterAsset, ReviewRef, SweepPage};
use ledger_core::ledger::settle_adapter::{AdapterInput, AdapterReply};
use ledger_core::lifecycle::keys::inbound_reference;
use ledger_core::operator::{CORRECTION_MATCHES, MatchRequest, OperatorOpKind};
use ledger_core::principal::{Caller, Verifier};
use ledger_core::refusal::Refusal;
use ledger_core::set::NonEmptySet;
use ledger_core::settlement::{
    DEPOSIT_CREDITS, EventKind, Gap, GapReason, SETTLEMENT_EPOCHS, SettlementConfig, SourceId,
};

/// Leaves the witness of one command of the match may hold: the ones it names, the operator's
/// grant and credential, the client-key and attribution leaves, the audit's. Every one is read by
/// its key.
const MAX_LEAVES: usize = 40;

/// The native port, keeping the size and the kinds of the last input's service witness.
struct Watched {
    inner: NativePort,
    leaves: usize,
    whole: usize,
    kinds: BTreeSet<u8>,
}

impl AgentPort for Watched {
    fn invoke(&mut self, message: Vec<u8>, blobs: Vec<Vec<u8>>) -> Result<Vec<u8>, PortError> {
        if let Ok(Envelope::Input(i)) = decode::<Envelope>(&message) {
            let blob = blobs
                .iter()
                .find(|b| self.inner.blob_key(b) == i.service)
                .expect("the service witness");
            let w: ServiceWitness = decode(blob).unwrap();
            self.leaves = w.leaves.len();
            self.whole = w.whole.len();
            self.kinds = w.leaves.iter().map(|(k, _, _)| *k).collect();
            self.kinds.extend(&w.whole);
        }
        self.inner.invoke(message, blobs)
    }
    fn blob_key(&self, bytes: &[u8]) -> BlobKey {
        self.inner.blob_key(bytes)
    }
    fn hot(&mut self) -> Result<Option<Hot>, PortError> {
        self.inner.hot()
    }
    fn entry(&mut self, seq: u64) -> Result<Option<RingEntry>, PortError> {
        self.inner.entry(seq)
    }
    fn switch_to(&mut self, code: [u8; 32]) -> Result<(), String> {
        self.inner.switch_to(code)
    }
    fn stage_code(
        &mut self,
        checked: core_binding::staging::Checked,
    ) -> Result<(), core_binding::staging::StageRefusal> {
        self.inner.stage_code(checked)
    }
    fn holds_code(&self, code: &[u8; 32]) -> bool {
        self.inner.holds_code(code)
    }
    fn can_install(&self, checked: &core_binding::staging::Checked) -> Result<(), String> {
        self.inner.can_install(checked)
    }
}

type Book = Fx<Watched>;

fn book() -> Book {
    Fx::new(
        Watched {
            inner: NativePort::new(),
            leaves: 0,
            whole: 0,
            kinds: BTreeSet::new(),
        },
        Limits::DEFAULT,
    )
}

/// An in-place upgrade to the next rules version, taken through the Agent.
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

fn upgrade_to(fx: &mut Book, generation: u64) {
    while fx.driver.writer().generation < generation {
        upgrade(fx);
    }
}

/// `REQ-RC-8`, `REQ-RT-16`, `REQ-RT-17`, `REQ-RT-20` (amendment 0047, test 9). Two late payments
/// and their corrections, one direct and one through a capture, are made the version before the
/// match exists. There the command and a grant of its kind are `ERR-MalformedCommand` and make no
/// input. After the upgrade both are matched, each command from a witness of a few leaves read by
/// key, and the comparison goes to zero. The whole log then replays from genesis.
#[test]
fn req_rt_20_late_payments_from_before_the_upgrade_are_matched_after_it_and_the_log_replays() {
    let mut fx = book();
    let who = settlement(&mut fx);
    fx.issuer();
    upgrade_to(&mut fx, CORRECTION_MATCHES - 1);
    let owner = fx.person();
    let account = fx.account(&owner);
    let to = (None, Some(account));
    shown(&mut fx, who, 0, EventKind::Deposited, to, 100);
    let mut requests = Vec::new();
    for (seq, through) in [(1, false), (2, true)] {
        let op = released(&mut fx, who, owner, account);
        shown(
            &mut fx,
            who,
            seq,
            EventKind::Withdrawn,
            (Some(op), None),
            30,
        );
        let (via, holder, source) = if through {
            let (via, holder, source) = moved(&mut fx, owner, account);
            (Some(via), holder, source)
        } else {
            (None, owner, account)
        };
        requests.push(MatchRequest {
            op,
            record: coordinate(seq),
            correction: redeemed(&mut fx, holder, source),
            via,
        });
    }
    assert_eq!(difference(&mut fx, who, 3, 40), -60);

    // Before its version: refused by the replica, and nothing to send.
    let before = fx.driver.seq();
    let kind = NonEmptySet::one(OperatorOpKind::MatchCorrection);
    let someone = owner.principal;
    let ctx = fx.ctx(fx.operator());
    let granted = fx
        .replica
        .grant_operator(&ctx, someone, kind, None, b"rota")
        .map(|a| a.value);
    assert_eq!(granted, Err(Refusal::MalformedCommand));
    let operator = fx.operator();
    let asked = matches(&mut fx, operator, requests[0]);
    assert_eq!(asked, Err(Refusal::MalformedCommand));
    assert!(fx.sync().unwrap().is_none(), "nothing to send");
    assert_eq!(fx.driver.seq(), before);

    upgrade_to(&mut fx, CORRECTION_MATCHES);
    let kind = OperatorOpKind::MatchCorrection;
    let (first, second) = (staff(&mut fx, kind), staff(&mut fx, kind));
    for (i, r) in requests.iter().enumerate() {
        for (person, matched) in [(first, false), (second, true)] {
            let reply = matches(&mut fx, person, *r).unwrap();
            fx.synced();
            assert_eq!(reply.matched, matched);
            let port = fx.driver.port();
            assert_eq!(port.whole, 0, "the match reads a kind whole");
            assert!(port.leaves <= MAX_LEAVES, "{} leaves", port.leaves);
        }
        let left = -30 * (1 - i as i128);
        assert_eq!(difference(&mut fx, who, 3, 40), left);
    }
    // A refusal is an input too: the Agent decides it as the replica does.
    let again = matches(&mut fx, first, requests[0]);
    assert!(again.is_err(), "{again:?}");
    fx.synced();
    // The capture a match went through is not reversed.
    let proposer = staff(&mut fx, OperatorOpKind::ProposeReversal);
    let ctx = fx.ctx(proposer);
    let via = requests[1].via.unwrap();
    let reversal = fx
        .replica
        .propose_reversal(&ctx, via, b"chargeback 90")
        .map(|a| a.value);
    assert_eq!(reversal, Err(Refusal::InvalidTransition));
    fx.synced();

    let founding = Founding {
        genesis: genesis(),
        op: op(0),
        at: 1,
        keys: keys(),
        limits: Limits::DEFAULT,
        genesis_roots: None,
    };
    let map = claimed_code_map(&mut NativePort::new(), &founding, &fx.archive).unwrap();
    assert_eq!(
        map.ranges.last().map(|r| r.generation),
        Some(CORRECTION_MATCHES)
    );
    let mut port = NativePort::new();
    port.code_map = map.versions();
    let (_, rolled) = roll_forward_agent(port, &founding, &fx.archive, &ReplicaStores::Memory)
        .unwrap_or_else(|e| panic!("the history replays: {e}"));
    assert_eq!(rolled.log_head, fx.archive.last().unwrap().log_hash());
}

/// `REQ-RT-16`, `REQ-RC-8`: before the match exists, no input reads a record of one, not even to
/// find it absent. The package in force then does not know the kind and refuses the input, and the
/// host that runs it may be newer.
#[test]
fn req_rt_16_no_input_reads_a_kind_its_rules_version_does_not_know() {
    let mut later: Vec<(u64, &str, u8)> = Vec::new();
    for generation in 0..CORRECTION_MATCHES {
        let mut fx = book();
        let who = settlement(&mut fx);
        fx.issuer();
        upgrade_to(&mut fx, generation);
        let owner = fx.person();
        let account = fx.account(&owner);
        let proposer = staff(&mut fx, OperatorOpKind::ProposeReversal);
        let approver = staff(&mut fx, OperatorOpKind::ApproveReversal);
        let mut read = |fx: &mut Book, input: &'static str| {
            fx.synced();
            let kinds = &fx.driver.port().kinds;
            assert!(!kinds.is_empty(), "{input} reads nothing");
            later.extend(
                kinds
                    .iter()
                    .filter(|k| since(**k) > generation)
                    .map(|k| (generation, input, *k)),
            );
        };

        let to = (None, Some(account));
        shown(&mut fx, who, 0, EventKind::Deposited, to, 100);
        let counted = |fx: &Book| fx.replica.state().settlement().tally().0;
        assert_eq!(counted(&fx), 0);
        let now = fx.now;
        fx.replica.tick(now).unwrap();
        read(&mut fx, "a tick that counts a position");
        assert_eq!(counted(&fx), 1);

        shown(&mut fx, who, 1, EventKind::Deposited, to, 100);
        let c = fx.ctx(who);
        let cut = |next_seq, layer| {
            AdapterInput::Positions(PositionCut {
                next_seq,
                height: 60,
                positions: vec![(usd(), Minor::new(layer))],
            })
        };
        fx.replica.adapter(&c, cut(2, 200)).unwrap();
        read(&mut fx, "a comparison ahead of the count");
        assert_eq!(counted(&fx), 2);
        let c = fx.ctx(who);
        fx.replica.adapter(&c, cut(1, 100)).unwrap();
        read(&mut fx, "a comparison behind the count");

        let (capture, _, _) = moved(&mut fx, owner, account);
        let c = fx.ctx(proposer);
        let proposal = fx
            .replica
            .propose_reversal(&c, capture, b"chargeback 91")
            .unwrap()
            .value;
        read(&mut fx, "a reversal proposed");
        let c = fx.ctx(approver);
        fx.replica
            .approve_reversal(&c, proposal, b"chargeback 91 confirmed")
            .unwrap();
        read(&mut fx, "a reversal approved");
    }
    assert!(later.is_empty(), "read before their version: {later:?}");
}

/// `REQ-RT-16`, `REQ-RT-20`: the inputs a book makes rarely, at every rules version that takes
/// them: a gap, untagged, of the sequence held and of a later one; a wrong asset retired, kept,
/// retired again, swept, removed and registered right; an upgrade scheduled, moved and cancelled,
/// and one that takes effect. None reads a record from after its version, and the whole log
/// replays from genesis to the same head.
#[test]
fn req_rt_16_a_gap_a_removal_and_a_cancelled_upgrade_read_what_their_rules_version_knows() {
    let mut later: Vec<(u64, &str, u8)> = Vec::new();
    for generation in 0..=CORRECTION_MATCHES {
        let mut fx = book();
        let who = settlement(&mut fx);
        upgrade_to(&mut fx, generation);
        let mut read = |fx: &mut Book, input: &'static str| {
            fx.synced();
            let kinds = &fx.driver.port().kinds;
            later.extend(
                kinds
                    .iter()
                    .filter(|k| since(**k) > generation)
                    .map(|k| (generation, input, *k)),
            );
        };

        let gap = |from, to| Gap {
            from,
            to,
            reason: GapReason::Unreadable,
        };
        let c = fx.ctx(who);
        fx.replica
            .adapter(&c, AdapterInput::Gap(gap(0, 2)))
            .unwrap();
        read(&mut fx, "a gap");
        for (from, sequence, input) in [
            (2, 0, "a gap of the sequence held"),
            (4, 1, "a gap of a later sequence"),
        ] {
            let c = fx.ctx(who);
            let r = fx.replica.adapter(
                &c,
                AdapterInput::SequenceGap {
                    gap: gap(from, from + 2),
                    sequence,
                },
            );
            assert_eq!(r.is_ok(), generation >= SETTLEMENT_EPOCHS, "{r:?}");
            read(&mut fx, input);
        }

        let wrong = AssetId::parse("TSTX").unwrap();
        let review = ReviewRef([7; 32]);
        let register = |precision| RegisterAsset {
            id: wrong,
            precision,
            kind: AssetKind::Stable,
            review,
        };
        let registrar = staff(&mut fx, OperatorOpKind::RegisterAsset);
        let c = fx.ctx(registrar);
        fx.replica.register_asset(&c, register(8), b"new").unwrap();
        read(&mut fx, "an asset registered");
        if generation >= ASSET_RETIREMENT {
            let remover = staff(&mut fx, OperatorOpKind::RemoveAsset);
            let why = b"8 decimals, never used";
            let c = fx.ctx(remover);
            fx.replica.retire_asset(&c, wrong, review, why).unwrap();
            read(&mut fx, "a retirement");
            let c = fx.ctx(remover);
            fx.replica.cancel_asset_retirement(&c, wrong, why).unwrap();
            read(&mut fx, "a retirement cancelled");
            let c = fx.ctx(remover);
            let r = fx.replica.retire_asset(&c, wrong, review, why).unwrap();
            read(&mut fx, "a retirement");
            let mut next = r.value;
            while let Some(n) = next {
                let page = SweepPage {
                    start: n.start,
                    level: n.level.expect("the replica suggests a level"),
                };
                let c = fx.ctx(remover);
                let r = fx.replica.sweep_asset_uses(&c, wrong, page, why).unwrap();
                read(&mut fx, "a page of the sweep");
                next = r.value;
            }
            let c = fx.ctx(remover);
            fx.replica.remove_asset(&c, wrong, review, why).unwrap();
            read(&mut fx, "a removal");
            let c = fx.ctx(registrar);
            fx.replica
                .register_asset(&c, register(6), b"right")
                .unwrap();
            read(&mut fx, "an asset registered again");
        }

        let source = HeldCode::default();
        let h = source.version(generation + 1);
        let checked = core_binding::staging::fetch(&source, &h, generation).unwrap();
        fx.driver.port_mut().stage_code(checked).unwrap();
        let from = fx.driver.seq() + 3;
        let c = fx.ctx(fx.operator());
        fx.replica.upgrade(&c, h, from, b"the next").unwrap();
        read(&mut fx, "an upgrade scheduled");
        let c = fx.ctx(fx.operator());
        fx.replica
            .reschedule_upgrade(&c, from + 2, b"later")
            .unwrap();
        read(&mut fx, "an upgrade moved");
        let c = fx.ctx(fx.operator());
        fx.replica.cancel_upgrade(&c, b"not this one").unwrap();
        read(&mut fx, "an upgrade cancelled");
        while fx.driver.seq() < from + 3 {
            let _ = fx.person();
        }
        assert_eq!(fx.driver.writer().generation, generation);
        if generation < CORRECTION_MATCHES {
            upgrade(&mut fx);
        }
        replays(&fx);
    }
    assert!(later.is_empty(), "read before their version: {later:?}");
}

/// Freeze `account`.
fn freeze(fx: &mut Book, ops: Caller, account: AccountId) {
    let ctx = fx.ctx(ops);
    fx.replica
        .freeze_account(&ctx, account, b"order 7")
        .unwrap();
    fx.synced();
}

fn held<P: AgentPort>(fx: &Fx<P>, account: &AccountId) -> i128 {
    fx.replica.balance_view(account, &usd()).unwrap().available
}

/// `INV-9`, `REQ-RT-16`, `REQ-RT-20` (`T-010-14`): a log with a deposit to a frozen account from
/// before the rules version that credits it, one from after it, and the first one resumed. The
/// Agent and the replica commit the same roots at every input, and the log replays from genesis.
#[test]
fn req_rt_20_deposits_to_a_frozen_account_replay_across_the_version_that_credits_them() {
    let mut fx = book();
    let who = settlement(&mut fx);
    fx.issuer();
    upgrade_to(&mut fx, DEPOSIT_CREDITS - 1);
    let owner = fx.person();
    let account = fx.account(&owner);
    let freezer = staff(&mut fx, OperatorOpKind::FreezeAccount);
    let resumer = staff(&mut fx, OperatorOpKind::Resume);
    freeze(&mut fx, freezer, account);
    let to = (None, Some(account));
    shown(&mut fx, who, 0, EventKind::Deposited, to, 100);
    assert_eq!(held(&fx, &account), 0);
    let before = fx.archive.last().unwrap().log_hash();

    upgrade_to(&mut fx, DEPOSIT_CREDITS);
    shown(&mut fx, who, 1, EventKind::Deposited, to, 30);
    assert_eq!(held(&fx, &account), 30);
    let ctx = fx.ctx(resumer);
    let first = inbound_reference(&coordinate(0).bytes());
    fx.replica.resume(&ctx, first, b"ticket 1").unwrap();
    fx.synced();
    assert_eq!(held(&fx, &account), 130);
    // Again: an input the Agent decides as the replica does, and no value moves.
    let ctx = fx.ctx(resumer);
    assert!(fx.replica.resume(&ctx, first, b"ticket 2").is_err());
    fx.synced();
    assert_eq!(held(&fx, &account), 130);
    assert!(fx.archive.iter().any(|e| e.log_hash() == before));
    replays(&fx);
}

/// The whole log replays from genesis to its own head.
fn replays(fx: &Book) {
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
    let (_, rolled) = roll_forward_agent(port, &founding, &fx.archive, &ReplicaStores::Memory)
        .unwrap_or_else(|e| panic!("the history replays: {e}"));
    assert_eq!(rolled.log_head, fx.archive.last().unwrap().log_hash());
}

/// The settlement adapter's principal, the configuration naming it, and its support for USD.
fn settlement<P: AgentPort>(fx: &mut Fx<P>) -> Caller {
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
        inbound_deadline: 1_000_000,
        expiry_window: 20,
        block_time: 1,
        finality_margin: 1,
    };
    fx.replica.configure_settlement(&ctx, config).unwrap();
    fx.synced();
    supporting(fx, adapter);
    adapter
}

/// 30 captured from `payer` into a new account: the reservation, and the account and its owner.
fn moved<P: AgentPort>(
    fx: &mut Fx<P>,
    owner: Caller,
    payer: AccountId,
) -> (OperationId, Caller, AccountId) {
    let to_owner = fx.person();
    let to = fx.account(&to_owner);
    let ctx = fx.ctx(owner);
    let amount = Minor::new(30);
    fx.replica.reserve(&ctx, payer, usd(), amount).unwrap();
    fx.synced();
    fx.replica.capture(&ctx, to, amount).unwrap();
    fx.synced();
    (ctx.op, to_owner, to)
}

/// What the layer holds, less what the book says it holds, at the cut `next_seq`.
fn difference<P: AgentPort>(fx: &mut Fx<P>, who: Caller, next_seq: u64, layer: u64) -> i128 {
    let cut = PositionCut {
        next_seq,
        height: 60,
        positions: vec![(usd(), Minor::new(layer))],
    };
    match adapter(fx, who, AdapterInput::Positions(cut)) {
        AdapterReply::Compared(c) => c.rows.iter().map(|r| r.difference()).sum(),
        other => panic!("{other:?}"),
    }
}
