// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The signals the process ends on: `SIGTERM`, an orchestrator's stop, and `SIGINT`.
//!
//! They are listened for from the start, so one sent while a step runs is kept and ends the process
//! when the step does. A step that outlasts the orchestrator's wait is killed inside it. That loses
//! nothing and sends nothing twice: what a step sends is stored before it is sent, and the next
//! process goes on from the store (`REQ-SA-5`, `REQ-SA-6`).

use std::future::Future;

use tokio::signal::unix::{Signal, SignalKind, signal};

/// The stop signals, listened for since [`Stop::listen`].
pub struct Stop {
    term: Signal,
    int: Signal,
}

impl Stop {
    /// Listen from now on. The signals no longer end the process by themselves.
    ///
    /// # Errors
    ///
    /// The system refuses the handler, or this is not called inside a runtime.
    pub fn listen() -> std::io::Result<Stop> {
        Ok(Stop {
            term: signal(SignalKind::terminate())?,
            int: signal(SignalKind::interrupt())?,
        })
    }

    /// Wait until a signal arrives; at once if one has since the last call.
    pub async fn asked(&mut self) {
        tokio::select! {
            _ = self.term.recv() => {}
            _ = self.int.recv() => {}
        }
    }
}

/// `work`'s result, or `None` if a stop was asked for before it ended: `work` is then dropped where
/// it is, so it must be safe to leave. With no `stop`, `work` runs to its end.
pub async fn during<F: Future>(stop: &mut Option<Stop>, work: F) -> Option<F::Output> {
    let Some(stop) = stop else {
        return Some(work.await);
    };
    tokio::select! {
        biased;
        () = stop.asked() => None,
        done = work => Some(done),
    }
}
