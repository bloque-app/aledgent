// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! A late payment and its correction, made through the core Agent (amendment 0047, `REQ-RC-8`):
//! what the match's own test and the code-history fixture's extension both need.

use crate::common::*;

use core_binding::host::AgentPort;
use ledger_core::asset::{Minor, NonZeroMinor};
use ledger_core::authority::{GrantKind, OperationKind, Subject};
use ledger_core::id::{AccountId, OperationId, account_reference};
use ledger_core::ledger::GrantRequest;
use ledger_core::ledger::operator::{MatchReply, ResolutionEvidence, Resolve, SubmitEvidence};
use ledger_core::ledger::settle_adapter::{AdapterInput, AdapterReply};
use ledger_core::ledger::settlement::Withdrawal;
use ledger_core::lifecycle::{Resolution, State as OpState};
use ledger_core::operator::{MatchRequest, OperatorOpKind};
use ledger_core::principal::Caller;
use ledger_core::refusal::Refusal;
use ledger_core::set::NonEmptySet;
use ledger_core::settlement::{
    Coordinate, Destination, EventKind, Movement, Observation, ObservedFinality, Payload, Signing,
    SigningRecord, SourceId, SupportDeclaration,
};

/// The adapter supports what a late payment and its correction need.
pub fn supporting<P: AgentPort>(fx: &mut Fx<P>, adapter: Caller) {
    let source = SourceId::of_identity(&adapter.principal);
    let support = SupportDeclaration {
        legs: [
            (OperationKind::Redeem, usd()),
            (OperationKind::Issue, usd()),
        ]
        .into(),
    };
    fx.replica.declare_support(source, support).unwrap();
    fx.synced();
}

pub fn adapter<P: AgentPort>(fx: &mut Fx<P>, who: Caller, input: AdapterInput) -> AdapterReply {
    let ctx = fx.ctx(who);
    let r = fx.replica.adapter(&ctx, input);
    fx.synced();
    r.unwrap()
}

pub fn coordinate(seq: u64) -> Coordinate {
    let mut digest = [0xA5; 32];
    digest[..8].copy_from_slice(&seq.to_be_bytes());
    Coordinate {
        instance: 1,
        seq,
        digest,
    }
}

/// The two inputs that make a deposit of 1 to `account` at position `seq` final.
#[allow(dead_code)]
pub fn observed(who: Caller, seq: u64, account: AccountId) -> [AdapterInput; 2] {
    [
        AdapterInput::Observe(Observation {
            source: SourceId::of_identity(&who.principal),
            coordinate: coordinate(seq),
            at: 5 + seq,
            kind: EventKind::Deposited,
            payload: Payload::default(),
            observed_finality: ObservedFinality::Provisional,
            operation_ref: None,
            account_ref: Some(account_reference(&account)),
            movement: Some(Movement {
                asset: usd(),
                amount: Minor::new(1),
            }),
            anchor: None,
        }),
        AdapterInput::Check {
            coordinate: coordinate(seq),
            finalised_through: 50.max(5 + seq),
            still_matches: true,
        },
    ]
}

/// The layer shows `amount` at position `seq`, for `op` or for `account`, final.
pub fn shown<P: AgentPort>(
    fx: &mut Fx<P>,
    who: Caller,
    seq: u64,
    kind: EventKind,
    (op, account): (Option<OperationId>, Option<AccountId>),
    amount: u64,
) {
    let record = Observation {
        source: SourceId::of_identity(&who.principal),
        coordinate: coordinate(seq),
        at: 5 + seq,
        kind,
        payload: Payload::default(),
        observed_finality: ObservedFinality::Provisional,
        operation_ref: op,
        account_ref: account.map(|a| account_reference(&a)),
        movement: Some(Movement {
            asset: usd(),
            amount: Minor::new(amount),
        }),
        anchor: None,
    };
    adapter(fx, who, AdapterInput::Observe(record));
    adapter(
        fx,
        who,
        AdapterInput::Check {
            coordinate: coordinate(seq),
            finalised_through: 50.max(5 + seq),
            still_matches: true,
        },
    );
}

/// A member of the operator's staff that holds `kind`.
pub fn staff<P: AgentPort>(fx: &mut Fx<P>, kind: OperatorOpKind) -> Caller {
    let who = fx.person();
    let ctx = fx.ctx(fx.operator());
    fx.replica
        .grant_operator(&ctx, who.principal, NonEmptySet::one(kind), None, b"rota")
        .unwrap();
    fx.synced();
    who
}

/// A withdrawal of 30 from `payer`, signed and never seen, past its deadline, then released by two
/// persons without proof.
pub fn released<P: AgentPort>(
    fx: &mut Fx<P>,
    who: Caller,
    owner: Caller,
    payer: AccountId,
) -> OperationId {
    let window = fx
        .replica
        .state()
        .settlement()
        .config()
        .unwrap()
        .expiry_window;
    let ctx = fx.ctx(owner);
    let withdrawal = Withdrawal {
        payer,
        asset: usd(),
        amount: Minor::new(30),
        deadline: Some(ctx.now + window + 10),
    };
    fx.replica.withdraw(&ctx, &withdrawal).unwrap();
    fx.synced();
    let to = Destination::Account([0x77; 32]);
    let sent = fx.replica.submit_outbound(&ctx, to).unwrap().value;
    fx.synced();
    let op = ctx.op;
    let instruction = sent.digest();
    adapter(fx, who, AdapterInput::Acknowledge { op, instruction });
    let signed = SigningRecord::Signed(Signing {
        // A key of its own for every instruction, as the simulated layer gives.
        key: std::array::from_fn(|i| op.as_bytes()[i % 16]),
        nonce: 0,
        last_valid: sent.expiry(),
    });
    adapter(
        fx,
        who,
        AdapterInput::Sign {
            op,
            instruction,
            record: signed,
        },
    );
    fx.now += window + 20;
    fx.replica.tick(fx.now).unwrap();
    fx.synced();
    let resolve = OperatorOpKind::ResolveOperation;
    let (one, two) = (staff(fx, resolve), staff(fx, resolve));
    let ctx = fx.ctx(one);
    let evidence = SubmitEvidence {
        op,
        block: 1,
        transaction: [0x01; 32],
    };
    let submission = fx
        .replica
        .submit_evidence(&ctx, evidence, b"ticket 50")
        .unwrap()
        .value;
    fx.synced();
    adapter(fx, who, AdapterInput::EvidenceChecked { op, submission });
    for person in [one, two] {
        let ctx = fx.ctx(person);
        let release = Resolve {
            op,
            target: Resolution::Release,
            evidence: ResolutionEvidence::NoProof,
        };
        fx.replica
            .resolve_operation(&ctx, release, b"ticket 50: no payout")
            .unwrap();
        fx.synced();
    }
    let state = fx.replica.state().operations().get(&op).unwrap().state();
    assert_eq!(state, OpState::Released);
    op
}

/// The operator redeems 30 from `source`, whose owner delegated that to it.
pub fn redeemed<P: AgentPort>(fx: &mut Fx<P>, owner: Caller, source: AccountId) -> OperationId {
    let issuer = fx.operator();
    let ctx = fx.ctx(owner);
    let grant = GrantRequest {
        kind: GrantKind::Delegated,
        principal: issuer.principal,
        subject: Subject::Account(source),
        ops: NonEmptySet::one(OperationKind::Redeem),
        per_operation: Some(NonZeroMinor::new(Minor::new(30)).unwrap()),
        per_window: None,
        assets: None,
        counterparties: None,
        parent: None,
        expires: None,
    };
    fx.replica.grant_authority(&ctx, grant).unwrap();
    fx.synced();
    let ctx = fx.ctx(issuer);
    fx.replica
        .redeem(&ctx, usd(), source, Minor::new(30))
        .unwrap();
    fx.synced();
    ctx.op
}

pub fn matches<P: AgentPort>(
    fx: &mut Fx<P>,
    who: Caller,
    r: MatchRequest,
) -> Result<MatchReply, Refusal> {
    let ctx = fx.ctx(who);
    fx.replica
        .match_correction(&ctx, r, b"ticket 50: paid after the release")
        .map(|a| a.value)
}
