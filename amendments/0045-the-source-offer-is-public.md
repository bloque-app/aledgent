<!--
Copyright (c) 2026 Pagos Cube LLC
SPDX-License-Identifier: CC-BY-4.0
-->

# Amendment 0045 — The source offer is public

**Status:** **proposed, applied to `SPEC.md` v0.4.33 in the same pass so the build can follow it.** The owner decided on
2026-11-25 to split the licences and to offer the source of the copyleft part to the users of the service
(`lic-section13-offer`, default yes); the merge of this pass is the owner's sign-off on the wording.
**Target:** `SPEC.md` v0.4.32 as on `main`; amendment 0044 is the last.
**Date:** 2026-12-04
**Amends:** `NFR-7` (two sentences added), `REQ-AU-21` (one clause). No command, query, error condition or invariant
changes, and no identifier is renumbered.
**Rationale in one line:** the software that answers includes copyleft components whose licence obliges the operator to
offer their source to everyone who uses the service over a network, and a caller with no credential is such a user.

---

## The problem

The core that aledgent reaches runs a runtime that is copyleft (the GNU Affero General Public License, version 3 or
later) and modified. That licence's network clause obliges whoever runs the modified software to offer its
corresponding source to every user who interacts with it remotely. Nothing in the product made that offer.
`NFR-7` allows one public route, so the offer could not be served without a credential, and a person who has none yet
is the one who needs it.

## The change

`NFR-7` gains two sentences.

1. The source offer is public: `GET /source`, and `HEAD` with it. It names the exact revisions of the source of the
   software that answers: the core host image (the part that runs the modified runtime), the aledgent revision this
   build of ingress and the services was made from, the runtime, and the kernel with the patches applied to it. It carries no ledger fact, no deployment data (no host, address, key or credential) and no
   credential.
2. Every response, a refusal included, carries a `Link` header with the relation `source` that names the offer's path.
   The header names a path and nothing else.

`REQ-AU-21`'s statement that every call is authenticated gains the matching clause.

## What does not change

- Every route other than `GET /openapi.json` and `GET /source` needs a credential. An unknown route and a wrong method,
  on either public path or any other, are refused with `ERR-CredentialInvalid`, and a missing check on a new route still
  fails closed, because each exception is one path named in the requirement.
- `/ready` and `/live` are not changed.

## Trade-off, stated plainly

The offer tells an unauthenticated caller which revision of the source built the service. That reveals the revision
in use, which the repository's public history already makes findable; it is the point of the offer. A build that was
not stamped with its revision says so (`commit: null`) and names the repository. The offer is only as exact as the
build's stamp, and for the core it is only as exact as what the deployment records.

The core host image is built and rolled separately from ingress, so its source commit can differ from the commit
ingress was built from. The offer therefore lists the core as its own component (`core`: repository, `commit`,
`image_digest`, `url`), apart from `aledgent` (ingress and services). The deployment records the core's commit beside
the image's pinned digest, in the `core_source` section of the ingress configuration (`commit`: the full 40-digit
commit; `image_digest`: optional, `sha256:` and 64 hex digits). The section is optional and checked when the file is
read. Without it the offer says `commit: null` for the core and still names the repository, as it does for an
unstamped ingress. Nothing is read from the core host, and its image is not rebuilt for this.
