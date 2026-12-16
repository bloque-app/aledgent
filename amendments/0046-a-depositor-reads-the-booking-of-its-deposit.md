<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# Amendment 0046 — A depositor reads whether its deposit was booked

**Status:** **proposed, applied to `SPEC.md` v0.4.34 in the same pass so the build can follow it.** The owner decided
on 2026-12-15: draft this amendment, then build it with a rules-version change in the
next in-flight upgrade. The merge of this pass, after a clean review, is the sign-off on the wording.
**Target:** `SPEC.md` v0.4.33 as on `develop` (at `5542cba`); amendment 0045 is the last on `develop`.
**Date:** 2026-12-16
**Number:** 0045 is the last on `develop`; no open pull request claims 0046.
**Amends:** `REQ-PV-1` (one sentence), `REQ-PV-2` (one row), `REQ-AU-7` (one item), `AC-I1.2` (one sentence), `REQ-QR-1` (one item),
`REQ-QR-6` (one sentence), §15 (Epic D gains `US-D4` and `REQ-QR-8`, in V0); adds `REQ-QR-8`, `US-D4` with
`AC-D4.1`–`AC-D4.5`, the commands `bind_depositor` and `unbind_depositor` (§8.1), the query `deposit(coordinate)`
(§8.2) and the error condition `ERR-DepositUnknown` (§10). No existing command, invariant or error condition changes
meaning, and no identifier is renumbered.
**Rationale in one line:** a party that sends value into customers' accounts must be able to learn whether each
deposit was booked, without holding any authority over those accounts.

---

## The problem

Value enters the book from the settlement layer addressed to an opaque account reference (`REQ-SL-7`). The party
that sends it, the **depositor**, is often not the account's owner: an issuer or a bridge that deposits on a
customer's behalf, for example. Once the deposit is recorded on the settlement layer, the book does one of these
with it:

- **credits** the account the reference names, once the deposit reaches finality (`US-D1`);
- **sets it aside**, recording the observation, raising an incident and crediting nothing, when the record carries
  no usable movement, the asset takes no deposits, or the reference names no account aledgent holds
  (`ERR-ObservationUnassociated`);
- **waits**: the deposit is not yet final (`AC-D1.1`), or the settlement layer reorganised it away;
- **holds it final and uncredited**, with the refusal on record, when the credit is refused at finality, for
  example because the account was not open (`INV-23`);
- **routes it to review** (`Needs-Review`), or **releases** it when the arrival is withdrawn.

The depositor cannot tell these apart today. Every read of a ledger fact is authorised against an authority over
the fact's subject (`REQ-PV-1`, `AC-I1.2`), and the depositor holds none over the customer's account. The
settlement layer cannot answer either: it holds no account (`REQ-SL-10`), so it shows the value arriving and
nothing about what the book did with it. A depositor that reports "delivered" on the settlement layer's record
alone is wrong whenever the deposit was set aside or held: the value left it, and no customer holds it.

The two ways around this give far more than the question needs. An operator grant over every account the
depositor sends to reads every movement of those accounts. A credential per customer gives the depositor each
customer's view. Both widen what the depositor can see for one question about its own deposit.

## The change

### A depositor binding (§8.1), and what it authorises (§4.5)

Two new operator commands:

| Command | Preconditions | Postconditions |
|---|---|---|
| `bind_depositor` | Operator authority; a justification; a principal that exists; a settlement-layer account the principal sends from, bound to no principal | The principal is the depositor of record for deposits from that settlement-layer account, from now on and for those already recorded with their sender (`REQ-QR-8`). Audit record (`REQ-AU-7`). Otherwise `ERR-NotAuthorised` (a principal that does not exist, or a settlement-layer account already bound, included) or `ERR-JustificationRequired` |
| `unbind_depositor` | Operator authority; a justification; the binding exists | The binding ends; the principal no longer reads the booking of that account's deposits. Audit record. Otherwise `ERR-NotAuthorised` (no such binding included) or `ERR-JustificationRequired` |

A binding names one principal and one settlement-layer account. A principal MAY hold several bindings, one per
account it sends from. A settlement-layer account is bound to at most one principal at a time.

A binding is an authority, and the only one that is over neither an account nor an identity: it covers the
booking of the deposits made from one settlement-layer account, and nothing else. So `REQ-PV-1` stays whole and
names it, `REQ-PV-2` gains its row, and `AC-I1.2` says what the depositor of a deposit to my account can read:

- `REQ-PV-1` gains: "The one authority that is over neither is a depositor binding (`bind_depositor`): it is an
  authority over the booking of the deposits made from one settlement-layer account, and over nothing else
  (`REQ-QR-8`)."
- `REQ-PV-2` gains the row **A depositor of record**: "For each deposit from a settlement-layer account it is bound
  to: whether it was booked, and the reason if not, which tells it whether the reference it wrote names an account
  that takes deposits; once booked, the account reference, asset and amount it wrote on the settlement layer, with
  the crediting operation's reference. Nothing else about the account: not its status, identifier, owner, kind,
  balance or other movements (`REQ-QR-8`)."
- `REQ-AU-7`'s closed list of authorities gains **depositor**, so a depositor's read is attributed like any other
  use of authority (`REQ-PV-5`).
- `AC-I1.2` gains: "The depositor of a deposit to my account reads that deposit's booking and nothing else
  (`REQ-QR-8`)."

`INV-16` is unchanged: the depositor reaches only what its binding is an authority over.

> **Trade-off, stated plainly.** The binding is the operator's statement that a principal is the sender behind a
> settlement-layer account. aledgent does not check, at bind time, that the principal controls that account's keys:
> the settlement layer's keys are not aledgent's to hold or to challenge (`REQ-SA-8`). A wrong binding lets the
> wrong principal read whether that account's deposits were booked, and nothing more: no balance, no owner, no
> other movement (`REQ-QR-8`). It is the same trust the operator already exercises when it ties a principal to an
> integrating party (`tie_principal`), and it is recorded and attributable the same way.

### The query (§7.B, §8.2)

**`REQ-QR-8`** **A depositor reads the booking of its deposit.** Given the coordinate of a deposit recorded on the
settlement layer (`REQ-SL-8`), aledgent MUST answer, from one consistent view (`REQ-QR-2`), to the depositor of
record and to the operator. The depositor of record is the principal bound (`bind_depositor`) to the
settlement-layer account the deposit came from, as the book recorded it with the deposit. A deposit the book
recorded without its sender has no depositor of record and answers the operator only.

The answer is **booked**, once the deposit's operation is `Settled`: the deposit's account reference, asset,
amount, and the reference of the operation that credited it. Otherwise it is **not booked**, with exactly one
reason, the first of these that holds:

1. `not-usable`: the record carries no usable movement, and the deposit was set aside;
2. `asset-not-accepted`: the asset is not one the deployment takes deposits in, and the deposit was set aside;
3. `unknown-account-reference`: the reference names no ledger account aledgent holds, or names the issuance
   counterparty, which takes no deposits, and the deposit was set aside. An account that is held but not open is
   not this case: its deposit reaches finality and is reason 9's;
4. `not-final`: the deposit's operation is `Observed`;
5. `orphaned`: the settlement layer no longer holds the record (`Orphaned`);
6. `withdrawn`: the arrival was withdrawn, or proven never to have happened (`Released` without a resolution);
7. `released-in-review`: the operator resolved the deposit's review by releasing it, so it will not be credited
   (`Released` by `resolve_operation`);
8. `in-review`: the deposit's operation is `Needs-Review`;
9. `final-not-credited`: the deposit is final and not yet credited; the credit waits with its refusal on record
   (`INV-23`), until it is credited or its deadline sends it to review (reason 8). The answer does not name the
   refusal.

Reasons 1 to 3 are the ones the book recorded when it set the deposit aside, and do not change afterwards; for a
deposit set aside before the book recorded which one applied, the book records it once, the first time it can,
and it does not change from then on.
The answer reveals nothing else about the account: not its status, identifier, owner, kind, balance or any
other movement. To any other caller, and for a coordinate aledgent has not recorded, the answer is
`ERR-DepositUnknown`, and the two cases MUST be indistinguishable. A coordinate at which aledgent recorded
something other than a deposit is, for this query, one at which it recorded no deposit. The query is free of side effects
(`REQ-QR-3`) and takes one coordinate per request.

The list is closed and ordered so that two implementations give the same answer: the set-aside reasons in the
order the book checks them when a deposit arrives, then the states of the deposit's operation. Every state an
inbound operation can be in has its answer.

`REQ-QR-1` gains the item "a deposit's booking, by coordinate, for its depositor (`REQ-QR-8`)".

`REQ-QR-6` gains one sentence: "`REQ-QR-8` takes a coordinate because its caller is the depositor, a party outside
the book reading a fact about a movement it made; an account's holder reads the same credit among its movements,
with no coordinate."

### The story (§6, Epic D; §15)

**`US-D4`** — As a **depositor**, I learn whether a deposit I sent was booked, without any authority over the
account I sent it to.
- `AC-D4.1` Given my deposit was credited, Then the answer is `booked`, with the account reference, asset, amount
  and the crediting operation's reference (`REQ-QR-8`).
- `AC-D4.2` Given my deposit named an account reference aledgent does not hold, Then the answer is `not booked`
  with `unknown-account-reference`, and nothing was credited (`REQ-QR-8`).
- `AC-D4.3` Given my deposit reached finality while its account was not open, and its deadline has not passed,
  Then the answer is `not booked` with `final-not-credited`, and the answer does not say why (`REQ-QR-8`,
  `INV-23`). Once the deadline passes it goes to review, and the answer is `in-review`.
- `AC-D4.4` Given a deposit I did not make, or a coordinate aledgent has not recorded, Then the answer is
  `ERR-DepositUnknown`, the same in both cases (`REQ-QR-8`).
- `AC-D4.5` Given any answer, Then it reveals no account identifier, owner, balance or other movement
  (`REQ-QR-8`, `REQ-PV-1`).

§15 puts `US-D4` in V0: it is a query surface of §7, and V0 has every surface of §7.

### The error condition (§10)

| Code | Meaning |
|---|---|
| `ERR-DepositUnknown` | No deposit at this coordinate that the caller may read: not recorded, or the caller is neither its depositor of record nor the operator (`REQ-QR-8`) |

## What does not change

- Booking itself: when a deposit is credited, refused or set aside is unchanged (`US-D1`, `REQ-IN-*`, `INV-9`,
  `INV-23`). This amendment adds a read of the outcome; it decides none.
- No caller asserts an outcome (`INV-11`): the depositor reads what aledgent derived.
- An account's holder still reads every credit to the account among its movements (`REQ-QR-4`), with no
  coordinate (`REQ-QR-6`).
- The settlement layer holds nothing more (`REQ-SL-10`): the binding lives in the book.
- No privacy property weakens beyond what the question needs: the depositor already knows the coordinate, the
  reference, the asset and the amount, because it wrote them on the settlement layer. What it gains is whether the
  book credited it, and why not, which includes whether the reference it wrote names an account that takes deposits.
  It never learns the account's status: a credit refused at finality reads `final-not-credited` without the
  refusal.

## Identifiers

Added: `REQ-QR-8`, `US-D4`, `AC-D4.1`–`AC-D4.5`, `ERR-DepositUnknown`, the commands `bind_depositor` and
`unbind_depositor`, the query `deposit(coordinate)`. Amended: `REQ-PV-1`, `REQ-PV-2`, `REQ-AU-7`, `AC-I1.2`, `REQ-QR-1`,
`REQ-QR-6`, §15's Epic D rows. Nothing renumbered.

## How the build follows (informative; `PLAN.md` binds it)

- The book records, with each deposit observation, the settlement-layer account it came from. The adapter already
  reads it from the deposit record. Deposits recorded before then have no sender, and so answer the operator only,
  as `REQ-QR-8` says.
- The book records which of reasons 1 to 3 set a deposit aside, so the answer does not depend on later changes to
  the asset registry or the accounts.
- The binding and the query ship together in one rules-version change, applied in flight in the next upgrade (no
  host restart), as the owner decided.
- The route is `GET /v1/deposits/{coordinate}` on the query surface, in the API description, with tests for each
  answer of `US-D4`, the two cases of `AC-D4.4` compared byte for byte.
