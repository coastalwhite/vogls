use std::ops::BitOrAssign;

use vogls_utils::TableKey;

use crate::RtSignalKey;

/// A container to track which signals have received updates.
#[derive(Default, Clone)]
pub struct Transactions {
    /// One bit per signal (0 = not yet seen, 1 = seen)
    words: Box<[u64]>,
    /// One bit per 64-bits of `words` OR-ed
    dirty: Box<[u64]>,
}

impl Transactions {
    /// A container for a design with `num_signals` signals: every pushed signal must be below
    /// it.
    pub fn new(num_signals: usize) -> Self {
        let num_words = num_signals.div_ceil(64);
        Self {
            words: vec![0; num_words].into_boxed_slice(),
            dirty: vec![0; num_words.div_ceil(64)].into_boxed_slice(),
        }
    }

    pub fn has_no_transactions(&self) -> bool {
        self.dirty.iter().all(|&dirty| dirty == 0)
    }

    #[inline(always)]
    pub fn push(&mut self, value: RtSignalKey) {
        let index = value.as_usize();
        self.words[index / 64] |= 1 << (index % 64);
        self.dirty[index / 4096] |= 1 << ((index / 64) % 64);
    }

    /// Replace the contents of `out` with the updated signals, and clear.
    pub fn drain<'a>(&mut self, out: &'a mut Vec<RtSignalKey>) -> &'a [RtSignalKey] {
        out.clear();
        for (dirty_idx, dirty) in self.dirty.iter_mut().enumerate() {
            let mut marks = std::mem::take(dirty);
            while marks != 0 {
                let word_idx = dirty_idx * 64 + marks.trailing_zeros() as usize;
                marks &= marks - 1;

                let mut w = std::mem::take(&mut self.words[word_idx]);
                while w != 0 {
                    let bit = w.trailing_zeros() as usize;
                    out.push(RtSignalKey::from_u64((word_idx * 64 + bit) as u64).unwrap());
                    w &= w - 1;
                }
            }
        }
        out
    }

    pub fn drain_or(&mut self, rhs: &mut Self) {
        assert_eq!(self.words.len(), rhs.words.len());
        assert_eq!(self.dirty.len(), rhs.dirty.len());

        for (i, (s, r)) in self.dirty.iter_mut().zip(rhs.dirty.iter_mut()).enumerate() {
            let mut r = std::mem::take(r);
            *s |= r;
            while r != 0 {
                let word_idx = i * 64 + r.trailing_zeros() as usize;
                r &= r - 1;
                self.words[word_idx] |= std::mem::take(&mut rhs.words[word_idx]);
            }
        }
    }

    pub fn words_ptr(&mut self) -> *mut u64 {
        self.words.as_mut_ptr()
    }

    pub fn dirty_ptr(&mut self) -> *mut u64 {
        self.dirty.as_mut_ptr()
    }

    pub fn clear(&mut self) {
        for (dirty_idx, dirty) in self.dirty.iter_mut().enumerate() {
            let mut marks = std::mem::take(dirty);
            while marks != 0 {
                let word_idx = dirty_idx * 64 + marks.trailing_zeros() as usize;
                marks &= marks - 1;
                self.words[word_idx] = 0;
            }
        }
    }
}

impl BitOrAssign<&Self> for Transactions {
    fn bitor_assign(&mut self, rhs: &Self) {
        assert_eq!(self.words.len(), rhs.words.len());
        assert_eq!(self.dirty.len(), rhs.dirty.len());

        for (i, (s, mut r)) in self
            .dirty
            .iter_mut()
            .zip(rhs.dirty.iter().copied())
            .enumerate()
        {
            *s |= r;
            while r != 0 {
                let word_idx = i * 64 + r.trailing_zeros() as usize;
                r &= r - 1;
                self.words[word_idx] |= rhs.words[word_idx];
            }
        }
    }
}
