// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! `T-018-16` (`NFR-11`, `REQ-PV-5`): the pages for a day limit nearly used, a refused issue or
//! redemption, and a count that cannot be made, through the committed rules and routes, from the
//! real surface and store; and that none of them carries a customer's data.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use ingress::query::{IssuanceDayBody, IssuanceRefusalBody, IssuanceRefusalsBody, SignalsBody};
use ingress::testkit::{Deployment, Party, USD, fast_config};
use ops::alerts::{Alert, Evaluator, Routing, Rules, TestRoute};
use ops::signals::{Snapshot, parse, render};
use serde_json::{Value, json};

const NOW: u64 = 1_900_000_000_000;
const MINUTE: u64 = 60_000;

fn snapshot(core: SignalsBody) -> Snapshot {
    Snapshot {
        at: core.now,
        core: Some(core),
        ..Snapshot::default()
    }
}

/// A core's body with the issuance signals given and nothing else wrong that these tests look at.
fn body(percent: u64, refusals: Vec<IssuanceRefusalBody>) -> SignalsBody {
    SignalsBody {
        now: NOW,
        issuance_day: Some(Box::new([IssuanceDayBody {
            operation: "issue".into(),
            asset: USD.into(),
            used_percent: percent,
            limit: "1000".into(),
        }])),
        issuance_refusals: Some(Box::new(IssuanceRefusalsBody {
            counted: true,
            open: Some(refusals.len() as u64),
            oldest: refusals,
        })),
        ..SignalsBody::default()
    }
}

/// The issuance alerts firing after the rules saw these bodies, each at its time.
fn firing(bodies: &[(u64, SignalsBody)]) -> Vec<Alert> {
    let mut ev = Evaluator::new(Rules::committed().unwrap());
    let mut last = Vec::new();
    for (at, b) in bodies {
        last = ev.step(*at, &parse(&render(&snapshot(b.clone()))));
    }
    last.retain(|a| a.alert.starts_with("AledgentIssuance"));
    last
}

fn at_once(body: SignalsBody) -> Vec<Alert> {
    firing(&[(NOW, body)])
}

fn delivered(alerts: &[Alert]) -> usize {
    let mut route = TestRoute::default();
    route.deliver(&Routing::committed().unwrap(), "issuance", alerts);
    route.delivered.len()
}

fn refused(n: u64) -> IssuanceRefusalBody {
    IssuanceRefusalBody {
        refusal: n,
        operation: "redeem".into(),
        asset: USD.into(),
        amount: "40".into(),
        code: "ERR-AccountFrozen".into(),
    }
}

/// 79% is silent and 80% pages; each refusal is a page of its own; all go to a person and a
/// backup, and nothing says "resolved".
#[test]
fn t_018_16_the_day_limit_and_each_refusal_page_a_person_and_a_backup() {
    assert!(at_once(body(79, vec![])).is_empty());
    let near = at_once(body(80, vec![]));
    assert_eq!(near.len(), 1, "{near:#?}");
    assert_eq!(near[0].alert, "AledgentIssuanceDayNearLimit");
    let both = at_once(body(0, vec![refused(1), refused(2)]));
    assert_eq!(both.len(), 2, "one each: {both:#?}");
    for (a, n) in both.iter().zip(["1", "2"]) {
        assert_eq!(a.alert, "AledgentIssuanceRefused");
        assert_eq!(a.labels.get("refusal").map(String::as_str), Some(n));
    }
    for a in near.iter().chain(&both) {
        let label = |k: &str| a.labels.get(k).map(String::as_str);
        assert_eq!(label("severity"), Some("page"));
        assert_eq!(label("owner"), Some("settlement-operations"));
        assert_eq!(delivered(std::slice::from_ref(a)), 1);
    }

    let raw: serde_yaml::Value = serde_yaml::from_str(ops::alerts::ROUTES).unwrap();
    for (alert, repeat) in [
        ("AledgentIssuanceDayNearLimit", "1h"),
        ("AledgentIssuanceRefused", "15m"),
        ("AledgentIssuanceNotCounted", "15m"),
        ("AledgentIssuanceRefusalsUnlisted", "15m"),
        ("AledgentIssuanceLimitUnread", "1h"),
    ] {
        let matcher = format!("alertname=\"{alert}\"");
        let routes = raw["route"]["routes"].as_sequence().unwrap();
        let node = routes
            .iter()
            .find(|r| {
                r["matchers"]
                    .as_sequence()
                    .unwrap()
                    .iter()
                    .any(|m| m.as_str() == Some(&matcher))
            })
            .unwrap();
        assert_eq!(node["receiver"].as_str(), Some("issuance"), "{alert}");
        assert_eq!(node["group_wait"].as_str(), Some("0s"), "{alert}");
        assert_eq!(node["repeat_interval"].as_str(), Some(repeat), "{alert}");
    }
    let receivers = raw["receivers"].as_sequence().unwrap();
    let issuance = receivers
        .iter()
        .find(|r| r["name"].as_str() == Some("issuance"))
        .unwrap();
    let hooks = issuance["webhook_configs"].as_sequence().unwrap();
    assert_eq!(hooks.len(), 3, "the pager, a person and a backup");
    for h in hooks {
        assert_eq!(h["send_resolved"].as_bool(), Some(false));
    }
}

/// Either count missing for ten minutes pages; an ingress that keeps neither pages too.
#[test]
fn t_018_16_a_count_that_cannot_be_made_pages_after_ten_minutes() {
    let mut no_day = body(0, vec![]);
    no_day.issuance_day = None;
    let mut no_refusals = body(0, vec![]);
    no_refusals.issuance_refusals.as_mut().unwrap().counted = false;
    let older = SignalsBody {
        now: NOW,
        ..SignalsBody::default()
    };
    for b in [no_day, no_refusals, older] {
        let early = firing(&[(NOW, b.clone()), (NOW + 10 * MINUTE - 1, b.clone())]);
        assert!(early.is_empty(), "{early:#?}");
        let late = firing(&[(NOW, b.clone()), (NOW + 10 * MINUTE, b.clone())]);
        assert_eq!(late.len(), 1, "{late:#?}");
        assert_eq!(late[0].alert, "AledgentIssuanceNotCounted");
        assert_eq!(delivered(&late), 1);
    }
}

async fn reader(d: &Deployment) -> Party {
    let p = d.party("reader", 0).await;
    let body = json!({
        "principal": p.identity, "kinds": ["read_signals"], "justification": "a test",
    });
    let (s, v) = d
        .call(
            "POST",
            "/v1/ops/operator-grants",
            Some(&d.operator.token),
            &[],
            Some(body),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    p
}

async fn signals(d: &Deployment, reader: &Party) -> SignalsBody {
    let (s, v) = d
        .call("GET", "/v1/ops/signals", Some(&reader.token), &[], None)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    serde_json::from_value(v).unwrap()
}

/// An undecided redemption, through the real store and the real signals, makes the decision bound
/// page, with no alert of its own beside it; a decision ends it.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_an_undecided_redemption_pages_at_the_decision_bound_until_decided() {
    let mut d = Deployment::start().await;
    let ops = reader(&d).await;
    let a = d.party("a", 100).await;
    // No forwarder: the row is logged and never decided.
    d.replica.kill();
    let body = json!({ "asset": USD, "source": a.account, "amount": "1" });
    let (s, v) = d
        .call("POST", "/v1/redemptions", Some(&a.token), &[], Some(body))
        .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    d.clock.advance(MINUTE + 1);
    let bound = "AledgentReceivedOverDecisionBound";
    let mut ev = Evaluator::new(Rules::committed().unwrap());
    let undecided = signals(&d, &ops).await;
    let now = undecided.now;
    let samples = parse(&render(&snapshot(undecided)));
    ev.step(now, &samples);
    let fired = ev.step(now + MINUTE, &samples);
    assert!(fired.iter().any(|a| a.alert == bound), "{fired:#?}");
    assert!(
        !fired.iter().any(|a| a.alert == "AledgentIssuanceRefused"),
        "{fired:#?}"
    );

    let (_replica, router) = d.replica_on(d.store.clone(), fast_config("ingress-1"));
    d.router = router;
    assert!(d.quiesce(ingress::testkit::PATIENCE).await);
    let decided = signals(&d, &ops).await;
    let fired = ev.step(now + 2 * MINUTE, &parse(&render(&snapshot(decided))));
    assert!(!fired.iter().any(|a| a.alert == bound), "{fired:#?}");
}

/// A store that does not answer for its oldest row leaves an age of zero; the refusals' count says
/// it cannot tell, and pages.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_a_silent_store_pages_as_not_counted() {
    let d = Deployment::start().await;
    let ops = reader(&d).await;
    for failing in [
        &["oldest_undecided"][..],
        &[
            "oldest_undecided",
            "log_head",
            "open_refusals",
            "refusal_scan",
        ],
    ] {
        d.store.fail(failing);
        let b = signals(&d, &ops).await;
        assert_eq!(b.oldest_undecided_age, None);
        assert!(
            !b.issuance_refusals.as_ref().unwrap().counted,
            "{failing:?}"
        );
        let text = render(&snapshot(b.clone()));
        assert!(
            text.contains("aledgent_issuance_refusals_counted 0"),
            "{text}"
        );
        let late = firing(&[(NOW, b.clone()), (NOW + 10 * MINUTE, b)]);
        assert!(
            late.iter().any(|a| a.alert == "AledgentIssuanceNotCounted"),
            "{late:#?}"
        );
        d.store.fail(&[]);
        let b = signals(&d, &ops).await;
        assert!(b.issuance_refusals.as_ref().unwrap().counted);
    }
}

/// What every logger wrote but the access log, which names each request's principal by design.
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Refused at the door and in the core with a marker in every field a caller writes: neither a
/// marker, an account nor a principal is in the signals' issuance fields, the metrics, the alerts,
/// the list of open refusals or the logs, and each metric has exactly its labels.
#[tokio::test(flavor = "multi_thread")]
async fn t_018_16_nothing_a_customer_wrote_or_is_named_by_leaves_the_table() {
    let logs = Logs::default();
    let sink = logs.clone();
    tracing_subscriber::fmt()
        .with_env_filter("info,aledgent_ingress::access=off")
        .with_writer(move || sink.clone())
        .try_init()
        .unwrap();
    let d = Deployment::start().await;
    let ops = reader(&d).await;
    let a = d.party("a", 100).await;
    let account = a.account.clone().unwrap();
    const MARK: &str = "zzmark";
    let marked = |n: &str| format!("{MARK}-{n}");
    let body = json!({
        "asset": USD, "destination": account, "amount": "7",
        "reference": { "note": marked("reference") },
    });
    // In the core: the party may not issue.
    let (_, v) = d
        .call(
            "POST",
            "/v1/issuances",
            Some(&a.token),
            &[("client-key", &marked("key-core"))],
            Some(body),
        )
        .await;
    assert_eq!(v["error"], "ERR-NotAuthorised", "{v}");
    // At the door: an asset, an amount and accounts that read as nothing.
    let bad = json!({
        "asset": marked("asset"), "source": marked("account"), "amount": marked("amount"),
        "reference": marked("reference"),
    });
    for token in [a.token.as_str(), "zzmark-credential"] {
        let (s, _) = d
            .call(
                "POST",
                "/v1/redemptions",
                Some(token),
                &[("client-key", &marked("key-door"))],
                Some(bad.clone()),
            )
            .await;
        assert!(s.is_client_error(), "{s}");
    }
    // Never logged, and given up on after ten minutes.
    d.store.fail(&["append"]);
    let body = json!({
        "asset": USD, "destination": account, "amount": "9",
        "reference": marked("reference"),
    });
    let key = marked("key-lost");
    let sent = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        d.call(
            "POST",
            "/v1/issuances",
            Some(&a.token),
            &[("client-key", &key)],
            Some(body),
        ),
    )
    .await;
    assert!(sent.is_err());
    d.store.fail(&[]);
    d.clock.advance(10 * MINUTE);

    let b = signals(&d, &ops).await;
    let refusals = b.issuance_refusals.as_ref().unwrap();
    assert!(refusals.counted);
    assert_eq!(refusals.open, Some(4), "{refusals:?}");
    let text = render(&snapshot(b.clone()));
    let alerts = firing(&[(NOW, b.clone())]);
    // Four refusals, and the grant the operator funds parties under, which has no figure.
    assert_eq!(alerts.len(), 5, "{alerts:#?}");
    let annotations: Vec<BTreeMap<String, String>> = Rules::committed()
        .unwrap()
        .0
        .into_iter()
        .filter(|r| r.alert.starts_with("AledgentIssuance"))
        .map(|r| r.annotations)
        .collect();
    let listed = ingress::issuance::open(&d.store).await.unwrap();
    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let shown = [
        serde_json::to_string(&b.issuance_refusals).unwrap(),
        serde_json::to_string(&b.issuance_day).unwrap(),
        text.clone(),
        format!("{alerts:?}{annotations:?}"),
        serde_json::to_string(&listed).unwrap(),
        logged,
    ];
    let secrets = [
        MARK,
        "ZZMARK",
        account.as_str(),
        a.identity.as_str(),
        a.credential.as_str(),
        a.token.as_str(),
        "did:",
    ];
    // Its id is in the log, to be found, and in nothing that leaves as a signal.
    assert!(
        shown[shown.len() - 1].contains("issuance limits are live and not watched"),
        "the log names it"
    );
    for (i, part) in shown.iter().enumerate() {
        for s in secrets {
            // The logs may name what is not a customer's: the deployment's own identifiers.
            if s == "did:" && i == shown.len() - 1 {
                continue;
            }
            assert!(!part.contains(s), "part {i} holds {s}: {part}");
        }
    }
    // Every annotation reads only labels that are there.
    for a in annotations.iter().flat_map(|a| a.values()) {
        for label in a.split("$labels.").skip(1) {
            let name: String = label.chars().take_while(|c| c.is_alphabetic()).collect();
            assert!(
                ["operation", "asset", "amount", "code", "limit", "refusal"]
                    .contains(&name.as_str()),
                "{a}"
            );
        }
    }
    let labels = |metric: &str| -> BTreeSet<String> {
        parse(&text)
            .into_iter()
            .filter(|(n, _, _)| n == metric)
            .flat_map(|(_, l, _)| l.into_keys())
            .collect()
    };
    let set = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<BTreeSet<_>>();
    // A day series, from a permission given to the same party.
    let may = json!({
        "principal": d.operator.identity,
        "kinds": ["issuance_authority"],
        "justification": "a test",
    });
    let (s, v) = d
        .call(
            "POST",
            "/v1/ops/operator-grants",
            Some(&d.operator.token),
            &[],
            Some(may),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let grant = json!({ "grant": {
        "kind": "issuance", "principal": a.identity, "subject": { "asset": USD },
        "ops": ["issue"], "assets": [USD],
        "per_window": { "length": 86_400_000u64, "limit": "1000" },
    }, "justification": marked("justification") });
    let (s, v): (StatusCode, Value) = d
        .call(
            "POST",
            "/v1/ops/issuance-grants",
            Some(&d.operator.token),
            &[],
            Some(grant),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let b = signals(&d, &ops).await;
    let with_day = render(&snapshot(b));
    let day: BTreeSet<String> = parse(&with_day)
        .into_iter()
        .filter(|(n, _, _)| n == "aledgent_issuance_day_used_percent")
        .flat_map(|(_, l, _)| l.into_keys())
        .collect();
    assert_eq!(day, set(&["operation", "asset", "limit"]));
    assert!(!with_day.contains(MARK) && !with_day.contains("did:"));
    assert_eq!(
        labels("aledgent_issuance_refused"),
        set(&["refusal", "operation", "asset", "amount", "code"])
    );
    for flat in [
        "aledgent_issuance_day_counted",
        "aledgent_issuance_refusals_counted",
        "aledgent_issuance_refusals_open",
    ] {
        assert!(labels(flat).is_empty(), "{flat}");
    }
}

/// A live limit with no figure has an alert of its own, to the same people; so has a number of
/// founding limits that cannot be known. Neither is the page for a count that cannot be made.
#[test]
fn t_018_16_a_limit_with_no_figure_has_its_own_page() {
    let mut none = body(0, vec![]);
    none.issuance_limits_unread = Some(0);
    assert!(at_once(none.clone()).is_empty());
    let mut one = none.clone();
    one.issuance_limits_unread = Some(1);
    let mut unknown = body(0, vec![]);
    unknown.issuance_founding_unknown = true;
    for b in [one, unknown] {
        // Past the ten minutes the other page waits, so that it would show.
        let fired = firing(&[(NOW, b.clone()), (NOW + 11 * MINUTE, b)]);
        assert_eq!(fired.len(), 1, "{fired:#?}");
        assert_eq!(fired[0].alert, "AledgentIssuanceLimitUnread");
        assert_eq!(delivered(&fired), 1);
    }
}

/// The 51st open refusal has no page of its own: the number itself pages. The rule's number is the
/// number exported.
#[test]
fn t_018_16_more_refusals_than_are_listed_page() {
    let listed = ingress::issuance::LISTED;
    let open = |n: u64| {
        let mut b = body(0, vec![]);
        b.issuance_refusals.as_mut().unwrap().open = Some(n);
        b
    };
    assert!(at_once(open(listed)).is_empty());
    let fired = at_once(open(listed + 1));
    assert_eq!(fired.len(), 1, "{fired:#?}");
    assert_eq!(fired[0].alert, "AledgentIssuanceRefusalsUnlisted");
    assert_eq!(delivered(&fired), 1);
    let rules = include_str!("../prometheus/rules/aledgent.yml");
    assert!(
        rules.contains(&format!(
            "expr: aledgent_issuance_refusals_open > {listed}\n"
        )),
        "the rule's number is issuance::LISTED"
    );
}
