<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# Runbook: before the second person agrees

`REQ-RC-5`, `REQ-OS-3`, `REQ-OS-1` · `F-013` · **Owner:** the deployment's owner, with whoever holds the
operator rights.

**What it means.** Two operations need two people, each with their own right: a release without proof, and
a reversal. From rules version 4 on the core reads both rights when the second person agrees:

- **Release without proof:** if the first person lost theirs, the second command becomes a new proposal and
  waits for somebody else.
- **Reversal:** if the proposer lost theirs, the approval is refused with `ERR-ApprovalRequired`.

The core's rules version is its code generation, in the release notes of the core that is installed. The
checks below are the people's own, on any version.

## Before proposing a reversal

**Nobody proposes a reversal unless somebody holds the right to `resolve_operation`.** A
reversal that is not approved by its deadline goes to `Needs-Review`, and only that right releases it.
Without a holder it stays there and pages, and nobody can clear it.

## Before approving a reversal

Done by the approver, just before approving, on their own:

1. Find who proposed it, in the audit trail or the reversal's record: the identity and the credential.
2. Check with the operator's owner that **all** of these are true now:
   - their grant with `propose_reversal` is not revoked and has not expired, or another grant in force gives
     them that right;
   - their identity is active, neither restricted nor closed;
   - the credential they used has not been removed.
3. **If any is not, or nobody can tell, do not approve.** Somebody who holds the right proposes the same
   reversal again, and that proposal is the one approved. The old one goes to `Needs-Review` at its deadline.
   It moved nothing, but it stays there, and counts as an operation in review, until one person with the
   right to `resolve_operation` releases it. Past the review's service level it pages
   (`AledgentReviewOverdue`). Do not silence the page: go to the deployment's owner.
4. Write in the approval's justification that the check was made, and by whom.

The check and the approval are two steps, so a right taken away between them is not seen. If a grant is
being revoked that day, wait until it is done.

## Exercised

By `req_os_3_*` and `req_rc_5_*` in `ledger-core`: each way of losing the right, before and from rules
version 4.
