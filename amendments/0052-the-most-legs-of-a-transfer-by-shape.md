<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# Amendment 0052 — The most legs of a transfer depends on its shape

**Status:** **proposed.** Applied to `SPEC.md` **v0.4.36** in the same pass as the build (`F-009`, `T-009-32`).
**Date:** 2027-01-02
**Amends:** `REQ-CS-10`, `AC-B3.4`.

---

## The change

A multi-leg submission has a declared maximum of legs (`REQ-CS-10`). It was one number. It is now two:

| Shape | The most legs |
|---|---|
| Every leg debits the same account, or every leg credits the same one | 4 |
| More than one account on both sides | 3 |

A submission over its number is `ERR-BatchTooLarge`, as before: nothing is taken in and nothing moved.

- **Decided where commands are taken in,** before an approval is spent and before anything is logged. The accounting
  core keeps its own maximum of 10, which is larger and looked at later. No core operation, state or rules version
  changes, so a book replays as it did.
- **It depends on the submission alone.** Who asks, whether the accounts exist and who owns them are not looked at, so
  the refusal says nothing about them (`INV-16`).
- **A repeat keeps its first answer.** A submission that was taken in under a larger maximum is answered with its first
  result. If the log cannot be read, the answer is `ERR-DecisionUnavailable`: "nothing moved" is not known.
- **The numbers are the version's, not a setting.**

## What a caller does

Divide the transfer into submissions within the maximum, each with its own client key. Each is atomic on its own, and
nothing is promised across them (`REQ-CS-10`).
