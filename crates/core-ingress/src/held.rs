// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The one way to the replica a read is answered from (`T-032-27`, `DEC-4`).
//!
//! A read answers the book as the Agent committed it. The replica runs an input before the Agent
//! does, so it may hold what was never committed; the core puts it back only once the two agree,
//! or once it has been rebuilt from the Agent's own record. If the core stops before either, the
//! replica it holds is not known to be the committed book.
//!
//! [`Held`] keeps the replica together with whether it is known to be committed, and its fields
//! are private to this module: everything that reads the book goes through [`Held::committed`],
//! which answers nothing otherwise, so no way out of the core can be added beside it. The
//! operational signals are the one exception, [`Held::for_signals`]: they are what says that the
//! core has stopped.

/// A value, and whether it is known to be what the Agent committed.
#[derive(Debug)]
pub struct Held<T> {
    value: Option<T>,
    committed: bool,
}

impl<T> Held<T> {
    /// A value the Agent committed.
    pub const fn new(value: T) -> Self {
        Held {
            value: Some(value),
            committed: true,
        }
    }

    /// Take the value out, whatever it is: the core's own writer, before it runs an input, or as it
    /// closes.
    pub const fn take(&mut self) -> Option<T> {
        self.value.take()
    }

    /// Put `value` back; `committed` is whether it is known to be what the Agent committed.
    pub fn put(&mut self, value: Option<T>, committed: bool) {
        self.value = value;
        self.committed = committed;
    }

    /// The value, if it is known to be what the Agent committed.
    pub fn committed(&self) -> Option<&T> {
        self.value.as_ref().filter(|_| self.committed)
    }

    /// [`Held::committed`], to change it.
    pub fn committed_mut(&mut self) -> Option<&mut T> {
        self.value.as_mut().filter(|_| self.committed)
    }

    /// The value as it is, for the operational signals only.
    pub const fn for_signals(&self) -> Option<&T> {
        self.value.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::Held;

    #[test]
    fn dec_4_a_value_not_known_to_be_committed_is_read_by_the_signals_alone() {
        let mut held = Held::new(7);
        assert_eq!(held.committed(), Some(&7));
        let value = held.take();
        assert_eq!(held.committed(), None);
        held.put(value, false);
        assert_eq!(held.committed(), None);
        assert_eq!(held.committed_mut(), None);
        assert_eq!(held.for_signals(), Some(&7));
        held.put(Some(8), true);
        assert_eq!(held.committed_mut(), Some(&mut 8));
    }
}
