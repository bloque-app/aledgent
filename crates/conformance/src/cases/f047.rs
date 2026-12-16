// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! `F-047` — a depositor reads the booking of its deposit (amendment 0046, `US-D4`, `REQ-QR-8`):
//! its registered cases (`F-015` §6, §7).
//!
//! All six are registered as pending when the amendment is applied (amendment 0013's practice),
//! before `F-047` is built. They need the deposit's sender recorded with its observation, the
//! depositor binding and the query (`T-047-02` to `T-047-05`). `ERR-DepositUnknown` is in §10 before
//! the core's closed list has it; the conformance allowance (`closure::SPEC_AHEAD_OF_PROGRAM`)
//! names it and ends with rules version 4.

// Case names end in `__<layer>`, so a test can be found by id and layer.
#![allow(non_snake_case)]

use crate::case::{Case, Feature, Layer};

/// `F-047`'s registered cases.
pub const CASES: &[Case] = &[
    Case::pending(
        "AC-D4.1",
        "ac_d4_1_a_credited_deposit_reads_booked_to_its_depositor__service",
        Layer::Service,
        Feature::F047,
        &["REQ-QR-8", "REQ-QR-2"],
    ),
    Case::pending(
        "AC-D4.2",
        "ac_d4_2_a_deposit_to_an_unknown_reference_reads_not_booked__service",
        Layer::Service,
        Feature::F047,
        &["REQ-QR-8", "REQ-SL-7"],
    ),
    Case::pending(
        "AC-D4.3",
        "ac_d4_3_a_deposit_final_on_a_closed_account_reads_final_not_credited__service",
        Layer::Service,
        Feature::F047,
        &["REQ-QR-8", "INV-23"],
    ),
    Case::pending(
        "AC-D4.4",
        "ac_d4_4_another_callers_deposit_and_an_unrecorded_one_read_the_same__service",
        Layer::Service,
        Feature::F047,
        &["REQ-QR-8", "ERR-DepositUnknown"],
    ),
    Case::pending(
        "AC-D4.5",
        "ac_d4_5_the_answer_reveals_nothing_else_about_the_account__service",
        Layer::Service,
        Feature::F047,
        &["REQ-QR-8", "REQ-PV-1"],
    ),
    Case::pending(
        "ERR-DepositUnknown",
        "err_deposit_unknown__service",
        Layer::Service,
        Feature::F047,
        &["REQ-QR-8", "REQ-ER-1"],
    ),
];
