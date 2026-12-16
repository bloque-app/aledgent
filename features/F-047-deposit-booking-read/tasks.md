<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# F-047 — tasks

All trace to amendment 0046. `T-047-01` is the pull request that carries this file. The rest ship together in
rules version 4.

| ID | Task | Traces | Done when |
|---|---|---|---|
| T-047-01 | **The spec.** Amendment 0046 applied to `SPEC.md` v0.4.34; the catalogue regenerated; the six new ids registered as pending cases of `F-047`; the allowance for `ERR-DepositUnknown` ending at rules version 4; this plan | `REQ-QR-8`, `US-D4`, `ERR-DepositUnknown` | `cargo xtask spec-ids --check` and the conformance closure pass |
| T-047-02 | **The sender and the set-aside reason.** `Observation.sender`, `serde(default)`; the adapter maps it from `Deposited.from`. The set-aside incident records reason 1, 2 or 3 of `REQ-QR-8`; the upgrade's migration records it once for set-aside deposits recorded before (design step 2) | `REQ-QR-8`, `INV-11`, `INV-12` | A stored observation from before the field reads `None` and answers the operator only; the adapter's deposit test carries the sender; each set-aside path records its reason; replaying the book's log gives the same state |
| T-047-03 | **The binding and the refusal.** `bind_depositor` / `unbind_depositor` in `ledger-core`, audit records, the index; the `depositor` authority in the audit record's closed list (`REQ-AU-7`); `Refusal::DepositUnknown` at the end of the enum; rules version 4 | `REQ-QR-8`, `REQ-AU-7`, `REQ-PV-1`, `REQ-ER-1` | Unit tests: bind; a second bind of the same settlement-layer account, an unknown principal and a non-operator refused with `ERR-NotAuthorised`; a missing justification `ERR-JustificationRequired`; unbind, and unbind of no binding refused; a depositor read audited as `depositor`. The conformance allowance is gone |
| T-047-04 | **The query.** `deposit(coordinate)` in `ledger-core`: `REQ-QR-8`'s ordered list (design step 4), one function building `ERR-DepositUnknown` | `REQ-QR-8`, `REQ-QR-2`, `REQ-QR-3` | The six cases of `F-047` run and pass; `AC-D4.4`'s two answers are compared byte for byte |
| T-047-05 | **The route.** `GET /v1/deposits/{coordinate}` in ingress, in the API description, and an integrator page | `REQ-QR-8`, `REQ-CS-4` | Ingress surface tests; the OpenAPI document regenerated; the page passes the internal-names check |
| T-047-06 | **The upgrade.** Rules version 4 on test through the in-flight upgrade, then prod | `REQ-RT-15`–`REQ-RT-18` | Test: a deposit to an unknown reference reads `unknown-account-reference` to its bound depositor and `ERR-DepositUnknown` to anyone else. Prod: the same read on the first real deposit after the upgrade |
