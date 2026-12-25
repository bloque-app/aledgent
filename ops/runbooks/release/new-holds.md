<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# Runbook: the ledger is not taking new holds

`REQ-CS-11`, `REQ-CS-12`, `REQ-OP-6`, `REQ-AT-3`, `NFR-11` · `F-009` · **Pages:** `AledgentNewHoldsClosed`,
`AledgentHoldRefusedAtCeiling`, `AledgentHoldOpenTooLong`, `AledgentOpenHoldUnanswered` and
`AledgentOperationInReview`, at once and every 15 minutes while they last · **Owner:** settlement-operations.

The ledger can stop taking new holds: every new `reserve` and `withdraw`, or only new withdrawals. A
refused caller gets 503 `ERR-NewHoldsClosed` with `Retry-After: 60`. Nothing was reserved and the
command was not logged, so the same client key goes in as new once the door is open. This is not
`ERR-DecisionUnavailable`, also a 503: there the command is logged and can still reserve.

Everything else goes on as before: capture, release, submission, acknowledgements, signings,
observations, deposits, transfers, the settlement adapter's inputs and ticks. A hold logged before the
closing is decided as usual, and a repeat of it under its client key gets its result.

## The three commands

Each takes ingress's configuration and database URL, like `serve`. None restarts anything: every copy of
ingress reads the store in the append itself.

1. **See how it stands:** `aledgent-ingress holds status --config <file>`.
2. **Close:**
   `aledgent-ingress holds close --config <file> --what all|withdrawals --by <who> --reason <text>`.
   `all` is reservations and withdrawals. The command returns once no append that started before is
   still running, then waits for the holds logged before to be decided, 60 seconds in all, and prints
   how many were undecided at the closing and how many still are.
3. **Open:** `aledgent-ingress holds open --config <file> --by <who> --reason <text>`.

`--by` and `--reason` are required and kept, with the time, in the record of changes. **The name is
recorded, not proven:** whoever can reach the store with ingress's configuration and secrets can run the
command and write any name.

## When the page comes

1. `holds status` says who closed it, when and why.
2. If nobody who should have closed it did, treat it as misuse of access to ingress's store and take it
   to the owner. Only the owner decides to open it (`CTR-OPS`).
3. If it was meant, leave it until whoever decides says to open. The page ends when the door is open.

**Holds still not decided** after a closing are decided when the core takes them; follow the queue on
the signals (`aledgent_oldest_undecided_row_age_ms`), and see [core-halt.md](core-halt.md) if the core is
not deciding.

**Run `holds status` after every change**, a closing or an opening, whatever the command printed.

**A change that fails** says one of two things:

- `the door is unchanged`: it failed before the commit, for example because an append did not end within
  60 seconds or the store did not answer. Nothing was changed. Look at the store, and run it again.
- ``it is not known whether the door changed: run `holds status` ``: the commit itself failed, for example
  because the connection dropped. The change may or may not have been saved. `holds status` says which;
  if it was not saved, run it again.

## The ceiling of open holds

`open_holds_ceiling` in ingress's configuration is the most holds open at once, reservations and
withdrawals together. While that many are open, a new one gets the same 503 `ERR-NewHoldsClosed`. A place is
free as soon as a hold ends; nobody has to do anything.

Ingress keeps one row for each open hold, in `open_holds`. A row leaves only when the core says that the
operation is `Settled`, `Released` or `Rejected`, or when the core refused the command. Ingress asks every minute, and
before it refuses a hold. **Never delete a row by hand:** the hold would go on in the core without a place.

**`AledgentHoldRefusedAtCeiling`** pages while a hold was refused in the last 15 minutes. Its `why`:

- `full`: as many were open as allowed. `aledgent_ingress_holds_over_ceiling` says how many were refused since the
  first. If it goes on, look at what is open: one in review keeps its place until it is resolved.
- `not_counted`: as many were open as allowed and the core did not answer for one of them, or the store did not
  answer in five seconds, or this copy has not read what is open since it started. See
  [core-halt.md](core-halt.md) if the core is not deciding.

**`AledgentHoldOpenTooLong`** pages while a hold has been open for more than an hour. Find it with its state: a
withdrawal waiting for the settlement layer, one in review, or a reservation that nobody captured or
released.

**`AledgentOpenHoldUnanswered`** pages when the core has not said for ten minutes how an open hold stands. Ingress asks as
who opened it, and the core may no longer take that caller, for example because the credential was
revoked. The hold keeps its place. Ingress then reads the core's notifications whole, every ten minutes or less often, and
takes it out once one says that it ended. If the core answers nobody, see [core-halt.md](core-halt.md).

**`AledgentHoldNeverSubmitted`** pages from the first withdrawal in review that was never submitted to the settlement layer, by
its operation. It takes no place under the ceiling, and it stays in review until it is resolved
(`REQ-OP-6`). Ingress sees it in a minute or two, once its log shows it and no notification says otherwise.

**`AledgentHoldsNeverSubmittedOverLimit`** pages when there are more than three. Those past the third take a place, so new holds
may be refused. Find who opens withdrawals and does not submit them.

**`AledgentOperationInReview`** pages as soon as an operation is in review, before its service level. It
keeps its place under the ceiling until it is resolved (`REQ-OP-6`), so new holds may be
refused meanwhile. Before treating a withdrawal as paid, find the transfer itself on the settlement layer,
with its destination and its amount.

**Changing the number** is a change of configuration and a restart of ingress. An ingress from before this version
does not start with a file that has the setting: going back needs the earlier file too.

**`open_holds_ceiling` needs the deployment's default deadlines** for `reserve` and `redeem`
(`genesis.default_deadlines_ms`): ingress does not start without them. A hold whose own deadline leaves it less than
the default for its kind, less a minute, gets 422 `ERR-DeadlineTooShort`.

**The first start reads the core's notifications whole**, and new holds wait for it. It writes a line to ingress's
log, `the core's notifications were read whole for the open holds`, with how many it read and in how many milliseconds.
Later starts read the log from where it was last read.

**After ingress's store is restored to an earlier point**, and before ingress starts, run
`aledgent-ingress holds reread --config <file>`. The holds opened after that point are not in the restored log, and only
the core's notifications have them: the next start reads them whole. It also looks again for the withdrawals that were never
submitted.

## Notes for a deployment

**Copies from before this version do not read the door and have no ceiling.** They start on the new schema, since a later
migration is reported and never refused (`t_009_26_checksums_backfill_at_6_and_a_mismatch_refuses_to_start` in
`services/ingress/tests/postgres.rs`), and they
go on logging new holds. A closing counts only once every copy runs this version or a later one. A hold that such
a copy logs takes its place as soon as a copy of this version reads the log: at its start, before it lets any
hold in, and every minute.

A role limited to rows needs `SELECT` and `UPDATE` on `new_holds_door`, `SELECT` and `INSERT` on
`new_holds_door_change`, the use of its sequence, `SELECT`, `INSERT` and `UPDATE` on `new_holds_refused`, and
`SELECT`, `INSERT`, `UPDATE` and `DELETE` on `open_holds` and `open_holds_read`.

## Exercised

By `services/ingress/tests/holds_door.rs` and `holds_ceiling.rs` (through the surface), `req_cs_11_*` and
`req_cs_12_*` in `services/ingress/tests/postgres.rs` (two copies on one database, many appends while it
closes, and many at once with one place free; the log read from a point) and `ops/tests/alerts.rs` (the committed rules and route). Before relying on it, a deployment closes and
opens it in its test environment and sees the page arrive (`REQ-AT-3`).
