//! What the isolation checker records about one transaction. Test-only.

use crate::btree::Isolation;

/// One read or write, in the order the transaction made it. Steps come from [`History`].
///
/// [`History`]: crate::history::History
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event {
    /// A read of `key` at `step`. `observed` is the transaction whose value it returned, or
    /// `None` when the key had no value.
    Read {
        step: u64,
        key: Vec<u8>,
        observed: Option<usize>,
    },
    /// A write of `key` at `step`.
    Write { step: u64, key: Vec<u8> },
}

/// How a transaction ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Neither committed nor rolled back yet.
    Open,
    /// Committed at `step`.
    Committed { step: u64 },
    /// Rolled back, or refused and rolled back.
    Aborted,
}

/// One transaction as the checker sees it.
#[derive(Debug, Clone)]
pub(crate) struct TxnRecord {
    pub(crate) level: Isolation,
    pub(crate) begin_step: u64,
    pub(crate) outcome: Outcome,
    pub(crate) events: Vec<Event>,
}

impl TxnRecord {
    pub(crate) fn new(level: Isolation, begin_step: u64) -> Self {
        Self {
            level,
            begin_step,
            outcome: Outcome::Open,
            events: Vec::new(),
        }
    }

    /// The step at which the transaction committed, if it did.
    pub(crate) fn committed_step(&self) -> Option<u64> {
        match self.outcome {
            Outcome::Committed { step } => Some(step),
            _ => None,
        }
    }

    /// Whether the transaction wrote `key`.
    pub(crate) fn wrote(&self, key: &[u8]) -> bool {
        self.events
            .iter()
            .any(|e| matches!(e, Event::Write { key: k, .. } if k == key))
    }
}
