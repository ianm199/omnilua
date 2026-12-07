//! `UpVal` — closure upvalues. PORT_STRATEGY §3.8.

use crate::value::LuaValue;
use crate::StackIdx;
use std::cell::Cell;

/// A closure upvalue. Open upvalues point at a slot on a thread's stack
/// (referred to by index, since the stack reallocates). Closed upvalues
/// own the value.
///
/// While open, `value` stores `LuaValue::Int(thread_id as i64)` and `idx`
/// holds the stack slot index. Once closed, `open` is cleared and `value`
/// holds the closed `LuaValue` directly in its own 8-byte-aligned `Cell` so
/// `OP_SETUPVAL` writes a single 16-byte slot without an enum staging copy.
/// Closing is terminal; an upvalue never reverts from closed to open.
#[derive(Debug)]
pub struct UpVal {
    value: Cell<LuaValue>,
    idx: Cell<u32>,
    open: Cell<bool>,
}

/// `UpVal` stays at 24 bytes so `GcBox<UpVal>` fits in the 48-byte class on
/// 64-bit targets.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<UpVal>() == 24);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<lua_gc::GcBox<UpVal>>() == 48);

impl UpVal {
    #[inline]
    pub fn open(thread_id: u64, idx: StackIdx) -> Self {
        UpVal {
            value: Cell::new(LuaValue::Int(thread_id as i64)),
            idx: Cell::new(idx.0),
            open: Cell::new(true),
        }
    }

    #[inline]
    pub fn closed(v: LuaValue) -> Self {
        UpVal {
            value: Cell::new(v),
            idx: Cell::new(0),
            open: Cell::new(false),
        }
    }

    #[inline(always)]
    pub fn is_open(&self) -> bool {
        self.open.get()
    }

    #[inline(always)]
    pub fn is_closed(&self) -> bool {
        !self.open.get()
    }

    /// Zero-overhead read of the open location `(thread_id, idx)`. Returns
    /// `None` once the upvalue is closed.
    #[inline(always)]
    pub fn try_open_payload(&self) -> Option<(u64, StackIdx)> {
        if !self.open.get() {
            return None;
        }
        let thread_id = match self.value.get() {
            LuaValue::Int(id) => id as u64,
            _ => unreachable!("open UpVal always stores thread_id in value"),
        };
        Some((thread_id, StackIdx(self.idx.get())))
    }

    /// Returns the closed-side value. Returns `LuaValue::Nil` if called while
    /// open.
    #[inline(always)]
    pub fn closed_value(&self) -> LuaValue {
        if self.open.get() {
            LuaValue::Nil
        } else {
            self.value.get()
        }
    }

    #[inline]
    pub fn close_with(&self, v: LuaValue) {
        self.value.set(v);
        self.open.set(false);
    }

    #[inline(always)]
    pub fn set_closed_value(&self, v: LuaValue) {
        self.value.set(v);
        self.open.set(false);
    }

    /// Overwrite the value of an upvalue the caller already knows is closed.
    #[inline(always)]
    pub fn set_already_closed_value(&self, v: LuaValue) {
        debug_assert!(!self.open.get());
        self.value.set(v);
    }

    /// Read the value of an upvalue the caller already knows is closed.
    #[inline(always)]
    pub fn already_closed_value(&self) -> LuaValue {
        debug_assert!(!self.open.get());
        self.value.get()
    }

    #[inline(always)]
    pub fn try_closed_value(&self) -> Option<LuaValue> {
        if self.open.get() {
            None
        } else {
            Some(self.value.get())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_scalar_write_updates_canonical_value() {
        let uv = UpVal::closed(LuaValue::Int(1));

        uv.set_closed_value(LuaValue::Int(2));

        assert_eq!(uv.closed_value(), LuaValue::Int(2));
        assert_eq!(uv.try_closed_value(), Some(LuaValue::Int(2)));
        assert!(uv.is_closed());
        assert_eq!(uv.try_open_payload(), None);
    }

    #[test]
    fn close_with_sets_cell_closed_state() {
        let uv = UpVal::open(7, StackIdx(3));
        assert_eq!(uv.try_open_payload(), Some((7, StackIdx(3))));

        uv.close_with(LuaValue::Bool(true));

        assert_eq!(uv.closed_value(), LuaValue::Bool(true));
        assert_eq!(uv.try_closed_value(), Some(LuaValue::Bool(true)));
        assert!(uv.is_closed());
        assert_eq!(uv.try_open_payload(), None);
    }

    /// A thread id above `i64::MAX` (and far above `u32::MAX`) must round-trip
    /// exactly — thread ids come from a never-reused monotonic `u64` counter.
    /// It would read back negative under an `i64` discriminant and truncate
    /// under a `u32`/32-bit-`usize` id, so this guards the full domain
    /// end-to-end.
    #[test]
    fn open_upvalue_preserves_full_u64_thread_id() {
        const BIG_TID: u64 = 0xFEDC_BA98_7654_3210;
        assert!(BIG_TID > i64::MAX as u64);
        let uv = UpVal::open(BIG_TID, StackIdx(9));
        assert_eq!(uv.try_open_payload(), Some((BIG_TID, StackIdx(9))));
        assert!(uv.is_open());
        assert_eq!(uv.try_closed_value(), None);
    }

    /// `closed_value()` on an open upvalue reports `Nil`, matching the value
    /// its closed slot held under the previous three-`Cell` layout (the
    /// byte-identical edge preserved by the tagged-`Cell` representation).
    #[test]
    fn open_upvalue_closed_value_reports_nil() {
        let uv = UpVal::open(3, StackIdx(1));
        assert!(uv.is_open());
        assert_eq!(uv.closed_value(), LuaValue::Nil);
    }
}
