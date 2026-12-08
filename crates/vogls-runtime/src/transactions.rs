use vogls_utils::Bitset;
use vogls_utils::TableKey;
use vogls_utils::retain::retain_vec_end;

use crate::RtSignalKey;

/// A container to track which signals have received updates.
///
/// The container consists of a vector split into two slices:
/// - Committed: deduplicated slice
/// - Uncommitted: non-deduplicated slice
///
/// Next to that there is a bitset which keeps track which signals are currently already in the
/// committed slice.
///
/// Every time the vector needs to grow, the end slice is deduplicated by looking at the bitset.
/// This balances memory consumption and cheap amortized performance.
#[derive(Default, Clone)]
pub struct Transactions {
    txs: Vec<RtSignalKey>,

    /// The split point of the commited slice and the uncommited slice.
    checkpoint: usize,

    /// The signals in the commited slice, one bit per signal of the design.
    seen: Bitset,
}

impl Transactions {
    /// A container for a design with `num_signals` signals: every pushed signal must be below
    /// it.
    pub fn new(num_signals: usize) -> Self {
        Self {
            txs: Vec::new(),
            checkpoint: 0,
            seen: Bitset::zeroed(num_signals),
        }
    }

    #[inline(always)]
    pub fn push(&mut self, value: RtSignalKey) {
        // We don't have to grow the transactions vector, just keep pushing.
        if self.txs.len() < self.txs.capacity() {
            self.txs.push(value);
            return;
        }

        std::hint::cold_path();
        self.flush();

        // @NOTE: Keep at least as many free slots as there are unique transactions, so the next
        // flush is at least `len` pushes away. Otherwise a buffer that is nearly full of unique
        // transactions would come back here on almost every push.
        self.txs.reserve(self.txs.len());
        self.txs.push(value);
    }

    pub fn flush(&mut self) {
        retain_vec_end(&mut self.txs, self.checkpoint, |tx| {
            self.seen.insert(tx.get())
        });
        self.checkpoint = self.txs.len();
    }

    pub fn flush_as_slice(&mut self) -> &[RtSignalKey] {
        self.flush();
        &self.txs
    }

    /// Number of pushes that fit without growing the buffer.
    pub fn spare_capacity(&self) -> usize {
        self.txs.capacity() - self.txs.len()
    }

    pub fn reserve(&mut self, additional: usize) {
        self.txs.reserve(additional);
    }

    pub fn clear(&mut self) {
        // Adaptive:
        // - if there only a few transactions, clear set bits individually.
        // - if there are a lot of transactions, just clear the whole bitset.
        if self.seen.len() / 64 <= 32 * self.checkpoint {
            self.seen.set_all_zero();
        } else {
            for tx in &self.txs[..self.checkpoint] {
                self.seen.clear_word_around(tx.get());
            }
        }
        self.txs.clear();
        self.checkpoint = 0;
    }

    /// The buffer, the checkpoint and the commited signals.
    pub fn into_inner(self) -> (Vec<RtSignalKey>, usize, Bitset) {
        (self.txs, self.checkpoint, self.seen)
    }
    pub fn from_inner(txs: Vec<RtSignalKey>, checkpoint: usize, seen: Bitset) -> Self {
        assert!(checkpoint <= txs.len());
        debug_assert!(
            seen.num_ones() == checkpoint && txs[..checkpoint].iter().all(|tx| seen.get(tx.get())),
            "the bitset must hold exactly the commited transactions"
        );
        Self {
            txs,
            checkpoint,
            seen,
        }
    }
}
