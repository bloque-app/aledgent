// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! What one input reads of the inbox's positions, from [`BOUNDED_POSITIONS`] on (`REQ-RT-1`): every
//! input that rests on the proof of non-inclusion
//! (`REQ-SL-4`), over the longest range it reads, and a tick and a comparison with the most
//! positions they pass (`REQ-PR-5`), in a book with many more final positions than that.

mod common;

use common::*;
use core_binding::envelope::BlobKey;
use core_binding::host::{AgentPort, NativePort, PortError};
use core_binding::hot::{Hot, Limits, RingEntry};
use core_binding::staging::Checked;
use guest_heap::{GUEST_HEAP, GuestHeap};
use ledger_core::anchor::PositionCut;
use ledger_core::asset::Minor;
use ledger_core::authority::OperationKind;
use ledger_core::id::{AccountId, OperationId};
use ledger_core::identity::IdentityKind;
use ledger_core::ledger::operator::{ResolutionEvidence, Resolve, SubmitEvidence};
use ledger_core::ledger::settle_adapter::{AdapterInput, AdapterReply};
use ledger_core::ledger::settlement::Withdrawal;
use ledger_core::ledger::{MAX_TALLY_PER_COMPARISON, MAX_TALLY_PER_TICK};
use ledger_core::lifecycle::{DEFAULT_MAX_FIRES_PER_TICK, Resolution, State};
use ledger_core::operator::OperatorOpKind;
use ledger_core::principal::{Caller, Verifier};
use ledger_core::set::NonEmptySet;
use ledger_core::settlement::{
    BOUNDED_POSITIONS, CanonicalCheck, Coordinate, Destination, EventKind, FinalisedHead, KeyNonce,
    MAX_PROOF_POSITIONS, Movement, Observation, ObservedFinality, Payload, SettlementConfig,
    Signing, SigningRecord, SourceId, SupportDeclaration,
};

#[global_allocator]
static HEAP: GuestHeap = GuestHeap;

const KEY: [u8; 32] = [0x5E; 32];

/// The final positions of the book, many times what one input reads of them.
const POSITIONS: u64 = 32 * MAX_PROOF_POSITIONS;

/// The heap model is the process's: one measured test at a time.
fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Modelled {
    inner: NativePort,
    arenas: Vec<usize>,
}

impl AgentPort for Modelled {
    fn invoke(&mut self, message: Vec<u8>, blobs: Vec<Vec<u8>>) -> Result<Vec<u8>, PortError> {
        guest_heap::begin(&[message.len()]);
        let r = self.inner.invoke(message, blobs);
        self.arenas.push(guest_heap::end());
        r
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
    fn stage_code(&mut self, checked: Checked) -> Result<(), core_binding::staging::StageRefusal> {
        self.inner.stage_code(checked)
    }
    fn holds_code(&self, code: &[u8; 32]) -> bool {
        self.inner.holds_code(code)
    }
    fn can_install(&self, checked: &Checked) -> Result<(), String> {
        self.inner.can_install(checked)
    }
}

/// What the guest holds beside the model's arena (`tests/guest_heap.rs`, `RUNTIME_MARGIN`).
const RUNTIME_MARGIN: usize = 32 * 1024;

/// Blocks from an instruction to its expiry.
const WINDOW: u64 = 1_000;

fn coordinate(seq: u64) -> Coordinate {
    let mut digest = [0x5A; 32];
    digest[..8].copy_from_slice(&seq.to_be_bytes());
    Coordinate {
        instance: 1,
        seq,
        digest,
    }
}

/// A book at rules version [`BOUNDED_POSITIONS`] whose settlement adapter is `source`.
struct Book {
    fx: Fx<Modelled>,
    adapter: Caller,
    source: SourceId,
    owner: Caller,
    account: AccountId,
    /// The last finalised head.
    height: u64,
    next_seq: u64,
    /// The key's next nonce. No head ever shows one consumed.
    nonce: u64,
}

impl Book {
    fn new() -> Book {
        let port = Modelled {
            inner: NativePort::new(),
            arenas: Vec::new(),
        };
        let mut fx = Fx::new(port, Limits::DEFAULT);
        // Upgraded in place, one rules version at a time.
        let held = HeldCode::default();
        for generation in 1..=BOUNDED_POSITIONS {
            let h = held.version(generation);
            let checked = core_binding::staging::fetch(&held, &h, generation - 1).unwrap();
            fx.driver.port_mut().stage_code(checked).unwrap();
            let at = fx.driver.seq() + 2;
            let c = fx.ctx(fx.operator());
            fx.replica.upgrade(&c, h, at, b"the next version").unwrap();
            fx.synced();
            let _ = fx.person();
            assert_eq!(fx.driver.writer().generation, generation);
        }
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
            expiry_window: WINDOW,
            block_time: 1,
            finality_margin: 1,
        };
        fx.replica.configure_settlement(&ctx, config).unwrap();
        fx.synced();
        let legs = [
            (OperationKind::Redeem, usd()),
            (OperationKind::Issue, usd()),
        ];
        let support = SupportDeclaration { legs: legs.into() };
        fx.replica.declare_support(source, support).unwrap();
        fx.synced();
        let (owner, account) = fx.funded(1_000_000_000);
        Book {
            fx,
            adapter,
            source,
            owner,
            account,
            height: 1,
            next_seq: 0,
            nonce: 1,
        }
    }

    /// Send what the last call recorded; the arena of the guest that ran it.
    fn sent(&mut self) -> usize {
        self.fx.synced();
        *self.fx.driver.port().arenas.last().unwrap()
    }

    /// A finalised head `blocks` on, over every position written.
    fn head(&mut self, blocks: u64) -> (Vec<State>, usize) {
        self.height += blocks;
        let head = FinalisedHead {
            height: self.height,
            next_seq: self.next_seq,
        };
        let (nonce, now) = (KeyNonce { key: KEY, nonce: 0 }, self.fx.now);
        let r = self
            .fx
            .replica
            .observe_head(self.source, head, &[nonce], now)
            .unwrap();
        (r.moved.iter().map(|m| m.1).collect(), self.sent())
    }

    /// A withdrawal instructed, and nothing more: `Reserved`.
    fn instructed(&mut self) -> (OperationId, [u8; 32]) {
        let ctx = self.fx.ctx(self.owner);
        let w = Withdrawal {
            payer: self.account,
            asset: usd(),
            amount: Minor::new(1),
            deadline: Some(self.fx.now + 1_000_000),
        };
        self.fx.replica.withdraw(&ctx, &w).unwrap();
        self.sent();
        let to = Destination::Account([0x70; 32]);
        let i = self.fx.replica.submit_outbound(&ctx, to).unwrap().value;
        self.sent();
        (ctx.op, i.digest())
    }

    /// A withdrawal instructed, acknowledged and signed: `Submitted`.
    fn withdrawal(&mut self) -> OperationId {
        let (op, digest) = self.instructed();
        let (now, source) = (self.fx.now, self.source);
        self.fx
            .replica
            .acknowledge(source, op, digest, now)
            .unwrap();
        self.sent();
        let signed = SigningRecord::Signed(Signing {
            key: KEY,
            nonce: self.nonce,
            last_valid: self.height + WINDOW,
        });
        self.nonce += 1;
        self.fx
            .replica
            .record_signing(source, op, digest, signed, now)
            .unwrap();
        self.sent();
        op
    }

    fn observe(&mut self, c: Coordinate, kind: EventKind, op: Option<OperationId>) {
        let deposit = kind == EventKind::Deposited;
        let o = Observation {
            source: self.source,
            coordinate: c,
            at: 1,
            kind,
            payload: Payload::default(),
            observed_finality: ObservedFinality::Final,
            operation_ref: op,
            account_ref: deposit.then(|| ledger_core::id::account_reference(&self.account)),
            movement: Some(Movement {
                asset: usd(),
                amount: Minor::new(1),
            }),
            anchor: None,
        };
        let now = self.fx.now;
        self.fx.replica.record_observation(o, now).unwrap();
        self.sent();
    }

    /// The canonical check of `coordinate`: final, or orphaned.
    fn check(&mut self, coordinate: Coordinate, still_matches: bool) -> usize {
        let check = CanonicalCheck {
            source: self.source,
            coordinate,
            finalised_through: 100,
            still_matches,
        };
        let now = self.fx.now;
        self.fx.replica.verify(check, now).unwrap();
        self.sent()
    }

    /// The next `n` positions, each a deposit's record, final.
    fn fill(&mut self, n: u64) {
        for seq in self.next_seq..self.next_seq + n {
            self.observe(coordinate(seq), EventKind::Deposited, None);
            self.check(coordinate(seq), true);
        }
        self.next_seq += n;
    }

    /// Two withdrawals past their expiry, waiting for the last position of a range of
    /// [`MAX_PROOF_POSITIONS`]: the head shows it written, and the book does not hold it.
    fn waiting(&mut self) -> [OperationId; 2] {
        self.head(1);
        let ops = [self.withdrawal(), self.withdrawal()];
        self.fill(MAX_PROOF_POSITIONS - 1);
        self.next_seq += 1;
        let (moved, _) = self.head(2 * WINDOW);
        assert_eq!(moved, [State::Expired, State::Expired]);
        ops
    }

    /// [`Book::waiting`], and their deadline passed.
    fn in_review(&mut self) -> [OperationId; 2] {
        let ops = self.waiting();
        self.past_deadline();
        for op in &ops {
            assert_eq!(self.state(op), State::NeedsReview);
        }
        ops
    }

    /// The position [`Book::waiting`] left out.
    fn last_position(&mut self) {
        self.next_seq -= 1;
        self.fill(1);
    }

    fn state(&self, op: &OperationId) -> State {
        self.fx.replica.operation(op).unwrap().state()
    }

    /// A tick `after` the last input: how many operations it moved.
    fn tick(&mut self, after: u64) -> (usize, usize) {
        self.fx.now += after;
        let now = self.fx.now;
        let moved = self.fx.replica.tick(now).unwrap().moved.len();
        (moved, self.sent())
    }

    /// Past every deadline: what has expired and is not proven goes to `Needs-Review`.
    fn past_deadline(&mut self) {
        self.tick(2_000_000);
    }

    /// A person who may resolve operations.
    fn resolver(&mut self) -> Caller {
        let who = self.fx.person();
        let ctx = self.fx.ctx(self.fx.operator());
        let kinds = NonEmptySet::new([OperatorOpKind::ResolveOperation].into()).unwrap();
        self.fx
            .replica
            .grant_operator(&ctx, who.principal, kinds, None, b"to resolve")
            .unwrap();
        self.sent();
        who
    }
}

/// `REQ-RT-1`, `REQ-SL-4`: every input that rests on the proof of non-inclusion stays within the
/// limit on what one input reads, over the longest range it may read, and so does every other input
/// of the run. Each time two withdrawals wait on the range, and a head ends both.
#[test]
fn req_rt_1_the_proof_over_its_longest_range_reads_within_the_limit() {
    let _one = one_at_a_time();
    let mut book = Book::new();
    book.fill(POSITIONS - 7 * MAX_PROOF_POSITIONS);
    let resolver = book.resolver();
    let released = [State::Released, State::Released];

    book.head(1);
    let _ = [book.withdrawal(), book.withdrawal()];
    book.fill(MAX_PROOF_POSITIONS);
    let (moved, submitted) = book.head(2 * WINDOW);
    assert_eq!(moved, released);

    book.waiting();
    book.last_position();
    let (moved, expired) = book.head(1);
    assert_eq!(moved, released);

    book.in_review();
    book.last_position();
    let (moved, review) = book.head(1);
    assert_eq!(moved, released);

    let ops = book.in_review();
    book.last_position();
    let ctx = book.fx.ctx(resolver);
    let request = Resolve {
        op: ops[0],
        target: Resolution::Release,
        evidence: ResolutionEvidence::NonInclusion,
    };
    book.fx
        .replica
        .resolve_operation(&ctx, request, b"never included")
        .unwrap();
    let operator = book.sent();
    assert_eq!(book.state(&ops[0]), State::Released);
    book.head(1);

    let ops = book.in_review();
    let ctx = book.fx.ctx(resolver);
    let request = SubmitEvidence {
        op: ops[0],
        block: 1,
        transaction: [0x71; 32],
    };
    book.fx
        .replica
        .submit_evidence(&ctx, request, b"where to look")
        .unwrap();
    book.sent();
    book.last_position();
    let (source, now) = (book.source, book.fx.now);
    book.fx
        .replica
        .evidence_checked(source, ops[0], ctx.op, now)
        .unwrap();
    let evidence = book.sent();
    assert_eq!(book.state(&ops[0]), State::Released);
    book.head(1);

    // Never acknowledged: its owner may release it once it provably cannot execute.
    book.head(1);
    let (op, _) = book.instructed();
    book.fill(MAX_PROOF_POSITIONS - 1);
    book.next_seq += 1;
    let (moved, _) = book.head(2 * WINDOW);
    assert_eq!(moved, []);
    book.last_position();
    let mut ctx = book.fx.ctx(book.owner);
    ctx.op = op;
    book.fx.replica.release(&ctx).unwrap();
    let caller = book.sent();
    assert_eq!(book.state(&op), State::Released);

    // A record of the withdrawal at the last position, then another record final there: the
    // check that orphans the first resolves the withdrawal.
    let ops = book.in_review();
    let last = book.next_seq - 1;
    let mut orphan = coordinate(last);
    orphan.digest[31] = 0;
    book.observe(orphan, EventKind::Withdrawn, Some(ops[0]));
    book.last_position();
    let record = book.check(orphan, false);
    assert_eq!(book.state(&ops[0]), State::Released);

    assert_eq!(book.next_seq, POSITIONS);
    let largest = *book.fx.driver.port().arenas.iter().max().unwrap();
    for (path, arena) in [
        ("a head, from submitted", submitted),
        ("a head, from expired", expired),
        ("a head, from review", review),
        ("the operator", operator),
        ("the evidence checked", evidence),
        ("the caller's release", caller),
        ("a record orphaned", record),
        ("the largest input of the run", largest),
    ] {
        println!("{path}: {arena} B of {GUEST_HEAP}");
        assert!(arena <= GUEST_HEAP - RUNTIME_MARGIN, "{path}: {arena} B");
    }
}

/// `REQ-RT-1`, `REQ-PR-5`: a tick that fires as many deadlines as one may, with more positions
/// waiting than it passes, stays within the limit on what one input reads; so does a comparison as
/// far from the tally's cursor as one may be, either way.
#[test]
fn req_rt_1_a_tick_and_a_comparison_behind_the_positions_read_within_the_limit() {
    let _one = one_at_a_time();
    let mut book = Book::new();
    book.fill(POSITIONS);
    while book.fx.replica.state().settlement().tally().0 < POSITIONS {
        book.tick(1);
    }
    book.head(1);
    for _ in 0..DEFAULT_MAX_FIRES_PER_TICK {
        book.withdrawal();
    }
    book.fill(16);
    let (moved, tick) = book.tick(2_000_000);
    assert_eq!(moved, DEFAULT_MAX_FIRES_PER_TICK);
    let through = POSITIONS + MAX_TALLY_PER_TICK;
    assert_eq!(book.fx.replica.state().settlement().tally().0, through);

    let held = |through: u64| Minor::new(through);
    let mut compare = |k: u64| {
        let ctx = book.fx.ctx(book.adapter);
        let cut = PositionCut {
            next_seq: k,
            height: 1,
            positions: vec![(usd(), held(k))],
        };
        let r = book
            .fx
            .replica
            .adapter(&ctx, AdapterInput::Positions(cut))
            .unwrap();
        assert!(matches!(r, AdapterReply::Compared(c) if !c.differs()));
        book.sent()
    };
    let ahead = compare(through + MAX_TALLY_PER_COMPARISON);
    let behind = compare(through);

    let largest = *book.fx.driver.port().arenas.iter().max().unwrap();
    for (path, arena) in [
        ("a tick", tick),
        ("a comparison ahead of the tally", ahead),
        ("a comparison behind it", behind),
        ("the largest input of the run", largest),
    ] {
        println!("{path}: {arena} B of {GUEST_HEAP}");
        assert!(arena <= GUEST_HEAP - RUNTIME_MARGIN, "{path}: {arena} B");
    }
}
