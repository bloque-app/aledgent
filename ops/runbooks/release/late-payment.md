<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# Runbook: a payment that went out after its release

`INV-11`, `REQ-RC-5`, `REQ-OP-9`, `REQ-OP-10`, `REQ-AT-3` · `F-010`, `F-016` · **Pages:**
`AledgentLatePayment`, at once and every 15 minutes until a person confirms it;
`AledgentPaidAfterProof`, at once and every 15 minutes for a day ([below](#a-payment-final-after-a-release-on-a-proof))
· **Owner:** settlement-operations.

**What it means.** A withdrawal was released, so its amount went back to the account. Then the
settlement layer recorded its payment as final. The money left, and the book still shows it. aledgent
keeps the record and moves nothing by itself.

**The amount can be spent from the moment of the release.** Nothing holds it. Once it is spent, the
commands below have nothing to work with.

**How it can happen.** A release that rests on a proof (the layer refused the payment, or it can no
longer be included) does not lead here unless the proof was wrong: treat that as a fault, and report
it. The way in is a release **without proof**, by two people (`REQ-RC-5` step 3).

## Preconditions

- [ ] **Two people**, each with their own access, and the **deployment owner's yes for this case**.
- [ ] Do not pay the operation again, and do not credit or refund it, until the steps say so.
- [ ] Do not confirm the alert yet: confirming is the last step.

## Before a release without proof

Avoid it: an operation in `Needs-Review` can wait, and it resolves by itself when a proof arrives. If
the owner approves one all the same, hold the amount, in this order:

1. Freeze the account (`POST /v1/ops/accounts/{account}/freeze`). It stops everything the customer
   does with the account, so it needs the owner's yes too. **Ask for that yes to cover freezing it
   again** if the correction is refused (step 5 below).
2. Release the operation (`POST /v1/ops/operations/{reference}/resolve`, by each of the two people).
   The amount is given back to the frozen account, where it cannot be spent or reserved.
3. **Keep it frozen while the payment is checked** (steps 1 to 3 below). It can neither be spent nor
   corrected while frozen: transfers, reservations and redemptions are all refused.
4. If it has to be unfrozen before the payment is decided, have the reservation of the exact amount
   ready (`POST /v1/reservations`), unfreeze and send it at once. If it is refused, freeze again.

**From the unfreeze to the next command, the amount can be spent**: any command on the account may be
decided first, and one is enough. That gap can be made short, never zero.

## Steps

1. **List what is open:** `aledgent-settle <config> late-payments`. Take the operation, the asset, the
   amount, the transaction and the block: the page names only the first three, since on a public layer
   the other two lead to the account that was paid. An empty transaction means the adapter signed
   none for it: another key paid it, which is a key incident too ([key-rotation](key-rotation.md)).
2. **Each person checks the settlement layer on their own**, against a node the deployment does not
   run if there is one. The block is final and the transaction is in it. **A successful transaction is
   not enough: read the transfer itself**, from its events. One transaction can pay several
   operations, so find the `Withdrawn` event with this operation's reference, and the asset's transfer
   event that goes with it. Compare the **asset, the amount and the destination** in both with what
   the withdrawal was submitted with. The alert does not carry the destination: take it from the
   submitted withdrawal, never from the layer. Both write down what they saw. If any of the three
   differs, go to step 3.
3. **They disagree, something differs, or the layer cannot be read:** stop and go to the owner.
   The account stays frozen, or the amount held. Nothing is paid, released or redeemed.
4. **It went out: correct the book**, with the owner's yes. Unfreeze the account if it is frozen, and
   send the first command at once. One of two ways, for the exact amount:
   - **From the account itself:** redeem it (`POST /v1/redemptions`, the account as the source). It
     takes the right to redeem on that account, which whoever withdrew from it by a grant already
     has, and the right to redeem that asset (an issuance grant).
   - **From a hold:** if the amount is reserved, capture the reservation, whole, into an account
     whose holder may redeem that asset (`POST /v1/reservations/{reference}/capture`), and redeem it
     from there. Capturing takes the right to capture on the account that pays. Never capture into
     another customer's account.

   **Redeem (`/v1/redemptions`), never withdraw:** a redemption lowers the book and pays nothing on
   the layer; a withdrawal takes the same right and pays again.

   Give each command a client key made from the operation's reference, so that a repeat is the same
   command and not a second one.
5. **The first command is refused, for whatever reason:** freeze the account again at once, complete
   nothing, and go to the owner. The owner's yes to the first freeze covers this one. If a later
   command is refused, complete nothing and go to the owner too. If the balance was spent, the book
   stays over by the amount, and no step here corrects that.
6. **Match the correction**, by two people, each with their own access and the right to match
   (`match_correction`). Each one, on their own: find the redemption by the client key made from the
   operation's reference (and the capture, if there was one, by its own), never by its amount; check the
   operation, the record and the redemption against the evidence kept; then send the match
   (`POST /v1/ops/operations/{reference}/correction`: `record`, `correction`, `justification`, and `via`,
   the reservation, if the amount was captured first). The second person does not copy the references
   from the first.
   - The first reply says `matched: false`: it is proposed, and nothing has changed. The second person's,
     naming the same facts, says `matched: true`. **It is permanent:** no command undoes it.
   - **Read `released_without_proof` in the reply.** `true`: two people released it without proof. `false`:
     it was released on a proof, and the proof was wrong. That raises `AledgentPaidAfterProof`: follow
     [its section](#a-payment-final-after-a-release-on-a-proof), and report the fault.
   - **It is refused:** stop and go to the owner. Do not look for another redemption that would pass.
   - The core needs rules version 4. Before it the command is refused, and the difference stays.
7. **Only now** mark the customer's order as paid, wherever it is kept, without sending anything.

**The payment did not go out after all** (both people agree, and the operation's expiry is past and
final): release the reservation if there is one (`POST /v1/reservations/{reference}/release`), and
unfreeze the account. Only then may it be paid again.

## Verification

- [ ] The redemption is `Settled`, and the account shows the amount paid once.
- [ ] The book's balances in the asset, less this operation's amount, are what they were before the
  correction, and equal what the layer holds.
- [ ] **Axis 3 no longer shows this amount** (`opsctl reconcile`), from the first comparison after the
  match. Until the match it does: it counts what the operations with a record on the layer settled, the
  released withdrawal settled nothing, and a redemption has no record there (`REQ-AS-6`). A late payment
  corrected and not matched goes on showing. Any other difference is a new incident
  ([divergence](divergence.md)).
- [ ] Both people's evidence is kept with the operation's reference.
- [ ] If the withdrawal was released on a proof (`released_without_proof: false`), the proof was wrong:
  before confirming, the person writes down with the operation where that fault was reported.
- [ ] **Last**, confirm the alert with the name of the person who does it:
  `aledgent-settle <config> confirm-late-payment <operation> <name>`. The page stops, and the
  adapter's store keeps the name and the time.

## Rollback

- A capture or a redemption is not undone by editing anything: a wrong one is corrected with a new
  command and the owner's yes (`REQ-AT-3`).
- A match is not undone at all, and a capture used in one cannot be reversed.
- An alert confirmed too early does not come back by itself. Write that down with the operation, and
  finish the steps.

## A payment final after a release on a proof

`AledgentPaidAfterProof`. A withdrawal was released on a proof that its payment could not happen, and
the payment is final all the same. **The proof was wrong**, so it may be wrong again.

1. **Stop releasing withdrawals on a proof** until the cause is known: two people decide it, and nobody
   resolves another operation on the same kind of proof meanwhile.
2. **Keep the evidence as it is:** the proof, the adapter's and the core's records, and the logs. Change
   and delete nothing.
3. **Find the operation from the audit trail** of the match: the page names none. Then treat its amount
   as above: hold it, check the layer, and correct the book with the owner's yes.
4. **Report it** as a fault of aledgent.

**The page ends a day after the latest such incident, even if nobody acted.** The incident itself stays
on record. There is nothing to confirm.

## Exercised

On every change: `services/settle/tests/late_payment.rs` raises the alert from a payment made after a
release without proof, restarts the adapter while it is open, shows that the amount can be spent
before the correction, makes the correction both ways until the balances equal the layer, and shows
that axis 3 still differs by the amount until it is matched. `crates/core-ingress/tests/correction_matches.rs`
makes the match and shows the difference gone. `ops/tests/late_payment.rs` takes a payment final after a
release on a proof from the match, by two people over the API, to its page.
`ops/tests/alerts.rs` checks both pages, their route, repeat, what they name and what they must not. Their
delivery to the two people is not exercised automatically: it is tried in a staging deployment, once
the deployment has named them.
