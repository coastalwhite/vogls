use vogls_codegen::{Heap, HeapView};

/// A copy of the runtime heap as of the end of the previous timestep.
///
/// Only the words marked dirty are copied over on [`ShadowHeap::update`], so keeping the shadow
/// in sync costs time proportional to what changed, not to the size of the heap.
#[derive(Clone)]
pub struct ShadowHeap {
    pub heap: Heap,
    /// One bit per word of `heap`: whether to copy it on the next [`ShadowHeap::update`].
    pub dirty: Vec<u64>,
}

impl ShadowHeap {
    pub fn new(heap: &HeapView) -> Self {
        let heap = Heap(heap.as_words().into());
        let dirty = vec![0u64; heap.0.len().div_ceil(64)];
        Self { heap, dirty }
    }

    /// Copy the dirty words over from `heap` and clear them.
    pub fn update(&mut self, heap: &HeapView) {
        let (old, new) = (&mut self.heap.0, heap.as_words());
        assert_eq!(old.len(), new.len());

        for (i, dirty) in self.dirty.iter_mut().enumerate() {
            let mut d = std::mem::take(dirty);
            while d != 0 {
                let word = i * 64 + d.trailing_zeros() as usize;
                old[word] = new[word];
                d &= d - 1;
            }
        }
    }
}
