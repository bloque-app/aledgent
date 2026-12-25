<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# Amendment 0047 — A payment seen after its release is matched with its correction

**Status:** **proposed; the design passed review on 2026-12-22.** Applied to `SPEC.md` **v0.4.35** in the same pass as the
build that follows it (`F-013`, `T-013-16`). The merge of this pass, after a clean review, is the sign-off on the wording.
**Target:** `SPEC.md` v0.4.34 as on `develop` (at `ae6e039`); amendment 0046 is the last on `develop`.
**Date:** 2026-12-22
**Number:** no open pull request claims 0047.
**Amends:** `REQ-RC-8` (new), `REQ-RC-2` and `REQ-PR-5` (one sentence each), `REQ-OS-2` (one line), §8's command table
(one row), §10's `ERR-ApprovalRequired` (its wording), `AC-K1.7`, `AC-K1.8` and `AC-J3.3` (new). No error condition is
added.
**Rationale in one line:** the correction of a payment seen after its release makes the balances right and leaves the
comparison with the settlement layer different for good, so the comparison can no longer show the next difference.

---

## The problem

A withdrawal in `Needs-Review` can be released without proof (`REQ-RC-5` step 3). The amount goes back to the account.
If its payment is then final on the settlement layer, value left and the book still shows it. The operation is terminal
and stays `Released` (`INV-21`). The correction is a redemption of the same amount (`REQ-AS-6`), which moves nothing on
the layer.

After it, every balance is right. The comparison of `REQ-PR-5` is not. It counts, for each operation with a final
deposit or withdrawal record, what that operation's own settling postings moved. The released withdrawal has a record
and no settling posting. The redemption has a settling posting and no record. The comparison therefore differs by the
amount, at that cut and every later one, and nothing clears it.

A lasting difference pages every day and can hide a new one of the same size. An offset outside the book, or a silenced
page, would be worse: the check would then depend on a number somebody wrote down.

## The change

One command, `match_correction`, records that a given redemption is the correction of a given late payment. The
comparison then counts that redemption with the operation that was paid. **It moves no balance, writes no posting and
changes no operation's state.**

### What it names

| Field | Meaning |
|---|---|
| `operation` | The withdrawal that was released |
| `record` | The coordinate of its final `Withdrawn` record |
| `correction` | The reference of the redemption |
| `via` | Optional: the reservation whose capture took the amount to the account it was redeemed from |
| justification | As every operator command (`REQ-AT-3`) |

The asset and the amount are not fields. They are read from the record, so nobody can state them wrongly, and the reply
and the audit record carry them.

### What must hold

Checked in this order, all of it for the proposal and all of it again for the agreement:

| # | Condition | Otherwise |
|---|---|---|
| 1 | The rules version in force has the command | `ERR-MalformedCommand`, nothing recorded |
| 2 | The caller is a **person** (§5.1), never an organisation or an agent, holds the authority for this command, and gives a justification | `ERR-NotAuthorised`, `ERR-AuthorityRevoked`, `ERR-JustificationRequired` |
| 3 | The operation exists, is an outbound leg and is `Released` | `ERR-UnknownOperation`, `ERR-InvalidTransition` |
| 4 | The operation is not matched already | `ERR-InvalidTransition` |
| 5 | The record is one the comparison counts: a final `Withdrawn` of the instance the book is configured with, associated with this operation | `ERR-EvidenceInsufficient` |
| 6 | The record names a movement, and its asset and amount are the withdrawal's own, which are what the release gave back | `ERR-EvidenceInsufficient` |
| 7 | The correction exists and is a redemption under issuance authority | `ERR-UnknownOperation`, `ERR-EvidenceInsufficient` |
| 8 | It is of the record's asset and exactly the record's amount, and was made after the release | `ERR-EvidenceInsufficient` |
| 9 | It took the amount from the account the release gave it back to: directly, or `via` a reservation on that account, made after the release and captured, for exactly that amount, into the account it was redeemed from, before the redemption | `ERR-EvidenceInsufficient` |
| 10 | The capture of `via` was not reversed, and no reversal of it is open | `ERR-InvalidTransition` |
| 11 | Neither the correction nor `via` is used by another match | `ERR-InvalidTransition` |

**Condition 9 is the one that keeps the comparison honest.** Without it, two people could cite an unrelated redemption
of the same amount. The comparison would fall silent while the account still held value that had left. With it, the book
itself shows that the amount given back is the amount taken out.

**Condition 6 stops a payment that was not the one instructed.** If the layer paid another amount, a redemption cannot
be both what was given back and what left. Nothing is matched, the difference stays, and it goes to the deployment's
owner.

**A reset of the layer's chain does not take a record away** (amendment 0041). Positions go on in the same instance,
and the comparison goes on counting the earlier ones, so a payment from before the reset is matched as any other. A
record of an instance the book is no longer configured with is not counted, so it is refused.

A `Rejected` withdrawal is out of scope. It never reserved anything, so nothing was given back: a payment that names it
was made by a key that should not have made it, and the difference must stay.

### A capture that is reversed

A captured reservation can be reversed (`REQ-RC-2`). After the redemption, that would give the payer the amount a second
time, from the account that received the capture. The book's total would not move, so the comparison would stay silent.
So:

| When | What happens |
|---|---|
| A reversal of `via` is open, or was approved | The proposal and the agreement of a match are refused (condition 10) |
| A match is proposed, not agreed | A reversal of `via` can be proposed and approved: a proposal of one person holds nothing. The agreement is then refused. If the reversal ends without approval, the match can be agreed |
| `via` is in a match | A reversal of it is refused, at the proposal and at the approval: `ERR-InvalidTransition` |

The last row also covers a reversal proposed before the rules version that brings this command: it is not marked as open
where condition 10 looks, and its approval is refused once `via` is matched.

### Two people

- The first principal's command records a **proposal**: the operation, the record, the correction and `via`. Nothing else
  changes, and the comparison still differs.
- A **different** principal sends the same four with its own authority. If every condition still holds, the match is
  made.
- The same principal twice is `ERR-ApprovalRequired`. Each of the two holds its own authority for this command.
- Any other combination of the four, from either principal, **replaces** the proposal. A mistaken proposal therefore
  never blocks the operation, and two people always agreed on the same four.
- If the first principal's authority was revoked or has lapsed, its proposal is void, and the second command stands as a
  new proposal.
- Either of them may be the person who made the redemption or the capture. The match moves nothing, and the check does not
  rest on anyone's word. The audit record says who made each.

The core knows what kind of identity a credential belongs to, not whose hands it is in. That a person's credential is
used by that person, and not by a service, is for the deployment to ensure when it gives the authority.

The authority is an operator kind of its own. It is not implied by the right to resolve operations, and a grant that
listed every older kind does not become a catch-all, or stop being one, because of it (as for `RemoveAsset`, amendment
0043).

### What it does

In one commit:

1. records the match under the operation, and the operation under the correction and under `via`, which is what makes each
   usable once;
2. clears the proposal;
3. takes the amount off the comparison's running sum for the asset, if the record is already counted there. If it is not
   yet, the sum takes it when it reaches the record;
4. writes the audit record: the second principal and its justification, **the reference of the proposal it agrees to**,
   whose own audit record carries the first principal and its justification, the operation, the record, the correction,
   `via`, both accounts, the asset and the amount, **who made the redemption** and, with `via`, **who made the capture**;
5. says **how the withdrawal was released**, in the audit record and in the reply: without proof, or on a proof. A proof
   that the payment could not take effect was wrong if the payment is final. The match is still made, and an incident is
   raised on the operator channel, because that is a fault to report.

**It is permanent.** There is no command to undo it, because each record can be matched once.

**It covers one payment.** If the layer has two final payments of the same operation, the comparison counts the operation
once and the layer moved the amount twice. The match takes away one amount. The second goes on showing as a difference,
and cannot be matched: the operation gave the amount back once.

It does not close the page of the late payment. A person confirms that by name, last.

## The text

**`REQ-RC-8`** (new, after `REQ-RC-7`) **Matching a late payment with its correction.** A withdrawal can be `Released`
and its payment then be final on the settlement layer. Its correction is a redemption of the asset and amount that were
paid and given back, taken from the account the release gave them back to, directly or through one captured
reservation. Two distinct principals, each a person and each holding its own authority for it, MAY match the two.
aledgent MUST check every fact of the match against its own records, and no principal, and no pair of principals, can
override the check. A match MUST NOT move a balance, write a posting or change an operation's state. An operation, a
redemption and a reservation MUST each be in at most one match, and a match MUST be permanent and audited (`REQ-AT-3`).
The audit record MUST say who made the redemption and the capture, and whether the withdrawal was released on a proof;
if it was, aledgent MUST raise an incident.

**`REQ-RC-2`**, added at the end: A capture used in a match (`REQ-RC-8`) MUST NOT be reversed.

**`REQ-PR-5`**, added at the end: The comparison MUST count a matched redemption (`REQ-RC-8`) with the operation whose
payment it corrects. It MUST NOT take any other adjustment.

**`REQ-OS-2`**, one line: "match a payment seen after its release with its correction (`REQ-RC-8`);".

**§8's command table**, one row:

| Command | Preconditions | Postconditions |
|---|---|---|
| `match_correction` | Operation `Released`, with a final withdrawal record; a redemption of the same asset and amount from the account the release credited, or from the account one captured reservation, not reversed, took it to; none of them matched before; a person with operator authority; a justification; a second, distinct person that agrees | The first principal's proposal changes nothing. The agreement records the match, and the comparison counts the redemption with the operation. No balance, posting or state changes. Audit record. The same principal twice is `ERR-ApprovalRequired`; a fact that does not hold is `ERR-EvidenceInsufficient` |

**§10**, `ERR-ApprovalRequired`: "A reversal, a release without proof (`REQ-RC-5` step 3), or a match (`REQ-RC-8`) was
submitted without a second, distinct principal approving it (`REQ-OS-3`)".

- `AC-K1.7` Given a released withdrawal whose payment is final, and its correction, When a principal proposes the match,
  Then nothing changes until a second, distinct principal agrees. Then every balance, posting and state is as it was,
  and the match is on the audit trail with both principals, who made the correction, and how the withdrawal was released
  (`REQ-RC-8`).
- `AC-K1.8` Given a matched late payment corrected through a reservation, When anyone proposes or approves a reversal of
  its capture, Then it is refused and nothing moves (`REQ-RC-2`, `REQ-RC-8`).
- `AC-J3.3` Given a matched late payment, When the comparison runs, Then it does not differ by that amount, and it still
  shows any other difference (`REQ-PR-5`).

## How it fits the book

- **One place changes in the comparison.** The sum of an operation is read by one function (`held_by_operation`). It will
  add the matched redemption's posting to the operation's own. The four readers of that sum (the running tally forward,
  a cut behind it, the check from nothing at an import, and a comparison on request) then follow without a rule of their
  own.
- **The past does not change.** A comparison already recorded keeps its difference. A later one, at any cut that includes
  the record, does not have it. That is already so for a settling posting written after its record.
- **Bounded reads.** The operation, the record, the correction, its posting, `via` and the three marks are each read by
  key. Nothing is scanned, so the core Agent can take it at any size of book. A reversal proposed from this rules version
  on marks the operation it reverses while it is open, so condition 10 is a read by key too.
- **Rules version 4.** The command, the operator kind and the extra read in the sum exist from the version that ships
  them, and an input decided before it replays as it did. The state commitment does not change until the first proposal
  of a match, or the first reversal proposed from that version on, which writes the mark condition 10 reads.
  It can ship in the same upgrade as amendment 0046. If they ship apart, the later one takes the next version.
- **Late payments from before the upgrade can be matched.** Everything the check reads is already in the book.
- **Export and import** carry the matches and the open proposals. An import refuses a match whose facts do not hold in
  the book it carries.
- **A record cannot be counted twice.** A redemption is not an operation of the lifecycle, so no record of the layer can
  be associated with one.

## What it does not do

- **It does not correct the book.** The redemption does. If the amount was spent first, there is nothing to redeem and
  nothing to match, and the difference stays. If the deployment's owner decides to cover it, the amount is transferred to
  the same account and redeemed from there, and conditions 8 and 9 hold.
- **It does not allow a release without proof.** It only makes its worst outcome repairable.
- **It does not prove the destination.** The two people compare it with the submitted withdrawal, as the runbook says.
- **It does not cover an asset that is not bound** to the settlement layer. The comparison does not look at those.
- **It does not see value issued again.** An `issue` after the match raises the book, and the comparison does not count
  it, as it counts no issuance under issuance authority (`REQ-AS-6`). That is so today, with or without a match.
- **A residue of trust remains, and it is wider with `via`.** The two people must cite the right redemption, because the
  core cannot know what one was made for:
  - *Directly:* another redemption from the same account, of the same amount, after the release, would pass. Only someone
    with both redemption rights over that account could have made it.
  - *With `via`:* **any** redemption of that amount from the receiving account, after the capture, would pass. That
    account can be a busy one, with many redemptions of its own.

  So both people identify the redemption by its client key, which the runbook has them make from the operation's
  reference, and not by its amount.

## The runbook

The steps of `ops/runbooks/release/late-payment.md` gain one, after the redemption and before the alert is confirmed:

> **Match the correction**, by two people, each with their own access. Each one, on their own: find the redemption by the
> client key made from the operation's reference (and the capture, if there was one, by its own), never by its amount;
> check the operation, the record and the redemption against the evidence kept; then send the match. The second person
> does not copy the references from the first. If it is refused, stop and go to the owner. If the reply says the
> withdrawal had been released on a proof, report it as a fault: the proof was wrong.

Its line on axis 3 changes with it: once matched, the comparison no longer shows the amount.

## Alternatives considered

1. **An offset in the alarms.** Rejected: the check would trust a number kept outside the book.
2. **Any redemption of the same asset and amount.** Simpler, and rejected for the reason given under condition 9.
3. **One command that redeems and matches.** It would close the gap between the two steps, but the command would move
   value, and would have to carry the redemption's authorities as well as its own.
4. **Move the operation from `Released` to `Settled`.** Rejected: terminal states are absorbing (`INV-21`).
5. **Let the redemption name the operation when it is made.** It would need a new field on a client command, would not
   serve redemptions already made, and would still need the second person.

## Tests the build must carry

Each fails before the change, or shows that a refusal changes nothing.

1. The late payment, corrected and matched: the comparison goes from the amount to zero, and every balance, posting and
   operation state is byte for byte the same. Both ways of correcting it, direct and `via`.
2. A second, unrelated difference is still shown after a match.
3. Each condition 2 to 11 broken alone: its refusal, and the state commitment unchanged but for the audit record. For
   condition 2: an organisation and an agent that hold the authority.
4. The same amount redeemed from another account, before the release, and through a partial capture: all refused. A record
   of another asset or amount than the withdrawal's: refused.
5. Two late payments of the same amount: one redemption cannot serve both. **Two final payments of one operation:** after
   the match the comparison still differs by one amount, and a second match is refused.
6. The same principal twice; a proposal replaced; the first principal revoked before the agreement; the redemption
   matched elsewhere between the two commands.
7. A match while the running sum is behind the record, at it, and past it; a comparison at an older cut.
8. A repeat with the same client key returns the first answer, for the proposal and for the agreement.
9. Replay of a log that crosses the upgrade, on the core Agent and a replica, with equal commitments; the command before
   its rules version records nothing.
10. Export and import with a match and with an open proposal; an import with a forged match is refused.
11. **A capture and its reversal, in each order:** the reversal open, then the match; the match proposed, then the
    reversal proposed and approved, then the agreement; the same, with the reversal ended without approval; the match
    made, then the reversal proposed; a reversal proposed before the rules version, the match made, then its approval.
    After each: every balance, and what the comparison shows.
12. **A reset of the layer's chain** between the payment and the match: the match is made and the comparison is zero. A
    record of an instance the book is no longer configured with is refused.
13. A withdrawal released on a proof, and one released without: the reply, the audit record, and the incident only for the
    first.
14. The audit record names who made the redemption and who made the capture, when they are the two people and when they
    are others.

## Ruled in review

1. **Condition 9** stays, though it goes further than "same asset and amount".
2. **The first principal's authority is read again at the agreement.** A release without proof (`REQ-RC-5` step 3) reads
   it the same way, from rules version 4 on. That is a change of its own (`T-013-14`).
3. **One of the two may have made the redemption**, if both are people and the audit record says who made it.
