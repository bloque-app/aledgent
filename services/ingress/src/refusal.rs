// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Refusals in `SPEC.md` §10 that the core's closed list does not have yet (amendment 0046,
//! `T-047-01`).
//!
//! `ledger_core::Refusal` is the closed list compiled into the core program, and a conformance
//! check holds it equal to §10 in both directions (`REQ-ER-1`), with one named allowance
//! (`conformance::closure::SPEC_AHEAD_OF_PROGRAM`). `ERR-DepositUnknown` is in §10 from amendment
//! 0046; the core's list gets it with the release that adds the deposit read (`T-047-03`, rules
//! version 4). Until then the API description publishes it beside the core's list, in the same
//! shape, so the published catalogue matches §10. Nothing sends it yet: the route that answers it
//! comes with the same release (`T-047-05`).
//!
//! When the core's `Refusal` has the line, this type goes, in the change that removes the
//! allowance. Amendment 0037's `ERR-CommandApprovalRequired` took the same path (`T-040-10`).

use axum::http::StatusCode;

/// A refusal §10 names and the core's list does not have yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpecAheadRefusal {
    /// `ERR-DepositUnknown`: no deposit at this coordinate that the caller may read (`REQ-QR-8`).
    DepositUnknown,
}

impl SpecAheadRefusal {
    /// Every refusal of this type, published beside `ledger_core::Refusal::ALL`.
    pub const ALL: [SpecAheadRefusal; 1] = [SpecAheadRefusal::DepositUnknown];

    /// The identifier, as `SPEC.md` §10 spells it.
    pub const fn code(self) -> &'static str {
        match self {
            SpecAheadRefusal::DepositUnknown => "ERR-DepositUnknown",
        }
    }

    /// The published condition, verbatim from `SPEC.md` §10 (`REQ-ER-1`).
    pub const fn description(self) -> &'static str {
        match self {
            SpecAheadRefusal::DepositUnknown => {
                "No deposit at this coordinate that the caller may read: not recorded, or the \
                 caller is neither its depositor of record nor the operator (`REQ-QR-8`)"
            }
        }
    }

    /// The HTTP status: 404, as every other unknown reference (`ERR-UnknownOperation`), so a
    /// caller that may not read a deposit cannot tell it from one never recorded (`AC-D4.4`).
    pub const fn status(self) -> StatusCode {
        match self {
            SpecAheadRefusal::DepositUnknown => StatusCode::NOT_FOUND,
        }
    }
}
