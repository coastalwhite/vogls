pub type VgHashSet<K> = hashbrown::HashSet<K, foldhash::fast::RandomState>;
pub type VgHashMap<K, V> = hashbrown::HashMap<K, V, foldhash::fast::RandomState>;

mod bitflags;
mod bitset;
mod ffi;
mod index_map;
mod iter_slice_contiguous;
mod non_max_int;
mod ordered_set;
pub mod retain;
mod scratch_map;
mod seenset;
mod sync_wrapper;
mod table;
mod timer_stack;
mod word_bitset;

pub use bitset::Bitset;
pub use ffi::{FfiBoxSlice, FfiRing, FfiVec};
pub use index_map::{Entry, IndexMap, IndexSet};
pub use iter_slice_contiguous::IterSliceContinguous;
pub use non_max_int::{NonMaxU8, NonMaxU16, NonMaxU32, NonMaxU64, NonMaxUsize};
pub use ordered_set::OrderedSet;
pub use scratch_map::{ScratchMap, ScratchSet, ScratchTable};
pub use seenset::SeenSet;
pub use sync_wrapper::SyncWrapper;
pub use table::{SecondaryTable, Table, TableKey, TableMap, TableMapEntry};
pub use timer_stack::TimerStack;
pub use word_bitset::{BitsetU8, BitsetU16, BitsetU32, BitsetU64};

/// Remainder that results the divisor if the remainder is zero.
///
/// `(a % b == 0) ? b : (a % b)`
#[inline(always)]
pub fn saturating_rem<T: std::ops::Rem<T, Output = T> + Copy + PartialEq + Default>(
    a: T,
    b: T,
) -> T {
    let r = a % b;
    if r == T::default() { b } else { r }
}

pub fn range_excl_overlap<T: PartialOrd>(a: &std::ops::Range<T>, b: &std::ops::Range<T>) -> bool {
    (a.start < b.end) & (b.start < a.end)
}

pub fn range_incl_overlap<T: PartialOrd>(
    a: &std::ops::RangeInclusive<T>,
    b: &std::ops::RangeInclusive<T>,
) -> bool {
    (a.start() <= b.end()) & (b.start() <= a.end())
}
