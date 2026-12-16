<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# F-047 — A depositor reads the booking of its deposit

| | |
|---|---|
| Milestone | V0 scope (`SPEC.md` §15: `US-D4` is a query surface of §7, and V0 has every surface of §7); ships in the next in-flight core upgrade, rules version 4, as the owner decided on 2026-12-15 |
| Track | A |
| Home | `crates/ledger-core` (the deposit's sender on its observation, the binding, the query), `agents/core` (rules version 4), `services/settle` (the adapter reports the sender), `services/ingress` (the route, its refusal, the API description), `site/` (the integrator page), `crates/conformance` (the cases) |
| Depends on | `F-010` (observations and the inbound path), `F-016` and `F-043` (the adapter; `Deposited` already carries `from`), `F-037` (in-flight upgrades) |
| Unblocks | A depositor that is not the account's owner (an issuer, a bridge) confirms each deposit's booking without any authority over the account |
| Realises | `REQ-QR-8`, `REQ-QR-1`, `REQ-QR-6` (`US-D4`, `AC-D4.1`–`AC-D4.5`, `ERR-DepositUnknown`), amendment 0046 |
| Status | **Planned.** Amendment 0046 applied to `SPEC.md` v0.4.34 in the pull request that carries this file. Nothing is built in it |

## The problem

Amendment 0046 states it. In the code today (`ledger/settlement.rs`, `deposited()` and `settling()`), a deposit
to a reference that names no account, or in an asset that takes no deposits, is recorded and set aside with an
`Unassociated` incident; one that reaches finality while its account is not open is held `Final` and queued with
the refusal on record (`INV-23`). The depositor sees neither.

## Design

1. **The sender, on the observation.** `Observation` gains `sender: Option<[u8; 32]>`, the settlement-layer
   account the deposit came from, as the adapter maps it from `Deposited.from` (`F-043`). It is `serde(default)`,
   so observations stored before it read `None`. It is stored, and it is never an outcome (`INV-11`): it decides
   who may read, not what the book did.
2. **The binding.** `bind_depositor` / `unbind_depositor`: operator commands with a justification, one binding per
   (principal, settlement-layer account), a settlement-layer account bound to at most one principal at a time.
   State: an index from settlement-layer account to principal. Audit records as `tie_principal`.
3. **The query.** `deposit(coordinate)` reads the ingested observation at the coordinate and, if the caller is the
   operator or the principal bound to its `sender`, derives the answer from what the book holds: the inbound
   operation `inbound_reference(coordinate)` `Settled` → `booked`; `Final` and queued with a refusal for an account
   not open → `account-not-open`; `Observed` → `not-final`; set aside with no operation → `unknown-account-reference`
   or `asset-not-accepted` (the two checks `deposited()` makes, re-evaluated in the order it makes them against the
   view the answer is read from). Anything else, a missing observation included, is `ERR-DepositUnknown`, built by
   one function so the two cases cannot differ.
4. **Old deposits.** A deposit recorded with no sender answers the operator only. The adapter can back-fill
   senders from the stored payloads as a later, separate step; nothing here depends on it.
5. **The release.** Binding and query ship together in rules version 4, applied in flight (`F-037`), no host
   restart. `ERR-DepositUnknown` enters `Refusal` at the end of the enum, so no audit code moves; the conformance
   allowance ends at rules version 4 by itself.

## Risks

- **A wrong binding** lets the wrong principal read booking status, and nothing more (amendment 0046's trade-off).
- **The re-evaluated reason** for a set-aside deposit could differ from the reason at ingestion if the asset was
  bound or the account opened since. The answer reads the current view, which is the fact a depositor can act on;
  the incident keeps the reason at ingestion.
