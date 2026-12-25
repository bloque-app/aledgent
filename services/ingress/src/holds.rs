// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The door for new holds (`REQ-CS-11`, amendment 0049): the ledger can stop taking new
//! `reserve` and `withdraw` commands, or only new withdrawals, and go on with everything else.
//!
//! The door is one row of the store. The append of a hold reads it in the same statement
//! ([`crate::store::Store::append_hold`]), so no copy of ingress keeps a value of its own: a
//! change is in force in every copy at once, without a restart. What is here is what the
//! `aledgent-ingress holds` commands do, and the gauge `/metrics` shows.

use std::fmt::{self, Write as _};
use std::time::Duration;

use ledger_core::account::Time;
use tokio::time::Instant;

use crate::store::{DoorError, HoldKind, HoldsClosed, HoldsDoor, Store, StoreError};

/// How long a change waits, both for the appends in flight and for the holds logged before a
/// closing to be decided.
pub const WAIT: Duration = Duration::from_secs(60);
/// How often the holds still undecided are counted while waiting.
const POLL: Duration = Duration::from_millis(100);

/// What a closing saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Closing {
    /// The holds logged and not yet decided when the door was closed.
    pub undecided_at_close: u64,
    /// Of which still undecided when the wait ended.
    pub still_undecided: u64,
}

impl fmt::Display for Closing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "holds logged before and not decided at the closing: {}; still not decided: {}",
            self.undecided_at_close, self.still_undecided
        )
    }
}

fn named(value: &str, what: &str) -> Result<String, String> {
    let v = value.trim();
    if v.is_empty() {
        return Err(format!("{what} is required"));
    }
    Ok(v.to_owned())
}

async fn change<S: Store>(
    store: &S,
    closed: HoldsClosed,
    by: &str,
    reason: &str,
    now: Time,
    wait: Duration,
) -> Result<(), String> {
    let door = HoldsDoor {
        closed,
        changed_at: now,
        changed_by: named(by, "--by")?,
        reason: named(reason, "--reason")?,
    };
    store.set_new_holds(door, wait).await.map_err(|e| match e {
        DoorError::Unchanged(e) => format!("the door is unchanged: {e}"),
        DoorError::Unknown(e) => {
            format!("it is not known whether the door changed: run `holds status` ({e})")
        }
    })
}

/// Close the door to `closed`, then wait until the holds logged before are decided, for `wait` in
/// all. After it returns `Ok`, the door is closed whatever the figures say.
pub async fn close<S: Store>(
    store: &S,
    closed: HoldsClosed,
    by: &str,
    reason: &str,
    now: Time,
    wait: Duration,
) -> Result<Closing, String> {
    if closed == HoldsClosed::None {
        return Err("a closing names all or withdrawals".into());
    }
    let until = Instant::now() + wait;
    change(store, closed, by, reason, now, wait).await?;
    let count = |e: StoreError| format!("the door is closed, but the holds cannot be counted: {e}");
    let at_close = store.undecided_holds().await.map_err(count)?;
    let mut still = at_close;
    while still > 0 && Instant::now() < until {
        tokio::time::sleep(POLL).await;
        still = store.undecided_holds().await.map_err(count)?;
    }
    Ok(Closing {
        undecided_at_close: at_close,
        still_undecided: still,
    })
}

/// Open the door to every new hold.
pub async fn open<S: Store>(
    store: &S,
    by: &str,
    reason: &str,
    now: Time,
    wait: Duration,
) -> Result<(), String> {
    change(store, HoldsClosed::None, by, reason, now, wait).await
}

/// The gauge of `/metrics`: by kind of hold, whether new ones are refused.
pub fn gauge(closed: HoldsClosed) -> String {
    let name = "aledgent_ingress_new_holds_closed";
    let mut out = format!(
        "# HELP {name} Whether the ledger refuses new holds of this kind.\n# TYPE {name} gauge\n"
    );
    for (kind, label) in [
        (HoldKind::Reserve, "reserve"),
        (HoldKind::Withdraw, "withdraw"),
    ] {
        let _ = writeln!(
            out,
            "{name}{{kind=\"{label}\"}} {}",
            u64::from(closed.refuses(kind))
        );
    }
    out
}
