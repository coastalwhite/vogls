use std::fmt;
use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, BitXor, BitXorAssign};

// @Performance: This is double storing the length. In theory, this should be 3-words instead of 4.
#[derive(Default, Clone)]
pub struct Bitset {
    data: Vec<u64>,
    num_bits: usize,
}

impl PartialEq for Bitset {
    fn eq(&self, other: &Self) -> bool {
        self.num_bits == other.num_bits && self.data == other.data
    }
}
impl Eq for Bitset {}

impl fmt::Debug for Bitset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bitset")
            .field("data", &self.data)
            .field("num_bits", &self.num_bits)
            .finish()
    }
}

impl Bitset {
    pub fn new() -> Self {
        Self {
            data: Vec::new(),
            num_bits: 0,
        }
    }

    pub fn zeroed(num_bits: usize) -> Self {
        Self {
            data: vec![0u64; num_bits.div_ceil(64)],
            num_bits,
        }
    }

    pub fn with_capacity(num_bits: usize) -> Self {
        Self {
            data: Vec::with_capacity(num_bits.div_ceil(64)),
            num_bits: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.num_bits
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn extend_zeroed(&mut self, n: usize) {
        self.data.resize((self.len() + n).div_ceil(64), 0u64);
        self.num_bits = self.len() + n;
    }

    pub fn push(&mut self, value: bool) {
        if self.num_bits * 64 == self.data.capacity() {
            self.data.reserve(1);
        }
        let boffset = self.num_bits % 64;
        if boffset == 0 {
            self.data.push(u64::from(value));
        } else {
            *self.data.last_mut().unwrap() |= u64::from(value) << boffset;
        }
    }

    pub fn set(&mut self, index: usize, value: bool) {
        assert!(index < self.num_bits);
        let boffset = index % 64;
        self.data[index / 64] &= !(1u64 << boffset);
        self.data[index / 64] |= u64::from(value) << boffset;
    }

    #[inline(always)]
    fn invariants(&self) {
        unsafe { std::hint::assert_unchecked(self.data.len() == self.num_bits.div_ceil(64)) }
    }

    /// Sets bit `index` and returns whether it was not set before.
    #[inline]
    pub fn insert(&mut self, index: usize) -> bool {
        self.invariants();
        assert!(index < self.num_bits);
        let word = &mut self.data[index / 64];
        let bit = 1u64 << (index % 64);
        let fresh = *word & bit == 0;
        *word |= bit;
        fresh
    }

    pub fn get(&self, index: usize) -> bool {
        assert!(index < self.num_bits);
        ((self.data[index / 64] >> (index % 64)) & 1) != 0
    }

    pub fn fill(&mut self, value: bool) {
        if !value {
            self.data.fill(0u64);
        } else {
            self.data.fill(u64::MAX);
            let boffset = self.num_bits % 64;
            if boffset != 0 {
                *self.data.last_mut().unwrap() &= (1u64 << boffset) - 1;
            }
        }
    }

    pub fn andnot_mut(&mut self, other: &Self) {
        assert_eq!(self.num_bits, other.num_bits);
        for (l, r) in self.data.iter_mut().zip(other.data.iter()) {
            *l &= !*r;
        }
    }

    /// Iterates over the indices of the bits that are not set, in increasing order.
    pub fn false_idx_iter<'a>(&'a self) -> FalseIdxIter<'a> {
        FalseIdxIter {
            bitset: self,
            word: self.false_word(0),
            word_idx: 0,
        }
    }

    /// The bits of word `idx` that are not set, without the bits past the end. `0` past the last
    /// word.
    fn false_word(&self, idx: usize) -> u64 {
        let Some(word) = self.data.get(idx) else {
            return 0;
        };
        let end = self.num_bits - idx * 64;
        let mask = if end < 64 {
            (1u64 << end) - 1
        } else {
            u64::MAX
        };
        !word & mask
    }

    pub fn true_idx_iter<'a>(&'a self) -> TrueIdxIter<'a> {
        TrueIdxIter {
            bitset: self,
            word: self.data.first().copied().unwrap_or_default(),
            word_idx: 0,
        }
    }

    pub fn find_n_contiguous_zeros(&self, n: usize) -> Result<usize, usize> {
        // @Performance: Specialized implementation
        let mut run_start = 0;
        for i in self.true_idx_iter() {
            // The zeros in the current run occupy `[run_start, i)`.
            if i - run_start >= n {
                return Ok(run_start);
            }
            run_start = i + 1;
        }

        // The trailing run of zeros occupies `[run_start, len)`.
        if self.len() - run_start >= n {
            Ok(run_start)
        } else {
            Err(run_start)
        }
    }

    /// Set `n` contiguous bits to `true` and return the first index.
    pub fn set_n_contiguous(&mut self, n: usize) -> usize {
        let offset = match self.find_n_contiguous_zeros(n) {
            Ok(offset) => offset,
            Err(offset) => {
                debug_assert!(offset <= self.len());
                self.extend_zeroed(n - (self.len() - offset));
                offset
            }
        };
        self.set_slice_constant(offset, n, true);
        offset
    }

    pub fn set_slice_constant(&mut self, offset: usize, num_words: usize, value: bool) {
        // @Performance: This should get a specialized method.
        for i in 0..num_words {
            self.set(offset + i, value);
        }
    }

    pub fn set_all_zero(&mut self) {
        self.data.fill(0u64);
    }

    #[inline]
    pub fn clear_word_around(&mut self, index: usize) {
        self.data[index / 64] = 0u64;
    }

    pub fn num_ones(&self) -> usize {
        self.data
            .iter()
            .fold(0, |acc, w| acc + w.count_ones() as usize)
    }
    pub fn num_zeros(&self) -> usize {
        self.num_bits - self.num_ones()
    }
}

pub struct TrueIdxIter<'a> {
    bitset: &'a Bitset,
    word: u64,
    word_idx: usize,
}

impl<'a> Iterator for TrueIdxIter<'a> {
    type Item = usize;
    fn next(&mut self) -> Option<Self::Item> {
        if self.word_idx >= self.bitset.data.len() {
            return None;
        }

        if self.word == 0u64 {
            for (i, w) in self.bitset.data.iter().enumerate().skip(self.word_idx + 1) {
                if *w != 0 {
                    self.word_idx = i;
                    self.word = *w;
                    break;
                }
            }

            if self.word == 0 {
                self.word_idx = self.bitset.data.len();
                return None;
            }
        }

        let tz = self.word.trailing_zeros();
        self.word ^= 1 << tz;
        Some(self.word_idx * 64 + tz as usize)
    }
}

pub struct FalseIdxIter<'a> {
    bitset: &'a Bitset,
    word: u64,
    word_idx: usize,
}

impl<'a> Iterator for FalseIdxIter<'a> {
    type Item = usize;
    fn next(&mut self) -> Option<Self::Item> {
        while self.word == 0 {
            if self.word_idx + 1 >= self.bitset.data.len() {
                self.word_idx = self.bitset.data.len();
                return None;
            }
            self.word_idx += 1;
            self.word = self.bitset.false_word(self.word_idx);
        }

        let tz = self.word.trailing_zeros();
        self.word ^= 1 << tz;
        Some(self.word_idx * 64 + tz as usize)
    }
}

macro_rules! impl_bitwise_ops {
    (
        |$l:ident, $r:ident|
        $(($op:ident, $opn:ident, $assign_op:ident, $assign_opn:ident, $f:expr)),+
        $(,)?
    ) => {
        $(
        impl $op<&Bitset> for Bitset {
            type Output = Bitset;
            fn $opn(self, rhs: &Bitset) -> Self::Output {
                assert_eq!(self.num_bits, rhs.num_bits);
                let data = self
                    .data
                    .iter()
                    .zip(rhs.data.iter())
                    .map(|($l, $r)| $f)
                    .collect();
                Self {
                    data,
                    num_bits: self.num_bits,
                }
            }
        }
        impl $assign_op<&Bitset> for Bitset {
            fn $assign_opn(&mut self, rhs: &Bitset) {
                assert_eq!(self.num_bits, rhs.num_bits);
                for ($l, $r) in self.data.iter_mut().zip(rhs.data.iter()) {
                    *$l = $f;
                }
            }
        }
        )+
    };
}

impl_bitwise_ops! {
    |l, r|
    (BitOr, bitor, BitOrAssign, bitor_assign, *l | *r),
    (BitAnd, bitand, BitAndAssign, bitand_assign, *l & *r),
    (BitXor, bitxor, BitXorAssign, bitxor_assign, *l ^ *r),
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn false_idx_iter() {
        for num_bits in [0, 1, 5, 63, 64, 65, 128, 130] {
            let mut bitset = Bitset::zeroed(num_bits);
            for i in (0..num_bits).filter(|i| i % 3 == 0) {
                bitset.set(i, true);
            }
            let expected = (0..num_bits).filter(|i| i % 3 != 0).collect::<Vec<_>>();
            assert_eq!(
                bitset.false_idx_iter().collect::<Vec<_>>(),
                expected,
                "{num_bits}"
            );

            bitset.fill(true);
            assert_eq!(bitset.false_idx_iter().next(), None, "{num_bits}");
            bitset.fill(false);
            assert!(bitset.false_idx_iter().eq(0..num_bits), "{num_bits}");
        }
    }
}
