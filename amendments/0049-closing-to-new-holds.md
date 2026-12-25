<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# Amendment 0049 — The ledger can stop taking new holds, and has a ceiling of open ones

**Status:** **proposed.** Applied to `SPEC.md` **v0.4.34** in the same pass as the build that follows it (`F-009`,
`T-009-29`, `T-009-30`). It takes a number after amendments that are still in work and ships before them.
**Date:** 2026-12-24
**Amends:** `REQ-CS-11`, `REQ-CS-12` and `REQ-CS-13` (new), §10 (two lines, `ERR-NewHoldsClosed` and `ERR-DeadlineTooShort`).

---

## The problem

The ledger has no way to stop taking new holds and go on with everything else. Taking the withdrawal permission
away, or the settlement adapter's support for an asset, also stops the holds that already exist: their submission
checks both again. Freezing is per account and stops everything on it. Stopping the adapter stops settlement.

## The change

The operator can close the ledger to new holds, to all or to new withdrawals only, and open it again, without a
restart (`REQ-CS-11`). A refused hold answers `ERR-NewHoldsClosed`: nothing was reserved and nothing was taken
in, so it is told apart from `ERR-DecisionUnavailable`, where the command is taken in and can still reserve.

The condition is decided where commands are taken in, not by the accounting core: no core operation, state or
rules version changes. The core's closed list of refusals therefore does not hold this condition, nor
`ERR-DeadlineTooShort` below. The conformance suite names the two as answered outside the core, and checks that the
list does not have them, that the API description publishes them and that a case sees each answered.

## The ceiling

A deployment also states how many holds may be open at once (`REQ-CS-12`), in ingress's configuration
(`open_holds_ceiling`). Over it, a new hold gets the same refusal as at a closed door. Ingress does not start
without the number, or with zero.

- **Each open hold has a place, kept in ingress's store**, over every instance. It is taken in the same transaction that
  takes the hold in, and it is freed only when the core says that the operation is `Settled`, `Released` or
  `Rejected`, which no operation leaves (`INV-21`), or that it refused the command. A payment that left the settlement
  layer and may return keeps its place, and so does an operation in review.
- **One exception.** A withdrawal in review that was never submitted cannot be submitted any more (`REQ-SO-2`). It stays open
  and takes no place, for three at most: the next one takes its place. Ingress's log must be whole since it was taken in, with
  no submission but refused ones, and no notice of the core may say otherwise. Each is reported by its operation.
- **What another version or another route took in is found too.** Ingress reads its own log from where it last read it,
  every minute and at every start, and takes no new hold in before the first read. When it has never read it, or
  the core does not answer for some hold, it reads the notices the core keeps of every operation (`REQ-EV-1`).
- **Reservations and withdrawals count together.** Both hold value until they end, and both end by a deadline if
  nothing else ends them. An operation that never holds value open, a deposit or a transfer, does not count.
- **Not known, not taken in.** If the store does not answer in time, or the ceiling is reached and the core does not
  answer, the hold is refused.
- **What it costs.** New holds are taken in one at a time over every instance. The core is asked about the open holds, as
  many as the ceiling, only when it is reached. Nothing else waits.

## The deadline of a new hold

A hold past its deadline goes to review (`REQ-OP-6`), and one with too little time gets there before it can end. So a new
hold whose own deadline leaves it less than the deployment's default for its kind, less one minute for the difference
between clocks, is refused with `ERR-DeadlineTooShort` and is not taken in (`REQ-CS-13`). The reply states the least
time. A command with no deadline takes the default, as before.
