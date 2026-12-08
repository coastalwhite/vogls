pub fn slice_retain<T: Copy>(items: &mut [T], mut f: impl FnMut(&T) -> bool) -> usize {
    let Some(fst) = items.iter().position(|i| !f(i)) else {
        return items.len();
    };
    let mut write = fst;
    for read in fst + 1..items.len() {
        if f(&items[read]) {
            items[write] = items[read];
            write += 1;
        }
    }
    write
}

/// Retain elements at the end of a vector.
///
/// This uses a branchless strategy to move the elements.
pub fn retain_vec_end<T: Copy>(items: &mut Vec<T>, offset: usize, mut f: impl FnMut(T) -> bool) {
    if items.len() <= offset {
        return;
    }

    let mut w = offset;
    for r in offset..items.len() {
        // This removes the bounds check on `items[w]`, which is not inferred.
        //
        // SAFETY:
        // - `r` and `w` start at the same value
        // - `r` is always incremented
        // - `w` is conditionally incremented
        unsafe { std::hint::assert_unchecked(w <= r) };

        let t = items[r];
        items[w] = t;
        w += usize::from(f(t));
    }
    items.truncate(w);
}
