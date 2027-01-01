// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The signals of `NFR-11`, and three more, as Prometheus metrics (`T-018-04`).
//!
//! | Signal | Metric | Source |
//! |---|---|---|
//! | Age of the oldest non-terminal operation (`REQ-OP-8`) | `aledgent_oldest_non_terminal_age_ms`; `aledgent_oldest_undecided_row_age_ms` (`REQ-CS-7`) | core; ingress's received-log |
//! | Observation completeness (`REQ-SA-7`, `REQ-IN-5`) | `aledgent_observation_cursor_lag`, `aledgent_observation_gaps_total`, `aledgent_observation_chain_mismatches`, `aledgent_observation_stopped` | adapter |
//! | Undelivered notifications, count and age (`REQ-EV-6`) | `aledgent_undelivered_notifications`, `aledgent_oldest_undelivered_age_ms` | core's outbox |
//! | Anchor lag | `aledgent_anchor_lag_ms`, `aledgent_anchor_in_flight_age_ms`, `aledgent_anchor_unanchored_entries` (`T-018-13`; absent from an older core) | core (`F-017`'s anchor store) |
//! | Reconciliation outcome per axis (`NFR-9`) | `aledgent_reconciliation_differences`, `aledgent_reconciliation_last_run_age_ms` | reconciliation records |
//! | Liquidity of the positions funding settlement (`REQ-SN-2`) | `aledgent_position`, `aledgent_lane_under_fee_floor`, `aledgent_liquidity_alerts` | adapter |
//! | Ticker age (`DEC-6`, `RISK-7`) | `aledgent_ticker_age_ms` | core |
//! | `Needs-Review` count and oldest (`REQ-OP-6`, `AC-C4.1`) | `aledgent_review_queue`, `aledgent_needs_review`, `aledgent_review_most_overdue_ms`, with the queue's owner | core |
//! | Block production (Kreivo's runtime) | `aledgent_finalized_height`, `aledgent_finalized_stall_ms` | adapter |
//! | Completion (`NFR-15`, amendment 0007): ceiling 30 s, target 19 s, at p99 | `aledgent_completion_p99_ms`, `aledgent_completion_p50_ms` | ingress |
//! | How long a writer has been fenced (`REQ-RT-20`, `T-037-15`): alert past `fence_alert_after`, five minutes by default | `aledgent_writer_fenced_seconds` | core host |
//! | What the code fetcher discarded as not its digest's bytes (`REQ-RT-17`, `T-037-06`), by place; none while the node has no source of code | `aledgent_code_source_mismatch_total` | core host |
//! | The release's signals (`T-018-10`): the core's halt, the audit trail's shipping, the runtime's Authority backlog, the adapter's service and finality; the sharded profile's lags and R-03's checks of the messages between Agents, deferred ([`RELEASE`], [`DEFERRED`]) | `aledgent_core_halted`, `aledgent_audit_*`, `aledgent_vos_unacknowledged_authority_decisions`, `aledgent_finality_lag_blocks` | core host; adapter |
//! | Which program the core's writer runs (`REQ-RT-16`, `REQ-RT-20`, `T-037-23`): its code generation, labelled with the code version in force, and the input a scheduled upgrade applies from | `aledgent_writer_generation`, `aledgent_writer_upgrade_scheduled_input` | core host |
//!
//! Beside them: anchoring's incidents and the latest settlement comparison (`F-017`), the
//! book's size (`aledgent_book_records`, `aledgent_book_leaves`, `aledgent_book_genesis_records`;
//! `T-018-11`, the trigger of `T-036-17`), the `Suspense` report (`REQ-LA-2`), whether each source
//! answered (`aledgent_signals_up`), the operator channel's incidents, the age of each store's last
//! verified backup, and the last drill's result. Every value is an integer — counts, milliseconds,
//! the layer's integer units — and none is a ledger fact: no account, amount of a customer,
//! identity or operation reference (`REQ-PV-5`). Two exceptions, each with its asset and amount:
//! a late payment (`INV-11`) is named by its operation, never by its transaction or block, and a
//! refused issue or redemption (`T-018-16`) by its refusal's number.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use ingress::query::{BookSizeBody, SignalsBody};
use serde::{Deserialize, Serialize};
use settle::signals::AdapterSignals;

use crate::backup::StoreKind;

/// The signals of `NFR-11` and the three extras, each with the metrics that show it. The rules
/// label each alert with its signal.
pub const SIGNALS: &[(&str, &[&str])] = &[
    (
        "oldest-non-terminal",
        &[
            "aledgent_oldest_non_terminal_age_ms",
            "aledgent_oldest_undecided_row_age_ms",
        ],
    ),
    (
        "observation-completeness",
        &[
            "aledgent_observation_cursor_lag",
            "aledgent_observation_gaps_total",
            "aledgent_observation_chain_mismatches",
            "aledgent_observation_stopped",
        ],
    ),
    (
        "undelivered-notifications",
        &[
            "aledgent_undelivered_notifications",
            "aledgent_oldest_undelivered_age_ms",
        ],
    ),
    (
        "anchor-lag",
        &[
            "aledgent_anchor_lag_ms",
            "aledgent_anchor_in_flight_age_ms",
            "aledgent_anchor_unanchored_entries",
        ],
    ),
    (
        "reconciliation",
        &[
            "aledgent_reconciliation_differences",
            "aledgent_reconciliation_last_run_age_ms",
        ],
    ),
    (
        "liquidity",
        &[
            "aledgent_position",
            "aledgent_lane_native",
            "aledgent_lane_under_fee_floor",
            "aledgent_liquidity_alerts",
        ],
    ),
    (
        "ticker",
        &["aledgent_ticker_age_ms", "aledgent_deadline_due_age_ms"],
    ),
    (
        "needs-review",
        &[
            "aledgent_review_queue",
            "aledgent_needs_review",
            "aledgent_review_overdue",
            "aledgent_review_most_overdue_ms",
            "aledgent_review_service_level_ms",
            "aledgent_outbound_left_out",
        ],
    ),
    (
        "block-production",
        &["aledgent_finalized_height", "aledgent_finalized_stall_ms"],
    ),
    (
        "completion",
        &["aledgent_completion_p99_ms", "aledgent_completion_p50_ms"],
    ),
    // `REQ-RT-20` (amendment 0033): how long a writer has been fenced is one of `NFR-11`'s.
    ("writer-fence", &["aledgent_writer_fenced_seconds"]),
];

/// The kinds of the adapter's alerts (`F-016`), each exported even at zero.
pub const ADAPTER_ALERTS: &[&str] = &[
    "chain",
    "check-later",
    "deposit-unbacked",
    "deposit-unverified",
    "digest",
    "epoch",
    "epoch-unsupported",
    "fees",
    "gap",
    "lane",
    "late-payment",
    "position",
    "refusing",
    "reset",
    "runtime",
    "unreadable",
];

/// Anchoring's signals beyond the anchor lag (`F-017`), and the `Suspense` report (`REQ-LA-2`).
pub const ANCHORING: &[(&str, &[&str])] = &[
    (
        "anchoring",
        &[
            "aledgent_anchor_incidents",
            "aledgent_settlement_differing_assets",
            "aledgent_settlement_comparison_age_ms",
            "aledgent_positions_uncounted",
            "aledgent_positions_oldest_uncounted_age_ms",
            "aledgent_positions_oldest_uncompared_age_ms",
            "aledgent_settlement_positions",
            "aledgent_settlement_positions_known",
        ],
    ),
    (
        "suspense",
        &[
            "aledgent_suspense_nonzero",
            "aledgent_suspense_oldest_age_ms",
        ],
    ),
];

/// The kinds of anchoring's incidents (`F-017`), each exported even at zero.
pub const ANCHOR_INCIDENTS: &[&str] = &[
    "commitment_mismatch",
    "unknown_anchor",
    "position_difference",
];

/// The release's signals beyond `NFR-11`'s (`T-018-10`): the core's halt, the
/// audit trail's shipping (`T-013-13`), the runtime's Authority backlog, the sharded profile's lags
/// and fence, the adapter's service and finality. The Agent core's archive has its own
/// (`T-005-15`).
pub const RELEASE: &[(&str, &[&str])] = &[
    ("core-halt", &["aledgent_core_halted"]),
    (
        "audit-shipping",
        &[
            "aledgent_audit_shipping_configured",
            "aledgent_audit_unshipped_records",
            "aledgent_audit_ship_lag_ms",
            "aledgent_audit_shipped_records",
            "aledgent_audit_store_up",
            "aledgent_audit_store_refused",
            "aledgent_audit_backpressure",
        ],
    ),
    (
        "vos-authority",
        &["aledgent_vos_unacknowledged_authority_decisions"],
    ),
    (
        "partition-lag",
        &[
            "aledgent_credit_lag_p99_ms",
            "aledgent_revocation_lag_p99_ms",
            "aledgent_stream_lag_ms",
            "aledgent_replay_fenced",
        ],
    ),
    (
        "settlement-adapter",
        &[
            "aledgent_adapter_serving",
            "aledgent_best_height",
            "aledgent_finality_lag_blocks",
        ],
    ),
    (
        "late-payment",
        &["aledgent_late_payment", "aledgent_adapter_alerts"],
    ),
    // `REQ-PR-5`: the adapter's own figure of the difference, on every pass.
    (
        "position-difference",
        &[
            "aledgent_position_difference",
            "aledgent_position_difference_known",
            "aledgent_position_difference_ring",
        ],
    ),
    // `T-018-15`: ingress's count of who was given the rights nobody should hold unseen.
    (
        "operator-rights",
        &[
            "aledgent_operator_right_grants",
            "aledgent_operator_rights_counted",
        ],
    ),
    // `T-018-16`: ingress's use of each issuance day limit, and the refusals no one has confirmed.
    (
        "issuance-limits",
        &[
            "aledgent_issuance_day_used_percent",
            "aledgent_issuance_day_counted",
            "aledgent_issuance_limits_unread",
            "aledgent_issuance_founding_unknown",
            "aledgent_issuance_refused",
            "aledgent_issuance_refusals_open",
            "aledgent_issuance_refusals_counted",
        ],
    ),
    (
        // `REQ-CS-11`, `REQ-CS-12`: whether the ledger is taking new holds.
        "new-holds",
        &[
            "aledgent_ingress_new_holds_closed",
            "aledgent_ingress_open_holds_ceiling",
            "aledgent_ingress_holds_over_ceiling",
            "aledgent_ingress_open_holds",
            "aledgent_ingress_never_submitted_holds",
        ],
    ),
    (
        "message-provenance",
        &[
            "aledgent_r03_failing_streams",
            "aledgent_r03_unverified_age_ms",
            "aledgent_r03_checks_total",
            "aledgent_r03_failures_total",
        ],
    ),
];

/// Metrics the rules and dashboards name that nothing exports yet, each with what will:
///
/// - `aledgent_credit_lag_p99_ms` (`NFR-19`), `aledgent_revocation_lag_p99_ms` (`NFR-20`),
///   `aledgent_stream_lag_ms` (`REQ-RT-13`): the sharded profile's host, once ingress routes to
///   shards (`s-04`). With the one core Agent of the MVP a credit is applied in its debit's
///   commit and a revocation takes effect at its commit (ingress's API-key cache is held under
///   `NFR-20`'s bound at start), so neither lag exists to measure;
/// - `aledgent_replay_fenced`: native decide (`F-034`), off in the MVP;
/// - `aledgent_r03_*` (R-03, owner ruling `rq-01`): the receivers' checks of the messages between the
///   book's Agents, which the sharded profile's host counts (`shards_host::attest::Report`). With the one
///   core Agent no message crosses Agents, so there is nothing to check.
///
/// Their rules are committed, so they page the day the metric appears.
pub const DEFERRED: &[&str] = &[
    "aledgent_credit_lag_p99_ms",
    "aledgent_revocation_lag_p99_ms",
    "aledgent_stream_lag_ms",
    "aledgent_replay_fenced",
    "aledgent_r03_failing_streams",
    "aledgent_r03_unverified_age_ms",
    "aledgent_r03_checks_total",
    "aledgent_r03_failures_total",
];

/// The `Suspense` report of the last reconciliation run (`REQ-LA-2`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuspenseSignal {
    /// (account, asset) pairs of `Suspense` accounts not at zero.
    pub nonzero: u64,
    /// How long the oldest of them has not been zero, in milliseconds, at the run.
    pub oldest_age: u64,
}

/// One reconciliation axis's last recorded run (`crate::reconcile`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxisSignal {
    /// The axis: `1`, `2` or `3`.
    pub axis: u8,
    /// When it last ran, if ever.
    pub last_run: Option<u64>,
    /// How many differences it found; zero when it passed.
    pub differences: u64,
    /// Whether it could run at all (axis 3 needs a positions report from the adapter).
    pub ran: bool,
}

/// Everything one scrape collected.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// When, in milliseconds since the Unix epoch.
    pub at: u64,
    /// The core's and ingress's signals, if the core answered.
    pub core: Option<SignalsBody>,
    /// The adapter's signals, if they could be read, and when they were written.
    pub adapter: Option<AdapterSignals>,
    /// How long the finalized height has not moved, as the exporter has seen it.
    pub finalized_stall: Option<u64>,
    /// How long the oldest final position the book has not counted has waited, as the exporter has
    /// seen it; `None` when the core does not report its count.
    pub oldest_uncounted: Option<u64>,
    /// How long the oldest final position above the latest settlement comparison has waited, as the
    /// exporter has seen it; `None` when the core does not report where that comparison reached.
    pub oldest_uncompared: Option<u64>,
    /// The reconciliation's axes.
    pub reconciliation: Vec<AxisSignal>,
    /// The last run's `Suspense` report.
    pub suspense: Option<SuspenseSignal>,
    /// When each store's last verified backup was taken.
    pub backups: BTreeMap<StoreKind, u64>,
    /// The last drill: when it started and whether it passed.
    pub drill: Option<(u64, bool)>,
    /// The Agent core's archiver status (`T-005-15`): `Some(None)` when it is configured and could
    /// not be read, which shows as a status as old as the epoch.
    pub core_archive: Option<Option<core_archive::ArchiveStatus>>,
    /// The review queue's owner, for its label (`REQ-OP-6`).
    pub review_owner: String,
}

/// A Prometheus text exposition, written metric by metric with its help and type.
struct Exposition {
    out: String,
    declared: BTreeMap<&'static str, ()>,
}

impl Exposition {
    fn new() -> Exposition {
        Exposition {
            out: String::new(),
            declared: BTreeMap::new(),
        }
    }

    fn declare(&mut self, name: &'static str, kind: &str, help: &str) {
        if self.declared.insert(name, ()).is_none() {
            let _ = writeln!(self.out, "# HELP {name} {help}");
            let _ = writeln!(self.out, "# TYPE {name} {kind}");
        }
    }

    fn sample(
        &mut self,
        name: &'static str,
        labels: &[(&str, &str)],
        value: impl std::fmt::Display,
    ) {
        let _ = write!(self.out, "{name}");
        if !labels.is_empty() {
            let body: Vec<String> = labels
                .iter()
                .map(|(k, v)| format!("{k}=\"{}\"", escape(v)))
                .collect();
            let _ = write!(self.out, "{{{}}}", body.join(","));
        }
        let _ = writeln!(self.out, " {value}");
    }

    fn gauge(
        &mut self,
        name: &'static str,
        help: &str,
        labels: &[(&str, &str)],
        value: impl std::fmt::Display,
    ) {
        self.declare(name, "gauge", help);
        self.sample(name, labels, value);
    }
}

fn escape(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// A code version's first eight bytes in hex (16 characters), the label of a series
/// (`T-037-23`). The signals carry the whole digest; a label must stay short.
fn short_code(code: &str) -> &str {
    code.get(..16).unwrap_or(code)
}

fn flag(b: bool) -> u8 {
    u8::from(b)
}

/// How many positions the settlement layer has, as far as the two sources say: the higher of the
/// final ones the book holds (counted, and still to count) and the finalized inbox's length. With
/// neither there is no figure, never a zero. The second value is whether both say it. An adapter
/// that did not find its instance reports an empty inbox: beside a book with positions, that says
/// nothing.
fn settlement_positions(s: &Snapshot) -> (Option<u64>, bool) {
    let book = s.core.as_ref().and_then(|c| {
        Some(
            c.positions_counted?
                .saturating_add(c.positions_uncounted.unwrap_or(0)),
        )
    });
    let inbox = s
        .adapter
        .as_ref()
        .map(|a| a.inbox)
        .filter(|n| *n > 0 || book == Some(0));
    (book.max(inbox), book.is_some() && inbox.is_some())
}

/// Render a snapshot as a Prometheus text exposition (format 0.0.4).
pub fn render(s: &Snapshot) -> String {
    let mut e = Exposition::new();
    let up = "Whether the source answered this scrape.";
    e.gauge(
        "aledgent_signals_up",
        up,
        &[("source", "core")],
        flag(s.core.is_some()),
    );
    e.gauge(
        "aledgent_signals_up",
        up,
        &[("source", "adapter")],
        flag(s.adapter.is_some()),
    );
    if let Some(c) = &s.core {
        core(&mut e, c, &s.review_owner);
    }
    if let Some(a) = &s.adapter {
        adapter(&mut e, a, s.at);
    }
    if let Some(stall) = s.finalized_stall {
        e.gauge(
            "aledgent_finalized_stall_ms",
            "How long the layer's finalized height has not moved: blocks need a crank when the chain is idle.",
            &[],
            stall,
        );
    }
    if let Some(age) = s.oldest_uncounted {
        e.gauge(
            "aledgent_positions_oldest_uncounted_age_ms",
            "How long the oldest final position the book's count has still to pass has waited, as the exporter has seen it (REQ-PR-5); absent when the core does not report its count.",
            &[],
            age,
        );
    }
    if let Some(age) = s.oldest_uncompared {
        e.gauge(
            "aledgent_positions_oldest_uncompared_age_ms",
            "How long the oldest final position above the latest settlement comparison has waited, as the exporter has seen it (REQ-PR-5); absent when the core does not report where that comparison reached.",
            &[],
            age,
        );
    }
    let (positions, known) = settlement_positions(s);
    if let Some(n) = positions {
        e.gauge(
            "aledgent_settlement_positions",
            "Positions of the settlement layer: the higher of what the book holds and the layer's finalized inbox (REQ-SL-4, REQ-RT-1); absent when neither is reported.",
            &[],
            n,
        );
    }
    e.gauge(
        "aledgent_settlement_positions_known",
        "Whether both the core and the adapter report how many positions there are; with one alone the figure may be low.",
        &[],
        flag(known),
    );
    for a in &s.reconciliation {
        let axis = a.axis.to_string();
        let l = [("axis", axis.as_str())];
        e.gauge(
            "aledgent_reconciliation_differences",
            "Differences the last reconciliation found on the axis, at one minor unit and zero tolerance (NFR-9).",
            &l,
            a.differences,
        );
        e.gauge(
            "aledgent_reconciliation_ran",
            "Whether the axis could run at all: axis 3 needs a positions report from the adapter.",
            &l,
            flag(a.ran),
        );
        e.gauge(
            "aledgent_reconciliation_last_run_age_ms",
            "Time since the axis last ran; since the epoch when it never has.",
            &l,
            s.at.saturating_sub(a.last_run.unwrap_or(0)),
        );
    }
    if let Some(x) = &s.suspense {
        e.gauge(
            "aledgent_suspense_nonzero",
            "Suspense (account, asset) pairs not at zero at the last reconciliation (REQ-LA-2).",
            &[],
            x.nonzero,
        );
        e.gauge(
            "aledgent_suspense_oldest_age_ms",
            "How long the oldest non-zero Suspense balance has not been zero; zero when none is.",
            &[],
            x.oldest_age,
        );
    }
    for store in StoreKind::ALL {
        let age =
            s.at.saturating_sub(s.backups.get(&store).copied().unwrap_or(0));
        e.gauge(
            "aledgent_backup_last_age_ms",
            "Time since the store's last verified backup; since the epoch when it has none.",
            &[("store", store.as_str())],
            age,
        );
    }
    if let Some(a) = &s.core_archive {
        archive(&mut e, a.as_ref(), s.at);
    }
    if let Some((at, passed)) = s.drill {
        e.gauge(
            "aledgent_drill_last_age_ms",
            "Time since the last restore drill started (NFR-10).",
            &[],
            s.at.saturating_sub(at),
        );
        e.gauge(
            "aledgent_drill_passed",
            "Whether the last restore drill passed.",
            &[],
            flag(passed),
        );
    }
    e.out
}

/// The Agent core's archive (`T-005-15`, `NFR-4`, `NFR-21` (c)): how much a loss of the core's
/// node would lose now, and whether the archiver is alive and writing.
fn archive(e: &mut Exposition, a: Option<&core_archive::ArchiveStatus>, now: u64) {
    e.gauge(
        "aledgent_archive_status_age_ms",
        "Time since the core host's archiver last wrote its status; since the epoch when it cannot be read.",
        &[],
        now.saturating_sub(a.map_or(0, |a| a.at)),
    );
    let Some(a) = a else {
        return;
    };
    e.gauge(
        "aledgent_archive_lag_ms",
        "How long the oldest committed decision not yet in the off-node archive has waited: the core's recovery point if its node were lost now.",
        &[],
        a.lag_ms,
    );
    e.gauge(
        "aledgent_archive_lag_inputs",
        "Committed core inputs not yet in the off-node archive.",
        &[],
        a.lag_inputs,
    );
    e.gauge(
        "aledgent_archive_pending_bytes",
        "Bytes of the core host's logs not yet in the off-node archive.",
        &[],
        a.pending_bytes,
    );
    e.gauge(
        "aledgent_archive_failures",
        "Archive uploads that failed in a row.",
        &[],
        a.failures,
    );
    e.gauge(
        "aledgent_archive_conflict",
        "Whether the archiver refuses to write because the node's logs are not the archive's history (INV-25).",
        &[],
        flag(a.conflict.is_some()),
    );
    e.gauge(
        "aledgent_archive_checkpoint_age_ms",
        "Time since the archive's latest checkpoint of the Agent's runtime state; a restore re-sends every input after it.",
        &[],
        now.saturating_sub(a.checkpoint.as_ref().map_or(0, |c| c.at)),
    );
}

fn anchoring(e: &mut Exposition, c: &SignalsBody) {
    e.gauge(
        "aledgent_anchor_lag_ms",
        "Anchor lag (NFR-11): time since the newest Final checkpoint was created; zero while there is no checkpoint.",
        &[],
        c.anchor_lag.unwrap_or(0),
    );
    e.gauge(
        "aledgent_anchor_in_flight_age_ms",
        "How long the checkpoint in flight has waited for finality; zero when none is in flight.",
        &[],
        c.anchor_in_flight_age.unwrap_or(0),
    );
    // Only when the core reports it: an older core host yields no series, never a zero that
    // would read as "nothing to anchor" (`T-018-13`).
    if let Some(n) = c.anchor_unanchored_entries {
        e.gauge(
            "aledgent_anchor_unanchored_entries",
            "Postings past the latest checkpoint, of any status (T-018-13, AC-J1.1): what the next checkpoint would cover. Zero means nothing new to anchor, so a growing anchor lag is not a late anchor.",
            &[],
            n,
        );
    }
    let mut kinds: BTreeMap<&str, u64> = ANCHOR_INCIDENTS.iter().map(|k| (*k, 0)).collect();
    for i in &c.anchor_incidents {
        kinds.insert(i.kind.as_str(), i.count);
    }
    for (kind, n) in kinds {
        e.gauge(
            "aledgent_anchor_incidents",
            "Anchoring's incidents (F-017) by kind, ever raised.",
            &[("kind", kind)],
            n,
        );
    }
    e.gauge(
        "aledgent_settlement_differing_assets",
        "Assets whose latest settlement comparison differs by at least one minor unit (REQ-PR-5).",
        &[],
        c.settlement_differing,
    );
    e.gauge(
        "aledgent_settlement_comparison_age_ms",
        "Age of the latest settlement comparison; zero while none was made (the reconciliation's axis 3 pages on that).",
        &[],
        c.settlement_comparison_age.unwrap_or(0),
    );
    if let Some(n) = c.positions_uncounted {
        e.gauge(
            "aledgent_positions_uncounted",
            "Final positions of the settlement layer the book's count has still to pass, up to a thousand (REQ-PR-5); absent when the core does not report it.",
            &[],
            n,
        );
    }
}

/// The issuance day limits and the refused issues and redemptions (`T-018-16`). The amount used
/// is not a label: it changes with every operation, and each change would be a new alert.
fn issuance(e: &mut Exposition, c: &SignalsBody) {
    e.gauge(
        "aledgent_issuance_day_counted",
        "Whether ingress can tell how much of each issuance day limit is used (T-018-16).",
        &[],
        flag(c.issuance_day.is_some()),
    );
    if let Some(unread) = c.issuance_limits_unread {
        e.gauge(
            "aledgent_issuance_limits_unread",
            "Live issuance limits with no figure: of grant_authority or of the chainspec (T-018-16).",
            &[],
            unread,
        );
    }
    e.gauge(
        "aledgent_issuance_founding_unknown",
        "Whether the number of issuance limits the chainspec founded cannot be known (T-018-16).",
        &[],
        flag(c.issuance_founding_unknown),
    );
    for d in c.issuance_day.iter().flatten() {
        e.gauge(
            "aledgent_issuance_day_used_percent",
            "The highest share of an issuance day limit used in its window now running, whole and rounded down, never whose (T-018-16, REQ-AU-10).",
            &[
                ("operation", &d.operation),
                ("asset", &d.asset),
                ("limit", &d.limit),
            ],
            d.used_percent,
        );
    }
    let refusals = c.issuance_refusals.as_deref();
    e.gauge(
        "aledgent_issuance_refusals_counted",
        "Whether every refused issue and redemption is known to be kept and listed (T-018-16).",
        &[],
        flag(refusals.is_some_and(|r| r.counted)),
    );
    if let Some(open) = refusals.and_then(|r| r.open) {
        e.gauge(
            "aledgent_issuance_refusals_open",
            "Refused issues and redemptions no person has confirmed (T-018-16).",
            &[],
            open,
        );
    }
    // One sample each, the oldest: the page must say what to look up. Never an account.
    for r in refusals.iter().flat_map(|r| &r.oldest) {
        e.gauge(
            "aledgent_issuance_refused",
            "A refused issue or redemption, until a person confirms it (T-018-16); the oldest 50.",
            &[
                ("refusal", &r.refusal.to_string()),
                ("operation", &r.operation),
                ("asset", &r.asset),
                ("amount", &r.amount),
                ("code", &r.code),
            ],
            1,
        );
    }
}

/// The core host's own signals (`T-018-10`): the halt, the audit trail's shipping (`T-013-13`),
/// and the runtime's Authority backlog.
fn host(e: &mut Exposition, c: &SignalsBody) {
    e.gauge(
        "aledgent_writer_fenced_seconds",
        "How long the core's writer has been fenced (T-037-15, REQ-RT-20): the code installed is not the code its state names, so it takes no input until the code map's code is installed or the upgrade is moved or cancelled. 0 when it is not fenced.",
        &[("writer", "core")],
        c.writer_fenced_age.map_or(0, |ms| ms / 1_000),
    );
    // Which program the writer runs (`T-037-23`, `REQ-RT-16`, `REQ-RT-20`): its generation, labelled
    // with the first eight bytes of the code version in force, and the input the upgrade scheduled
    // applies from, while there is one. A label is one code version, so a series exists for the
    // version in force and, while one is scheduled, the one it installs: never a digest per input.
    if let Some(w) = &c.writer_code {
        e.gauge(
            "aledgent_writer_generation",
            "The code generation the core's writer is in (T-037-23): 0 at genesis, one more after each upgrade. The label is the first eight bytes of the code version in force, in hex.",
            &[("writer", "core"), ("code", short_code(&w.code))],
            w.generation,
        );
        if let Some(u) = &w.upgrade {
            e.gauge(
                "aledgent_writer_upgrade_scheduled_input",
                "The input number the scheduled upgrade applies from (T-037-23); present only while an upgrade is scheduled. The label is the first eight bytes of the version it installs, in hex.",
                &[("writer", "core"), ("code", short_code(&u.code))],
                u.from,
            );
        }
    }
    // Who was given the rights to resolve operations and to freeze accounts (`T-018-15`). Without a
    // count there is no series for a right, and the flag says so: never a zero nobody counted.
    e.gauge(
        "aledgent_operator_rights_counted",
        "Whether ingress can tell how many grants give the rights to resolve operations and to freeze and unfreeze accounts (T-018-15).",
        &[],
        flag(c.operator_rights.is_some()),
    );
    for r in c.operator_rights.iter().flatten() {
        e.gauge(
            "aledgent_operator_right_grants",
            "Operator grants that give this right (T-018-15, REQ-OS-1): each one that can be used now, and each one given in the last day whatever became of it. The book's founding grants are not counted.",
            &[("right", &r.right)],
            r.grants,
        );
    }
    issuance(e, c);
    // No series while ingress cannot read it: never a zero nobody read.
    if let Some(door) = c.new_holds_closed {
        for (kind, closed) in [("reserve", door.reserve), ("withdraw", door.withdraw)] {
            e.gauge(
                "aledgent_ingress_new_holds_closed",
                "Whether the ledger refuses new holds of this kind (REQ-CS-11).",
                &[("kind", kind)],
                flag(closed),
            );
        }
    }
    if let Some(h) = &c.open_holds {
        e.gauge(
            "aledgent_ingress_open_holds_ceiling",
            "The most holds the deployment lets be open at once (REQ-CS-12).",
            &[],
            u64::from(h.ceiling),
        );
        if let Some(open) = h.open {
            e.gauge(
                "aledgent_ingress_open_holds",
                "How many holds are open (REQ-CS-12): those the core has not said are terminal.",
                &[],
                open,
            );
        }
        if let Some(age) = h.oldest_age {
            e.gauge(
                "aledgent_ingress_oldest_open_hold_age_ms",
                "How long the oldest of them has been open, milliseconds.",
                &[],
                age,
            );
        }
        if let Some(age) = h.unanswered_age {
            e.gauge(
                "aledgent_ingress_open_hold_unanswered_age_ms",
                "Milliseconds since the core last said how it stands, for the open hold it was longest ago.",
                &[],
                age,
            );
        }
        e.gauge(
            "aledgent_ingress_never_submitted_holds",
            "Withdrawals in review that were never submitted to the settlement layer (REQ-CS-12). Three at most take no place.",
            &[],
            h.never_submitted.len(),
        );
        for n in &h.never_submitted {
            e.gauge(
                "aledgent_ingress_never_submitted_hold_age_ms",
                "How long each of them has been open, milliseconds.",
                &[("operation", &n.operation)],
                n.age,
            );
        }
        for (why, r) in [("full", h.full), ("not_counted", h.not_counted)] {
            let Some(r) = r else { continue };
            e.gauge(
                "aledgent_ingress_holds_over_ceiling",
                "New holds refused since the first (REQ-CS-12): as many were open as the deployment allows, or what is open was not known.",
                &[("why", why)],
                r.refused,
            );
            if let Some(age) = r.last_age {
                e.gauge(
                    "aledgent_ingress_hold_over_ceiling_age_ms",
                    "Milliseconds since the last of them.",
                    &[("why", why)],
                    age,
                );
            }
        }
    }
    e.gauge(
        "aledgent_core_halted",
        "Whether the core has stopped deciding: halted on an input the Agent cannot apply (F18), or stopped on an incident. Every input waits Received.",
        &[],
        flag(c.core_halted),
    );
    e.gauge(
        "aledgent_audit_shipping_configured",
        "Whether the core ships its audit trail to an audit store (T-013-13, REQ-AT-2, NFR-6).",
        &[],
        flag(c.audit.is_some()),
    );
    if let Some(a) = &c.audit {
        e.gauge(
            "aledgent_audit_unshipped_records",
            "Audit records in the core's outbox the audit store has not confirmed.",
            &[],
            a.unshipped,
        );
        e.gauge(
            "aledgent_audit_ship_lag_ms",
            "Age of the oldest audit record the store has not confirmed; zero when none waits.",
            &[],
            a.oldest_unshipped_age.unwrap_or(0),
        );
        e.gauge(
            "aledgent_audit_shipped_records",
            "Audit records the audit store holds.",
            &[],
            a.shipped,
        );
        e.gauge(
            "aledgent_audit_store_up",
            "Whether the last shipping round reached the audit store.",
            &[],
            flag(a.store_up),
        );
        e.gauge(
            "aledgent_audit_store_refused",
            "Whether the audit store refused a record under its rules, or holds another than the core's at its head: shipping has stopped.",
            &[],
            flag(a.refused),
        );
        e.gauge(
            "aledgent_audit_backpressure",
            "Whether the core refuses new inputs because its audit outbox is at its bound.",
            &[],
            flag(a.backpressure),
        );
        e.gauge(
            "aledgent_audit_max_unshipped",
            "The audit outbox's bound, past which the core refuses new inputs.",
            &[],
            a.max_unshipped,
        );
    }
    // The code fetcher's discarded answers (`T-037-06`), one series per place it asks, each listed
    // even at zero; none when the node has no source of code. The label is the place's name
    // (`cache`, `fs:0`): never a path, a URL or a credential (`REQ-AU-8`).
    if !c.code_source_mismatches.is_empty() {
        e.declare(
            "aledgent_code_source_mismatch_total",
            "counter",
            "Answers the code fetcher discarded because the bytes were not what their digest and length name (REQ-RT-17), by place: the cache or a configured source.",
        );
        for m in &c.code_source_mismatches {
            e.sample(
                "aledgent_code_source_mismatch_total",
                &[("source", &m.source)],
                m.count,
            );
        }
    }
    if let Some(u) = c.vos_unacknowledged {
        e.gauge(
            "aledgent_vos_unacknowledged_authority_decisions",
            "Authority decisions the core host issued for invocations not yet acknowledged; VOS refuses past 256.",
            &[],
            u,
        );
    }
}

fn core(e: &mut Exposition, c: &SignalsBody, owner: &str) {
    anchoring(e, c);
    host(e, c);
    e.gauge(
        "aledgent_operations_open",
        "Non-terminal operations.",
        &[],
        c.open,
    );
    if let Some(b) = &c.book {
        book(e, b);
    }
    e.gauge(
        "aledgent_oldest_non_terminal_age_ms",
        "Age of the oldest non-terminal operation (REQ-OP-8); zero when none is open.",
        &[],
        c.oldest_open_age.unwrap_or(0),
    );
    e.gauge(
        "aledgent_operations_received",
        "Operations in Received in the core.",
        &[],
        c.received,
    );
    e.gauge(
        "aledgent_oldest_undecided_row_age_ms",
        "Age of the oldest row ingress holds undecided (REQ-CS-7); zero when all are decided.",
        &[],
        c.oldest_undecided_age.unwrap_or(0),
    );
    e.gauge(
        "aledgent_completion_p99_ms",
        "Completion of a command at p99 (NFR-15): pages over the 30 s ceiling; the target is 19 s. Zero before the first sample.",
        &[],
        c.completion_p99.unwrap_or(0),
    );
    e.gauge(
        "aledgent_completion_p50_ms",
        "Completion of a command at p50 (NFR-15). Zero before the first sample.",
        &[],
        c.completion_p50.unwrap_or(0),
    );
    e.gauge(
        "aledgent_undelivered_notifications",
        "Undelivered notifications (REQ-EV-6).",
        &[],
        c.undelivered,
    );
    e.gauge(
        "aledgent_oldest_undelivered_age_ms",
        "Age of the oldest undelivered notification; zero when none is owed.",
        &[],
        c.oldest_undelivered_age.unwrap_or(0),
    );
    // Before the first tick the ticker is as old as the deployment: report the read's time.
    e.gauge(
        "aledgent_ticker_age_ms",
        "Time since the core applied its last tick (DEC-6, RISK-7).",
        &[],
        c.tick_age.unwrap_or(c.now),
    );
    if let Some(age) = c.deadline_due_age {
        e.gauge(
            "aledgent_deadline_due_age_ms",
            "How long the earliest deadline that is due has waited for a tick to take it (REQ-RT-5); absent when the core does not report it.",
            &[],
            age,
        );
    }
    let o = [("owner", owner)];
    e.gauge(
        "aledgent_review_queue",
        "Operations in the review queue: Needs-Review, past deadline, flagged (REQ-OP-6).",
        &o,
        c.review,
    );
    e.gauge(
        "aledgent_needs_review",
        "Operations in Needs-Review.",
        &o,
        c.needs_review,
    );
    e.gauge(
        "aledgent_review_overdue",
        "Review-queue entries past their service level.",
        &o,
        c.review_overdue,
    );
    e.gauge(
        "aledgent_review_most_overdue_ms",
        "How far past its service level the most overdue review entry is.",
        &o,
        c.review_most_overdue,
    );
    e.gauge(
        "aledgent_review_service_level_ms",
        "The review queue's service level.",
        &o,
        c.review_service_level,
    );
    if let Some(n) = c.outbound_left_out {
        e.gauge(
            "aledgent_outbound_left_out",
            "Outbound legs past their expiry that finalised heads leave as they are (REQ-SL-4, REQ-OP-6); absent when the core does not report it.",
            &o,
            n,
        );
    }
    for i in &c.incidents {
        let l = [("kind", i.kind.as_str())];
        e.declare(
            "aledgent_incidents_total",
            "counter",
            "Incidents raised on the operator channel (F-013).",
        );
        e.sample("aledgent_incidents_total", &l, i.count);
        e.gauge(
            "aledgent_incident_latest_age_ms",
            "Time since the latest incident of the kind was raised.",
            &l,
            c.now.saturating_sub(i.latest),
        );
    }
}

/// The book's size (`T-018-11`): the trigger of `T-036-17`, the disk-backed service store the
/// owner requires before a book of about three times its genesis is served (ruling `a0022-q5`).
fn book(e: &mut Exposition, b: &BookSizeBody) {
    e.gauge(
        "aledgent_book_records",
        "The book's records, in a chainspec's unit: identities, ledger accounts, grants, aliases and operations, and the seed's opening rows and credential imports (T-018-11). T-036-17 is required before about 3x genesis.",
        &[],
        b.records,
    );
    e.gauge(
        "aledgent_book_leaves",
        "Leaves of the core's service store: what the core host's replica holds in memory, and T-036-17 moves to disk.",
        &[],
        b.leaves,
    );
    if let Some(g) = b.genesis_records {
        e.gauge(
            "aledgent_book_genesis_records",
            "Records of the chainspec the book was founded on (F-036); absent for a book founded without one.",
            &[],
            g,
        );
    }
}

/// What the adapter works out of each position against the book on every pass (`REQ-PR-5`), and its
/// rings. A figure that is not known is absent, and said to be not known: never a zero.
fn position_differences(e: &mut Exposition, a: &AdapterSignals) {
    e.declare(
        "aledgent_position_difference_ring",
        "gauge",
        "A ring of a position's difference that still shows, by direction (`more` or `less` on the settlement layer) and number: how much, in minor units (REQ-PR-5). None while nothing rings.",
    );
    for p in &a.positions {
        let asset = [("asset", p.asset.as_str())];
        e.gauge(
            "aledgent_position_difference_known",
            "Whether the adapter can work the difference out: not until the core has stated the book's side once (REQ-PR-5).",
            &asset,
            flag(p.difference.is_some()),
        );
        if let Some(d) = &p.difference {
            e.gauge(
                "aledgent_position_difference",
                "The settlement layer's position less the book's, as the adapter last worked it out, in minor units: below zero, the layer holds less (REQ-PR-5).",
                &asset,
                d,
            );
        }
        for r in &p.rings {
            let ring = r.ring.to_string();
            e.sample(
                "aledgent_position_difference_ring",
                &[
                    ("asset", p.asset.as_str()),
                    ("direction", r.direction.as_str()),
                    ("ring", ring.as_str()),
                ],
                &r.amount,
            );
        }
    }
}

fn adapter(e: &mut Exposition, a: &AdapterSignals, now: u64) {
    e.gauge(
        "aledgent_adapter_serving",
        "Whether the settlement adapter serves.",
        &[],
        flag(a.serving),
    );
    e.gauge(
        "aledgent_adapter_signals_age_ms",
        "Age of the adapter's last written signals.",
        &[],
        now.saturating_sub(a.at),
    );
    e.gauge(
        "aledgent_observation_cursor_lag",
        "Inbox positions the adapter's cursor is behind the finalized inbox (REQ-SA-7).",
        &[],
        a.lag(),
    );
    e.declare(
        "aledgent_observation_gaps_total",
        "counter",
        "Ranges the adapter was forced to skip, ever (REQ-SA-7).",
    );
    e.sample("aledgent_observation_gaps_total", &[], a.gaps);
    let open = |k: &str| a.alerts.get(k).copied().unwrap_or(0);
    e.gauge(
        "aledgent_observation_chain_mismatches",
        "Open chain mismatches (alert kind `chain`): entries the adapter read that do not lead to the head the layer holds, after a second read (REQ-IN-5).",
        &[],
        open("chain"),
    );
    e.gauge(
        "aledgent_observation_stopped",
        "Open stops of observation that wait for an operator: a range no reader can serve (`unreadable`), or the layer reset under a running adapter (`reset`, until `refound`) (REQ-IN-5).",
        &[],
        open("unreadable") + open("reset"),
    );
    for kind in ["position", "fees"] {
        e.gauge(
            "aledgent_liquidity_alerts",
            "Open liquidity or fee shortfalls, one per position (REQ-SN-2).",
            &[("kind", kind)],
            open(kind),
        );
    }
    let mut kinds: BTreeMap<&str, u64> = ADAPTER_ALERTS.iter().map(|k| (*k, 0)).collect();
    for (kind, n) in &a.alerts {
        kinds.insert(kind.as_str(), *n);
    }
    for (kind, n) in kinds {
        e.gauge(
            "aledgent_adapter_alerts",
            "The adapter's open alerts by kind.",
            &[("kind", kind)],
            n,
        );
    }
    e.gauge(
        "aledgent_check_later_age_ms",
        "How long the oldest check the core has not taken has waited (REQ-RT-1); 0 if none waits.",
        &[],
        a.check_later_since
            .map_or(0, |since| a.at.saturating_sub(since)),
    );
    // One sample per payment, named by its operation. Never an account, nor the transaction or its
    // block: on a public layer they lead to the account that was paid. Whoever answers the page reads
    // them with `aledgent-settle <config> late-payments`.
    e.declare(
        "aledgent_late_payment",
        "gauge",
        "A payment that went out after its withdrawal was released, until a person confirms it (INV-11, REQ-RC-5); none while there is none.",
    );
    for p in &a.late_payments {
        e.sample(
            "aledgent_late_payment",
            &[
                ("operation", p.operation.as_str()),
                ("asset", p.asset.as_str()),
                ("amount", p.amount.as_str()),
            ],
            1,
        );
    }
    for l in &a.lanes {
        let lane = [("lane", l.lane.as_str())];
        e.gauge(
            "aledgent_lane_native",
            "A lane's native balance, in the layer's units: it pays the fees.",
            &lane,
            &l.native,
        );
        e.gauge(
            "aledgent_lane_under_fee_floor",
            "Whether a lane's native balance is under the fee floor (REQ-SN-2).",
            &lane,
            flag(l.under_floor),
        );
    }
    for p in &a.positions {
        e.gauge(
            "aledgent_position",
            "The instance's position per asset, in the layer's units.",
            &[("asset", p.asset.as_str())],
            &p.position,
        );
    }
    position_differences(e, a);
    e.gauge(
        "aledgent_finalized_height",
        "The settlement layer's finalized height, as the adapter read it.",
        &[],
        a.finalized,
    );
    e.gauge(
        "aledgent_best_height",
        "The settlement layer's best height, as the adapter read it.",
        &[],
        a.best.max(a.finalized),
    );
    e.gauge(
        "aledgent_finality_lag_blocks",
        "Blocks the finalized head is behind the best one: finality stalls while blocks come.",
        &[],
        a.finality_lag(),
    );
}

/// Parse a text exposition into samples: `(name, labels, value)`. Only what [`render`] writes:
/// integer values. For the tests and the alert rules' evaluation.
pub fn parse(text: &str) -> Vec<(String, BTreeMap<String, String>, i128)> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let Some((series, value)) = line.rsplit_once(' ') else {
            continue;
        };
        let Ok(value) = value.parse::<i128>() else {
            continue;
        };
        let (name, labels) = match series.split_once('{') {
            None => (series.to_owned(), BTreeMap::new()),
            Some((n, rest)) => {
                let body = rest.trim_end_matches('}');
                let mut labels = BTreeMap::new();
                for pair in body.split("\",") {
                    if let Some((k, v)) = pair.split_once("=\"") {
                        labels.insert(k.to_owned(), v.trim_end_matches('"').to_owned());
                    }
                }
                (n.to_owned(), labels)
            }
        };
        out.push((name, labels, value));
    }
    out
}
