<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# F-047 — A depositor reads the booking of its deposit

| | |
|---|---|
| Milestone | V0 scope (`SPEC.md` §15: `US-D4` is a query surface of §7, and V0 has every surface of §7); ships in the next in-flight core upgrade after the match of a late payment (amendment 0047, version 4), rules version 5, as the owner decided on 2026-12-15 |
| Track | A |
| Home | `crates/ledger-core` (the deposit's sender on its observation, the binding, the query), `agents/core` (rules version 5), `services/settle` (the adapter reports the sender), `services/ingress` (the route, its refusal, the API description), `site/` (the integrator page), `crates/conformance` (the cases) |
| Depends on | `F-010` (observations and the inbound path), `F-016` and `F-043` (the adapter; `Deposited` already carries `from`), `F-037` (in-flight upgrades) |
| Unblocks | A depositor that is not the account's owner (an issuer, a bridge) confirms each deposit's booking without any authority over the account |
| Realises | `REQ-QR-8`, `REQ-QR-1`, `REQ-QR-6` (`US-D4`, `AC-D4.1`–`AC-D4.5`, `ERR-DepositUnknown`), amendment 0046 |
| Status | **Planned.** Amendment 0046 applied to `SPEC.md` v0.4.34 in the pull request that carries this file. Nothing is built in it |

## The problem

Amendment 0046 states it. In the code today (`ledger/settlement.rs`, `deposited()` and `settling()`), a deposit
with no usable movement is set aside as `Unusable`; one to a reference that names no account, or in an asset that
takes no deposits, is set aside as `Unassociated`; one that reaches finality while its credit is refused (an account
not open) is held `Final` with the refusal on record (`INV-23`). The depositor sees none of it.

## Design

1. **The sender, on the observation.** `Observation` gains `sender: Option<[u8; 32]>`, the settlement-layer
   account the deposit came from, as the adapter maps it from `Deposited.from` (`F-043`). It is `serde(default)`,
   so observations stored before it read `None`, and such deposits answer the operator only (`REQ-QR-8`). It is
   stored, and it is never an outcome (`INV-11`): it decides who may read, not what the book did.
2. **The set-aside reason, recorded.** The set-aside incident records which of `REQ-QR-8`'s reasons 1 to 3 applied
   (`not-usable`, `asset-not-accepted`, `unknown-account-reference`), in the order `deposited()` checks them. Set-aside
   deposits recorded before rules version 5 carry only `Unusable` or `Unassociated`: the upgrade's migration records
   their reason once (`REQ-QR-8`: recorded once, the first time it can), and from then on it never changes. For an
   `Unassociated` one it re-evaluates in `deposited()`'s order against the book at the upgrade: the asset not
   accepted now → `asset-not-accepted`; otherwise → `unknown-account-reference`, even if an account with that
   reference has been opened since (the deposit was set aside, and nothing credited it). Every set-aside deposit
   therefore has a recorded reason, and none reaches the `ERR-Internal` case of step 4.
3. **The binding.** `bind_depositor` / `unbind_depositor`: operator commands with a justification, one binding per
   (principal, settlement-layer account), a settlement-layer account bound to at most one principal at a time.
   State: an index from settlement-layer account to principal. Audit records as `tie_principal`. The binding is an
   authority (`REQ-PV-1`), and the read checks it as one and records it as `depositor` (`REQ-AU-7`).
4. **The query.** `deposit(coordinate)` reads the ingested observation at the coordinate, and only a `Deposited`
   one counts: any other kind (a bind, a refusal, a withdrawal) is treated as nothing recorded. If the caller is
   neither the operator nor the principal bound to its `sender`, or no deposit is recorded there, the answer is
   `ERR-DepositUnknown`, built by one function so the two cases cannot differ. Otherwise it follows `REQ-QR-8`'s
   list in order: a recorded set-aside reason first; then the inbound operation `inbound_reference(coordinate)` by
   state: `Observed` → `not-final`, `Orphaned` → `orphaned`, `Released` by `resolve_operation` → `released-in-review`,
   any other `Released` → `withdrawn`, `Needs-Review` → `in-review`, `Final` → `final-not-credited` (never naming
   the refusal), `Settled` → `booked`. Today an inbound deposit passes `Orphaned` → `Released` in one commit, so
   `orphaned` is not reached; it stays in the list for any path that rests there. A recorded deposit with
   neither a set-aside record nor an operation is a fault (`ERR-Internal`), not `ERR-DepositUnknown`: an authorised
   reader is never told "unknown" about a deposit the book holds.
5. **The release.** Binding and query ship together in rules version 5, applied in flight (`F-037`), no host
   restart. `ERR-DepositUnknown` enters `Refusal` at the end of the enum, so no audit code moves, and ingress's
   `SpecAheadRefusal` goes in the same change. The conformance allowance ends at rules version 5 by itself.

## Risks

- **A wrong binding** lets the wrong principal read booking status, and nothing more (amendment 0046's trade-off).
- **Another core release before this one.** The conformance allowance ends at rules version 5. It
  ended at 4 until the match of a late payment (amendment 0047) shipped first and took that version. If a different
  core release has to ship first and take rules version 5, that release moves the allowance to the version F-047
  will ship in, stating why, in the same change; it never drops it. Another core change is also
  planned for version 5. It does not wait for this feature: if this one is not ready, that change takes 5 and this one
  moves again.
- **A frozen account's deposit.** `settling()` refuses an inbound credit to a frozen account (`require_open`),
  where `INV-9` says a frozen account accepts credits. That is a separate defect, tracked on its own; until it is
  fixed such a deposit reads `final-not-credited`, which is what the book did.
