//! The objects that the handles of the VPI application refer to.

use std::num::NonZeroUsize;

use slotmap::{Key, KeyData, SlotMap, new_key_type};
use vogls::Bits;

use crate::ffi::*;
use crate::tree::NodeId;

/// A registered callback.
pub struct Callback {
    /// The data that it was registered with, but without the pointers to the time and the value.
    pub data: s_cb_data,
    pub time: s_vpi_time,
    pub value: Option<s_vpi_value>,
    /// The time that a `cbAfterDelay` fires at.
    pub timer: Option<u64>,
    /// The last value of the object of a `cbValueChange`.
    pub last: Option<Bits>,
}

pub enum Obj {
    Node(NodeId),
    /// A constant integer, e.g. the bound of a range.
    Int(i32),
    Iter {
        items: Vec<Handle>,
        pos: usize,
    },
    Callback(Callback),
}

new_key_type! { struct ObjectKey; }

// A `Handle` is as large as a pointer, and has to fit a key.
const _: () = assert!(
    size_of::<Handle>() == size_of::<u64>(),
    "VPI needs a 64-bit target"
);

impl From<ObjectKey> for Handle {
    fn from(key: ObjectKey) -> Self {
        let addr = NonZeroUsize::new(key.data().as_ffi() as usize);
        Self::from_addr(addr.expect("the version in a key is not zero"))
    }
}

impl From<Handle> for ObjectKey {
    fn from(handle: Handle) -> Self {
        KeyData::from_ffi(handle.addr().get() as u64).into()
    }
}

/// The objects by their [`Handle`]. The handle of a removed object does not refer to a later one.
#[derive(Default)]
pub struct Objects(SlotMap<ObjectKey, Obj>);

impl Objects {
    pub fn insert(&mut self, obj: Obj) -> Handle {
        self.0.insert(obj).into()
    }

    pub fn remove(&mut self, handle: Handle) {
        self.0.remove(handle.into());
    }

    pub fn get(&self, handle: impl Into<vpiHandle>) -> Option<&Obj> {
        self.0.get(handle.into()?.into())
    }

    pub fn contains(&self, handle: impl Into<vpiHandle>) -> bool {
        let Some(handle) = handle.into() else {
            return false;
        };
        self.0.contains_key(handle.into())
    }

    pub fn get_mut(&mut self, handle: impl Into<vpiHandle>) -> Option<&mut Obj> {
        self.0.get_mut(handle.into()?.into())
    }

    pub fn node(&self, handle: impl Into<vpiHandle>) -> Option<NodeId> {
        match self.get(handle)? {
            Obj::Node(node) => Some(*node),
            _ => None,
        }
    }

    pub fn callback(&mut self, handle: impl Into<vpiHandle>) -> Option<&mut Callback> {
        match self.get_mut(handle)? {
            Obj::Callback(cb) => Some(cb),
            _ => None,
        }
    }
}
