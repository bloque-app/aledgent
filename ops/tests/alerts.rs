// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Alert rules, paging routes and dashboards (`T-018-05`, `NFR-9`, `NFR-11`, `REQ-OP-6`,
//! `AC-C4.1`, `RISK-7`): each signal pushed over its line pages the test route, through the
//! committed rules (`ops/prometheus/rules/aledgent.yml`) and routes
//! (`ops/alertmanager/alertmanager.yml`); a healthy deployment pages no one; the dashboards show
//! every signal, and the Needs-Review queue with its owner and service level.
//!
//! There is no staging environment and no pager here: the rules are evaluated by `ops::alerts`
//! and the `pager` receiver is the test route. The staging run is deferred (NOTES.md).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::Duration;

use core_archive::ArchiveStatus;
use core_archive::archiver::CheckpointAt;
use ingress::clock::Clock as _;
use ingress::query::{
    AuditShipBody, BookSizeBody, HoldRefusalsBody, IncidentCountBody, IssuanceDayBody,
    IssuanceRefusalBody, IssuanceRefusalsBody, NeverSubmittedBody, OpenHoldsBody, SignalsBody,
};
use ops::alerts::{Evaluator, Routing, Rules, TestRoute};
use ops::backup::StoreKind;
use ops::exporter::{Exporter, Fixed, Records, RouterSource};
use ops::kit::{OPS_TOKEN, OpsKit};
use ops::signals::{ANCHORING, AxisSignal, DEFERRED, RELEASE, SIGNALS, Snapshot, parse, render};
use settle::late_payment::LatePayment;
use settle::signals::{AdapterSignals, LaneSignal, PositionSignal, RingSignal};

const NOW: u64 = 1_900_000_000_000;

/// The open holds in the core's signals.
fn open_holds(s: &mut Snapshot) -> &mut OpenHoldsBody {
    s.core.as_mut().unwrap().open_holds.as_mut().unwrap()
}

/// A healthy deployment's snapshot: every signal inside its line.
fn healthy() -> Snapshot {
    Snapshot {
        at: NOW,
        core: Some(SignalsBody {
            now: NOW,
            open: 3,
            oldest_open_age: Some(2_000),
            received: 0,
            review: 0,
            needs_review: 0,
            review_overdue: 0,
            review_most_overdue: 0,
            review_service_level: 3_600_000,
            undelivered: 1,
            oldest_undelivered_age: Some(500),
            tick_age: Some(800),
            oldest_undecided_age: None,
            incidents: vec![IncidentCountBody {
                kind: "audit_gap".into(),
                count: 1,
                latest: NOW - 86_400_000,
            }],
            anchor_lag: Some(1_800_000),
            anchor_in_flight_age: Some(60_000),
            anchor_unanchored_entries: Some(3),
            anchor_incidents: Vec::new(),
            outbound_left_out: Some(0),
            deadline_due_age: Some(0),
            positions_uncounted: Some(0),
            positions_counted: Some(100),
            settlement_differing: 0,
            settlement_comparison_age: Some(1_800_000),
            settlement_compared: Some(100),
            completion_p50: Some(400),
            completion_p99: Some(19_000),
            core_halted: false,
            audit: Some(AuditShipBody {
                unshipped: 3,
                oldest_unshipped_age: Some(400),
                shipped: 10_000,
                store_up: true,
                refused: false,
                backpressure: false,
                max_unshipped: 65_536,
            }),
            vos_unacknowledged: Some(0),
            // Fenced, but well inside `fence_alert_after`.
            writer_fenced_age: Some(299_000),
            code_source_mismatches: Vec::new(),
            book: Some(BookSizeBody {
                records: 600_000,
                leaves: 2_400_000,
                genesis_records: Some(581_404),
            }),
            writer_code: Some(Box::new(ingress::query::WriterCodeBody {
                code: "a0".repeat(32),
                generation: 1,
                upgrade: None,
            })),
            operator_rights: Some(rights([0, 0, 0])),
            issuance_limits_unread: Some(0),
            issuance_founding_unknown: false,
            issuance_day: Some(Box::new([IssuanceDayBody {
                operation: "issue".into(),
                asset: "USD".into(),
                used_percent: 79,
                limit: "1000".into(),
            }])),
            issuance_refusals: Some(Box::new(IssuanceRefusalsBody {
                counted: true,
                open: Some(0),
                oldest: Vec::new(),
            })),
            new_holds_closed: Some(ingress::query::NewHoldsClosedBody::default()),
            open_holds: Some(Box::new(OpenHoldsBody {
                ceiling: 1,
                full: Some(HoldRefusalsBody {
                    refused: 1,
                    last_age: Some(900_000),
                }),
                not_counted: Some(HoldRefusalsBody::default()),
                open: Some(1),
                oldest_age: Some(3_600_000),
                unanswered_age: Some(600_000),
                never_submitted: Vec::new(),
            })),
        }),
        adapter: Some(AdapterSignals {
            at: NOW - 1_000,
            serving: true,
            instance: 1,
            finalized: 120,
            best: 123,
            inbox: 40,
            cursor: 40,
            gaps: 0,
            alerts: BTreeMap::new(),
            check_later_since: None,
            late_payments: Vec::new(),
            lanes: vec![LaneSignal {
                lane: "5e".repeat(32),
                native: "1000000".into(),
                under_floor: false,
            }],
            fee_floor: "100".into(),
            positions: vec![PositionSignal {
                asset: "USD".into(),
                position: "10000000".into(),
                difference: Some("0".into()),
                rings: Vec::new(),
            }],
        }),
        finalized_stall: Some(6_000),
        oldest_uncounted: Some(0),
        oldest_uncompared: Some(0),
        reconciliation: (1..=3)
            .map(|axis| AxisSignal {
                axis,
                last_run: Some(NOW - 3_600_000),
                differences: 0,
                ran: true,
            })
            .collect(),
        suspense: Some(ops::signals::SuspenseSignal {
            nonzero: 1,
            oldest_age: 3_600_000,
        }),
        backups: StoreKind::ALL
            .into_iter()
            .map(|s| (s, NOW - 600_000))
            .collect(),
        drill: Some((NOW - 86_400_000, true)),
        core_archive: Some(Some(ArchiveStatus {
            at: NOW - 500,
            sink: "fs:/archive".into(),
            segments: 40,
            point: None,
            committed_input: 1_000,
            lag_inputs: 3,
            lag_ms: 400,
            pending_bytes: 900,
            failures: 0,
            last_error: None,
            conflict: None,
            checkpoint: Some(CheckpointAt {
                n: 30,
                entries: 700,
                at: NOW - 600_000,
            }),
        })),
        review_owner: "settlement-operations".into(),
    }
}

/// Evaluate `s` twice, `for_ms` apart (every rule's `for` is at most ten minutes), and route
/// what fires: what the pager's test route received, and what went to the dashboard.
fn page(s: &Snapshot) -> (TestRoute, TestRoute) {
    page_with(s, &[])
}

/// Ingress's count of the rights that page, in its own order.
fn rights(grants: [u64; 3]) -> Box<[ingress::query::OperatorRightBody]> {
    ingress::operator_rights::RIGHTS
        .iter()
        .zip(grants)
        .map(|((_, right), grants)| ingress::query::OperatorRightBody {
            right: (*right).to_owned(),
            grants,
        })
        .collect()
}

/// [`page`], with samples of metrics nothing exports yet (`DEFERRED`) beside the snapshot's.
fn page_with(
    s: &Snapshot,
    extra: &[(String, BTreeMap<String, String>, i128)],
) -> (TestRoute, TestRoute) {
    let rules = Rules::committed().unwrap();
    let routing = Routing::committed().unwrap();
    let mut ev = Evaluator::new(rules);
    let mut samples = parse(&render(s));
    samples.extend(extra.iter().cloned());
    ev.step(s.at, &samples);
    let firing = ev.step(s.at + 600_000, &samples);
    let (mut pager, mut dashboard) = (TestRoute::default(), TestRoute::default());
    pager.deliver(&routing, "pager", &firing);
    dashboard.deliver(&routing, "dashboard", &firing);
    (pager, dashboard)
}

/// A healthy deployment pages no one and warns no one.
#[test]
fn nfr_11_a_healthy_deployment_pages_no_one() {
    let (pager, dashboard) = page(&healthy());
    assert!(pager.delivered.is_empty(), "{:#?}", pager.delivered);
    assert!(dashboard.delivered.is_empty(), "{:#?}", dashboard.delivered);
}

/// `NFR-11`, `NFR-9`, `REQ-OP-6`, `RISK-7`: each signal, pushed over its line, pages the test
/// route with its signal and owner.
#[test]
fn nfr_11_each_signal_over_its_line_pages_the_test_route() {
    type Push = fn(&mut Snapshot);
    let cases: &[(&str, &str, Push)] = &[
        ("AledgentOperatorRightGiven", "operator-rights", |s| {
            s.core.as_mut().unwrap().operator_rights = Some(rights([0, 1, 0]));
        }),
        ("AledgentOperatorRightsNotCounted", "operator-rights", |s| {
            s.core.as_mut().unwrap().operator_rights = None;
        }),
        (
            "AledgentOldestNonTerminalOverServiceLevel",
            "oldest-non-terminal",
            |s| s.core.as_mut().unwrap().oldest_open_age = Some(3_600_001),
        ),
        (
            "AledgentReceivedOverDecisionBound",
            "oldest-non-terminal",
            |s| s.core.as_mut().unwrap().oldest_undecided_age = Some(60_001),
        ),
        ("AledgentObservationGap", "observation-completeness", |s| {
            s.adapter.as_mut().unwrap().alerts.insert("gap".into(), 1);
        }),
        ("AledgentDepositUnbacked", "observation-completeness", |s| {
            s.adapter
                .as_mut()
                .unwrap()
                .alerts
                .insert("deposit-unbacked".into(), 1);
        }),
        (
            "AledgentDepositUnverified",
            "observation-completeness",
            |s| {
                s.adapter
                    .as_mut()
                    .unwrap()
                    .alerts
                    .insert("deposit-unverified".into(), 1);
            },
        ),
        (
            "AledgentSettlementChainMismatch",
            "observation-completeness",
            |s| {
                s.adapter.as_mut().unwrap().alerts.insert("chain".into(), 1);
            },
        ),
        (
            "AledgentSettlementCheckLater",
            "observation-completeness",
            |s| {
                s.adapter
                    .as_mut()
                    .unwrap()
                    .alerts
                    .insert("check-later".into(), 1);
            },
        ),
        (
            "AledgentObservationStopped",
            "observation-completeness",
            |s| {
                s.adapter
                    .as_mut()
                    .unwrap()
                    .alerts
                    .insert("unreadable".into(), 1);
            },
        ),
        (
            "AledgentObservationStopped",
            "observation-completeness",
            |s| {
                s.adapter.as_mut().unwrap().alerts.insert("reset".into(), 1);
            },
        ),
        (
            "AledgentSettlementEpochRefused",
            "observation-completeness",
            |s| {
                s.adapter.as_mut().unwrap().alerts.insert("epoch".into(), 1);
            },
        ),
        (
            "AledgentSettlementEpochUnsupported",
            "settlement-adapter",
            |s| {
                s.adapter
                    .as_mut()
                    .unwrap()
                    .alerts
                    .insert("epoch-unsupported".into(), 1);
            },
        ),
        ("AledgentObservationLag", "observation-completeness", |s| {
            s.adapter.as_mut().unwrap().cursor = 0;
            s.adapter.as_mut().unwrap().inbox = 101;
        }),
        (
            "AledgentUndeliveredNotification",
            "undelivered-notifications",
            |s| s.core.as_mut().unwrap().oldest_undelivered_age = Some(900_001),
        ),
        ("AledgentReconciliationDifference", "reconciliation", |s| {
            s.reconciliation[0].differences = 1
        }),
        ("AledgentReconciliationNotRun", "reconciliation", |s| {
            s.reconciliation[2].last_run = None
        }),
        ("AledgentLiquidityShortfall", "liquidity", |s| {
            s.adapter
                .as_mut()
                .unwrap()
                .alerts
                .insert("position".into(), 1);
        }),
        ("AledgentLaneUnderFeeFloor", "liquidity", |s| {
            s.adapter.as_mut().unwrap().lanes[0].under_floor = true
        }),
        // T-018-14: past the idle heartbeat (60 s) and its margin.
        ("AledgentTickerStale", "ticker", |s| {
            s.core.as_mut().unwrap().tick_age = Some(90_001)
        }),
        // REQ-RT-20, T-037-15: a writer fenced past `fence_alert_after` (five minutes).
        ("AledgentWriterFenced", "writer-fence", |s| {
            s.core.as_mut().unwrap().writer_fenced_age = Some(301_000)
        }),
        ("AledgentReviewOverdue", "needs-review", |s| {
            let c = s.core.as_mut().unwrap();
            c.review = 1;
            c.needs_review = 1;
            c.review_overdue = 1;
            c.review_most_overdue = 1;
        }),
        // REQ-SL-4, REQ-OP-6: from the first one.
        ("AledgentOutboundLeftOut", "needs-review", |s| {
            s.core.as_mut().unwrap().outbound_left_out = Some(1)
        }),
        ("AledgentPositionsUncounted", "anchoring", |s| {
            s.oldest_uncounted = Some(60_001)
        }),
        ("AledgentPositionsUncompared", "anchoring", |s| {
            s.oldest_uncompared = Some(43_800_001)
        }),
        ("AledgentSettlementPositionsHigh", "anchoring", |s| {
            s.adapter.as_mut().unwrap().inbox = 130
        }),
        ("AledgentSettlementPositionsAtLimit", "anchoring", |s| {
            s.core.as_mut().unwrap().positions_counted = Some(145)
        }),
        ("AledgentSettlementPositionsNotKnown", "anchoring", |s| {
            s.core.as_mut().unwrap().positions_counted = None
        }),
        ("AledgentDeadlineWaiting", "ticker", |s| {
            s.core.as_mut().unwrap().deadline_due_age = Some(300_001)
        }),
        ("AledgentBlockProductionStalled", "block-production", |s| {
            s.finalized_stall = Some(120_001)
        }),
        ("AledgentSignalsDown", "exporter", |s| s.core = None),
        ("AledgentAdapterSignalsStale", "exporter", |s| {
            s.adapter.as_mut().unwrap().at = NOW - 60_001
        }),
        ("AledgentAuditGap", "audit", |s| {
            s.core.as_mut().unwrap().incidents[0].latest = NOW - 1
        }),
        // NFR-15 (amendment 0007): the 30 s ceiling pages; the 19 s target of `healthy` does not.
        ("AledgentCompletionOverCeiling", "completion", |s| {
            s.core.as_mut().unwrap().completion_p99 = Some(30_001)
        }),
        // REQ-ER-2 (amendment 0006 item 8): an internal fault pages.
        ("AledgentInternalFault", "audit", |s| {
            s.core.as_mut().unwrap().incidents.push(IncidentCountBody {
                kind: "internal_fault".into(),
                count: 1,
                latest: NOW - 1,
            })
        }),
        ("AledgentCoreBackupLate", "backup", |s| {
            s.backups.insert(StoreKind::Core, NOW - 7_200_001);
        }),
        ("AledgentAuditBackupLate", "backup", |s| {
            s.backups.remove(&StoreKind::Audit);
        }),
        ("AledgentIngressBackupLate", "backup", |s| {
            s.backups.insert(StoreKind::Ingress, NOW - 172_800_001);
        }),
        ("AledgentNewHoldsClosed", "new-holds", |s| {
            s.core.as_mut().unwrap().new_holds_closed = Some(ingress::query::NewHoldsClosedBody {
                reserve: false,
                withdraw: true,
            })
        }),
        ("AledgentHoldRefusedAtCeiling", "new-holds", |s| {
            s.core.as_mut().unwrap().open_holds = Some(Box::new(OpenHoldsBody {
                ceiling: 1,
                full: Some(HoldRefusalsBody {
                    refused: 2,
                    last_age: Some(899_999),
                }),
                not_counted: Some(HoldRefusalsBody::default()),
                open: None,
                oldest_age: None,
                unanswered_age: None,
                never_submitted: Vec::new(),
            }))
        }),
        ("AledgentHoldOpenTooLong", "new-holds", |s| {
            open_holds(s).oldest_age = Some(3_600_001)
        }),
        ("AledgentOpenHoldUnanswered", "new-holds", |s| {
            open_holds(s).unanswered_age = Some(600_001)
        }),
        ("AledgentHoldNeverSubmitted", "new-holds", |s| {
            open_holds(s).never_submitted = vec![NeverSubmittedBody::default()]
        }),
        ("AledgentHoldsNeverSubmittedOverLimit", "new-holds", |s| {
            open_holds(s).never_submitted = vec![NeverSubmittedBody::default(); 4]
        }),
        ("AledgentOperationInReview", "new-holds", |s| {
            s.core.as_mut().unwrap().needs_review = 1
        }),
        ("AledgentAdapterBackupLate", "backup", |s| {
            s.backups.insert(StoreKind::Adapter, NOW - 172_800_001);
        }),
        // T-018-13: with postings past the latest checkpoint (`healthy` has three).
        ("AledgentAnchorLag", "anchor-lag", |s| {
            s.core.as_mut().unwrap().anchor_lag = Some(7_200_001)
        }),
        ("AledgentAnchorStuck", "anchor-lag", |s| {
            s.core.as_mut().unwrap().anchor_in_flight_age = Some(3_600_001)
        }),
        ("AledgentAnchorCommitmentMismatch", "anchoring", |s| {
            s.core.as_mut().unwrap().anchor_incidents = vec![IncidentCountBody {
                kind: "commitment_mismatch".into(),
                count: 1,
                latest: 0,
            }]
        }),
        ("AledgentUnknownAnchor", "anchoring", |s| {
            s.core.as_mut().unwrap().anchor_incidents = vec![IncidentCountBody {
                kind: "unknown_anchor".into(),
                count: 1,
                latest: 0,
            }]
        }),
        ("AledgentLayerHoldsMore", "position-difference", |s| {
            ring(s, "more", 1, "1")
        }),
        ("AledgentLayerHoldsLess", "position-difference", |s| {
            ring(s, "less", 1, "1")
        }),
        (
            "AledgentPositionDifferenceNotKnown",
            "position-difference",
            |s| s.adapter.as_mut().unwrap().positions[0].difference = None,
        ),
        ("AledgentSettlementDifference", "reconciliation", |s| {
            s.core.as_mut().unwrap().settlement_differing = 1
        }),
        ("AledgentSuspenseNotReconciled", "suspense", |s| {
            s.suspense = Some(ops::signals::SuspenseSignal {
                nonzero: 1,
                oldest_age: 86_400_001,
            })
        }),
        ("AledgentDrillFailed", "drill", |s| {
            s.drill = Some((NOW, false))
        }),
        // T-018-10: the release's blockers.
        ("AledgentCoreHalted", "core-halt", |s| {
            s.core.as_mut().unwrap().core_halted = true
        }),
        ("AledgentAuditNotShipped", "audit-shipping", |s| {
            s.core.as_mut().unwrap().audit = None
        }),
        ("AledgentAuditShipLag", "audit-shipping", |s| {
            s.core
                .as_mut()
                .unwrap()
                .audit
                .as_mut()
                .unwrap()
                .oldest_unshipped_age = Some(300_001)
        }),
        ("AledgentAuditStoreDown", "audit-shipping", |s| {
            s.core.as_mut().unwrap().audit.as_mut().unwrap().store_up = false
        }),
        ("AledgentAuditStoreRefused", "audit-shipping", |s| {
            s.core.as_mut().unwrap().audit.as_mut().unwrap().refused = true
        }),
        ("AledgentAuditBackpressure", "audit-shipping", |s| {
            s.core
                .as_mut()
                .unwrap()
                .audit
                .as_mut()
                .unwrap()
                .backpressure = true
        }),
        ("AledgentVosAuthorityBacklog", "vos-authority", |s| {
            s.core.as_mut().unwrap().vos_unacknowledged = Some(192)
        }),
        ("AledgentAdapterNotServing", "settlement-adapter", |s| {
            s.adapter.as_mut().unwrap().serving = false
        }),
        // F-027 NOTES decision 52: a runtime the layer has not confirmed.
        (
            "AledgentAdapterRuntimeUnconfirmed",
            "settlement-adapter",
            |s| {
                s.adapter
                    .as_mut()
                    .unwrap()
                    .alerts
                    .insert("runtime".into(), 1);
            },
        ),
        // F-045: a signing key's engine (Vault Transit) not ready.
        ("AledgentAdapterSignerNotReady", "settlement-adapter", |s| {
            s.adapter
                .as_mut()
                .unwrap()
                .alerts
                .insert("signer".into(), 1);
        }),
        ("AledgentFinalityStalled", "settlement-adapter", |s| {
            s.adapter.as_mut().unwrap().best = 141
        }),
        // T-005-15: the Agent core's off-node archive.
        ("AledgentCoreArchiveLag", "backup", |s| {
            if let Some(Some(a)) = s.core_archive.as_mut() {
                a.lag_ms = 300_001;
            }
        }),
        ("AledgentCoreArchiveStale", "backup", |s| {
            s.core_archive = Some(None)
        }),
        ("AledgentCoreArchiveConflict", "backup", |s| {
            if let Some(Some(a)) = s.core_archive.as_mut() {
                a.conflict = Some("not this host's history".into());
            }
        }),
    ];
    // The rules over metrics nothing exports yet, each pushed over its line as a raw sample.
    let deferred: &[(&str, &str, &str, i128)] = &[
        (
            "AledgentCreditLag",
            "partition-lag",
            "aledgent_credit_lag_p99_ms",
            2_001,
        ),
        (
            "AledgentRevocationLag",
            "partition-lag",
            "aledgent_revocation_lag_p99_ms",
            1_001,
        ),
        (
            "AledgentStreamLag",
            "partition-lag",
            "aledgent_stream_lag_ms",
            2_001,
        ),
        (
            "AledgentReplayFenced",
            "partition-lag",
            "aledgent_replay_fenced",
            1,
        ),
        // R-03 (rq-01): a message between Agents its sender did not commit; messages no
        // certificate has covered for over a minute.
        (
            "AledgentR03CheckFailed",
            "message-provenance",
            "aledgent_r03_failing_streams",
            1,
        ),
        (
            "AledgentR03Unverified",
            "message-provenance",
            "aledgent_r03_unverified_age_ms",
            60_001,
        ),
    ];
    for (alert, signal, metric, value) in deferred {
        assert!(DEFERRED.contains(metric), "{metric} is deferred");
        let (pager, _) = page_with(&healthy(), &[((*metric).into(), BTreeMap::new(), *value)]);
        let got: Vec<_> = pager
            .delivered
            .iter()
            .filter(|a| a.alert == *alert)
            .collect();
        assert!(
            !got.is_empty(),
            "{alert} did not page: {:#?}",
            pager.delivered
        );
        for a in got {
            assert_eq!(a.labels.get("signal").map(String::as_str), Some(*signal));
            assert!(a.labels.contains_key("owner"), "{alert} has no owner");
        }
        // Healthy at the line: nothing pages.
        let (pager, _) = page_with(&healthy(), &[((*metric).into(), BTreeMap::new(), 0)]);
        assert!(pager.delivered.is_empty(), "{:#?}", pager.delivered);
    }
    for (alert, signal, push) in cases {
        let mut s = healthy();
        push(&mut s);
        let (pager, _) = page(&s);
        let got: Vec<_> = pager
            .delivered
            .iter()
            .filter(|a| a.alert == *alert)
            .collect();
        assert!(
            !got.is_empty(),
            "{alert} did not page: {:#?}",
            pager.delivered
        );
        for a in got {
            assert_eq!(a.labels.get("signal").map(String::as_str), Some(*signal));
            assert!(a.labels.contains_key("owner"), "{alert} has no owner");
            assert_eq!(a.labels.get("severity").map(String::as_str), Some("page"));
        }
    }
    // Every rule that pages is exercised above, but those with a receiver of their own
    // (`inv_11_a_late_payment_reaches_a_person_and_a_backup_and_names_the_operation`,
    // `inv_11_a_payment_final_after_a_release_on_a_proof_pages_for_a_day`, and the issuance ones
    // in `tests/issuance.rs`).
    let exercised: BTreeSet<&str> = cases
        .iter()
        .map(|(a, _, _)| *a)
        .chain(deferred.iter().map(|(a, _, _, _)| *a))
        .chain([
            "AledgentLatePayment",
            "AledgentPaidAfterProof",
            "AledgentIssuanceDayNearLimit",
            "AledgentIssuanceRefused",
            "AledgentIssuanceRefusalsUnlisted",
            "AledgentIssuanceLimitUnread",
            "AledgentIssuanceNotCounted",
        ])
        .collect();
    for r in &Rules::committed().unwrap().0 {
        let pages = r.labels.get("severity").map(String::as_str) == Some("page");
        if pages {
            assert!(
                exercised.contains(r.alert.as_str()),
                "{} is untested",
                r.alert
            );
        }
    }
    // A condition that clears before its `for` does not page.
    let mut s = healthy();
    s.core.as_mut().unwrap().oldest_open_age = Some(3_600_001);
    let mut ev = Evaluator::new(Rules::committed().unwrap());
    let oldest = |a: &Vec<ops::alerts::Alert>| {
        a.iter()
            .any(|a| a.alert == "AledgentOldestNonTerminalOverServiceLevel")
    };
    assert!(!oldest(&ev.step(NOW, &parse(&render(&s)))));
    assert!(!oldest(
        &ev.step(NOW + 600_000, &parse(&render(&healthy())))
    ));
}

/// `T-018-15`, `REQ-OS-1`: each of the three rights pages at once, by itself, naming the right and no
/// one who holds it. Without a count no right has a series, and ten minutes of that page too.
#[test]
fn t_018_15_each_right_pages_at_once_and_a_missing_count_pages_on_its_own() {
    let at_once =
        |s: &Snapshot| Evaluator::new(Rules::committed().unwrap()).step(s.at, &parse(&render(s)));
    for (i, (_, right)) in ingress::operator_rights::RIGHTS.iter().enumerate() {
        let mut grants = [0; 3];
        grants[i] = 1;
        let mut s = healthy();
        s.core.as_mut().unwrap().operator_rights = Some(rights(grants));
        let firing = at_once(&s);
        assert_eq!(firing.len(), 1, "{right}: {firing:#?}");
        assert_eq!(firing[0].alert, "AledgentOperatorRightGiven");
        assert_eq!(firing[0].labels.get("right").unwrap(), right);
    }
    let mut s = healthy();
    s.core.as_mut().unwrap().operator_rights = None;
    assert!(!render(&s).contains("aledgent_operator_right_grants"));
    assert!(at_once(&s).is_empty());
    let (pager, _) = page(&s);
    assert!(pager.got("AledgentOperatorRightsNotCounted"));
    assert!(!pager.got("AledgentOperatorRightGiven"));
}

/// `T-018-15`: this exporter in front of an ingress that does not count the grants yet (it was put
/// into service first). The reply reads as before, and what comes is the page that says there is no
/// count, after its ten minutes: not a zero, and not silence.
#[test]
fn t_018_15_an_ingress_that_does_not_count_pages_as_no_count() {
    let mut s = healthy();
    let mut reply = serde_json::to_value(s.core.as_ref().unwrap()).unwrap();
    let left_out = reply.as_object_mut().unwrap().remove("operator_rights");
    assert!(left_out.is_some());
    s.core = Some(serde_json::from_value(reply).unwrap());
    assert!(!render(&s).contains("aledgent_operator_right_grants"));
    let mut ev = Evaluator::new(Rules::committed().unwrap());
    assert!(ev.step(NOW, &parse(&render(&s))).is_empty());
    assert!(ev.step(NOW + 599_000, &parse(&render(&s))).is_empty());
    let firing = ev.step(NOW + 600_000, &parse(&render(&s)));
    assert_eq!(firing.len(), 1, "{firing:#?}");
    assert_eq!(firing[0].alert, "AledgentOperatorRightsNotCounted");
}

/// `T-018-13`, `AC-J1.1`, `NFR-11`: the anchor lag of a book with nothing new to anchor grows, since
/// the cadence makes no checkpoint without a new posting, and pages no one; the same lag with
/// postings waiting past the latest checkpoint pages once it has held ten minutes; a core that does
/// not report the postings (an older core host) exports no series, and the rule does not fire.
#[test]
fn t_018_13_anchor_lag_pages_only_while_postings_wait_past_the_latest_checkpoint() {
    let with = |lag: u64, unanchored: Option<u64>| {
        let mut s = healthy();
        let c = s.core.as_mut().unwrap();
        c.anchor_lag = Some(lag);
        c.anchor_unanchored_entries = unanchored;
        s
    };
    let lag = |s: &Snapshot| page(s).0.got("AledgentAnchorLag");
    // A quiet book: days since the newest Final checkpoint, and nothing past it.
    let quiet = with(3 * 86_400_000, Some(0));
    assert!(!lag(&quiet));
    let (pager, dashboard) = page(&quiet);
    assert!(pager.delivered.is_empty(), "{:#?}", pager.delivered);
    assert!(dashboard.delivered.is_empty(), "{:#?}", dashboard.delivered);
    // Postings past it, and the lag over twice the cadence: it pages.
    assert!(lag(&with(7_200_001, Some(1))));
    // Postings past it, the lag inside its line: nothing.
    assert!(!lag(&with(7_200_000, Some(1))));
    // An older core: no series, and so no page, whatever the lag.
    let older = with(3 * 86_400_000, None);
    assert!(
        !parse(&render(&older))
            .iter()
            .any(|(n, _, _)| n == "aledgent_anchor_unanchored_entries")
    );
    assert!(!lag(&older));
    // The first posting after a quiet spell: the tick takes its checkpoint within seconds, the
    // lag drops, and the rule's `for` has not run out.
    let mut ev = Evaluator::new(Rules::committed().unwrap());
    let fired = |a: &Vec<ops::alerts::Alert>| a.iter().any(|a| a.alert == "AledgentAnchorLag");
    assert!(!fired(
        &ev.step(NOW, &parse(&render(&with(3 * 86_400_000, Some(1)))))
    ));
    assert!(!fired(
        &ev.step(NOW + 5_000, &parse(&render(&with(5_000, Some(0)))))
    ));
    assert!(!fired(
        &ev.step(NOW + 600_000, &parse(&render(&with(600_000, Some(0)))))
    ));
}

/// `T-018-14`, `DEC-6`, `RISK-7`: an idle book's ticker logs a tick once per heartbeat (60 s by
/// default), so its tick age reaches about a minute and pages no one; ninety seconds without a tick
/// does.
#[test]
fn t_018_14_an_idle_ticker_at_its_heartbeat_pages_no_one() {
    let at = |age: u64| {
        let mut s = healthy();
        s.core.as_mut().unwrap().tick_age = Some(age);
        page(&s).0.got("AledgentTickerStale")
    };
    for idle in [30_001, 60_000, 61_500, 90_000] {
        assert!(!at(idle), "{idle} ms is the heartbeat's");
    }
    assert!(at(90_001));
}

/// `AC-C4.1`, `REQ-OP-6`: over a running deployment, a reservation left past its deadline and its
/// service level joins the review queue, and the exporter's scrape pages its owner through the
/// test route.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ac_c4_1_a_reservation_past_its_deadline_pages_the_queue_owner() {
    let tmp = tempfile::tempdir().unwrap();
    let k: OpsKit<ingress::store::mem::MemStore, settle::store::mem::MemStore> = OpsKit::start(
        ingress::store::mem::MemStore::new(Duration::from_millis(50)),
        settle::store::mem::MemStore::new(),
        &tmp.path().join("audit"),
        &tmp.path().join("book"),
    )
    .await;
    let b = k.parties[1].clone();
    let (s, v) =
        k.d.call_decided(
            "POST",
            "/v1/reservations",
            Some(&b.token),
            &[("client-key", "left")],
            Some(serde_json::json!({ "payer": b.account, "asset": "USD", "amount": "5" })),
        )
        .await;
    assert_eq!(s.as_u16(), 200, "{v}");
    // Past its deadline (ten minutes) and its service level (one hour).
    k.d.clock.advance(600_000 + 3_600_000 + 1_000);
    k.tick_to_now().await;
    assert!(k.d.quiesce(ops::kit::PATIENCE).await);
    let adapter = k.adapter.signals(k.d.clock.now()).await.unwrap();
    let exporter = Exporter::new(
        RouterSource::new(k.d.router.clone(), OPS_TOKEN),
        Fixed(Mutex::new(Some(adapter))),
        Records::default(),
        "settlement-operations",
        ops::kit::PATIENCE,
    );
    let now = k.d.clock.now();
    let samples = parse(&exporter.scrape(now).await);
    let mut ev = Evaluator::new(Rules::committed().unwrap());
    ev.step(now, &samples);
    let firing = ev.step(now + 600_000, &samples);
    let mut pager = TestRoute::default();
    pager.deliver(&Routing::committed().unwrap(), "pager", &firing);
    let review: Vec<_> = pager
        .delivered
        .iter()
        .filter(|a| a.alert == "AledgentReviewOverdue")
        .collect();
    assert_eq!(review.len(), 1, "{:#?}", pager.delivered);
    assert_eq!(
        review[0].labels.get("owner").map(String::as_str),
        Some("settlement-operations")
    );
    assert!(pager.got("AledgentOldestNonTerminalOverServiceLevel"));
    let sl = samples
        .iter()
        .find(|(n, _, _)| n == "aledgent_review_service_level_ms")
        .map(|(_, _, v)| *v);
    assert_eq!(sl, Some(3_600_000));
}

/// The dashboards show every signal, and name no metric nothing exports (but the deferred anchor
/// lag); the Needs-Review queue has its panel, with its owner and service level.
#[test]
fn req_op_6_the_dashboards_show_every_signal_and_the_review_queue() {
    let dash: serde_json::Value = serde_json::from_str(include_str!(
        "../grafana/dashboards/aledgent-operations.json"
    ))
    .unwrap();
    let mut exprs = Vec::new();
    for p in dash["panels"].as_array().unwrap() {
        for t in p["targets"].as_array().unwrap() {
            exprs.push((
                p["title"].as_str().unwrap().to_owned(),
                t["expr"].as_str().unwrap().to_owned(),
            ));
        }
    }
    let metric = |e: &str| e.split(['{', ' ']).next().unwrap_or_default().to_owned();
    let shown: BTreeSet<String> = exprs.iter().map(|(_, e)| metric(e)).collect();
    for (signal, metrics) in SIGNALS.iter().chain(ANCHORING).chain(RELEASE) {
        for m in *metrics {
            assert!(shown.contains(*m), "{signal}: {m} has no panel");
        }
    }
    // A late payment is exported while it is open, one sample each; so is a refusal. A withdrawal
    // that was never submitted has its own signal, and a healthy deployment has none of the three.
    let mut with_all = with_late_payments(&["a"]);
    let refusals = with_all.core.as_mut().unwrap().issuance_refusals.as_mut();
    refusals.unwrap().oldest = vec![IssuanceRefusalBody {
        refusal: 1,
        operation: "issue".into(),
        asset: "USD".into(),
        amount: "40".into(),
        code: "ERR-BoundExceeded".into(),
    }];
    open_holds(&mut with_all).never_submitted = vec![NeverSubmittedBody::default()];
    ring(&mut with_all, "more", 1, "1");
    let exported: BTreeSet<String> = parse(&render(&with_all))
        .into_iter()
        .map(|(n, _, _)| n)
        .collect();
    for m in &shown {
        assert!(
            exported.contains(m) || DEFERRED.contains(&m.as_str()),
            "{m} is on a dashboard and not exported"
        );
    }
    for r in &Rules::committed().unwrap().0 {
        for m in r.expr.metrics() {
            assert!(
                exported.contains(m) || DEFERRED.contains(&m),
                "{}: {m} is not exported",
                r.alert
            );
        }
    }
    let queue = dash["panels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["title"].as_str().unwrap().contains("Needs-Review"))
        .unwrap();
    let text = queue.to_string();
    assert!(text.contains("owner") && text.contains("aledgent_review_service_level_ms"));
}

/// A ring of the first position's difference that shows, over the one before it.
fn ring(s: &mut Snapshot, direction: &str, ring: u64, amount: &str) {
    s.adapter.as_mut().unwrap().positions[0].rings = vec![RingSignal {
        direction: direction.to_owned(),
        ring,
        amount: amount.to_owned(),
    }];
}

/// `REQ-PR-5`, `AC-J3.2`: each ring of the difference pages at once as an alert of its own, grouped
/// by its number, and says which way the layer moved; the figure keeps its sign; and one that is
/// not known is no zero, and pages after ten minutes.
#[test]
fn req_pr_5_each_ring_of_a_difference_is_a_page_that_says_which_way() {
    let mut ev = Evaluator::new(Rules::committed().unwrap());
    let mut s = healthy();
    let mut pages = Vec::new();
    for (direction, n, amount, difference) in [
        ("more", 1, "1", "1"),
        ("more", 2, "5001", "5001"),
        ("less", 1, "1", "5000"),
        ("less", 2, "5040", "-40"),
    ] {
        ring(&mut s, direction, n, amount);
        s.adapter.as_mut().unwrap().positions[0].difference = Some(difference.into());
        let samples = parse(&render(&s));
        let figure = samples
            .iter()
            .find(|(m, _, _)| m == "aledgent_position_difference");
        assert_eq!(figure.unwrap().2, difference.parse::<i128>().unwrap());
        let firing = ev.step(s.at, &samples);
        assert_eq!(firing.len(), 1, "at once, and nothing else: {firing:#?}");
        let mut pager = TestRoute::default();
        pager.deliver(&Routing::committed().unwrap(), "pager", &firing);
        let a = pager.delivered.remove(0);
        pages.push((a.alert, a.labels["asset"].clone(), a.labels["ring"].clone()));
    }
    let page = |a: &str, n: &str| (a.to_owned(), "USD".to_owned(), n.to_owned());
    assert_eq!(
        pages,
        [
            page("AledgentLayerHoldsMore", "1"),
            page("AledgentLayerHoldsMore", "2"),
            page("AledgentLayerHoldsLess", "1"),
            page("AledgentLayerHoldsLess", "2"),
        ]
    );

    let rules = Rules::committed().unwrap();
    for (alert, word) in [
        ("AledgentLayerHoldsMore", "MORE on the settlement layer"),
        ("AledgentLayerHoldsLess", "LESS on the settlement layer"),
    ] {
        let summary = &rules.get(alert).unwrap().annotations["summary"];
        assert!(summary.starts_with(word), "{summary}");
        assert!(summary.contains("{{ $value }}") && summary.contains("{{ $labels.asset }}"));
    }
    let raw: serde_yaml::Value = serde_yaml::from_str(ops::alerts::ROUTES).unwrap();
    let routes = raw["route"]["routes"].as_sequence().unwrap();
    let node = routes
        .iter()
        .find(|r| {
            let m = r["matchers"].as_sequence().unwrap();
            m.iter()
                .any(|m| m.as_str() == Some("signal=\"position-difference\""))
        })
        .unwrap();
    assert_eq!(node["group_wait"].as_str(), Some("0s"));
    let grouped = node["group_by"].as_sequence().unwrap();
    assert!(grouped.iter().any(|g| g.as_str() == Some("ring")));

    let mut s = healthy();
    s.adapter.as_mut().unwrap().positions[0].difference = None;
    let samples = parse(&render(&s));
    assert!(
        !samples
            .iter()
            .any(|(m, _, _)| m == "aledgent_position_difference")
    );
    assert!(ev.step(s.at, &samples).is_empty());
    let firing = ev.step(s.at + 600_000, &samples);
    assert_eq!(firing.len(), 1, "{firing:#?}");
    assert_eq!(firing[0].alert, "AledgentPositionDifferenceNotKnown");
}

/// [`healthy`], with a late payment open for each of `operations`.
fn with_late_payments(operations: &[&str]) -> Snapshot {
    let mut s = healthy();
    let a = s.adapter.as_mut().unwrap();
    a.alerts
        .insert("late-payment".into(), operations.len() as u64);
    a.late_payments = operations
        .iter()
        .map(|op| LatePayment {
            operation: (*op).to_owned(),
            state: "Released".into(),
            asset: "USD".into(),
            amount: "40".into(),
            transaction: "ab".repeat(32),
            block: 118,
            position: 39,
        })
        .collect();
    s
}

/// `INV-11`, `REQ-RC-5`: a payment that went out after its release pages at once, on a route of
/// its own that reaches the pager, a named person and a backup, and repeats every fifteen minutes
/// until a person confirms it. Each payment is an alert of its own that names the operation, the
/// asset and the amount; its summary says which command shows what to check on the layer.
#[test]
fn inv_11_a_late_payment_reaches_a_person_and_a_backup_and_names_the_operation() {
    let evaluate = |s: &Snapshot| {
        let mut ev = Evaluator::new(Rules::committed().unwrap());
        ev.step(s.at, &parse(&render(s)))
    };
    assert!(evaluate(&healthy()).is_empty());
    let firing = evaluate(&with_late_payments(&["did:op:1", "did:op:2"]));
    let mut route = TestRoute::default();
    route.deliver(&Routing::committed().unwrap(), "late-payment", &firing);
    assert_eq!(route.delivered.len(), 2, "at once, one each: {firing:#?}");
    assert_eq!(firing.len(), 2, "and nothing else: {firing:#?}");
    for (a, op) in route.delivered.iter().zip(["did:op:1", "did:op:2"]) {
        let label = |k: &str| a.labels.get(k).map(String::as_str);
        assert_eq!(a.alert, "AledgentLatePayment");
        assert_eq!(label("severity"), Some("page"));
        assert_eq!(label("operation"), Some(op));
        assert_eq!((label("asset"), label("amount")), (Some("USD"), Some("40")));
    }

    let rules = Rules::committed().unwrap();
    let rule = rules.get("AledgentLatePayment").unwrap();
    let summary = &rule.annotations["summary"];
    for named in ["operation", "asset", "amount"] {
        assert!(
            summary.contains(&format!("{{{{ $labels.{named} }}}}")),
            "{named}: {summary}"
        );
    }
    assert!(summary.contains("aledgent-settle <config> late-payments"));

    let raw: serde_yaml::Value = serde_yaml::from_str(ops::alerts::ROUTES).unwrap();
    let find = |list: &serde_yaml::Value, key: &str| {
        let all = list.as_sequence().unwrap().clone();
        all.into_iter()
            .find(|x| x[key].as_str() == Some("late-payment"))
            .unwrap()
    };
    let node = find(&raw["route"]["routes"], "receiver");
    assert_eq!(node["group_wait"].as_str(), Some("0s"));
    assert_eq!(node["repeat_interval"].as_str(), Some("15m"));
    let grouped = node["group_by"].as_sequence().unwrap();
    assert!(grouped.iter().any(|g| g.as_str() == Some("operation")));
    let receiver = find(&raw["receivers"], "name");
    let hooks = receiver["webhook_configs"].as_sequence().unwrap();
    let files: Vec<&str> = hooks
        .iter()
        .map(|h| h["url_file"].as_str().unwrap())
        .collect();
    assert_eq!(
        files,
        [
            "/etc/alertmanager/secrets/pager-url",
            "/etc/alertmanager/secrets/late-payment-person-url",
            "/etc/alertmanager/secrets/late-payment-backup-url",
        ]
    );
    // Signals that cannot be read for a moment are not a confirmation: no one is told "resolved".
    for h in hooks {
        assert_eq!(h["send_resolved"].as_bool(), Some(false));
    }
}

/// `INV-11`, `REQ-PV-5`: neither the transaction of a late payment nor its block leaves in the
/// metric, the alert, its labels or its text, whatever they are. On a public layer they lead to the
/// account that was paid; the person who answers reads them with `late-payments`.
#[test]
fn inv_11_a_late_payment_page_names_neither_the_transaction_nor_its_block() {
    let mut s = with_late_payments(&["did:op:1"]);
    let p = &mut s.adapter.as_mut().unwrap().late_payments[0];
    p.transaction = "c4".repeat(32);
    p.block = 987_654_321;
    p.position = 876_543_219;
    let text = render(&s);
    let hidden = ["c4".repeat(32), "987654321".into(), "876543219".into()];
    for h in &hidden {
        assert!(!text.contains(h.as_str()), "{h} is exported");
    }
    let labels: Vec<BTreeSet<String>> = parse(&text)
        .into_iter()
        .filter(|(n, _, _)| n == "aledgent_late_payment")
        .map(|(_, l, _)| l.into_keys().collect())
        .collect();
    let only = ["amount", "asset", "operation"].map(str::to_owned);
    assert_eq!(labels, [BTreeSet::from(only)]);

    let firing = Evaluator::new(Rules::committed().unwrap()).step(s.at, &parse(&text));
    assert_eq!(firing.len(), 1);
    let alert = format!("{:?}", firing[0]);
    for h in &hidden {
        assert!(!alert.contains(h.as_str()), "{h} is in the alert");
    }
    let rules = Rules::committed().unwrap();
    for (name, text) in &rules.get("AledgentLatePayment").unwrap().annotations {
        for label in ["transaction", "block"] {
            assert!(
                !text.contains(&format!("$labels.{label}")),
                "{name} names the {label}"
            );
        }
    }
    let dashboards = include_str!("../grafana/dashboards/aledgent-operations.json");
    assert!(!dashboards.contains("{{transaction}}") && !dashboards.contains("{{block}}"));
}

/// `INV-11`, `REQ-RC-5`: a payment that became final after its withdrawal was released on a proof
/// pages at once, for a day after the latest, on the late payments' route: the pager, a named
/// person and a backup. Its labels and text carry the incident's kind and nothing of the payment.
#[test]
fn inv_11_a_payment_final_after_a_release_on_a_proof_pages_for_a_day() {
    const DAY: u64 = 86_400_000;
    let alert = "AledgentPaidAfterProof";
    let fired = |incident: Option<(&str, u64)>| {
        let mut s = healthy();
        if let Some((kind, age)) = incident {
            s.core.as_mut().unwrap().incidents.push(IncidentCountBody {
                kind: kind.into(),
                count: 1,
                latest: NOW - age,
            });
        }
        let mut ev = Evaluator::new(Rules::committed().unwrap());
        let mut firing = ev.step(s.at, &parse(&render(&s)));
        firing.retain(|a| a.alert == alert);
        firing
    };
    assert!(fired(None).is_empty());
    assert!(fired(Some(("another_kind", 0))).is_empty());
    assert!(fired(Some(("paid_after_proof", DAY))).is_empty());
    assert_eq!(fired(Some(("paid_after_proof", DAY - 1))).len(), 1);
    let now = fired(Some(("paid_after_proof", 0)));
    assert_eq!(now.len(), 1, "at once: {now:#?}");
    let labels: Vec<(&str, &str)> = now[0]
        .labels
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .filter(|(k, _)| *k != "alertname")
        .collect();
    assert_eq!(
        labels,
        [
            ("kind", "paid_after_proof"),
            ("owner", "settlement-operations"),
            ("severity", "page"),
            ("signal", "late-payment"),
        ]
    );
    let rules = Rules::committed().unwrap();
    let rule = rules.get(alert).unwrap();
    for (name, text) in &rule.annotations {
        assert!(!text.contains('$'), "{name} takes from the sample: {text}");
    }
    // The route of the late payments, whose receiver, repeat and hooks are checked above.
    let mut route = TestRoute::default();
    route.deliver(&Routing::committed().unwrap(), "late-payment", &now);
    assert!(route.got(alert), "{:#?}", route.delivered);
}

/// R-03 (owner ruling `rq-01`, 2026-10-05): a failed check of a message between the book's Agents
/// pages security at once, through its own route; so do messages left unverified, after five
/// minutes over a minute. Report mode never refuses a message, so the page is the control.
#[test]
fn req_rt_13_a_failed_r03_check_pages_security_at_once() {
    let rules = Rules::committed().unwrap();
    for alert in ["AledgentR03CheckFailed", "AledgentR03Unverified"] {
        let r = rules
            .get(alert)
            .unwrap_or_else(|| panic!("{alert} is committed"));
        assert_eq!(r.labels.get("severity").map(String::as_str), Some("page"));
        assert_eq!(r.labels.get("owner").map(String::as_str), Some("security"));
    }
    let failed = rules.get("AledgentR03CheckFailed").unwrap();
    assert_eq!(failed.expr.metric, "aledgent_r03_failing_streams");
    assert_eq!(failed.for_ms, 0, "at once");
    let routing = Routing::committed().unwrap();
    let mut labels = BTreeMap::new();
    labels.insert("severity".to_owned(), "page".to_owned());
    labels.insert("signal".to_owned(), "message-provenance".to_owned());
    labels.insert("owner".to_owned(), "security".to_owned());
    assert_eq!(routing.receiver(&labels), "pager");
}

/// `T-018-10`: the release's alerts each link a runbook under `ops/runbooks/release/` that
/// exists; the book's halt and the audit trail's shipping reach the pager at once, through their
/// own routes; a warning of the Authority backlog reaches the dashboard only.
#[test]
fn t_018_10_release_alerts_link_their_runbooks_and_route_to_the_pager() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let signals: BTreeSet<&str> = RELEASE.iter().map(|(s, _)| *s).collect();
    let rules = Rules::committed().unwrap();
    let mut release = 0;
    for r in &rules.0 {
        let Some(signal) = r.labels.get("signal") else {
            continue;
        };
        if !signals.contains(signal.as_str()) {
            continue;
        }
        release += 1;
        let runbook = r
            .annotations
            .get("runbook")
            .unwrap_or_else(|| panic!("{} has no runbook", r.alert));
        assert!(
            runbook.starts_with("ops/runbooks/release/") && root.join(runbook).is_file(),
            "{}: {runbook}",
            r.alert
        );
    }
    assert_eq!(release, 38, "the release alerts");
    let routing = Routing::committed().unwrap();
    let mut labels = BTreeMap::new();
    labels.insert("severity".to_owned(), "page".to_owned());
    for signal in [
        "core-halt",
        "audit-shipping",
        "partition-lag",
        "message-provenance",
        "operator-rights",
        "new-holds",
    ] {
        labels.insert("signal".to_owned(), signal.to_owned());
        assert_eq!(routing.receiver(&labels), "pager", "{signal}");
    }
    labels.insert("severity".to_owned(), "warning".to_owned());
    labels.insert("signal".to_owned(), "vos-authority".to_owned());
    assert_eq!(routing.receiver(&labels), "dashboard");
    // A warning over its line reaches the dashboard and pages no one.
    let mut s = healthy();
    s.core.as_mut().unwrap().vos_unacknowledged = Some(1);
    let (pager, dashboard) = page(&s);
    assert!(pager.delivered.is_empty(), "{:#?}", pager.delivered);
    assert!(dashboard.got("AledgentVosAuthorityUnacknowledged"));
    // Amendment 0041: a reset the core cannot take yet holds the adapter, so withdrawals are
    // refused: it pages (the delta review's finding 5).
    let mut s = healthy();
    s.adapter
        .as_mut()
        .unwrap()
        .alerts
        .insert("epoch-unsupported".into(), 1);
    let (pager, _) = page(&s);
    assert!(
        pager.got("AledgentSettlementEpochUnsupported"),
        "{:#?}",
        pager.delivered
    );
}

/// `T-005-15`, `NFR-4`: the exporter reads the Agent core's archiver status; the core's backup is
/// the archive, as old as its lag; an unreadable status pages as stale; a checkpoint two hours old
/// warns on the dashboard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t_005_15_the_archive_is_the_agent_cores_backup_and_its_lag_is_exported() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("archive.status.json");
    let mut status = match healthy().core_archive {
        Some(Some(a)) => a,
        _ => unreachable!(),
    };
    status.point = Some(core_archive::record::Point {
        inputs: 997,
        entries: 900,
        log_head: "00".into(),
        kernel_root: String::new(),
        service_root: String::new(),
        audit: String::new(),
        at: NOW - 900,
        archive_bytes: 1,
        replies_bytes: 1,
    });
    std::fs::write(&path, serde_json::to_vec(&status).unwrap()).unwrap();
    let exporter = |records: Records| {
        Exporter::new(
            Fixed(Mutex::new(None::<SignalsBody>)),
            Fixed(Mutex::new(None::<AdapterSignals>)),
            records,
            "settlement-operations",
            Duration::from_millis(100),
        )
    };
    let e = exporter(Records {
        core_archive: Some(path.clone()),
        ..Records::default()
    });
    let s = e.collect(NOW).await;
    assert_eq!(s.backups.get(&StoreKind::Core), Some(&(NOW - 500 - 400)));
    let metric = |s: &Snapshot, name: &str| {
        parse(&render(s))
            .into_iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, _, v)| v)
    };
    assert_eq!(metric(&s, "aledgent_archive_lag_ms"), Some(400));
    assert_eq!(metric(&s, "aledgent_archive_lag_inputs"), Some(3));
    assert_eq!(metric(&s, "aledgent_archive_conflict"), Some(0));
    assert_eq!(metric(&s, "aledgent_archive_status_age_ms"), Some(500));
    // Configured and unreadable: as old as the epoch.
    let e = exporter(Records {
        core_archive: Some(tmp.path().join("absent.json")),
        ..Records::default()
    });
    let s = e.collect(NOW).await;
    assert_eq!(s.core_archive, Some(None));
    assert_eq!(
        metric(&s, "aledgent_archive_status_age_ms"),
        Some(i128::from(NOW))
    );
    assert_eq!(metric(&s, "aledgent_archive_lag_ms"), None);
    // An old checkpoint warns, and pages no one.
    let mut old = healthy();
    if let Some(Some(a)) = old.core_archive.as_mut() {
        a.checkpoint = None;
    }
    let (pager, dashboard) = page(&old);
    assert!(pager.delivered.is_empty(), "{:#?}", pager.delivered);
    assert!(dashboard.got("AledgentCoreCheckpointLate"));
}

/// The core's signals, changed between readings.
struct Shared(std::sync::Arc<Mutex<SignalsBody>>);

impl ops::exporter::CoreSource for Shared {
    async fn signals(&self) -> Result<SignalsBody, String> {
        Ok(self.0.lock().unwrap().clone())
    }
}

/// `REQ-PR-5`: positions arrive for five minutes as fast as the book counts them, never fewer than
/// nine waiting, and then stop for the twelve hours a comparison may wait. Where a comparison follows
/// them nothing pages; where none is made, the one page is the comparison's, past twelve hours and ten
/// minutes, and it ends with the comparison.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_a_long_run_with_no_comparison_pages_after_twelve_hours_and_nothing_else_does() {
    const EVERY: u64 = 10_000;
    const FINAL: u64 = 80;
    const TWELVE_HOURS: u64 = 12 * 60 * 60 * 1_000;
    // Five minutes of arrivals, and then a look every ten minutes until one past the line.
    let looks: Vec<(u64, u64)> = (0..=30)
        .map(|i| (EVERY * i, i))
        .chain((1..=74).map(|i| (300_000 + 600_000 * i, 31)))
        .collect();
    let over = looks.len() - 1;
    let mut pages: Vec<Vec<(u64, std::collections::BTreeSet<String>)>> = Vec::new();
    for compares in [true, false] {
        let body = std::sync::Arc::new(Mutex::new(healthy().core.unwrap()));
        let exporter = Exporter::new(
            Shared(body.clone()),
            Fixed(Mutex::new(None::<AdapterSignals>)),
            Records::default(),
            "settlement-operations",
            Duration::from_millis(100),
        );
        let mut ev = Evaluator::new(Rules::committed().unwrap());
        let mut run = Vec::new();
        for (n, (ms, i)) in looks.iter().enumerate() {
            let end = 100 + FINAL * i;
            let waiting = if *i == 31 { 0 } else { 9 };
            {
                let mut b = body.lock().unwrap();
                b.positions_counted = Some(end - waiting);
                b.positions_uncounted = Some(waiting);
                b.settlement_compared = Some(if compares || n == over {
                    end - waiting
                } else {
                    91
                });
            }
            let at = NOW + ms;
            let fired = ev.step(at, &parse(&exporter.scrape(at).await));
            run.push((*ms, fired.iter().map(|a| a.alert.clone()).collect()));
        }
        pages.push(run);
    }
    let last = looks[over].0;
    let mut paged = 0;
    for ((ms, with), (_, without)) in pages[0].iter().zip(&pages[1]) {
        let more: Vec<_> = without.difference(with).map(String::as_str).collect();
        let due = *ms > TWELVE_HOURS + 600_000 && *ms < last;
        let expected: &[&str] = if due {
            &["AledgentPositionsUncompared"]
        } else {
            &[]
        };
        paged += usize::from(due);
        assert_eq!(more, expected, "after {ms} ms");
        assert_eq!(with.difference(without).count(), 0, "after {ms} ms");
        assert!(!with.iter().any(|a| a.starts_with("AledgentPositions")));
    }
    assert!(paged > 0, "the line was reached");
}

/// `REQ-PR-5`: a core that does not report how far its count or its comparison reached gives no age,
/// and never a zero that would read as "none waits". Neither alert can fire then, however many wait,
/// so they say something only once the core that reports both is running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn req_pr_5_a_core_that_does_not_report_its_count_shows_no_age_and_not_a_zero() {
    const AGES: [&str; 2] = [
        "aledgent_positions_oldest_uncounted_age_ms",
        "aledgent_positions_oldest_uncompared_age_ms",
    ];
    for reports in [false, true] {
        let mut body = healthy().core.unwrap();
        body.positions_uncounted = Some(17);
        body.positions_counted = reports.then_some(100);
        body.settlement_compared = reports.then_some(100);
        let exporter = Exporter::new(
            Fixed(Mutex::new(Some(body))),
            Fixed(Mutex::new(None::<AdapterSignals>)),
            Records::default(),
            "settlement-operations",
            Duration::from_millis(100),
        );
        let mut ev = Evaluator::new(Rules::committed().unwrap());
        let mut fired = std::collections::BTreeSet::new();
        // A quarter of an hour, and then a look past twelve hours and ten minutes.
        for ms in (0..=90u64).map(|i| 10_000 * i).chain([43_800_001]) {
            let at = NOW + ms;
            let page = exporter.scrape(at).await;
            for age in AGES {
                assert_eq!(page.contains(age), reports, "{age}");
            }
            let now = ev.step(at, &parse(&page));
            fired.extend(
                now.iter()
                    .map(|a| a.alert.clone())
                    .filter(|a| a.starts_with("AledgentPositions")),
            );
        }
        let expected: &[&str] = if reports {
            &["AledgentPositionsUncompared", "AledgentPositionsUncounted"]
        } else {
            &[]
        };
        assert_eq!(fired.iter().collect::<Vec<_>>(), expected);
    }
}

/// The settlement layer's positions as `s` exports them: the figure, if there is one, and whether
/// both sources report it.
fn positions(s: &Snapshot) -> (Option<i128>, i128) {
    let samples = parse(&render(s));
    let of = |name: &str| {
        samples
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, _, v)| *v)
    };
    (
        of("aledgent_settlement_positions"),
        of("aledgent_settlement_positions_known").unwrap(),
    )
}

/// The alerts on the number of positions that page for `s`.
fn position_pages(s: &Snapshot) -> Vec<&'static str> {
    let (pager, _) = page(s);
    [
        "AledgentSettlementPositionsHigh",
        "AledgentSettlementPositionsAtLimit",
        "AledgentSettlementPositionsNotKnown",
    ]
    .into_iter()
    .filter(|a| pager.got(a))
    .collect()
}

/// `REQ-SL-4`, `REQ-RT-1`: the book's size pages twice before the limit of what one input reads,
/// at 130 and at 145, whichever of the two sources reaches the line first.
#[test]
fn req_sl_4_the_books_size_pages_twice_before_its_limit() {
    const HIGH: &str = "AledgentSettlementPositionsHigh";
    const LIMIT: &str = "AledgentSettlementPositionsAtLimit";
    const { assert!(145 < ledger_core::settlement::MAX_CHOSEN_BOOK_POSITIONS) };
    for (n, expected) in [
        (129, vec![]),
        (130, vec![HIGH]),
        (144, vec![HIGH]),
        (145, vec![HIGH, LIMIT]),
        (151, vec![HIGH, LIMIT]),
    ] {
        // Counted by the book, held and not counted yet, and in the layer's inbox alone.
        for (counted, waiting, inbox) in [(n, 0, 1), (n - 20, 20, 1), (1, 0, n)] {
            let mut s = healthy();
            let c = s.core.as_mut().unwrap();
            c.positions_counted = Some(counted);
            c.positions_uncounted = Some(waiting);
            s.adapter.as_mut().unwrap().inbox = inbox;
            assert_eq!(positions(&s), (Some(i128::from(n)), 1));
            assert_eq!(position_pages(&s), expected, "{counted} {waiting} {inbox}");
        }
    }
}

/// `REQ-SL-4`: with a source missing the figure is the other's, with none there is no figure and
/// never a zero, and either way somebody is told that it is not known.
#[test]
fn req_sl_4_a_missing_book_size_is_no_zero_and_pages_on_its_own() {
    type Lose = fn(&mut Snapshot);
    let cases: [(&str, Lose, Option<i128>); 6] = [
        // An older ingress or core: no count.
        (
            "no count",
            |s| s.core.as_mut().unwrap().positions_counted = None,
            Some(40),
        ),
        ("no core", |s| s.core = None, Some(40)),
        ("no adapter", |s| s.adapter = None, Some(100)),
        // The adapter did not find its instance.
        (
            "an empty inbox",
            |s| s.adapter.as_mut().unwrap().inbox = 0,
            Some(100),
        ),
        (
            "neither",
            |s| {
                s.core.as_mut().unwrap().positions_counted = None;
                s.adapter.as_mut().unwrap().inbox = 0;
            },
            None,
        ),
        (
            "nothing",
            |s| {
                s.core = None;
                s.adapter = None;
            },
            None,
        ),
    ];
    for (name, lose, figure) in cases {
        let mut s = healthy();
        lose(&mut s);
        assert_eq!(positions(&s), (figure, 0), "{name}");
        assert_eq!(
            position_pages(&s),
            ["AledgentSettlementPositionsNotKnown"],
            "{name}"
        );
    }
    // One source missing does not hide a number past the line.
    let mut s = healthy();
    s.core = None;
    s.adapter.as_mut().unwrap().inbox = 131;
    assert_eq!(
        position_pages(&s),
        [
            "AledgentSettlementPositionsHigh",
            "AledgentSettlementPositionsNotKnown"
        ]
    );
    // An empty book on an empty inbox is a real zero.
    let mut s = healthy();
    s.core.as_mut().unwrap().positions_counted = Some(0);
    s.adapter.as_mut().unwrap().inbox = 0;
    assert_eq!(positions(&s), (Some(0), 1));
    assert!(position_pages(&s).is_empty());
}
