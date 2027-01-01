<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# Runbook: divergence

`NFR-9`, `INV-5`, `INV-6`, `INV-18`, `INV-19`, `REQ-RT-11`, `REQ-AT-3`, guardrail 7 · **Pages:**
`AledgentReconciliationDifference`, `AledgentReconciliationNotRun`, `AledgentSettlementDifference`,
`AledgentSuspenseNotReconciled`, `AledgentAnchorCommitmentMismatch`, `AledgentUnknownAnchor`,
`AledgentSettlementChainMismatch`, `AledgentLayerHoldsLess`, `AledgentLayerHoldsMore`,
`AledgentPositionDifferenceNotKnown` · **Owner:** finance-operations with platform; security for anchors.

**A divergence is an incident, never a ticket** (`NFR-9`). Tolerance is zero, at a resolution of one minor
unit.

**The rules that do not bend:**

- Nothing here edits a store.
- A correction is an **operation** through `CTR-OPS`, with its justification on the audit trail: an
  issue, a redemption, a resolution with evidence, or a reversal under two-person approval
  (`REQ-AT-3`, `REQ-RC-2`).

## Kinds of divergence

| Signal | What diverged | Where to go |
|---|---|---|
| The core host stops with a replica difference (`HostError::Divergence`, or a summary or root mismatch in `serve`) | The Agent's committed result differs from the native replica's, for the same input | Steps below, with platform first. The host refuses to go on by design |
| Axis 1(a), 1(b) or 2 (`commitment`, `rebuild`, `unbalanced`, `trial-balance`) | The book's own consistency: storage corruption or a kernel defect | [reconciliation-failure](../reconciliation-failure.md), step 2 |
| Axis 2 with credits in transit (sharded) | A pair's in-transit positions do not match the credits enqueued and not applied, at a consistent cut (`REQ-RT-14`) | Steps below. Suspect a forged or lost stream message (`R-03`) |
| Axis 3 (`settlement`) | The book's position against Kreivo's contract holding, per asset | [reconciliation-failure](../reconciliation-failure.md); [anchoring](../anchoring.md) (daily comparison) |
| `AledgentLayerHoldsLess`, `AledgentLayerHoldsMore` | The layer's position moved against the book's, as the adapter works it out on every pass | "The adapter's own figure" below |
| Settlement chain mismatch | The entries the adapter read do not lead to the head the layer holds, or the range cannot be read | [gap-filling](../gap-filling.md) |
| Anchor commitment mismatch, or an unknown anchor | Someone else wrote under the instance's keys, or the anchors came from another book | [anchoring](../anchoring.md). Page security |
| A replay reply differs from the received-log's recorded reply | Restore or failover produced a different decision for an answered command (`INV-18`) | Stop serving. Steps below |

## The adapter's own figure

The adapter compares each position with the book itself, on every pass. `aledgent_position_difference` is the
settlement layer's position less the book's: below zero, the layer holds less. It does not wait for the book's recorded
comparison, which is made at most every twelve hours while there is a difference.

1. **`AledgentLayerHoldsLess`** pages each time the figure falls, by any amount, even while a surplus remains, and
   shows for a day. Treat it as value leaving until the layer's records say otherwise. Call the person responsible
   for the release at once. Then look for the entry that moved it: an outgoing movement that no withdrawal of the
   book explains is a key compromise, and security leads from there.
   Two ordinary events lower the figure too, and neither takes value out. One is a deposit that the book credits
   late, when an operator resumes it: a surplus goes away by exactly that amount, and the book has the credit. The
   other is an operator's command that credits what the layer already held. Close the page only with that credit in
   hand.
2. **`AledgentLayerHoldsMore`** pages when a surplus appears, when it doubles, and every six hours if it grew.
   Nothing is missing. Find the movement the book has not credited in the layer's finalised records. Correct
   nothing by hand. It can page once by mistake when the adapter has just started for the first time and the
   answer to its first comparison was lost: the next comparison corrects the figure.
3. **`AledgentPositionDifferenceNotKnown`** is not a difference of zero: neither page above can come. The adapter
   knows the book's side from the first comparison the book answers. Look at the adapter's own alerts first.
4. **`AledgentPositionsUncompared`** pages after twelve hours and ten minutes. Up to twelve hours is normal while there is
   a difference or a checkpoint waits. Start with the pages above.

## Preconditions

- [ ] Page the owners on the alert's `owner` label. Open an incident under the operator's incident process.
- [ ] **Freeze the evidence before anything else:** a core backup and an audit backup now; a snapshot of
  the core volume; the reconciliation run's JSON record; the host's last reports; the image digests.

## Steps

1. **Classify** with the table above.
2. **The book versus itself** (axes 1 and 2, or a replica difference):
   - Restore the last backup from before the first failing run onto an isolated host, and run the drill's
     checks ([restore](../restore.md)).
   - If the restored book is clean, the live store diverged after that backup. Replace the core from the
     restore ([total-loss-recovery](total-loss-recovery.md)); the book is re-derived from its entries
     (`INV-6`).
   - If the restored book fails too, **stop writes**: stop the forwarder and keep ingress acknowledging.
     Escalate to the owner. This is an `INV-5` or `INV-6` breach.
3. **Between shards** (sharded profile): read every shard's heads at the last consistent cut. Find the
   pair with `applied > enqueued` (a credit counted twice) or a credit missing from the source's outbox.
   A message the source never committed means the relay is not trustworthy. **Stop the relay** and page
   security (`R-03`).
4. **Against Kreivo** (axis 3): decide per asset from Kreivo's finalised records. A difference the book
   cannot explain is corrected only by an operation, with the chain's record as evidence.
5. **Fix the cause** (a defect, a lost message, a key compromise) through the normal release path before
   resuming.

## Verification

- [ ] Every axis is back to zero, on a run started after the fix (`aledgent_reconciliation_differences` is
  0).
- [ ] Every correcting operation is on the audit trail with its justification and its approvers.
- [ ] The next anchor goes final and is consistent.
- [ ] The incident record names the cause, the operations that corrected it, and the time from the page to
  zero.

## Rollback

Corrections are operations: a wrong correction is itself corrected by a reversal (two approvers), never
by deleting it. A restore that replaced the core is not rolled back. The old store is kept as evidence.

## Exercised

On every change: `ops/tests/reconcile.rs` (the reconciliation's axes) and `ops/tests/alerts.rs` (each
signal above pages the test route). The end-to-end response is not
exercised automatically yet; it is exercised by hand in a staging deployment.
