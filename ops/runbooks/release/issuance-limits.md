<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# Runbook: a day limit nearly used, and a refused issue or redemption

`REQ-AU-2`, `REQ-AU-10`, `REQ-CS-4`, `REQ-AT-3`, `NFR-11` · `F-018` · **Pages:**
`AledgentIssuanceDayNearLimit`, at once and every hour; `AledgentIssuanceRefused`, at once and every 15
minutes until a person confirms it; `AledgentIssuanceRefusalsUnlisted`, at once and every 15 minutes
while more than 50 are open; `AledgentIssuanceLimitUnread`, at once and every hour while a limit is not
watched; `AledgentIssuanceNotCounted`, after ten minutes without a count · **Owner:**
settlement-operations.

All of them reach the pager, a named person and a backup (the `issuance` receiver; the deployment
provisions the two files). None says "resolved". No page carries an account, a principal or anything a
customer wrote: the operation, the asset, the amount, the code, the limit and the share of it.

## A day limit is nearly used

80% or more of an issuance limit is used. The limits read are the live ones made with `grant_issuance`
(`POST /v1/ops/issuance-grants`). Each has its own share: everything its principal moved in the asset,
by the operations the limit names, inside the limit's own window. The page shows the highest share per
operation and asset. At 100% of the grant the core charges, further issues or redemptions are refused
with `ERR-BoundExceeded` until the window ends. Windows are fixed, counted from the start of 1970 in
UTC, so a window of one day ends at midnight UTC.

1. Find the grant: the limit in the page names it among the issuance grants over that asset.
2. **Is the volume expected?** If not, treat it as a possible misuse of the credential that issues: stop
   it at its source, or revoke the grant (`POST /v1/ops/issuance-grants/{grant}/revoke`, `CTR-OPS`).
3. If it is expected and more is needed, a higher limit is a new grant with a review and the deployment
   owner's yes. Every live limit is counted, so revoke the old one too.

**The figure can read high, never low, with one exception.** When someone else holds a limit narrowed from
a watched one, what they move uses up the watched limit in the core and does not appear in its figure. The
page for a limit that is not watched covers that case ([below](#a-live-limit-is-not-watched)): while it is
open, do not trust the figure of the limit above.

It reads high because, of the grants that fit an operation, the core charges one, and the figure counts it
against all of them:

- A principal with several limits over an asset: a movement counts against every one that names its
  operation, whichever the core charged.
- A limit that replaced another in the middle of a window counts what was moved before it. The core's
  counter for the new grant starts at zero.
- A limit naming both `issue` and `redeem` adds the two, as the core's one counter does, and shows the
  same share under both.

**What the figure does not cover.**

- **A grant made through `POST /v1/grants`, narrowed from another, or founded at genesis** has no
  figure. It is counted as not watched, below.
- **A grant without a per-window limit** does not exist: the core refuses it.

## A live limit is not watched

`AledgentIssuanceLimitUnread`: `aledgent_issuance_limits_unread` or
`aledgent_issuance_founding_unknown` is above 0. **It does not clear by itself.** It is not the page
for counts that cannot be made: there, ingress could not read; here it read, and found a limit it makes
no figure for. The figures of the other limits are still shown and still page.

**Find the grant.** Ingress's log, at warn level, once per change and once after a start:
`issuance limits are live and not watched`, with the grant ids in the field `grants`. Each instance
logs it when its signals are read.

**Put it right**, for each grant, with a review and the deployment owner's yes for each step:

1. Make its replacement on the dedicated route, `POST /v1/ops/issuance-grants`, one grant per
   operation, to the principal that holds the old one. The new grant's counter in the core starts at
   zero, so in the running window the two allow more than the one did.
2. Revoke the old one: `POST /v1/ops/issuance-grants/{grant}/revoke` (`CTR-OPS`), or
   `POST /v1/grants/{grant}/revoke`. Every grant narrowed from it stops with it.

A narrowed grant that stopped **stays counted while a live limit above it is still in the window it
stopped in**, because that limit's counter holds its charges and the limit's figure does not. The page
ends when the longest such window does. Revoking the limit above it too ends it at once.

**`the number of founding issuance limits cannot be known`**, with the reason in the field `reason`
(`aledgent_issuance_founding_unknown`): the genesis commits a chainspec and ingress has not read it.
Set `ALEDGENT_INGRESS_CHAINSPEC` to the path of the book's `chainspec.bin` (or name it in
`archived_identifiers.chainspec`) and restart ingress. It is checked against the genesis's commitment,
so another file is refused.

## An issue or a redemption was refused

The page gives the refusal's number, the operation, the asset, the amount and the code. The asset and the
amount are empty when the request named none that reads as one, and always for a request with no valid
credential.

| Code | What to look at |
|---|---|
| `ERR-BoundExceeded` | The day limit or the per-operation limit of the grant |
| `ERR-NotAuthorised`, `ERR-AuthorityRevoked` | The grant: missing, lapsed or revoked |
| `ERR-AccountFrozen`, `ERR-AccountClosed` | Why the account is so |
| `ERR-InsufficientAvailable` | The balance, or what is reserved of it |
| `ERR-CredentialInvalid` | A credential that does not resolve, expired, or someone guessing |
| `ERR-CommandApprovalRequired` | The caller sent no approval, and the deployment requires one |
| `ERR-MalformedCommand`, `ERR-ClientKeyReused` | The caller's own software |
| `ERR-DecisionUnavailable` | The request was never logged and nobody tried it again: nothing was issued or redeemed. Tell the integrating party. The caller sends the request again **with the same client key** |

1. **List what is open:** `aledgent-ingress issuance-refusals --config <file>`. The signals list the
   oldest 50; the command lists all.
2. Look into it. A refused operation moved nothing: the caller sends it again if it should happen, with a
   new client key when the first one was refused by the core. For `ERR-DecisionUnavailable` the caller
   sends it again with the **same** client key.
3. **Last**, confirm it:
   `aledgent-ingress confirm-issuance-refusal --config <file> <id> <name>`. The page stops, and the
   store keeps the name and the time. An unknown or confirmed number fails, and a second confirmation
   does not replace the first.

**The name is recorded, not proven:** whoever can run the command can write any name. Who can run it is
who can reach the store with ingress's configuration and secrets.

An entry is never closed by time, by a restart or by a later success.

**More than 50 open** (`AledgentIssuanceRefusalsUnlisted`). Only the oldest 50 are exported, so a newer
refusal raises no page of its own until older ones are confirmed. List them all with the command in step
1, look first for what is new, and work them down. A burst of one code is usually one cause.

**What it does not cover.**

- A request refused with no credential is one open entry per operation and code, however many there are.
  An authenticated caller has one per request and code.
- A request that was never logged is remembered in memory for ten minutes before it is kept. **A restart
  of that ingress instance within those ten minutes forgets it.**
- A request whose credential could not be resolved (`ERR-DecisionUnavailable` at authentication) is
  neither kept nor remembered: nothing was issued or redeemed, and only the caller and the access log
  know of it.
- Each ingress instance holds in memory what it has not written yet. Every instance writes it, and gives
  up on its unanswered requests, whether or not its signals are read; until it does, another instance
  cannot list or count those entries.
- Refusals given before the database migration that added the list are not listed.
- A request lost before ingress could read it, or refused by step (a) of an approval
  (`/v1/approvals/...`), is not a refused issue or redemption and is not listed.

## Before a planned restart of an ingress instance

A request that was neither logged nor refused is held only in the memory of the instance that received
it, for ten minutes, and a restart forgets it. **No command, signal or metric lists these requests.**
What exists is the instance's access log (target `aledgent_ingress::access`):

1. Look at the last ten minutes of that instance's log for lines with `route` `issue` or `redeem` and
   `status` 503.
2. With none, restart. With any, stop sending the instance new traffic, wait until ten minutes have
   passed since the last such line, check the open refusals (step 1 above), and then restart.

A 503 line does not say whether the request was logged (then it is kept in the log and nothing is lost).
A request whose caller hung up before the answer may leave no line at all, so an empty log does not
prove that nothing is held.

## The counts cannot be made

`AledgentIssuanceNotCounted`: `aledgent_issuance_day_counted` or `aledgent_issuance_refusals_counted`
is 0. While the day is not counted, limits that are not watched may not be counted either. In this order:

1. **Ingress is older than the exporter:** it does not count. Deploy ingress first.
2. **Ingress has just started:** it reads its log first. One read of the signals gives all of ingress's
   own counts two seconds together, store calls included, so that the exporter's five are not spent; what
   is not reached has no count and is read on from there at the next scrape. **After a restart with a cold
   database the counts may be missing for a few minutes.** The page waits ten. Each read goes further than the
   last because the query a read gives up on keeps running in the server and warms its cache. So **do not set a
   statement timeout for ingress's database user** without measuring a cold restart again: with one, the counts
   may never come back by themselves.
3. **PostgreSQL does not answer**, or the serving role lacks `SELECT`, `INSERT` and `UPDATE` on
   `issuance_refusal` and `issuance_refusal_scan`, and the use of the sequence of the first.
4. **Its log says `a command in the log cannot be read for the issuance signals`:** the message has the
   row's number. Keep the row as it is, and report it.
5. **Its log says `too many ...`:** more refusals or unanswered requests arrived than an instance holds in
   memory, and some may be lost. The count stays off until that instance restarts. Find out what caused
   them in the access log before restarting it.

Meanwhile, watch the access log for refused `issue` and `redeem` requests by hand.

## Exercised

By `services/ingress/tests/issuance.rs` (the shares, the limits not watched, the codes, the confirmation
and the requests never logged, through the surface), `t_018_16_*` in
`services/ingress/tests/postgres.rs` (the same reads and writes on PostgreSQL, and the migration) and `ops/tests/issuance.rs` (the committed rules and routes).
Before relying on it, a deployment has one refusal in its test environment, sees the page reach both
people, and confirms it (`REQ-AT-3`).
