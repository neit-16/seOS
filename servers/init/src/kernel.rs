//! `resource::Kernel` over the init thread's root CNode.

use resource::{Error, KINDS, Kernel, Slot};
use sel4::init_thread::{self, slot::CNODE};

pub struct Sel4;

pub fn code(e: sel4::Error) -> u32 {
    e.into_sys()
}

pub fn err(e: sel4::Error) -> Error {
    Error::Kernel(code(e))
}

/// Absolute path of a slot in the root CNode.
pub fn abs(slot: Slot) -> sel4::AbsoluteCPtr {
    CNODE.cap().absolute_cptr(cptr(slot))
}

pub fn cptr(slot: Slot) -> sel4::CPtr {
    init_thread::Slot::<sel4::cap_type::Null>::from_index(slot as usize).cptr()
}

pub fn cap<T: sel4::CapType>(slot: Slot) -> sel4::Cap<T> {
    init_thread::Slot::<T>::from_index(slot as usize).cap()
}

impl Kernel for Sel4 {
    type Object = sel4::ObjectBlueprint;

    fn size_bits(obj: Self::Object) -> usize {
        obj.physical_size_bits()
    }

    fn kind(obj: Self::Object) -> usize {
        (obj.ty().into_sys() as usize).min(KINDS - 1)
    }

    fn untyped(size_bits: usize) -> Self::Object {
        sel4::ObjectBlueprint::Untyped { size_bits }
    }

    fn retype(&mut self, untyped: Slot, obj: Self::Object, dest: Slot) -> Result<(), u32> {
        let ut = cap::<sel4::cap_type::Untyped>(untyped);
        ut.untyped_retype(
            &obj,
            &CNODE.cap().absolute_cptr_for_self(),
            dest as usize,
            1,
        )
        .map_err(code)
    }

    fn revoke(&mut self, slot: Slot) -> Result<(), u32> {
        abs(slot).revoke().map_err(code)
    }

    fn delete(&mut self, slot: Slot) -> Result<(), u32> {
        abs(slot).delete().map_err(code)
    }
}
