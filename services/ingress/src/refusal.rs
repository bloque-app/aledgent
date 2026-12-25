// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The refusals in `SPEC.md` §10 that ingress publishes beside the core's closed list.
//!
//! **Ahead of the core.** Refusals in `SPEC.md` §10 that the core's closed list does not have yet (amendment 0046,
//! `T-047-01`).
//!
//! `ledger_core::Refusal` is the closed list compiled into the core program, and a conformance
//! check holds it equal to §10 in both directions (`REQ-ER-1`), with one named allowance
//! (`conformance::closure::SPEC_AHEAD_OF_PROGRAM`). `ERR-DepositUnknown` is in §10 from amendment
//! 0046; the core's list gets it with the release that adds the deposit read (`T-047-03`, rules
//! version 5). Until then the API description publishes it beside the core's list, in the same
//! shape, so the published catalogue matches §10. Nothing sends it yet: the route that answers it
//! comes with the same release (`T-047-05`).
//!
//! When the core's `Refusal` has the line, this type goes, in the change that removes the
//! allowance. Amendment 0037's `ERR-CommandApprovalRequired` took the same path (`T-040-10`).
//!
//! **Ingress's own.** The refusals in `SPEC.md` §10 that ingress alone answers and the core never will (amendment
//! 0049): [`NewHoldsClosed`] (`REQ-CS-11`) and [`DeadlineTooShort`] (`REQ-CS-13`).
//!
//! `ledger_core::Refusal` is the closed list compiled into the core program, and a conformance
//! check holds it equal to §10 in both directions (`REQ-ER-1`), with a named allowance for each of
//! these lines.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ledger_core::account::Time;
use serde_json::json;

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

/// `ERR-NewHoldsClosed`: ingress refused a `reserve` or a `withdraw` because the ledger is not
/// taking it at the moment (`REQ-CS-11`). Nothing was reserved and the command was not logged, so
/// the same client key goes in as new later. It is ingress's own condition: the core never answers
/// it.
#[derive(Clone, Copy, Debug)]
pub struct NewHoldsClosed;

impl NewHoldsClosed {
    /// The identifier, as `SPEC.md` §10 spells it.
    pub const CODE: &'static str = "ERR-NewHoldsClosed";
    /// The published condition, verbatim from `SPEC.md` §10 (`REQ-ER-1`).
    pub const DESCRIPTION: &'static str = "The ledger is not taking new holds at the moment";
    /// 503: the ledger's state, not a fault of the command.
    pub const STATUS: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
    /// The `Retry-After` it carries, in seconds.
    pub const RETRY_AFTER_SECS: u64 = 60;

    /// The reply: the body of a refusal, the status and `Retry-After`.
    pub fn response() -> Response {
        let body = json!({ "error": Self::CODE, "description": Self::DESCRIPTION });
        let mut resp = (Self::STATUS, axum::Json(body)).into_response();
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            HeaderValue::from(Self::RETRY_AFTER_SECS),
        );
        resp
    }
}

/// `ERR-DeadlineTooShort`: ingress refused a `reserve` or a `withdraw` whose own deadline leaves it less
/// time than the deployment gives a new hold (`REQ-CS-13`). Nothing was reserved and the command was not
/// logged. It is ingress's own condition: the core never answers it.
#[derive(Clone, Copy, Debug)]
pub struct DeadlineTooShort;

impl DeadlineTooShort {
    /// The identifier, as `SPEC.md` §10 spells it.
    pub const CODE: &'static str = "ERR-DeadlineTooShort";
    /// The published condition, verbatim from `SPEC.md` §10 (`REQ-ER-1`).
    pub const DESCRIPTION: &'static str =
        "The deadline leaves a new hold less time than the deployment gives one";
    /// 422: the command is well formed, and this deadline is not taken.
    pub const STATUS: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;

    /// The reply: the body of a refusal with `minimum_ms`, the least time the deadline must leave, and
    /// the status.
    pub fn response(minimum: Time) -> Response {
        let body = json!({
            "error": Self::CODE,
            "description": Self::DESCRIPTION,
            "minimum_ms": minimum,
        });
        (Self::STATUS, axum::Json(body)).into_response()
    }
}
