//! `LuaClosure` — the function variant of `LuaValue`. Three sub-kinds:
//! Lua closure (compiled Proto + upvalues), C closure (function pointer +
//! upvalues), light C function (function pointer, no upvalues).

use std::cell::{Cell, RefCell};

use crate::gc::GcRef;
use crate::proto::LuaProto;
use crate::upval::UpVal;
use crate::value::LuaValue;

/// Opaque registry index into `GlobalState.c_functions`, where the real
/// `lua_CFunction` (`fn(&mut LuaState) -> Result<usize, LuaError>`) is stored.
/// Lua-types can't reference `LuaState` without a circular dep, so we keep
/// the closure variant type-erased here and resolve through the registry at
/// call time.
pub type LuaCFnPtr = usize;

#[derive(Debug, Clone, Copy)]
pub enum LuaClosure {
    Lua(GcRef<LuaLClosure>),
    C(GcRef<LuaCClosure>),
    LightC(LuaCFnPtr),
}

/// Inline-first storage for a Lua closure's upvalue slots. Holds up to 3
/// upvalues directly inside `LuaLClosure` (keeping `GcBox<LuaLClosure>` at
/// exactly 64 bytes on 64-bit targets) and spills to a heap slice only for
/// closures with 4+ upvalues.
#[derive(Debug)]
pub enum UpvalSlots {
    Inline {
        len: u8,
        slots: [Cell<Option<GcRef<UpVal>>>; 3],
    },
    Heap(Box<[Cell<GcRef<UpVal>>]>),
}

impl UpvalSlots {
    pub const INLINE_CAP: usize = 3;

    #[inline]
    pub fn empty() -> Self {
        UpvalSlots::Inline {
            len: 0,
            slots: [const { Cell::new(None) }; 3],
        }
    }

    #[inline]
    pub fn from_fn(len: usize, mut f: impl FnMut(usize) -> GcRef<UpVal>) -> Self {
        if len <= Self::INLINE_CAP {
            let slots = [const { Cell::new(None) }; 3];
            for i in 0..len {
                slots[i].set(Some(f(i)));
            }
            UpvalSlots::Inline {
                len: len as u8,
                slots,
            }
        } else {
            let mut v = Vec::with_capacity(len);
            for i in 0..len {
                v.push(Cell::new(f(i)));
            }
            UpvalSlots::Heap(v.into_boxed_slice())
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        match self {
            UpvalSlots::Inline { len, .. } => *len as usize,
            UpvalSlots::Heap(b) => b.len(),
        }
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline(always)]
    pub fn get(&self, i: usize) -> GcRef<UpVal> {
        match self {
            UpvalSlots::Inline { slots, .. } => match slots.get(i).and_then(|c| c.get()) {
                Some(uv) => uv,
                None => upval_oob(),
            },
            UpvalSlots::Heap(b) => get_heap_upval(b, i),
        }
    }

    #[inline(always)]
    pub fn set(&self, i: usize, new: GcRef<UpVal>) {
        match self {
            UpvalSlots::Inline { slots, .. } => slots[i].set(Some(new)),
            UpvalSlots::Heap(b) => b[i].set(new),
        }
    }

    #[inline]
    pub fn for_each(&self, mut f: impl FnMut(GcRef<UpVal>)) {
        match self {
            UpvalSlots::Inline { len, slots } => {
                for slot in &slots[..(*len as usize)] {
                    if let Some(uv) = slot.get() {
                        f(uv);
                    }
                }
            }
            UpvalSlots::Heap(b) => {
                for slot in b.iter() {
                    f(slot.get());
                }
            }
        }
    }

    #[inline]
    pub fn buffer_bytes(&self) -> usize {
        match self {
            UpvalSlots::Inline { .. } => 0,
            UpvalSlots::Heap(b) => b.len() * std::mem::size_of::<Cell<GcRef<UpVal>>>(),
        }
    }
}

#[derive(Debug)]
pub struct LuaLClosure {
    pub proto: GcRef<LuaProto>,
    /// Upvalue slots, inline for 0..=3 upvalues and boxed for 4+.
    pub upvals: UpvalSlots,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<LuaLClosure>() == 40);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<lua_gc::GcBox<LuaLClosure>>() == 64);

#[derive(Debug)]
pub struct LuaCClosure {
    pub func: LuaCFnPtr,
    pub upvalues: RefCell<Vec<LuaValue>>,
}

impl LuaLClosure {
    pub fn placeholder() -> Self {
        LuaLClosure {
            proto: GcRef::new(LuaProto::placeholder()),
            upvals: UpvalSlots::empty(),
        }
    }

    /// Returns the upvalue slot at index `i`.
    #[inline(always)]
    pub fn upval(&self, i: usize) -> GcRef<UpVal> {
        self.upvals.get(i)
    }

    /// Replaces the upvalue slot at index `i` with `new`.
    pub fn set_upval(&self, i: usize, new: GcRef<UpVal>) {
        self.upvals.set(i, new);
    }

    /// Bytes owned outside the `GcBox` header/object allocation.
    pub fn buffer_bytes(&self) -> usize {
        self.upvals.buffer_bytes()
    }
}

#[cold]
#[inline(never)]
fn upval_oob() -> ! {
    panic!("inline upvalue slot out of bounds")
}

#[cold]
#[inline(never)]
fn get_heap_upval(b: &[Cell<GcRef<UpVal>>], i: usize) -> GcRef<UpVal> {
    b[i].get()
}

impl LuaCClosure {
    /// Bytes owned outside the `GcBox` header/object allocation.
    pub fn buffer_bytes(&self) -> usize {
        self.upvalues.borrow().capacity() * std::mem::size_of::<LuaValue>()
    }
}
