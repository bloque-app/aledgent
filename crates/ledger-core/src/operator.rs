// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Operator operations: the records of `CTR-OPS` and their store rules (`F-013` §4–§8,
//! `REQ-OS-1`–`REQ-OS-4`, `REQ-AU-5`, `REQ-RC-2`, `REQ-SA-1`).
//!
//! - [`OperatorOpKind`]: every operator capability is its own kind. There is no "all" kind, and a
//!   grant must name a strict subset of the kinds, so a catch-all cannot be expressed
//!   (`REQ-OS-1`, `REQ-AU-5`).
//! - [`OperatorGrant`]: operator-surface authority, held by a principal for a non-empty set of
//!   kinds. The operator's organisation identity makes these grants with its policy authority
//!   (`DEP-8`); using an operator command needs a live grant naming its kind, whoever the
//!   principal is.
//! - [`PendingReversal`]: a proposed reversal, until a second, distinct principal approves it
//!   (`REQ-OS-3`). The store itself refuses an approval by the proposer.
//! - [`ResolutionCase`]: a `Needs-Review` operation's resolution (`REQ-RC-5`, amendment 0006 as
//!   refined on 2026-09-29): the evidence authorities submitted for the settlement adapter to
//!   verify, what it found, and a resolution one principal proposed without proof, until a second,
//!   distinct principal agrees.
//! - [`Correction`]: a payment that became final after its withdrawal was released, and the
//!   redemption that corrects it (`REQ-RC-8`, amendment 0047): proposed by one person, matched when
//!   a second, distinct person agrees on the same facts. Each operation, redemption and reservation
//!   is in at most one match.
//! - [`Incident`]: the operator incident channel, paged by `F-018` (`REQ-RC-2`).
//! - Integrating parties and the principals tied to them ([`crate::party`], `REQ-ID-7`): a party
//!   is registered once, and a principal is tied to at most one party, never untied.
//!
//! The adapter's declared support and the evidence `resolve_operation` cites are `F-010`'s
//! records, in the settlement store ([`crate::settlement`]).
//!
//! The store rules are enforced by `OpsState::apply`, inside the service store's
//! all-or-nothing batches ([`crate::state::State`]).

use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use cipher_clerk::crypto::blake2b_256;

use crate::account::Time;
use crate::asset::{AssetId, Minor};
use crate::authority::AuthorityUsed;
use crate::export::canon::{Canonical, Dec, DecodeError, Enc};
use crate::id::{AccountId, GrantId, IdentityId, Mint, OperationId};
use crate::leaves::{LeafHost, LeafMap, Leaves, kind};
use crate::lifecycle::{Resolution, State};
use crate::party::{IntegratingParty, PartyId, PartyTie};
use crate::set::NonEmptySet;
use crate::settlement::Coordinate;

/// One operator capability (`REQ-OS-1`, `REQ-OS-2`). Encumbrance is deferred (`DEF-11`, `F-024`);
/// recovery is `F-012`'s, with its own authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum OperatorOpKind {
    /// Resolve a `Needs-Review` operation.
    ResolveOperation,
    /// Resume an open operation past its deadline (`F-007` §9).
    Resume,
    /// Propose a reversal.
    ProposeReversal,
    /// Approve a reversal proposed by someone else.
    ApproveReversal,
    /// Freeze an account.
    FreezeAccount,
    /// Unfreeze an account.
    UnfreezeAccount,
    /// Register an asset.
    RegisterAsset,
    /// Deprecate an asset.
    DeprecateAsset,
    /// Grant and revoke issuance authority.
    IssuanceAuthority,
    /// Declare the settlement adapter's supported operations.
    DeclareAdapterSupport,
    /// Read through the privileged-read mechanism (`REQ-PV-4`).
    PrivilegedRead,
    /// Import a whole export into an empty deployment (`F-014`, `REQ-RC-3`).
    ImportBook,
    /// Load opening balances (`F-014`, `REQ-RC-4`).
    LoadOpeningBalances,
    /// Create a checkpoint on demand (`F-017`, `REQ-PR-1`).
    AnchorCheckpoint,
    /// Compare the book with the settlement layer's positions on request (`F-017`, `REQ-PR-5`).
    CompareSettlement,
    /// Issue a disclosure under a legal obligation, without the subject's authorisation, audited
    /// with a justification (`F-017`, `REQ-DS-5`).
    LegalDisclosure,
    /// Read the operational signals: counts and ages, never a ledger fact (`F-018`, `NFR-11`,
    /// `REQ-PV-5`).
    ReadSignals,
    /// Import credentials into an identity's set (`F-028`, `REQ-MG-7`, amendment 0010).
    ImportCredentials,
    /// Open identities: the **identities principal**'s role (`REQ-ID-6`, amendment 0025). Its
    /// holder opens identities, and ledger accounts for any identity, as the operator does. Only
    /// the operator grants it.
    OpenIdentity,
    /// Remove an asset that was registered book-only and never used (amendment 0043).
    RemoveAsset,
    /// Match a payment seen after its release with its correction (`REQ-RC-8`, amendment 0047).
    /// Not implied by [`OperatorOpKind::ResolveOperation`], and used by a person only.
    MatchCorrection,
}

impl OperatorOpKind {
    /// Every kind.
    pub const ALL: [OperatorOpKind; 21] = [
        OperatorOpKind::ResolveOperation,
        OperatorOpKind::Resume,
        OperatorOpKind::ProposeReversal,
        OperatorOpKind::ApproveReversal,
        OperatorOpKind::FreezeAccount,
        OperatorOpKind::UnfreezeAccount,
        OperatorOpKind::RegisterAsset,
        OperatorOpKind::DeprecateAsset,
        OperatorOpKind::IssuanceAuthority,
        OperatorOpKind::DeclareAdapterSupport,
        OperatorOpKind::PrivilegedRead,
        OperatorOpKind::ImportBook,
        OperatorOpKind::LoadOpeningBalances,
        OperatorOpKind::AnchorCheckpoint,
        OperatorOpKind::CompareSettlement,
        OperatorOpKind::LegalDisclosure,
        OperatorOpKind::ReadSignals,
        OperatorOpKind::ImportCredentials,
        OperatorOpKind::OpenIdentity,
        OperatorOpKind::RemoveAsset,
        OperatorOpKind::MatchCorrection,
    ];

    /// Whether `kinds` is a catch-all: it holds every kind there was before `RemoveAsset` (amendment
    /// 0043). Counting the kinds would make a grant of the nineteen older ones stop being a
    /// catch-all the day a twentieth is added, and an input decided before it would replay
    /// differently. The same for `MatchCorrection` (amendment 0047).
    pub fn is_catch_all(kinds: &crate::set::NonEmptySet<OperatorOpKind>) -> bool {
        OperatorOpKind::ALL
            .iter()
            .filter(|k| {
                !matches!(
                    k,
                    OperatorOpKind::RemoveAsset | OperatorOpKind::MatchCorrection
                )
            })
            .all(|k| kinds.contains(k))
    }

    /// A stable one-byte code. Never reorder.
    pub const fn code(self) -> u8 {
        match self {
            OperatorOpKind::ResolveOperation => 1,
            OperatorOpKind::Resume => 2,
            OperatorOpKind::ProposeReversal => 3,
            OperatorOpKind::ApproveReversal => 4,
            OperatorOpKind::FreezeAccount => 5,
            OperatorOpKind::UnfreezeAccount => 6,
            OperatorOpKind::RegisterAsset => 7,
            OperatorOpKind::DeprecateAsset => 8,
            OperatorOpKind::IssuanceAuthority => 9,
            OperatorOpKind::DeclareAdapterSupport => 10,
            OperatorOpKind::PrivilegedRead => 11,
            OperatorOpKind::ImportBook => 12,
            OperatorOpKind::LoadOpeningBalances => 13,
            OperatorOpKind::AnchorCheckpoint => 14,
            OperatorOpKind::CompareSettlement => 15,
            OperatorOpKind::LegalDisclosure => 16,
            OperatorOpKind::ReadSignals => 17,
            OperatorOpKind::ImportCredentials => 18,
            OperatorOpKind::OpenIdentity => 19,
            OperatorOpKind::RemoveAsset => 20,
            OperatorOpKind::MatchCorrection => 21,
        }
    }
}

/// Why an operator-surface grant cannot be used now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantState {
    /// It can be used.
    Live,
    /// It was revoked (`ERR-AuthorityRevoked`).
    Revoked,
    /// It expired (`ERR-NotAuthorised`).
    Lapsed,
}

/// Operator-surface authority: a principal may run the operator commands of `kinds`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorGrant {
    id: GrantId,
    minted: Mint,
    grantor: IdentityId,
    principal: IdentityId,
    kinds: NonEmptySet<OperatorOpKind>,
    granted_at: Time,
    expires: Option<Time>,
    revoked: Option<Time>,
}

impl OperatorGrant {
    /// A new grant minted by `minted`.
    pub fn new(
        minted: Mint,
        grantor: IdentityId,
        principal: IdentityId,
        kinds: NonEmptySet<OperatorOpKind>,
        now: Time,
        expires: Option<Time>,
    ) -> OperatorGrant {
        OperatorGrant {
            id: GrantId::mint(&minted.op, minted.ordinal),
            minted,
            grantor,
            principal,
            kinds,
            granted_at: now,
            expires,
            revoked: None,
        }
    }

    /// Its identifier.
    pub const fn id(&self) -> GrantId {
        self.id
    }

    /// The operation that minted it.
    pub const fn minted(&self) -> Mint {
        self.minted
    }

    /// Who granted it.
    pub const fn grantor(&self) -> IdentityId {
        self.grantor
    }

    /// Who holds it.
    pub const fn principal(&self) -> IdentityId {
        self.principal
    }

    /// What it may be used for.
    pub const fn kinds(&self) -> &NonEmptySet<OperatorOpKind> {
        &self.kinds
    }

    /// When it was granted.
    pub const fn granted_at(&self) -> Time {
        self.granted_at
    }

    /// When it stops working.
    pub const fn expires(&self) -> Option<Time> {
        self.expires
    }

    /// When it was revoked.
    pub const fn revoked(&self) -> Option<Time> {
        self.revoked
    }

    /// Whether it can be used at `now`.
    pub fn state(&self, now: Time) -> GrantState {
        if self.revoked.is_some() {
            GrantState::Revoked
        } else if self.expires.is_some_and(|t| now >= t) {
            GrantState::Lapsed
        } else {
            GrantState::Live
        }
    }

    /// The same record under an identifier that is not its minting: something only a raw store
    /// write could attempt, and the store refuses (`INV-17`). Tests and the conformance suite
    /// only (`REQ-CS-5`).
    #[cfg(any(test, feature = "conformance-ports"))]
    pub fn forged(mut self, id: GrantId) -> OperatorGrant {
        self.id = id;
        self
    }
}

/// A proposed reversal (`REQ-RC-2`, `REQ-OS-3`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingReversal {
    /// The proposal's own reference: the operation reference of `propose_reversal`.
    pub proposal: OperationId,
    /// The operation reversed.
    pub op: OperationId,
    /// The state it was in when proposed: `Settled`, or `Needs-Review` (Proposal, `F-013`
    /// Open points).
    pub from: State,
    /// The postings reversed, by sequence number (`REQ-PO-3`).
    pub reverses: Vec<u64>,
    /// Who proposed it, under which authority.
    pub proposer: AuthorityUsed,
    /// When.
    pub proposed_at: Time,
    /// Who approved it, and when. Never the proposer.
    pub approval: Option<(AuthorityUsed, Time)>,
}

/// What the settlement adapter found when it verified submitted evidence (`REQ-RC-5`, step 2).
/// Only a finding of no proof is kept: a proof resolves the operation there and then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finding {
    /// The adapter fetched and checked the evidence, and the records it reported prove nothing.
    Unprovable,
}

/// Evidence an authority submitted for a `Needs-Review` operation (`REQ-RC-5`, step 2): the
/// settlement layer's block and transaction the adapter is to fetch and verify on its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceSubmission {
    /// The submission's reference: the operation reference of `submit_evidence`.
    pub id: OperationId,
    /// The operation it is for.
    pub op: OperationId,
    /// The settlement layer's block the transaction is in.
    pub block: u64,
    /// The transaction's hash.
    pub transaction: [u8; 32],
    /// Who submitted it, under which authority.
    pub by: AuthorityUsed,
    /// When.
    pub at: Time,
    /// What the adapter found, once it checked.
    pub finding: Option<Finding>,
}

/// The rules version from which a release without proof and the approval of a reversal read **both**
/// principals' rights when the second one agrees (`REQ-RC-5` step 3, `REQ-OS-3`: two distinct
/// principals, *each holding its own authority*). Before it, the first principal's right was read
/// only when it proposed, so a proposal outlived the right it was made under. An input of an earlier rules version is decided
/// as its code decided it (amendment 0033).
///
/// It is 4, the rules version of the core package that carries this code. If another upgrade takes
/// 4 without it, this moves to the first core package that has it.
pub const AGREEMENT_READS_BOTH: u64 = 4;

/// A resolution one principal proposed without proof (`REQ-RC-5`, step 3), until a second,
/// distinct principal agrees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProposedResolution {
    /// What it resolves to.
    pub target: Resolution,
    /// Who proposed it, under which authority.
    pub by: AuthorityUsed,
    /// When.
    pub at: Time,
}

/// A `Needs-Review` operation's resolution case (`REQ-RC-5`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolutionCase {
    /// The operation.
    pub op: OperationId,
    /// The evidence submitted, in order.
    pub evidence: Vec<EvidenceSubmission>,
    /// A resolution proposed without proof, if one is.
    pub proposed: Option<ProposedResolution>,
}

impl ResolutionCase {
    /// Whether the adapter checked submitted evidence and found no proof: step 3 is open.
    pub fn unprovable(&self) -> bool {
        self.evidence
            .iter()
            .any(|e| e.finding == Some(Finding::Unprovable))
    }
}

/// The rules version from which a payment seen after its release can be matched with its correction
/// (`REQ-RC-8`, amendment 0047): `match_correction`, a `grant_operator` naming
/// [`OperatorOpKind::MatchCorrection`], and the record of which reversals of an operation are open.
/// Before it the command and the grant are `ERR-MalformedCommand`, and recorded nowhere.
///
/// It is 4, with [`AGREEMENT_READS_BOTH`]: they ship in the same core package. If another upgrade
/// takes 4 without this code, this moves to the first core package that carries it.
pub const CORRECTION_MATCHES: u64 = 4;

/// What `match_correction` names (`REQ-RC-8`). The asset and the amount are not here: they are read
/// from the record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MatchRequest {
    /// The withdrawal that was released.
    pub op: OperationId,
    /// Where its final `Withdrawn` record is.
    pub record: Coordinate,
    /// The redemption that corrects it.
    pub correction: OperationId,
    /// The reservation whose capture took the amount to the account it was redeemed from, if it
    /// was not redeemed from the account the release credited.
    pub via: Option<OperationId>,
}

impl MatchRequest {
    /// The operations it uses up: each is in at most one match.
    pub fn uses(&self) -> impl Iterator<Item = OperationId> {
        core::iter::once(self.correction).chain(self.via)
    }
}

/// What the book's own records say about a [`MatchRequest`] whose conditions hold (`REQ-RC-8`). The
/// audit record of the command carries it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CorrectionFacts {
    /// The record of the payment.
    pub record: Coordinate,
    /// The asset paid, given back and redeemed.
    pub asset: AssetId,
    /// The amount paid, given back and redeemed.
    pub amount: Minor,
    /// The account the release gave the amount back to.
    pub released_to: AccountId,
    /// The account it was redeemed from.
    pub redeemed_from: AccountId,
    /// Who made the redemption.
    pub redeemed_by: IdentityId,
    /// Who made the capture, if the amount went through a reservation.
    pub captured_by: Option<IdentityId>,
    /// Whether two principals released the withdrawal without proof (`REQ-RC-5` step 3). If not, it
    /// was released on a proof, which was wrong: its payment is final.
    pub released_without_proof: bool,
    /// The proposal this agrees to: its audit record has the first principal's justification.
    /// `None` on the audit record of a proposal.
    pub agrees_to: Option<OperationId>,
}

/// A match one person proposed, until a second, distinct person agrees (`REQ-RC-8`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProposedMatch {
    /// What it matches.
    pub request: MatchRequest,
    /// The proposal's own reference: the operation reference of its command.
    pub reference: OperationId,
    /// Who proposed it, under which authority.
    pub by: AuthorityUsed,
    /// When.
    pub at: Time,
}

/// A late payment matched with its correction (`REQ-RC-8`). Permanent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CorrectionMatch {
    /// The proposal it agrees to, and what it matches.
    pub proposed: ProposedMatch,
    /// The agreement's own reference: the operation reference of its command.
    pub reference: OperationId,
    /// Who agreed. Never the proposer.
    pub by: AuthorityUsed,
    /// When.
    pub at: Time,
}

/// How the correction of one operation's late payment stands (`REQ-RC-8`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Correction {
    /// One person proposed a match.
    Proposed(ProposedMatch),
    /// Two persons agreed.
    Matched(CorrectionMatch),
}

impl Correction {
    /// What it matches, or would match.
    pub const fn request(&self) -> &MatchRequest {
        match self {
            Correction::Proposed(p) => &p.request,
            Correction::Matched(m) => &m.proposed.request,
        }
    }
}

/// What an incident is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IncidentKind {
    /// A reversal was proposed (`REQ-RC-2`).
    ReversalProposed,
    /// The audit store's head does not match what the core emitted (`F-013` §3).
    AuditGap,
    /// A `Needs-Review` operation was resolved without mechanical proof, by two principals
    /// (`REQ-RC-5`, step 3).
    ResolvedWithoutProof,
    /// A payment is final although its withdrawal was released on a proof that it could not take
    /// effect: the proof was wrong (`REQ-RC-8`).
    PaidAfterProof,
}

/// One item on the operator incident channel. `F-018` pages on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Incident {
    /// Its stable identity, `H(kind, key)`: raising the same incident twice is recognisable.
    pub id: [u8; 32],
    /// What it is about.
    pub kind: IncidentKind,
    /// The operation it concerns, if one.
    pub op: Option<OperationId>,
    /// When it was raised.
    pub at: Time,
}

impl Incident {
    /// The incident of `kind` identified by `key` (a proposal's reference, a sequence number).
    pub fn new(kind: IncidentKind, key: &[u8], op: Option<OperationId>, at: Time) -> Incident {
        let code = match kind {
            IncidentKind::ReversalProposed => 1u8,
            IncidentKind::AuditGap => 2u8,
            IncidentKind::ResolvedWithoutProof => 3u8,
            IncidentKind::PaidAfterProof => 4u8,
        };
        Incident {
            id: blake2b_256(b"aledgent/incident/v1", &[&[code], key]),
            kind,
            op,
            at,
        }
    }
}

/// One change to the operator records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpsWrite {
    /// Insert an operator-surface grant.
    PutGrant(OperatorGrant),
    /// Revoke one.
    Revoke(GrantId, Time),
    /// Record a proposed reversal.
    Propose(PendingReversal),
    /// Approve a proposed reversal.
    Approve {
        /// The proposal.
        proposal: OperationId,
        /// Who approves.
        approver: AuthorityUsed,
        /// When.
        at: Time,
    },
    /// Raise an incident.
    Incident(Incident),
    /// Record evidence an authority submitted for a `Needs-Review` operation (`REQ-RC-5`).
    SubmitEvidence(EvidenceSubmission),
    /// Record that the adapter checked a submission and found no proof.
    EvidenceFound {
        /// The operation.
        op: OperationId,
        /// The submission.
        id: OperationId,
        /// What it found.
        finding: Finding,
    },
    /// Record a resolution proposed without proof, by its first principal.
    ProposeResolution {
        /// The operation.
        op: OperationId,
        /// The proposal.
        proposed: ProposedResolution,
        /// The proposal on record that this one replaces, exactly as it stands: one whose principal
        /// no longer holds the right (from [`AGREEMENT_READS_BOTH`] on). `None` where there is none.
        replaces: Option<ProposedResolution>,
    },
    /// Record which reversals of `op` are open, this one's proposal included (`REQ-RC-8`): the
    /// ones that ended leave the record.
    OpenReversals {
        /// The operation being reversed.
        op: OperationId,
        /// The reversals' references.
        open: BTreeSet<OperationId>,
    },
    /// Record a match proposed by its first person, in the place of any other one proposed for the
    /// operation (`REQ-RC-8`).
    ///
    /// Boxed, as the match is: a commit holds a list of writes and one of undos, in the core Agent's
    /// arena, and these two would make every one of them larger.
    ProposeMatch(Box<ProposedMatch>),
    /// Match a late payment with its correction: the second person agrees to the proposal on
    /// record (`REQ-RC-8`).
    Match(Box<CorrectionMatch>),
    /// Register an integrating party (`REQ-ID-7`).
    RegisterParty(IntegratingParty),
    /// Tie a principal to a registered party (`REQ-ID-7`).
    Tie(PartyTie),
}

/// Why the store refused an operator write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpsRefusal {
    /// A grant's identifier is not its minting (`INV-17`).
    NotMinted,
    /// A record with this identifier exists.
    Exists,
    /// The record named does not exist.
    Missing,
    /// A principal or grantor it names does not exist.
    Dangling,
    /// A second revocation, an approval of an approved proposal, or a second match of an operation.
    Absorbing,
    /// A grant naming every kind: a catch-all (`REQ-OS-1`).
    CatchAll,
    /// The approver is the proposer (`REQ-OS-3`).
    SameApprover,
    /// A redemption or a reservation another match uses (`REQ-RC-8`).
    Used,
    /// The principal is tied to a party already (`REQ-ID-7`).
    Tied,
    /// A second live holder of the identities principal's role, or the role in a grant with other
    /// kinds (amendment 0025, `a0025-q1`).
    SecondIdentitiesPrincipal,
}

/// How to undo one operator write.
#[derive(Clone, Debug)]
pub(crate) enum OpsUndo {
    RemoveGrant(GrantId),
    RestoreGrant(OperatorGrant),
    RemoveProposal(OperationId),
    RestoreProposal(PendingReversal),
    RemoveIncident([u8; 32]),
    RestoreCase(OperationId, Option<ResolutionCase>),
    RestoreOpenReversals(OperationId, Option<BTreeSet<OperationId>>),
    RestoreCorrection(OperationId, Option<Box<Correction>>),
    Unmatch(Box<ProposedMatch>),
    RemoveParty(PartyId),
    Untie(IdentityId),
}

/// The operator records, part of the service store.
///
/// Each collection is leaves of the service tree (`crate::leaves`).
#[derive(Clone, Debug, Default)]
pub struct OpsState {
    grants: Leaves<GrantId, OperatorGrant, { kind::OPERATOR_GRANT }>,
    by_principal: Leaves<IdentityId, BTreeSet<GrantId>, { kind::OPERATOR_GRANTS_BY_PRINCIPAL }>,
    reversals: Leaves<OperationId, PendingReversal, { kind::REVERSAL }>,
    incidents: Leaves<[u8; 32], Incident, { kind::OPERATOR_INCIDENT }>,
    resolutions: Leaves<OperationId, ResolutionCase, { kind::RESOLUTION_CASE }>,
    parties: Leaves<PartyId, IntegratingParty, { kind::INTEGRATING_PARTY }>,
    /// Each late payment's match, proposed or made, by the operation that was released.
    corrections: Leaves<OperationId, Correction, { kind::CORRECTION }>,
    /// The redemptions and reservations in a match, with the operation each was matched to.
    corrects: Leaves<OperationId, OperationId, { kind::CORRECTS }>,
    /// The open reversals of an operation, by it, from [`CORRECTION_MATCHES`] on: one that ended
    /// since may still be here, so its own state decides.
    open_reversals: Leaves<OperationId, BTreeSet<OperationId>, { kind::OPEN_REVERSALS }>,
    /// Each principal's tie, by principal: at most one, so the key is the principal.
    ties: Leaves<IdentityId, PartyTie, { kind::PARTY_TIE }>,
}

impl LeafHost for OpsState {
    fn leaf_maps<'a>(&'a self, out: &mut Vec<&'a dyn LeafMap>) {
        out.push(&self.grants);
        out.push(&self.by_principal);
        out.push(&self.reversals);
        out.push(&self.incidents);
        out.push(&self.resolutions);
        out.push(&self.corrections);
        out.push(&self.corrects);
        out.push(&self.open_reversals);
        out.push(&self.parties);
        out.push(&self.ties);
    }
    fn leaf_maps_mut<'a>(&'a mut self, out: &mut Vec<&'a mut dyn LeafMap>) {
        out.push(&mut self.grants);
        out.push(&mut self.by_principal);
        out.push(&mut self.reversals);
        out.push(&mut self.incidents);
        out.push(&mut self.resolutions);
        out.push(&mut self.corrections);
        out.push(&mut self.corrects);
        out.push(&mut self.open_reversals);
        out.push(&mut self.parties);
        out.push(&mut self.ties);
    }
}

/// An operator-surface grant as a leaf: its terms and when it was revoked; its identifier is its
/// minting's.
impl Canonical for OperatorGrant {
    fn encode(&self, e: &mut Enc) {
        e.put(&self.minted)
            .put(&self.grantor)
            .put(&self.principal)
            .put(&self.kinds)
            .put(&self.granted_at)
            .put(&self.expires)
            .put(&self.revoked);
    }
    fn decode(d: &mut Dec<'_>) -> Result<Self, DecodeError> {
        let minted: Mint = d.get()?;
        Ok(OperatorGrant {
            id: GrantId::mint(&minted.op, minted.ordinal),
            minted,
            grantor: d.get()?,
            principal: d.get()?,
            kinds: d.get()?,
            granted_at: d.get()?,
            expires: d.get()?,
            revoked: d.get()?,
        })
    }
}

impl OpsState {
    /// Empty records.
    pub fn new() -> OpsState {
        OpsState::default()
    }

    /// Apply one write under the rules. `known` says whether an identity exists; `taken` whether
    /// a grant identifier is used by another kind of grant.
    pub(crate) fn apply(
        &mut self,
        w: &OpsWrite,
        known: impl Fn(&IdentityId) -> bool,
        taken: impl Fn(&GrantId) -> bool,
    ) -> Result<OpsUndo, OpsRefusal> {
        match w {
            OpsWrite::PutGrant(g) => {
                if g.id != GrantId::mint(&g.minted.op, g.minted.ordinal) {
                    return Err(OpsRefusal::NotMinted);
                }
                if self.grants.contains_key(&g.id) || taken(&g.id) {
                    return Err(OpsRefusal::Exists);
                }
                if !known(&g.principal) || !known(&g.grantor) {
                    return Err(OpsRefusal::Dangling);
                }
                if g.revoked.is_some() {
                    return Err(OpsRefusal::Absorbing);
                }
                if OperatorOpKind::is_catch_all(&g.kinds) {
                    return Err(OpsRefusal::CatchAll);
                }
                if g.kinds.contains(&OperatorOpKind::OpenIdentity)
                    && (g.kinds.len() != 1
                        || self.grants.values().any(|h| {
                            h.revoked.is_none() && h.kinds.contains(&OperatorOpKind::OpenIdentity)
                        }))
                {
                    return Err(OpsRefusal::SecondIdentitiesPrincipal);
                }
                self.by_principal.entry_or_default(g.principal).insert(g.id);
                self.grants.insert(g.id, g.clone());
                Ok(OpsUndo::RemoveGrant(g.id))
            }
            OpsWrite::Revoke(id, at) => {
                let before = self.grants.get(id).ok_or(OpsRefusal::Missing)?.clone();
                if before.revoked.is_some() {
                    return Err(OpsRefusal::Absorbing);
                }
                let mut after = before.clone();
                after.revoked = Some(*at);
                self.grants.insert(*id, after);
                Ok(OpsUndo::RestoreGrant(before))
            }
            OpsWrite::Propose(p) => {
                if self.reversals.contains_key(&p.proposal) {
                    return Err(OpsRefusal::Exists);
                }
                if p.approval.is_some() {
                    return Err(OpsRefusal::Absorbing);
                }
                if !known(&p.proposer.principal) {
                    return Err(OpsRefusal::Dangling);
                }
                self.reversals.insert(p.proposal, p.clone());
                Ok(OpsUndo::RemoveProposal(p.proposal))
            }
            OpsWrite::Approve {
                proposal,
                approver,
                at,
            } => {
                let before = self
                    .reversals
                    .get(proposal)
                    .ok_or(OpsRefusal::Missing)?
                    .clone();
                if before.approval.is_some() {
                    return Err(OpsRefusal::Absorbing);
                }
                if approver.principal == before.proposer.principal {
                    return Err(OpsRefusal::SameApprover);
                }
                if !known(&approver.principal) {
                    return Err(OpsRefusal::Dangling);
                }
                let mut after = before.clone();
                after.approval = Some((*approver, *at));
                self.reversals.insert(*proposal, after);
                Ok(OpsUndo::RestoreProposal(before))
            }
            OpsWrite::Incident(i) => {
                if self.incidents.contains_key(&i.id) {
                    return Err(OpsRefusal::Exists);
                }
                self.incidents.insert(i.id, *i);
                Ok(OpsUndo::RemoveIncident(i.id))
            }
            OpsWrite::SubmitEvidence(e) => {
                if !known(&e.by.principal) {
                    return Err(OpsRefusal::Dangling);
                }
                if e.finding.is_some() {
                    return Err(OpsRefusal::Absorbing);
                }
                let before = self.resolutions.get(&e.op).cloned();
                let mut case = before.clone().unwrap_or(ResolutionCase {
                    op: e.op,
                    evidence: Vec::new(),
                    proposed: None,
                });
                if case.evidence.iter().any(|x| x.id == e.id) {
                    return Err(OpsRefusal::Exists);
                }
                case.evidence.push(e.clone());
                self.resolutions.insert(e.op, case);
                Ok(OpsUndo::RestoreCase(e.op, before))
            }
            OpsWrite::EvidenceFound { op, id, finding } => {
                let before = self
                    .resolutions
                    .get(op)
                    .cloned()
                    .ok_or(OpsRefusal::Missing)?;
                let mut case = before.clone();
                let e = case
                    .evidence
                    .iter_mut()
                    .find(|x| x.id == *id)
                    .ok_or(OpsRefusal::Missing)?;
                if e.finding.is_some() {
                    return Err(OpsRefusal::Absorbing);
                }
                e.finding = Some(*finding);
                self.resolutions.insert(*op, case);
                Ok(OpsUndo::RestoreCase(*op, Some(before)))
            }
            OpsWrite::ProposeResolution {
                op,
                proposed,
                replaces,
            } => {
                if !known(&proposed.by.principal) {
                    return Err(OpsRefusal::Dangling);
                }
                let before = self
                    .resolutions
                    .get(op)
                    .cloned()
                    .ok_or(OpsRefusal::Missing)?;
                if before.proposed != *replaces {
                    return Err(OpsRefusal::Exists);
                }
                let mut case = before.clone();
                case.proposed = Some(*proposed);
                self.resolutions.insert(*op, case);
                Ok(OpsUndo::RestoreCase(*op, Some(before)))
            }
            OpsWrite::OpenReversals { op, open } => {
                if !open
                    .iter()
                    .all(|r| self.reversals.get(r).is_some_and(|p| p.op == *op))
                {
                    return Err(OpsRefusal::Missing);
                }
                let before = self.open_reversals.get(op).cloned();
                self.open_reversals.insert(*op, open.clone());
                Ok(OpsUndo::RestoreOpenReversals(*op, before))
            }
            OpsWrite::ProposeMatch(p) => {
                if !known(&p.by.principal) {
                    return Err(OpsRefusal::Dangling);
                }
                let op = p.request.op;
                let before = self.corrections.get(&op).copied();
                if matches!(before, Some(Correction::Matched(_))) {
                    return Err(OpsRefusal::Absorbing);
                }
                self.corrections.insert(op, Correction::Proposed(**p));
                Ok(OpsUndo::RestoreCorrection(op, before.map(Box::new)))
            }
            OpsWrite::Match(m) => {
                if !known(&m.by.principal) {
                    return Err(OpsRefusal::Dangling);
                }
                let request = m.proposed.request;
                match self.corrections.get(&request.op) {
                    None => return Err(OpsRefusal::Missing),
                    Some(Correction::Matched(_)) => return Err(OpsRefusal::Absorbing),
                    Some(Correction::Proposed(p)) if *p != m.proposed => {
                        return Err(OpsRefusal::Missing);
                    }
                    Some(Correction::Proposed(_)) => {}
                }
                if m.by.principal == m.proposed.by.principal {
                    return Err(OpsRefusal::SameApprover);
                }
                if request.uses().any(|u| self.corrects.contains_key(&u)) {
                    return Err(OpsRefusal::Used);
                }
                self.corrections
                    .insert(request.op, Correction::Matched(**m));
                for u in request.uses() {
                    self.corrects.insert(u, request.op);
                }
                Ok(OpsUndo::Unmatch(Box::new(m.proposed)))
            }
            OpsWrite::RegisterParty(p) => {
                if self.parties.contains_key(&p.party) {
                    return Err(OpsRefusal::Exists);
                }
                if !known(&p.party.identity()) {
                    return Err(OpsRefusal::Dangling);
                }
                self.parties.insert(p.party, *p);
                Ok(OpsUndo::RemoveParty(p.party))
            }
            OpsWrite::Tie(t) => {
                if !self.parties.contains_key(&t.party) {
                    return Err(OpsRefusal::Missing);
                }
                if !known(&t.principal) {
                    return Err(OpsRefusal::Dangling);
                }
                if self.ties.contains_key(&t.principal) {
                    return Err(OpsRefusal::Tied);
                }
                self.ties.insert(t.principal, *t);
                Ok(OpsUndo::Untie(t.principal))
            }
        }
    }

    pub(crate) fn undo(&mut self, u: OpsUndo) {
        match u {
            OpsUndo::RemoveGrant(id) => {
                if let Some(g) = self.grants.remove(&id) {
                    self.by_principal.remove_from(&g.principal, &id);
                }
            }
            OpsUndo::RestoreGrant(g) => {
                self.grants.insert(g.id, g);
            }
            OpsUndo::RemoveProposal(id) => {
                self.reversals.remove(&id);
            }
            OpsUndo::RestoreProposal(p) => {
                self.reversals.insert(p.proposal, p);
            }
            OpsUndo::RemoveIncident(id) => {
                self.incidents.remove(&id);
            }
            OpsUndo::RestoreCase(op, before) => match before {
                Some(c) => {
                    self.resolutions.insert(op, c);
                }
                None => {
                    self.resolutions.remove(&op);
                }
            },
            OpsUndo::RestoreOpenReversals(op, before) => match before {
                Some(open) => {
                    self.open_reversals.insert(op, open);
                }
                None => {
                    self.open_reversals.remove(&op);
                }
            },
            OpsUndo::RestoreCorrection(op, before) => match before {
                Some(c) => {
                    self.corrections.insert(op, *c);
                }
                None => {
                    self.corrections.remove(&op);
                }
            },
            OpsUndo::Unmatch(p) => {
                for u in p.request.uses() {
                    self.corrects.remove(&u);
                }
                self.corrections
                    .insert(p.request.op, Correction::Proposed(*p));
            }
            OpsUndo::RemoveParty(p) => {
                self.parties.remove(&p);
            }
            OpsUndo::Untie(p) => {
                self.ties.remove(&p);
            }
        }
    }

    /// An operator-surface grant.
    pub fn grant(&self, id: &GrantId) -> Option<&OperatorGrant> {
        self.grants.get(id)
    }

    /// Every operator-surface grant, by id.
    pub fn grants(&self) -> impl Iterator<Item = &OperatorGrant> {
        self.grants.values()
    }

    /// Every operator-surface grant a principal holds.
    pub fn grants_of(&self, principal: &IdentityId) -> impl Iterator<Item = &OperatorGrant> {
        self.by_principal
            .get(principal)
            .into_iter()
            .flatten()
            .filter_map(|id| self.grants.get(id))
    }

    /// A proposed reversal.
    pub fn reversal(&self, proposal: &OperationId) -> Option<&PendingReversal> {
        self.reversals.get(proposal)
    }

    /// Every proposed reversal, approved or not.
    pub fn reversals(&self) -> impl Iterator<Item = &PendingReversal> {
        self.reversals.values()
    }

    /// Every incident raised.
    pub fn incidents(&self) -> impl Iterator<Item = &Incident> {
        self.incidents.values()
    }

    /// A `Needs-Review` operation's resolution case, if evidence was submitted for it.
    pub fn resolution(&self, op: &OperationId) -> Option<&ResolutionCase> {
        self.resolutions.get(op)
    }

    /// Every resolution case.
    pub fn resolutions(&self) -> impl Iterator<Item = &ResolutionCase> {
        self.resolutions.values()
    }

    /// The match proposed or made for the late payment of the released operation `op`
    /// (`REQ-RC-8`).
    pub fn correction(&self, op: &OperationId) -> Option<&Correction> {
        self.corrections.get(op)
    }

    /// The match made for the late payment of the released operation `op`, if two persons agreed.
    pub fn matched(&self, op: &OperationId) -> Option<&CorrectionMatch> {
        match self.corrections.get(op) {
            Some(Correction::Matched(m)) => Some(m),
            _ => None,
        }
    }

    /// Every match, proposed or made, by the operation that was released.
    pub fn corrections(&self) -> impl Iterator<Item = &Correction> {
        self.corrections.values()
    }

    /// The released operation whose match uses `op`, a redemption or a captured reservation.
    pub fn corrects(&self, op: &OperationId) -> Option<&OperationId> {
        self.corrects.get(op)
    }

    /// The reversals of `op` recorded as open. One may have ended since: its state says.
    pub fn open_reversals(&self, op: &OperationId) -> impl Iterator<Item = &OperationId> {
        self.open_reversals.get(op).into_iter().flatten()
    }

    /// Every record of open reversals, by the operation reversed.
    pub(crate) fn all_open_reversals(
        &self,
    ) -> impl Iterator<Item = (&OperationId, &BTreeSet<OperationId>)> {
        self.open_reversals.iter()
    }

    /// A registered integrating party (`REQ-ID-7`).
    pub fn party(&self, party: &PartyId) -> Option<&IntegratingParty> {
        self.parties.get(party)
    }

    /// Every registered integrating party, by identifier.
    pub fn parties(&self) -> impl Iterator<Item = &IntegratingParty> {
        self.parties.values()
    }

    /// The tie of a principal to its integrating party, if it has one (`REQ-ID-7`).
    pub fn tie(&self, principal: &IdentityId) -> Option<&PartyTie> {
        self.ties.get(principal)
    }

    /// Every tie, by principal.
    pub fn ties(&self) -> impl Iterator<Item = &PartyTie> {
        self.ties.values()
    }
}
