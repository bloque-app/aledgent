<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# Amendment 0046 — A depositor reads whether its deposit was booked

**Status:** **proposed, applied to `SPEC.md` v0.4.34 in the same pass so the build can follow it.** The owner decided
on 2026-12-15 (`q39-deposit-status-amendment`): draft this amendment, then build it with a rules-version change in the
next in-flight upgrade. The merge of this pass, after a clean review, is the sign-off on the wording.
**Target:** `SPEC.md` v0.4.33 as on `develop` (at `5542cba`); amendment 0045 is the last on `develop`.
**Date:** 2026-12-16
**Number:** 0045 is the last on `develop`; no open pull request claims 0046.
**Amends:** `REQ-QR-1` (one item), `REQ-QR-6` (one sentence), §15 (Epic D gains `US-D4` and `REQ-QR-8`, in V0); adds `REQ-QR-8`, `US-D4` with `AC-D4.1`–`AC-D4.5`, the
commands `bind_depositor` and `unbind_depositor` (§8.1), the query `deposit(coordinate)` (§8.2) and the error
condition `ERR-DepositUnknown` (§10). No existing command, invariant or error condition changes meaning, and no
identifier is renumbered.
**Rationale in one line:** a party that sends value into customers' accounts must be able to learn whether each
deposit was booked, without holding any authority over those accounts.

---

## The problem

Value enters the book from the settlement layer addressed to an opaque account reference (`REQ-SL-7`). The party
that sends it, the **depositor**, is often not the account's owner: an issuer or a bridge that deposits on a
customer's behalf, for example. Once the deposit is recorded on the settlement layer, one of four things is true in
the book:

1. it was **booked**: the account the reference names was credited once the deposit reached finality (`US-D1`);
2. the reference named **no account** aledgent holds, or the asset takes no deposits: the observation was recorded,
   nothing was credited, and an incident was raised (`ERR-ObservationUnassociated`);
3. the account was **not open** when the deposit reached finality: the credit was refused and queued with the
   refusal on record (`INV-23`), so nothing was credited yet;
4. it is **not yet final**, so nothing is credited yet (`AC-D1.1`).

The depositor cannot tell these apart today. Every read of a ledger fact is authorised against an authority over
the fact's subject (`AC-I1.2`), and the depositor holds none over the customer's account. The settlement layer
cannot answer either: it holds no account (`REQ-SL-10`), so it shows the value arriving and nothing about what the
book did with it. A depositor that reports "delivered" on the settlement layer's record alone is wrong in cases 2
and 3: the value left it, and no customer holds it.

The two ways around this give far more than the question needs. An operator grant over every account the
depositor sends to reads every movement of those accounts. A credential per customer gives the depositor each
customer's view. Both widen what the depositor can see for a yes-or-no question about its own deposit.

## The change

### A depositor binding (§8.1)

Two new operator commands:

| Command | Preconditions | Postconditions |
|---|---|---|
| `bind_depositor` | Operator authority; a justification; a principal that exists; a settlement-layer account the principal names as one it sends from; that settlement-layer account bound to no principal | The principal is the depositor of record for deposits made from that settlement-layer account, from now on and for deposits already recorded. Audit record (`REQ-AU-7`). Otherwise `ERR-NotAuthorised` |
| `unbind_depositor` | Operator authority; a justification; the binding exists | The binding ends. The principal no longer reads the booking of deposits from that settlement-layer account. Audit record |

A binding names one principal and one settlement-layer account. A principal MAY hold several bindings, one per
account it sends from. A settlement-layer account is bound to at most one principal at a time.

> **Trade-off, stated plainly.** The binding is the operator's statement that a principal is the sender behind a
> settlement-layer account. aledgent does not check, at bind time, that the principal controls that account's keys:
> the settlement layer's keys are not aledgent's to hold or to challenge (`REQ-SA-8`). A wrong binding lets the
> wrong principal read the booking status of that account's deposits, and nothing more: no balance, no owner, no
> movement (`REQ-QR-8`). It is the same trust the operator already exercises when it ties a principal to an
> integrating party (`tie_principal`), and it is recorded and attributable the same way.

### The query (§7.B, §8.2)

**`REQ-QR-8`** **A depositor reads the booking of its deposit.** Given the coordinate of a deposit recorded on the
settlement layer (`REQ-SL-8`), aledgent MUST answer, from one consistent view (`REQ-QR-2`), to the depositor of
record (`bind_depositor`) and to the operator:

- **booked**: the deposit's account reference, asset, amount, and the reference of the operation that credited it;
  or
- **not booked**, with exactly one reason:
  - `unknown-account-reference`: the reference names no account aledgent holds, or names one that takes no
    deposits;
  - `asset-not-accepted`: the asset is not one the deployment takes deposits in;
  - `account-not-open`: the account was not open when the deposit reached finality; the credit waits, with the
    refusal on record (`INV-23`), and the answer says so;
  - `not-final`: the deposit is recorded and not yet final.

The answer reveals nothing else about the account: not its identifier, owner, kind, balance or any other movement.
The account reference in it is the one the depositor itself wrote on the settlement layer.

To any other caller, and for a coordinate aledgent has not recorded, the answer is `ERR-DepositUnknown`. The two
cases MUST be indistinguishable, so a caller that is not the depositor learns nothing, not even whether the deposit
exists.

The query is free of side effects (`REQ-QR-3`). It is bounded by construction: one coordinate per request.

`REQ-QR-1` gains the item "a deposit's booking, by coordinate, for its depositor (`REQ-QR-8`)".

`REQ-QR-6` gains one sentence: "`REQ-QR-8` takes a coordinate because its caller is the depositor, a party outside
the book reading a fact about a movement it made; an account's holder reads the same credit among its movements,
with no coordinate."

### The story (§6, Epic D)

**`US-D4`** — As a **depositor**, I learn whether a deposit I sent was booked, without any authority over the
account I sent it to.
- `AC-D4.1` Given my deposit was credited, Then the answer is `booked`, with the account reference, asset, amount
  and the crediting operation's reference (`REQ-QR-8`).
- `AC-D4.2` Given my deposit named an account reference aledgent does not hold, Then the answer is `not booked`
  with `unknown-account-reference`, and nothing was credited (`REQ-QR-8`).
- `AC-D4.3` Given my deposit reached finality while its account was not open, Then the answer is `not booked`
  with `account-not-open` (`REQ-QR-8`, `INV-23`).
- `AC-D4.4` Given a deposit I did not make, or a coordinate aledgent has not recorded, Then the answer is
  `ERR-DepositUnknown`, the same in both cases (`REQ-QR-8`).
- `AC-D4.5` Given any answer, Then it reveals no account identifier, owner, balance or other movement
  (`REQ-QR-8`, `REQ-PV-1`).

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
- No privacy property weakens: the depositor already knows the coordinate, the reference, the asset and the amount,
  because it wrote them on the settlement layer. What it gains is one bit with a reason: whether the book credited
  it.

## Identifiers

Added: `REQ-QR-8`, `US-D4`, `AC-D4.1`–`AC-D4.5`, `ERR-DepositUnknown`, the commands `bind_depositor` and
`unbind_depositor`, the query `deposit(coordinate)`. Amended: `REQ-QR-1`, `REQ-QR-6`, §15's Epic D rows (`US-D4` is in V0: it is a query surface of §7, and V0 has
every surface of §7). Nothing renumbered.

## How the build follows (informative; `PLAN.md` binds it)

- The book records, for each deposit observation, the settlement-layer account it came from. The adapter already
  reads it from the deposit record; the observation gains a field for it, defaulting to absent for observations
  recorded before. A deposit recorded before the field existed answers to the operator only, until its sender is
  filled from the stored record.
- The binding and the query ship together in one rules-version change, applied in flight in the next upgrade (no
  host restart), as the owner decided.
- The route is `GET /v1/deposits/{coordinate}` on the query surface, in the API description, with tests for each
  answer of `US-D4`, the two cases of `AC-D4.4` compared byte for byte.
