use std::mem::offset_of;
use std::ptr::NonNull;

/// An FFI safe vector wrapper.
#[repr(C)]
pub struct FfiVec<T> {
    ptr: *mut T,
    length: usize,
    capacity: usize,
    grow: extern "C" fn(NonNull<Self>),
}

impl<T> Default for FfiVec<T> {
    fn default() -> Self {
        Self::new()
    }
}

// SAFETY: `FfiVec` owns its elements just like `Vec`.
unsafe impl<T: Send> Send for FfiVec<T> {}
// SAFETY: `FfiVec` owns its elements just like `Vec`.
unsafe impl<T: Sync> Sync for FfiVec<T> {}

impl<T: Clone> Clone for FfiVec<T> {
    /// Clones the elements and keeps the capacity: users such as the schedule rely on
    /// preallocated capacity as an invariant.
    fn clone(&self) -> Self {
        let mut v = Vec::with_capacity(self.capacity());
        v.extend_from_slice(self.as_slice());
        Self::from_vec(v)
    }
}

impl<T> FfiVec<T> {
    pub const PTR_OFFSET: usize = offset_of!(Self, ptr);
    pub const LEN_OFFSET: usize = offset_of!(Self, length);
    pub const CAP_OFFSET: usize = offset_of!(Self, capacity);
    pub const GROW_OFFSET: usize = offset_of!(Self, grow);

    pub const fn new() -> Self {
        Self::from_vec(Vec::new())
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self::from_vec(Vec::with_capacity(capacity))
    }

    pub const fn from_vec(mut vec: Vec<T>) -> Self {
        /// At least doubles the capacity..
        extern "C" fn grow<T>(mut slf: NonNull<FfiVec<T>>) {
            let slf = unsafe { slf.as_mut() };
            let mut v = unsafe { Vec::from_raw_parts(slf.ptr, slf.length, slf.capacity) };
            v.reserve(2 * slf.capacity.max(1) - slf.length);
            slf.ptr = v.as_mut_ptr();
            slf.length = v.len();
            slf.capacity = v.capacity();
            std::mem::forget(v);
        }

        let slf = Self {
            ptr: vec.as_mut_ptr(),
            length: vec.len(),
            capacity: vec.capacity(),
            grow,
        };
        std::mem::forget(vec);
        slf
    }

    #[inline(always)]
    pub fn push(&mut self, value: T) {
        debug_assert!(self.length <= self.capacity);
        if self.length == self.capacity {
            std::hint::cold_path();
            (self.grow)(NonNull::from_mut(self));
        }

        debug_assert!(self.length < self.capacity);
        unsafe { self.ptr.add(self.length).write(value) };
        self.length += 1;
    }

    #[inline(always)]
    pub fn pop(&mut self) -> Option<T> {
        if self.length == 0 {
            None
        } else {
            unsafe {
                self.length -= 1;
                core::hint::assert_unchecked(self.length < self.capacity);
                Some(std::ptr::read(self.ptr.add(self.length)))
            }
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.length
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    #[inline(always)]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn clear(&mut self) {
        if std::mem::needs_drop::<T>() {
            for i in 0..self.length {
                drop(unsafe { self.ptr.add(i).read() });
            }
        }
        self.length = 0;
    }

    /// Extend with items from the `values`.
    ///
    /// # Safety
    ///
    /// No capacity is reserved for values and thus it is assumed that enough capacity is
    /// available.
    pub unsafe fn extend_from_slice_unchecked(&mut self, values: &[T]) {
        debug_assert!(self.capacity() - self.len() >= values.len());

        // SAFETY: Precondition on the function.
        unsafe {
            std::ptr::copy_nonoverlapping(values.as_ptr(), self.ptr.add(self.length), values.len());
        }
        self.length += values.len();
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[T] {
        if self.length == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.ptr, self.length) }
        }
    }

    #[inline(always)]
    pub fn as_slice_mut(&mut self) -> &mut [T] {
        if self.length == 0 {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.length) }
        }
    }

    pub fn as_ptr(&self) -> *const T {
        self.ptr
    }

    pub fn as_mut_ptr(&mut self) -> *mut T {
        self.ptr
    }

    /// Set the length of the vector.
    ///
    /// # Safety
    ///
    /// `new_length` must not exceed the capacity, and the first `new_length` elements must be
    /// initialized.
    pub unsafe fn set_len(&mut self, new_length: usize) {
        debug_assert!(new_length <= self.capacity);
        self.length = new_length;
    }

    pub fn into_vec(self) -> Vec<T> {
        let v = unsafe { Vec::from_raw_parts(self.ptr, self.length, self.capacity) };
        std::mem::forget(self);
        v
    }
}

impl<T> From<Vec<T>> for FfiVec<T> {
    #[inline(always)]
    fn from(value: Vec<T>) -> Self {
        Self::from_vec(value)
    }
}

impl<T> From<FfiVec<T>> for Vec<T> {
    fn from(value: FfiVec<T>) -> Vec<T> {
        value.into_vec()
    }
}

impl<T> Drop for FfiVec<T> {
    fn drop(&mut self) {
        _ = unsafe { Vec::from_raw_parts(self.ptr, self.length, self.capacity) }
    }
}

impl<T> AsRef<[T]> for FfiVec<T> {
    #[inline(always)]
    fn as_ref(&self) -> &[T] {
        self.as_slice()
    }
}
impl<T> AsMut<[T]> for FfiVec<T> {
    #[inline(always)]
    fn as_mut(&mut self) -> &mut [T] {
        self.as_slice_mut()
    }
}

/// An FFI safe owned slice, i.e. a `Box<[T]>` with a guaranteed `(ptr, len)` layout.
#[repr(C)]
pub struct FfiBoxSlice<T> {
    ptr: *mut T,
    length: usize,
}

// SAFETY: `FfiBoxSlice` owns its elements just like `Box<[T]>`.
unsafe impl<T: Send> Send for FfiBoxSlice<T> {}
// SAFETY: `FfiBoxSlice` owns its elements just like `Box<[T]>`.
unsafe impl<T: Sync> Sync for FfiBoxSlice<T> {}

impl<T> FfiBoxSlice<T> {
    pub const PTR_OFFSET: usize = offset_of!(Self, ptr);
    pub const LEN_OFFSET: usize = offset_of!(Self, length);

    pub fn from_box(slice: Box<[T]>) -> Self {
        let length = slice.len();
        let ptr = Box::into_raw(slice).cast::<T>();
        Self { ptr, length }
    }

    pub fn into_box(self) -> Box<[T]> {
        let slice = std::ptr::slice_from_raw_parts_mut(self.ptr, self.length);
        std::mem::forget(self);
        // SAFETY: `ptr` and `length` come from `Box::into_raw` in `from_box`.
        unsafe { Box::from_raw(slice) }
    }
}

impl<T> From<Box<[T]>> for FfiBoxSlice<T> {
    fn from(value: Box<[T]>) -> Self {
        Self::from_box(value)
    }
}

impl<T> FromIterator<T> for FfiBoxSlice<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        Self::from_box(iter.into_iter().collect())
    }
}

impl<T> std::ops::Deref for FfiBoxSlice<T> {
    type Target = [T];

    #[inline(always)]
    fn deref(&self) -> &[T] {
        // SAFETY: `ptr` and `length` come from `Box::into_raw`. An empty boxed slice has a
        // dangling, well-aligned, non-null pointer, which is valid for a zero-length slice.
        unsafe { std::slice::from_raw_parts(self.ptr, self.length) }
    }
}

impl<T> std::ops::DerefMut for FfiBoxSlice<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: See `deref`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.length) }
    }
}

impl<T: Clone> Clone for FfiBoxSlice<T> {
    fn clone(&self) -> Self {
        self.iter().cloned().collect()
    }
}

impl<T> Drop for FfiBoxSlice<T> {
    fn drop(&mut self) {
        let slice = std::ptr::slice_from_raw_parts_mut(self.ptr, self.length);
        // SAFETY: `ptr` and `length` come from `Box::into_raw` in `from_box`.
        _ = unsafe { Box::from_raw(slice) };
    }
}

/// An FFI safe, fixed-capacity FIFO ring buffer with a power-of-two capacity.
///
/// `head` and `tail` are free-running counters: an element lives at slot `counter & mask`, the
/// queue is empty when `head == tail` and holds `tail - head` elements. The ring never grows.
/// Users must guarantee that it never holds more than `capacity` elements.
#[repr(C)]
pub struct FfiRing<T: Copy> {
    ptr: *mut T,
    head: u64,
    tail: u64,
    mask: u64,
}

// SAFETY: `FfiRing` owns its elements just like `Vec`.
unsafe impl<T: Copy + Send> Send for FfiRing<T> {}
// SAFETY: `FfiRing` owns its elements just like `Vec`.
unsafe impl<T: Copy + Sync> Sync for FfiRing<T> {}

impl<T: Copy> FfiRing<T> {
    pub const PTR_OFFSET: usize = offset_of!(Self, ptr);
    pub const HEAD_OFFSET: usize = offset_of!(Self, head);
    pub const TAIL_OFFSET: usize = offset_of!(Self, tail);
    pub const MASK_OFFSET: usize = offset_of!(Self, mask);

    /// The capacity of a ring that holds at least `min_capacity` elements.
    pub const fn capacity_for(min_capacity: usize) -> usize {
        if min_capacity <= 1 {
            1
        } else {
            min_capacity.next_power_of_two()
        }
    }

    /// Create an empty ring with room for at least `min_capacity` elements.
    pub fn with_capacity(min_capacity: usize) -> Self {
        let capacity = Self::capacity_for(min_capacity);
        let slots = Box::<[T]>::new_uninit_slice(capacity);
        Self {
            ptr: Box::into_raw(slots).cast::<T>(),
            head: 0,
            tail: 0,
            mask: capacity as u64 - 1,
        }
    }

    #[inline(always)]
    pub fn capacity(&self) -> usize {
        self.mask as usize + 1
    }

    #[inline(always)]
    pub fn mask(&self) -> u64 {
        self.mask
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.tail.wrapping_sub(self.head) as usize
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.head == self.tail
    }

    /// Append `value` at the back.
    #[inline(always)]
    pub fn push(&mut self, value: T) {
        debug_assert!(self.len() < self.capacity(), "FfiRing overflow");
        // SAFETY: The masked index is within the capacity.
        unsafe { self.ptr.add((self.tail & self.mask) as usize).write(value) };
        self.tail = self.tail.wrapping_add(1);
    }

    /// Remove the element at the front.
    #[inline(always)]
    pub fn pop(&mut self) -> Option<T> {
        if self.head == self.tail {
            return None;
        }
        // SAFETY: The masked index is within the capacity, and the slot between `head` and
        // `tail` is initialized.
        let value = unsafe { self.ptr.add((self.head & self.mask) as usize).read() };
        self.head = self.head.wrapping_add(1);
        Some(value)
    }

    /// The start of the slot buffer.
    #[inline(always)]
    pub fn as_mut_ptr(&mut self) -> *mut T {
        self.ptr
    }

    /// Make the ring hold exactly slots `0..len` of the buffer, in order.
    ///
    /// # Safety
    ///
    /// `len` must not exceed the capacity, and slots `0..len` must be initialized.
    #[inline(always)]
    pub unsafe fn set_linear(&mut self, len: usize) {
        debug_assert!(len <= self.capacity());
        self.head = 0;
        self.tail = len as u64;
    }

    pub fn replace_with_slice(&mut self, slice: &[T]) {
        const { assert!(!std::mem::needs_drop::<T>()) };
        assert!(slice.len() <= self.capacity());

        // SAFETY:
        // - T is copy
        //   => We do not need to drop existing elements.
        //   => We can safely copy over elements from the slice
        // - We just asserted that the number of elements fits
        unsafe {
            std::ptr::copy_nonoverlapping(slice.as_ptr(), self.as_mut_ptr(), slice.len());
            self.set_linear(slice.len());
        }
    }
}

impl<T: Copy> Clone for FfiRing<T> {
    fn clone(&self) -> Self {
        let capacity = self.capacity();
        let mut slots = Box::<[T]>::new_uninit_slice(capacity);
        // SAFETY: Both buffers have `capacity` slots. The slots are copied as `MaybeUninit`, so
        // uninitialized slots are fine.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.ptr.cast::<std::mem::MaybeUninit<T>>(),
                slots.as_mut_ptr(),
                capacity,
            );
        }
        Self {
            ptr: Box::into_raw(slots).cast::<T>(),
            head: self.head,
            tail: self.tail,
            mask: self.mask,
        }
    }
}

impl<T: Copy> Drop for FfiRing<T> {
    fn drop(&mut self) {
        let slots = std::ptr::slice_from_raw_parts_mut(
            self.ptr.cast::<std::mem::MaybeUninit<T>>(),
            self.capacity(),
        );
        // SAFETY: `ptr` and the capacity come from `Box::into_raw` in `with_capacity` or `clone`.
        // `T: Copy`, so no element needs dropping.
        _ = unsafe { Box::from_raw(slots) };
    }
}
