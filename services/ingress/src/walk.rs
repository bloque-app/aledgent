// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The one way ingress follows its own log for a count (`T-018-15`, `T-018-16`): from the last
//! row that will not change to the head, in spans, within a time budget.
//!
//! Every read takes the rows logged since the last one, and [`OVERLAP`] rows before them: a row's
//! number is given before the row can be read, so a lower one can appear after a higher one. A row
//! that must be read again (the core has not decided it) holds the position before it. Taking a
//! row twice must change nothing.

use std::time::Duration;

use tokio::time::Instant;

/// The rows before the log's head that are read again every time.
pub const OVERLAP: u64 = 10_000;
/// How long one read of the signals may take over ingress's own counts, every one of them and
/// every store call included: the exporter gives up on ingress after five seconds, and then has no
/// signal at all. What is left waits for the next read.
pub(crate) const BUDGET: Duration = Duration::from_secs(2);

/// The deadline of a read that starts now.
pub(crate) fn deadline() -> Instant {
    Instant::now() + BUDGET
}

/// One pass over the log.
pub(crate) struct Walk {
    at: u64,
    head: u64,
    span: u64,
    open: Option<u64>,
    deadline: Instant,
}

/// What a walk does next.
pub(crate) enum Step {
    /// Read the rows numbered above the first and up to the second, then [`Walk::passed`].
    Read(u64, u64),
    /// Every row up to the head was read.
    Done,
    /// The deadline passed before the head: there is no answer yet.
    Late,
}

impl Walk {
    pub(crate) fn new(from: u64, head: u64, span: u64, deadline: Instant) -> Walk {
        Walk {
            at: from,
            head,
            span,
            open: None,
            deadline,
        }
    }

    pub(crate) fn step(&self) -> Step {
        if self.at >= self.head {
            Step::Done
        } else if Instant::now() >= self.deadline {
            Step::Late
        } else {
            Step::Read(self.at, self.head.min(self.at.saturating_add(self.span)))
        }
    }

    /// The row `seq` will change: it is read again next time.
    pub(crate) fn again(&mut self, seq: u64) {
        self.open = Some(self.open.map_or(seq, |o| o.min(seq)));
    }

    /// The rows up to `to` were taken. Returns the number up to which they need not be read again.
    pub(crate) fn passed(&mut self, to: u64) -> u64 {
        self.at = to;
        to.min(self.head.saturating_sub(OVERLAP))
            .min(self.open.map_or(u64::MAX, |s| s.saturating_sub(1)))
    }
}
