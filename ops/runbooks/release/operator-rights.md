<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# Runbook: somebody was given a right that nobody should hold unseen

`REQ-OS-1`, `REQ-AT-3`, `REQ-RC-5` · `F-013`, `F-018` · **Pages:** `AledgentOperatorRightGiven`, at
once and every 15 minutes; `AledgentOperatorRightsNotCounted`, after ten minutes without a count ·
**Owner:** security.

**What it means.** An operator grant gives the right named in the page:

| Right | What its holder can do |
|---|---|
| `resolve_operation` | Decide, with a second person, how an operation in `Needs-Review` ends, without proof |
| `freeze_account` | Stop everything a customer does with an account |
| `unfreeze_account` | Lift a freeze, including one that holds an amount while a payment is checked |

Nobody holds any of them unless a review and the deployment owner's yes said so. The page counts each
grant that can be used now, and each one given in the last day, even if it was revoked since. The page
therefore stays for a day after a grant is taken back.

**What it does not cover.**

- **The book's founding grants.** They are in the chainspec, not in the log this count reads. Read them
  before relying on the page: the grants in the chainspec whose digest is the one the core started
  from.
- **A grant that did not come through ingress**, written straight to the core, and a row changed in
  ingress's database. So the grants are counted from the core itself before the page is relied on, and
  again after every core upgrade.
- **The right to give rights.** The operator's own identity can give any of the three, to itself too.
  This page is how that is seen.

## Somebody was given a right

1. Find the grant in the received-log, with a read-only connection. The body names who gave it, who
   holds it, the rights and the reason; the reply names the grant:

   ```sql
   SELECT seq, principal, to_timestamp(decided_at / 1000.0) AS decided,
          convert_from(body, 'UTF8') AS body, convert_from(core_reply, 'UTF8') AS reply
     FROM received_log
    WHERE input_kind = 'command' AND surface = 2
      AND convert_from(body, 'UTF8') LIKE '%"grant_operator"%'
    ORDER BY seq DESC LIMIT 20;
   ```

2. **Was it reviewed, with the owner's yes for this grant?** Ask the owner, not whoever made it.
3. **If not, revoke it now:** `POST /v1/ops/operator-grants/{grant}/revoke`, as the operator, with a
   justification (`CTR-OPS`). Revoking moves nothing.
4. Read what its holder did while it could be used: the same query with `principal` set to the holder's
   identity and without the last condition. Look for `resolve`, `freeze_account` and
   `unfreeze_account`. **A release without proof is a payment that may still go out:** go to
   `ops/runbooks/release/late-payment.md`.
5. Treat the operator's credential as exposed if nobody can say who made the grant.

If the grant was reviewed, the same review changes the number in the rule
(`ops/prometheus/rules/aledgent.yml`) for that right, so that one more grant still pages. Do not
silence the page.

## Nobody can tell who holds the rights

`aledgent_operator_rights_counted` is 0, so a new grant would not page. In this order:

1. **Ingress is older than the exporter:** it does not count. Deploy ingress first.
2. **Ingress has just started:** it reads its whole log first, within the two seconds one read of the signals
   gives all of ingress's own counts together. A
   log of a million rows takes one or two scrapes, so this passes before it pages.
3. **Its log says `an operator command in the log cannot be read`:** a grant or a revocation is damaged,
   or was written by another version. The message has the row's number. Keep the row as it is, and report it.
4. **PostgreSQL does not answer:** ingress's other signals show it too.

Meanwhile, use the query above by hand once a day, and after any work by the operator.

## Exercised

By `services/ingress/tests/operator_rights.rs` (a grant, a revocation, a refused grant and a lapsed one,
through the surface), `t_018_15_*` in `services/ingress/tests/postgres.rs` (the same reads on
PostgreSQL) and in `ops/tests/alerts.rs` (the committed rules and routes). Before relying on it, a
deployment gives one of the rights in its test environment, sees the page reach a person, and revokes
the grant (`REQ-AT-3`).
