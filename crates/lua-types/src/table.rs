//! Lua table implementation (array + hash hybrid).
//!
//! Closely mirrors `reference/lua-5.4.7/src/ltable.c`'s algorithms (see
//! below). Lives in `lua-types` because `LuaValue::Table(GcRef<LuaTable>)`
//! is defined here and the table storage must be reachable without
//! depending on `lua-vm`. The crate `lua_unsafe = "forbid"` lint is
//! preserved.
//!
//! # Interior mutability
//!
//! `GcRef<T>` only yields `&T` on deref, so the mutable algorithms in
//! C-Lua's `ltable.c` (which write through `Table *`) must operate
//! through a `RefCell`. The split is:
//!
//! * `LuaTable` — outer handle. All public methods take `&self`.
//! * `TableInner` — storage + algorithms. All mutating methods are
//!   `&mut TableInner` and are reached via `inner.borrow_mut()`.
//!
//! The hash part uses Brent's variation of chained scatter tables.
//! The key invariant: if an element is not in its *main position*
//! (the slot its hash maps to), the colliding element *is* in its
//! own main position.

#[cfg(debug_assertions)]
use std::cell::Cell;
use std::cell::{RefCell, UnsafeCell};

use crate::closure::{LuaCClosure, LuaCFnPtr, LuaLClosure};
use crate::error::LuaError;
use crate::gc::GcRef;
use crate::string::LuaString;
use crate::userdata::LuaUserData;
use crate::value::{LuaThread, LuaValue};

// ── Constants ─────────────────────────────────────────────────────────────────

/// Largest `k` such that `2^k` fits in a signed `i32`.
const MAXABITS: u32 = (std::mem::size_of::<i32>() as u32) * 8 - 1;

/// Maximum size of the array part.
pub const MAXASIZE: u32 = 1u32 << MAXABITS;

/// Largest `k` such that `2^k` fits in a signed `i32` minus one (hash part).
pub const MAXHBITS: u32 = MAXABITS - 1;

/// Maximum size of the hash part (power-of-2 count of nodes).
const MAXHSIZE: u32 = 1u32 << MAXHBITS;

/// Minimum hash node count when lazily materializing a brand-new dummy table
/// on first non-array key insertion.
///
/// In workloads that create many tiny record-like tables (`binarytrees`),
/// a dummy→rehash path on every first insert adds avoidable overhead.
const DUMMY_TABLE_INIT_HASH_NODES: u32 = 1;

/// Bit 7 of `TableFlags`: when set, `alimit` is NOT the real array size.
const BIT_RAS: u8 = 1 << 7;

/// Soft cap on array growth in a single `raw_set` call.
///
/// Prevents pathological inserts of a far-away integer key (e.g.
/// `t[1<<30] = 1`) from allocating gigabytes when an array slot would
/// be the wrong choice; falls back to the hash part for keys above the
/// cap. Matches C-Lua's behavioural bound, which is governed by
/// `MAXASIZE` and the rehash density heuristic.
pub const ARRAY_GROW_CAP: u32 = 1u32 << 20;

/// Cap on total entries (array + hash). Growing a table past this with a
/// fresh key raises `LuaError::Memory` (pcall reports `"not enough memory"`),
/// emulating C-Lua's `malloc`-NULL termination of an unbounded
/// `for i = 1, math.huge do a[i] = ... end` loop.
///
/// Ideally this would be a byte budget rather than an entry count, but this
/// crate has no `LuaState`/heap context. VM-mediated table mutations account
/// buffer deltas at the wrapper layer; this local guard still prevents raw
/// table growth from attempting unbounded allocations before the VM can report
/// memory pressure. It is sized to comfortably hold realistic large tables
/// (a 10M-element array, issue #37) while keeping the unbounded-loop stress
/// tests terminating within the harness time and memory limits.
pub const TOTAL_GROW_CAP: usize = 1usize << 24;

const WEAK_KEYS: u8 = 1 << 0;
const WEAK_VALUES: u8 = 1 << 1;
const WEAK_MASK: u8 = WEAK_KEYS | WEAK_VALUES;
/// Bit 2 of `weak_mode`: caches that `self["__index"]` is `self` itself
/// (the standard Lua OOP pattern `Class.__index = Class`). Cleared on any
/// string-key mutation or weak pruning of this table.
const INDEX_IS_SELF: u8 = 1 << 2;
/// Bit 3 of `weak_mode`: caches that this table has neither a `__gc` nor a
/// `__mode` entry. Cleared on any string-key mutation or weak pruning.
const NO_GC_OR_MODE: u8 = 1 << 3;
/// Bit 4 of `weak_mode`: caches that this table has no `__newindex` entry.
/// Cleared on any string-key mutation or weak pruning.
const NO_NEWINDEX: u8 = 1 << 4;
const MT_CACHE_MASK: u8 = INDEX_IS_SELF | NO_GC_OR_MODE | NO_NEWINDEX;

// ── TableFlags ─────────────────────────────────────────────────────────────────

/// Bitfield for a [`LuaTable`]: lower bits record absent fast-access
/// metamethods; bit 7 encodes whether `alimit` is the real array size.
#[derive(Clone, Copy, Debug, Default)]
pub struct TableFlags(pub u8);

impl TableFlags {
    /// `isrealasize(t)` — bit 7 clear means alimit IS the real array size.
    #[inline]
    pub fn is_real_asize(self) -> bool {
        (self.0 & BIT_RAS) == 0
    }

    /// `setrealasize(t)` — clear bit 7 so alimit becomes the canonical size.
    #[inline]
    pub fn set_real_asize(&mut self) {
        self.0 &= !BIT_RAS;
    }

    /// `setnorealasize(t)` — set bit 7 so alimit is only a hint.
    #[inline]
    pub fn set_no_real_asize(&mut self) {
        self.0 |= BIT_RAS;
    }

    /// `invalidateTMcache(t)` — clear all fast-access metamethod bits.
    #[inline]
    pub fn invalidate_tm_cache(&mut self) {
        const MASK_FLAGS: u8 = 0x7F;
        self.0 &= !MASK_FLAGS;
    }
}

// ── TableNode ──────────────────────────────────────────────────────────────────

const TAG_NIL: u8 = 0;
const TAG_BOOL: u8 = 1;
const TAG_INT: u8 = 2;
const TAG_FLOAT: u8 = 3;
const TAG_LIGHT_C: u8 = 4;
const TAG_LIGHT_UD: u8 = 5;
const TAG_FIRST_COLLECTABLE: u8 = 6;
const TAG_SHORT_STR: u8 = 6;
const TAG_LONG_STR: u8 = 7;
const TAG_TABLE: u8 = 8;
const TAG_LUA_FN: u8 = 9;
const TAG_C_FN: u8 = 10;
const TAG_USERDATA: u8 = 11;
const TAG_THREAD: u8 = 12;
const TAG_DEAD_BIT: u8 = 0x80;

#[derive(Clone, Copy)]
#[repr(C)]
union RawPayload {
    zero: u64,
    b: bool,
    i: i64,
    f: f64,
    s: GcRef<LuaString>,
    t: GcRef<LuaTable>,
    lua_fn: GcRef<LuaLClosure>,
    c_fn: GcRef<LuaCClosure>,
    light_c: LuaCFnPtr,
    ud: GcRef<LuaUserData>,
    lud: *mut std::ffi::c_void,
    th: GcRef<LuaThread>,
}

const _: () = assert!(std::mem::size_of::<RawPayload>() == 8);

#[inline(always)]
fn pack_key(k: &LuaValue) -> (u8, RawPayload) {
    match *k {
        LuaValue::Nil => (TAG_NIL, RawPayload { zero: 0 }),
        LuaValue::Bool(b) => (TAG_BOOL, RawPayload { b }),
        LuaValue::Int(i) => (TAG_INT, RawPayload { i }),
        LuaValue::Float(f) => (TAG_FLOAT, RawPayload { f }),
        LuaValue::Str(s) => (
            if s.is_short() {
                TAG_SHORT_STR
            } else {
                TAG_LONG_STR
            },
            RawPayload { s },
        ),
        LuaValue::Table(t) => (TAG_TABLE, RawPayload { t }),
        LuaValue::LuaFn(lua_fn) => (TAG_LUA_FN, RawPayload { lua_fn }),
        LuaValue::CFn(c_fn) => (TAG_C_FN, RawPayload { c_fn }),
        LuaValue::LightCFn(light_c) => (TAG_LIGHT_C, RawPayload { light_c }),
        LuaValue::UserData(ud) => (TAG_USERDATA, RawPayload { ud }),
        LuaValue::LightUserData(lud) => (TAG_LIGHT_UD, RawPayload { lud }),
        LuaValue::Thread(th) => (TAG_THREAD, RawPayload { th }),
    }
}

#[allow(unsafe_code)]
#[inline(always)]
fn unpack_value(tag: u8, payload: RawPayload) -> LuaValue {
    // SAFETY: Every `TableNode` tag is written alongside the matching active
    // `RawPayload` variant by `pack_val`, `pack_key`, `set_short_str_key`, or
    // `TableNode::empty`. All union fields are `Copy` and keep exact pointer
    // provenance; callers strip `TAG_DEAD_BIT` only for non-dereferencing
    // raw-identity comparisons (`gc_identity_bits`).
    unsafe {
        match tag {
            TAG_NIL => LuaValue::Nil,
            TAG_BOOL => LuaValue::Bool(payload.b),
            TAG_INT => LuaValue::Int(payload.i),
            TAG_FLOAT => LuaValue::Float(payload.f),
            TAG_LIGHT_C => LuaValue::LightCFn(payload.light_c),
            TAG_LIGHT_UD => LuaValue::LightUserData(payload.lud),
            TAG_SHORT_STR | TAG_LONG_STR => LuaValue::Str(payload.s),
            TAG_TABLE => LuaValue::Table(payload.t),
            TAG_LUA_FN => LuaValue::LuaFn(payload.lua_fn),
            TAG_C_FN => LuaValue::CFn(payload.c_fn),
            TAG_USERDATA => LuaValue::UserData(payload.ud),
            TAG_THREAD => LuaValue::Thread(payload.th),
            _ => unreachable!(),
        }
    }
}

/// One node in a table's hash part (32 bytes = half a 64-byte cache line).
///
/// Storing `value` directly as a `LuaValue` avoids tag pack/unpack branches on
/// hot reads and writes, while packing `key` into `(key_tag, key_payload)`
/// shrinks the node from 40 bytes to 32 bytes (power-of-two stride, zero
/// cache-line splits, single-byte `TAG_SHORT_STR` / `TAG_DEAD_BIT` checks).
#[derive(Clone, Copy)]
pub struct TableNode {
    pub value: LuaValue,
    key_payload: RawPayload,
    /// Collision-chain offset (positive or negative; zero means end of chain).
    pub next: i32,
    /// Key tag; high bit (`TAG_DEAD_BIT`) marks a GC-tombstoned dead key.
    key_tag: u8,
}

const _: () = assert!(std::mem::size_of::<TableNode>() == 32);

impl TableNode {
    #[inline(always)]
    fn empty() -> Self {
        TableNode {
            value: LuaValue::Nil,
            key_payload: RawPayload { zero: 0 },
            next: 0,
            key_tag: TAG_NIL,
        }
    }

    #[inline(always)]
    fn val_is_nil(&self) -> bool {
        matches!(self.value, LuaValue::Nil)
    }

    #[inline(always)]
    fn value(&self) -> LuaValue {
        self.value.load()
    }

    #[inline(always)]
    fn set_value(&mut self, v: LuaValue) {
        self.value = v;
    }

    #[inline(always)]
    fn set_value_nil(&mut self) {
        self.value = LuaValue::Nil;
    }

    #[inline(always)]
    fn key_is_nil(&self) -> bool {
        self.key_tag == TAG_NIL
    }

    #[inline(always)]
    fn key_is_dead(&self) -> bool {
        (self.key_tag & TAG_DEAD_BIT) != 0
    }

    #[inline(always)]
    fn key_is_collectable(&self) -> bool {
        self.key_tag >= TAG_FIRST_COLLECTABLE && (self.key_tag & TAG_DEAD_BIT) == 0
    }

    #[inline(always)]
    fn mark_dead_if_collectable(&mut self) {
        if (self.key_tag & TAG_DEAD_BIT) == 0 && self.key_tag >= TAG_FIRST_COLLECTABLE {
            self.key_tag |= TAG_DEAD_BIT;
        }
    }

    #[inline(always)]
    fn key_is_int(&self) -> bool {
        self.key_tag == TAG_INT
    }

    #[inline(always)]
    fn key_int(&self) -> i64 {
        debug_assert_eq!(self.key_tag, TAG_INT);
        match unpack_value(TAG_INT, self.key_payload) {
            LuaValue::Int(i) => i,
            _ => unreachable!(),
        }
    }

    #[inline(always)]
    fn key_short_str(&self) -> Option<GcRef<LuaString>> {
        if self.key_tag == TAG_SHORT_STR {
            match unpack_value(TAG_SHORT_STR, self.key_payload) {
                LuaValue::Str(s) => Some(s),
                _ => unreachable!(),
            }
        } else {
            None
        }
    }

    #[inline(always)]
    fn key_value(&self) -> LuaValue {
        debug_assert!(!self.key_is_dead());
        unpack_value(self.key_tag, self.key_payload)
    }

    #[inline(always)]
    fn dead_key_identity(&self) -> Option<usize> {
        let raw = unpack_value(self.key_tag & !TAG_DEAD_BIT, self.key_payload);
        gc_identity_bits(&raw)
    }

    #[inline(always)]
    fn set_key(&mut self, k: &LuaValue) {
        let (tag, payload) = pack_key(k);
        self.key_tag = tag;
        self.key_payload = payload;
    }

    #[inline(always)]
    fn set_short_str_key(&mut self, s: GcRef<LuaString>) {
        debug_assert!(s.is_short());
        self.key_tag = TAG_SHORT_STR;
        self.key_payload = RawPayload { s };
    }

    #[inline(always)]
    fn copy_entry_from(&mut self, src: &TableNode) {
        self.key_tag = src.key_tag;
        self.key_payload = src.key_payload;
        self.value = src.value.load();
    }
}

fn lua_string_content_eq(a: &GcRef<LuaString>, b: &GcRef<LuaString>) -> bool {
    GcRef::ptr_eq(a, b) || (a.hash() == b.hash() && lua_string_bytes_eq_cold(a, b))
}

#[inline(always)]
fn lua_string_content_eq_with_hash(
    a: &GcRef<LuaString>,
    b: &GcRef<LuaString>,
    b_hash: u32,
) -> bool {
    GcRef::ptr_eq(a, b) || (a.hash() == b_hash && lua_string_bytes_eq_cold(a, b))
}

#[cold]
#[inline(never)]
fn lua_string_bytes_eq_cold(a: &GcRef<LuaString>, b: &GcRef<LuaString>) -> bool {
    a.as_bytes() == b.as_bytes()
}

/// Outcome of [`LuaTable::try_insert_absent_short_str`], telling the VM whether a
/// new key was inserted (needing a key write barrier) and whether backing
/// buffers resized (needing a pacer byte-delta adjustment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortStrSetOutcome {
    Updated,
    InsertedNoResize,
    InsertedResized(isize),
}

// ── TableSlotRef ───────────────────────────────────────────────────────────────

/// Internal slot reference returned by the "get" family of functions.
///
/// Replaces C's `const TValue *` pattern, which may point into either
/// the array part, the hash part, or the static `absentkey` sentinel.
#[derive(Debug, Clone, Copy)]
pub enum TableSlotRef {
    /// Key lives in the array part at this 0-based index.
    Array(usize),
    /// Key lives in the hash part at this 0-based node index.
    Hash(usize),
    /// Key is absent from the table (C: `&absentkey`).
    Absent,
}

// ── ceil_log2 ─────────────────────────────────────────────────────────────────

/// Computes `ceil(log2(x))`; returns the minimum `k` such that `2^k >= x`.
fn ceil_log2(x: u32) -> i32 {
    static LOG_2: [u8; 256] = [
        0, 1, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 4, 4, 4, 4, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5,
        5, 5, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6,
        6, 6, 6, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
        7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
        7, 7, 7, 7, 7, 7, 7, 7, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8,
        8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8,
        8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8,
        8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8,
        8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8, 8,
    ];
    let mut l: i32 = 0;
    let mut x = x.wrapping_sub(1);
    while x >= 256 {
        l += 8;
        x >>= 8;
    }
    l + LOG_2[x as usize] as i32
}

// ── float hash (frexp-based) ──────────────────────────────────────────────────

/// Hash a `f64` to an `i32` bucket index.
///
/// Uses `frexp` decomposition to produce a well-distributed integer hash.
/// Handles inf/NaN by returning 0.
///
fn hash_float(n: f64) -> i32 {
    if n.is_nan() || n.is_infinite() {
        return 0;
    }
    let (mantissa, exp) = frexp(n);
    let scaled = mantissa * -(i32::MIN as f64);
    let ni = scaled as i64;
    if ni as f64 != scaled {
        return 0;
    }
    let u = (exp as u32).wrapping_add(ni as u32);
    if u <= i32::MAX as u32 {
        u as i32
    } else {
        !(u as i32)
    }
}

/// Decompose `x` into mantissa ∈ `[0.5, 1)` and integer exponent.
fn frexp(x: f64) -> (f64, i32) {
    if x == 0.0 || x.is_nan() || x.is_infinite() {
        return (x, 0);
    }
    let bits = x.to_bits();
    let exp_bits = ((bits >> 52) & 0x7FFu64) as i32;
    if exp_bits == 0 {
        let scaled = x * (2.0f64.powi(64));
        let (m, e) = frexp(scaled);
        return (m, e - 64);
    }
    let exp = exp_bits - 1022;
    let mantissa_bits = (bits & !(0x7FFu64 << 52)) | (0x3FEu64 << 52);
    (f64::from_bits(mantissa_bits), exp)
}

// ── TableInner ─────────────────────────────────────────────────────────────────

const NODE_POOL_MAX_LSIZE: usize = 7; // power-of-two lengths 1, 2, 4, 8, 16, 32, 64, 128
const NODE_POOL_CAPS: [usize; NODE_POOL_MAX_LSIZE + 1] =
    [32768, 32768, 32768, 8192, 4096, 2048, 1024, 512];
const ARRAY_POOL_MAX_LEN: usize = 16; // exact lengths 1..=16
const ARRAY_POOL_CAP_SMALL: usize = 16384; // lengths 1..=8
const ARRAY_POOL_CAP_MED: usize = 4096; // lengths 9..=16
const ARRAY_POW2_BUCKETS: usize = 4; // power-of-two lengths 32, 64, 128, 256
const ARRAY_POW2_CAPS: [usize; ARRAY_POW2_BUCKETS] = [2048, 1024, 512, 256];

thread_local! {
    static SMALL_NODE_POOL: RefCell<[Vec<Box<[TableNode]>>; NODE_POOL_MAX_LSIZE + 1]> = const {
        RefCell::new([
            Vec::new(), Vec::new(), Vec::new(), Vec::new(),
            Vec::new(), Vec::new(), Vec::new(), Vec::new(),
        ])
    };
    static SMALL_ARRAY_POOL: RefCell<[Vec<Box<[LuaValue]>>; ARRAY_POOL_MAX_LEN]> = const {
        RefCell::new([
            Vec::new(), Vec::new(), Vec::new(), Vec::new(),
            Vec::new(), Vec::new(), Vec::new(), Vec::new(),
            Vec::new(), Vec::new(), Vec::new(), Vec::new(),
            Vec::new(), Vec::new(), Vec::new(), Vec::new(),
        ])
    };
    static POW2_ARRAY_POOL: RefCell<[Vec<Box<[LuaValue]>>; ARRAY_POW2_BUCKETS]> = const {
        RefCell::new([
            Vec::new(), Vec::new(), Vec::new(), Vec::new(),
        ])
    };
}

/// Release all cached small table node and array slices on the current thread.
pub fn clear_thread_local_pools() {
    SMALL_NODE_POOL.with(|pool| {
        if let Ok(mut buckets) = pool.try_borrow_mut() {
            for bucket in buckets.iter_mut() {
                *bucket = Vec::new();
            }
        }
    });
    SMALL_ARRAY_POOL.with(|pool| {
        if let Ok(mut buckets) = pool.try_borrow_mut() {
            for bucket in buckets.iter_mut() {
                *bucket = Vec::new();
            }
        }
    });
    POW2_ARRAY_POOL.with(|pool| {
        if let Ok(mut buckets) = pool.try_borrow_mut() {
            for bucket in buckets.iter_mut() {
                *bucket = Vec::new();
            }
        }
    });
}

#[inline]
fn alloc_node_slice(lsize: u8) -> Box<[TableNode]> {
    let idx = lsize as usize;
    if idx <= NODE_POOL_MAX_LSIZE {
        if let Some(mut buf) = SMALL_NODE_POOL.with(|pool| pool.borrow_mut()[idx].pop()) {
            buf.fill(TableNode::empty());
            return buf;
        }
    }
    let actual_size = 1usize << lsize;
    vec![TableNode::empty(); actual_size].into_boxed_slice()
}

#[inline]
fn recycle_node_slice(buf: Box<[TableNode]>, lsize: u8) {
    let idx = lsize as usize;
    if idx <= NODE_POOL_MAX_LSIZE && buf.len() == (1usize << idx) {
        let _ = SMALL_NODE_POOL.try_with(|pool| {
            let mut pools = pool.borrow_mut();
            let bucket = &mut pools[idx];
            if bucket.len() < NODE_POOL_CAPS[idx] {
                bucket.push(buf);
            }
        });
    }
}

#[inline(always)]
fn pow2_array_bucket(len: usize) -> Option<usize> {
    match len {
        32 => Some(0),
        64 => Some(1),
        128 => Some(2),
        256 => Some(3),
        _ => None,
    }
}

#[inline]
fn pop_array_slice_unfilled(len: usize) -> Option<Box<[LuaValue]>> {
    if len <= ARRAY_POOL_MAX_LEN {
        SMALL_ARRAY_POOL.with(|pool| pool.borrow_mut()[len - 1].pop())
    } else if let Some(b) = pow2_array_bucket(len) {
        POW2_ARRAY_POOL.with(|pool| pool.borrow_mut()[b].pop())
    } else {
        None
    }
}

#[inline]
fn alloc_array_slice(len: usize) -> Box<[LuaValue]> {
    if len == 0 {
        return Box::default();
    }
    if let Some(mut buf) = pop_array_slice_unfilled(len) {
        buf.fill(LuaValue::Nil);
        return buf;
    }
    vec![LuaValue::Nil; len].into_boxed_slice()
}

#[inline]
fn recycle_array_slice(buf: Box<[LuaValue]>) {
    let len = buf.len();
    if (1..=ARRAY_POOL_MAX_LEN).contains(&len) {
        let _ = SMALL_ARRAY_POOL.try_with(|pool| {
            let mut pools = pool.borrow_mut();
            let bucket = &mut pools[len - 1];
            let cap = if len <= 8 {
                ARRAY_POOL_CAP_SMALL
            } else {
                ARRAY_POOL_CAP_MED
            };
            if bucket.len() < cap {
                bucket.push(buf);
            }
        });
    } else if let Some(b) = pow2_array_bucket(len) {
        let _ = POW2_ARRAY_POOL.try_with(|pool| {
            let mut pools = pool.borrow_mut();
            let bucket = &mut pools[b];
            if bucket.len() < ARRAY_POW2_CAPS[b] {
                bucket.push(buf);
            }
        });
    }
}

impl Drop for TableInner {
    fn drop(&mut self) {
        if !self.node.is_empty() {
            let buf = std::mem::take(&mut self.node);
            recycle_node_slice(buf, self.lsizenode);
        }
        if !self.array.is_empty() {
            let buf = std::mem::take(&mut self.array);
            recycle_array_slice(buf);
        }
    }
}

/// Hybrid array + hash storage backing a [`LuaTable`].
///
/// All mutating algorithms live as `&mut TableInner` methods so they
/// can be called from the outer `&self` API via `RefCell::borrow_mut`.
#[repr(C)]
pub struct TableInner {
    /// Hash part (placed first in Cache Line 0 of `GcBox<LuaTable>`).
    pub node: Box<[TableNode]>,
    /// Free-slot search cursor for `get_free_pos`; [`NO_LASTFREE`] means the
    /// table has no allocated hash part (`isdummy` in C).
    pub lastfree: u32,
    pub alimit: u32,
    pub flags: TableFlags,
    pub lsizenode: u8,
    weak_mode: u8,
    metatable: Option<GcRef<LuaTable>>,
    /// Array part (placed in bytes 64..80 of `GcBox<LuaTable>` so hash-only
    /// objects and metatables stay inside Cache Line 0).
    pub array: Box<[LuaValue]>,
}

/// Sentinel for [`TableInner::lastfree`]: no allocated hash part.
pub const NO_LASTFREE: u32 = u32::MAX;

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<TableInner>() == 56);
#[cfg(all(target_pointer_width = "64", not(debug_assertions)))]
const _: () = assert!(std::mem::size_of::<LuaTable>() == 56);
#[cfg(all(target_pointer_width = "64", not(debug_assertions)))]
const _: () = assert!(std::mem::size_of::<lua_gc::GcBox<LuaTable>>() == 80);

impl TableInner {
    fn new() -> Self {
        TableInner {
            node: Box::default(),
            lastfree: NO_LASTFREE,
            alimit: 0,
            flags: TableFlags(0x7F),
            lsizenode: 0,
            weak_mode: 0,
            metatable: None,
            array: Box::default(),
        }
    }

    /// `isdummy(t)` — true when the table has no allocated hash part.
    #[inline]
    fn is_dummy(&self) -> bool {
        self.lastfree == NO_LASTFREE
    }

    /// `sizenode(t)` — nominal hash-part capacity (`1 << lsizenode`).
    #[inline]
    fn sizenode(&self) -> u32 {
        1u32 << self.lsizenode
    }

    /// `allocsizenode(t)` — 0 when dummy, else `1 << lsizenode`.
    #[inline]
    fn alloc_sizenode(&self) -> u32 {
        if self.is_dummy() {
            0
        } else {
            self.sizenode()
        }
    }

    /// `isrealasize(t)` accessor.
    #[inline]
    fn is_real_asize(&self) -> bool {
        self.flags.is_real_asize()
    }

    /// `ispow2(x)` — C treats 0 as a power of two.
    #[inline]
    fn is_pow2(x: u32) -> bool {
        x == 0 || x.is_power_of_two()
    }

    /// Returns the real size of the array part. C: `luaH_realasize`.
    fn real_asize(&self) -> u32 {
        if self.limit_equals_asize() {
            return self.alimit;
        }
        let mut size = self.alimit;
        size |= size >> 1;
        size |= size >> 2;
        size |= size >> 4;
        size |= size >> 8;
        size |= size >> 16;
        size = size.wrapping_add(1);
        debug_assert!(Self::is_pow2(size) && size / 2 < self.alimit && self.alimit < size);
        size
    }

    #[inline]
    fn limit_equals_asize(&self) -> bool {
        self.is_real_asize() || Self::is_pow2(self.alimit)
    }

    fn is_pow2_real_asize(&self) -> bool {
        !self.is_real_asize() || Self::is_pow2(self.alimit)
    }

    fn set_limit_to_size(&mut self) -> u32 {
        self.alimit = self.real_asize();
        self.flags.set_real_asize();
        self.alimit
    }

    // ── Hash helper functions ──────────────────────────────────────────────

    fn hash_idx_for_int(&self, i: i64) -> usize {
        let ui = i as u64;
        let sn = self.sizenode() as usize;
        let modulo = (sn - 1) | 1;
        if ui <= i32::MAX as u64 {
            (ui as usize) % modulo
        } else {
            (ui as usize) % modulo
        }
    }

    #[inline]
    fn hashpow2_idx(&self, h: u32) -> usize {
        (h & (self.sizenode() - 1)) as usize
    }

    #[inline]
    fn hashmod_idx(&self, h: usize) -> usize {
        let sn = self.sizenode() as usize;
        let modulo = (sn - 1) | 1;
        h % modulo
    }

    fn main_position(&self, key: &LuaValue) -> usize {
        match key {
            LuaValue::Int(i) => self.hash_idx_for_int(*i),
            LuaValue::Float(f) => {
                let h = hash_float(*f);
                self.hashmod_idx(h as usize)
            }
            LuaValue::Str(s) if s.is_short() => self.hashpow2_idx(s.hash()),
            LuaValue::Str(s) => self.hashpow2_idx(s.hash()),
            LuaValue::Bool(false) => self.hashpow2_idx(0),
            LuaValue::Bool(true) => self.hashpow2_idx(1),
            LuaValue::LightUserData(p) => {
                let h = (*p as usize as u32) as usize;
                self.hashmod_idx(h)
            }
            LuaValue::LightCFn(f) => {
                let h = (*f as u32) as usize;
                self.hashmod_idx(h)
            }
            LuaValue::Table(t) => {
                let h = (GcRef::identity(t) as u32) as usize;
                self.hashmod_idx(h)
            }
            LuaValue::LuaFn(cl) => {
                let h = (GcRef::identity(cl) as u32) as usize;
                self.hashmod_idx(h)
            }
            LuaValue::CFn(cl) => {
                let h = (GcRef::identity(cl) as u32) as usize;
                self.hashmod_idx(h)
            }
            LuaValue::UserData(u) => {
                let h = (GcRef::identity(u) as u32) as usize;
                self.hashmod_idx(h)
            }
            LuaValue::Thread(th) => {
                let h = (GcRef::identity(th) as u32) as usize;
                self.hashmod_idx(h)
            }
            LuaValue::Nil => 0,
        }
    }

    fn main_position_from_node(&self, nd: usize) -> usize {
        let key = self.node[nd].key_value();
        self.main_position(&key)
    }

    // ── Key equality ───────────────────────────────────────────────────────

    fn equal_key(k1: &LuaValue, n2: &TableNode) -> bool {
        if n2.key_is_dead() {
            return false;
        }
        let n2_key = n2.key_value();
        let types_match = std::mem::discriminant(k1) == std::mem::discriminant(&n2_key);
        if !types_match {
            return false;
        }
        match &n2_key {
            LuaValue::Nil => true,
            LuaValue::Bool(b) => matches!(k1, LuaValue::Bool(b2) if b == b2),
            LuaValue::Int(ni) => matches!(k1, LuaValue::Int(ki) if ki == ni),
            LuaValue::Float(nf) => matches!(k1, LuaValue::Float(kf) if kf == nf),
            LuaValue::LightUserData(np) => matches!(k1, LuaValue::LightUserData(kp) if kp == np),
            LuaValue::LightCFn(nf) => {
                matches!(k1, LuaValue::LightCFn(kf) if kf == nf)
            }
            LuaValue::Str(ns) if ns.is_long() => {
                if let LuaValue::Str(ks) = k1 {
                    lua_string_content_eq(ks, ns)
                } else {
                    false
                }
            }
            _ => Self::gc_ptr_eq(k1, &n2_key),
        }
    }

    fn gc_ptr_eq(a: &LuaValue, b: &LuaValue) -> bool {
        match (a, b) {
            (LuaValue::Str(sa), LuaValue::Str(sb)) => GcRef::ptr_eq(sa, sb),
            (LuaValue::Table(ta), LuaValue::Table(tb)) => GcRef::ptr_eq(ta, tb),
            (LuaValue::LuaFn(fa), LuaValue::LuaFn(fb)) => {
                GcRef::ptr_eq(fa, fb)
            }
            (LuaValue::CFn(fa), LuaValue::CFn(fb)) => {
                GcRef::ptr_eq(fa, fb)
            }
            (LuaValue::UserData(ua), LuaValue::UserData(ub)) => GcRef::ptr_eq(ua, ub),
            (LuaValue::Thread(ta), LuaValue::Thread(tb)) => GcRef::ptr_eq(ta, tb),
            _ => false,
        }
    }

    // ── Generic hash-part lookup ───────────────────────────────────────────

    fn get_generic_slot(&self, key: &LuaValue) -> TableSlotRef {
        if self.is_dummy() {
            return TableSlotRef::Absent;
        }
        let mut n = self.main_position(key);
        loop {
            if Self::equal_key(key, &self.node[n]) {
                return TableSlotRef::Hash(n);
            }
            let nx = self.node[n].next;
            if nx == 0 {
                return TableSlotRef::Absent;
            }
            n = (n as isize + nx as isize) as usize;
        }
    }

    /// `get_generic_slot` for the `next`-position lookup only: dead-key
    /// tombstones match by raw pointer bits without dereferencing (C's
    /// `equalkey` with `deadok` in `luaH_next`), so iteration can continue
    /// past a key whose object died mid-loop. Never used by get/set —
    /// matching a dead node there would store a live value behind a
    /// dangling key.
    fn get_generic_slot_deadok(&self, key: &LuaValue) -> TableSlotRef {
        if self.is_dummy() {
            return TableSlotRef::Absent;
        }
        let mut n = self.main_position(key);
        loop {
            let node = &self.node[n];
            let matched = if node.key_is_dead() {
                match (gc_identity_bits(key), node.dead_key_identity()) {
                    (Some(a), Some(b)) => a == b,
                    _ => false,
                }
            } else {
                Self::equal_key(key, node)
            };
            if matched {
                return TableSlotRef::Hash(n);
            }
            let nx = node.next;
            if nx == 0 {
                return TableSlotRef::Absent;
            }
            n = (n as isize + nx as isize) as usize;
        }
    }

    // ── arrayindex / findindex ─────────────────────────────────────────────

    fn array_index(k: i64) -> u32 {
        let uk = k as u64;
        if uk.wrapping_sub(1) < MAXASIZE as u64 {
            k as u32
        } else {
            0
        }
    }

    /// Find the linear traversal position of `key`. Returns 0 for `Nil`
    /// (first iteration). Errors with `"invalid key to 'next'"` when
    /// the key is non-nil and not present in the table.
    ///
    /// An integer-valued [`LuaValue::Float`] resumption key is normalised to
    /// the equivalent [`LuaValue::Int`] before the array-index / hash lookup,
    /// mirroring `new_key`'s unconditional float→int key normalisation: keys
    /// are *stored* as `Int(k)`, so a resumption probe of `Float(k.0)` must
    /// resolve to the same slot the loop variable produced. On the float-only
    /// legacy model (5.1/5.2) the loop variable IS a float (`1.0, 2.0, …`),
    /// so `next(t, k)` legitimately receives `Float(k.0)` and reference Lua
    /// finds it. On the dual model (5.3+) integer loop variables stay `Int`,
    /// so this path is normally unreached; reference 5.4/5.5 would *reject* a
    /// hand-written `next(t, 2.0)` against an `Int(2)` key, but that requires
    /// user code to pass a float literal to `next`, which no official suite
    /// file does. A fully version-faithful gate (normalise only on
    /// `FloatOnly`) needs the [`crate::version::LuaVersion`] threaded into
    /// `next_pair`, which would change the public `next_pair`/`try_next_pair`
    /// signatures and the `lua-vm` callers (`state.rs:1108`,
    /// `debug.rs:138`) — out of this file's scope.
    fn find_index(&self, key: &LuaValue, asize: u32) -> Result<u32, LuaError> {
        if matches!(key, LuaValue::Nil) {
            return Ok(0);
        }
        let i = if let LuaValue::Int(k) = key {
            Self::array_index(*k)
        } else {
            0
        };
        if i.wrapping_sub(1) < asize {
            return Ok(i);
        }
        let slot = self.get_generic_slot_deadok(key);
        match slot {
            TableSlotRef::Absent => Err(LuaError::runtime(format_args!("invalid key to 'next'"))),
            TableSlotRef::Hash(node_idx) => Ok((node_idx as u32 + 1) + asize),
            TableSlotRef::Array(_) => unreachable!("getgeneric returned Array slot"),
        }
    }

    /// Iteration step: given a key (`Nil` for first call), return the
    /// next `(key, value)` pair in C-Lua's array-then-hash order.
    fn next_pair(&self, key: &LuaValue) -> Result<Option<(LuaValue, LuaValue)>, LuaError> {
        let asize = self.real_asize();
        let i = self.find_index(key, asize)?;
        let mut i = i as usize;
        while i < asize as usize {
            if !matches!(self.array[i], LuaValue::Nil) {
                return Ok(Some((LuaValue::Int((i + 1) as i64), self.array[i].clone())));
            }
            i += 1;
        }
        let mut hi = i.saturating_sub(asize as usize);
        while hi < self.node.len() {
            if !self.node[hi].val_is_nil() {
                return Ok(Some((
                    self.node[hi].key_value(),
                    self.node[hi].value(),
                )));
            }
            hi += 1;
        }
        Ok(None)
    }

    // ── Rehash helpers ─────────────────────────────────────────────────────

    fn compute_sizes(nums: &[u32], pna: &mut u32) -> u32 {
        let mut twotoi: u32 = 1;
        let mut a: u32 = 0;
        let mut na: u32 = 0;
        let mut optimal: u32 = 0;
        for i in 0..nums.len() {
            if twotoi == 0 || *pna <= twotoi / 2 {
                break;
            }
            a += nums[i];
            if a > twotoi / 2 {
                optimal = twotoi;
                na = a;
            }
            twotoi = twotoi.wrapping_mul(2);
        }
        debug_assert!(optimal == 0 || optimal / 2 < na && na <= optimal);
        *pna = na;
        optimal
    }

    fn count_int(key: i64, nums: &mut [u32]) -> bool {
        let k = Self::array_index(key);
        if k != 0 {
            nums[ceil_log2(k) as usize] += 1;
            true
        } else {
            false
        }
    }

    fn num_use_array(&self, nums: &mut [u32]) -> u32 {
        debug_assert!(
            self.is_real_asize(),
            "numusearray: alimit must be real size"
        );
        let asize = self.alimit as usize;
        let mut ause: u32 = 0;
        let mut i: usize = 1;
        let mut ttlg: usize = 1;
        for lg in 0..=(MAXABITS as usize) {
            let mut lc: u32 = 0;
            let lim = if ttlg > asize { asize } else { ttlg };
            if i > lim {
                break;
            }
            while i <= lim {
                if !matches!(self.array[i - 1], LuaValue::Nil) {
                    lc += 1;
                }
                i += 1;
            }
            nums[lg] += lc;
            ause += lc;
            ttlg = ttlg.saturating_mul(2);
        }
        ause
    }

    fn num_use_hash(&self, nums: &mut [u32], pna: &mut u32) -> i32 {
        let mut totaluse: i32 = 0;
        let mut ause: u32 = 0;
        let mut i = self.node.len();
        while i > 0 {
            i -= 1;
            let n = &self.node[i];
            if !n.val_is_nil() {
                if n.key_is_int() {
                    if Self::count_int(n.key_int(), nums) {
                        ause += 1;
                    }
                }
                totaluse += 1;
            }
        }
        *pna += ause;
        totaluse
    }

    /// Rebuild the array part to exactly `new_size` slots, preserving the
    /// live prefix and `Nil`-filling any growth tail.
    ///
    /// This is the array-part analogue of [`Self::set_node_vector`]: with a
    /// boxed slice there is no in-place `truncate`/`resize_with`, so every
    /// size change allocates a fresh box, moves the survivors (the prefix
    /// `[0, min(old_len, new_size))`) into it by value — no clone — and
    /// swaps it in. On grow the appended tail is `Nil`; on shrink the
    /// dropped suffix is freed with the old box. The caller owns the
    /// `alimit` bookkeeping and any re-insertion of displaced keys, exactly
    /// as with the prior `Vec` code.
    fn set_array_size(&mut self, new_size: usize) {
        let old_len = self.array.len();
        if new_size == old_len {
            return;
        }
        if new_size == 0 {
            let old = std::mem::take(&mut self.array);
            recycle_array_slice(old);
            return;
        }
        if let Some(mut buf) = pop_array_slice_unfilled(new_size) {
            let old = std::mem::take(&mut self.array);
            let keep = old_len.min(new_size);
            if keep > 0 {
                buf[..keep].copy_from_slice(&old[..keep]);
            }
            if new_size > keep {
                buf[keep..].fill(LuaValue::Nil);
            }
            if old_len > 0 {
                recycle_array_slice(old);
            }
            self.array = buf;
            return;
        }
        let old = std::mem::take(&mut self.array);
        let keep = old_len.min(new_size);
        let mut survivors = old.into_vec();
        survivors.truncate(keep);
        survivors.reserve_exact(new_size - keep);
        survivors.resize_with(new_size, || LuaValue::Nil);
        self.array = survivors.into_boxed_slice();
    }

    fn set_node_vector(&mut self, size: u32) -> Result<(), LuaError> {
        let old = std::mem::take(&mut self.node);
        let old_lsize = self.lsizenode;
        if !old.is_empty() {
            recycle_node_slice(old, old_lsize);
        }
        if size == 0 {
            self.lsizenode = 0;
            self.lastfree = NO_LASTFREE;
        } else {
            let lsize = ceil_log2(size);
            if lsize as u32 > MAXHBITS || (1u32 << lsize) > MAXHSIZE {
                return Err(LuaError::runtime(format_args!("table overflow")));
            }
            let actual_size = 1u32 << lsize;
            self.node = alloc_node_slice(lsize as u8);
            self.lsizenode = lsize as u8;
            self.lastfree = actual_size;
        }
        Ok(())
    }

    /// Resize the table to new array and hash sizes.
    fn resize(&mut self, new_asize: u32, nhsize: u32) -> Result<(), LuaError> {
        let old_asize = self.set_limit_to_size();

        let (mut new_hash_node, mut new_hash_lsize, mut new_hash_lastfree) = if nhsize == 0 {
            (Box::default(), 0u8, NO_LASTFREE)
        } else {
            let lsize = ceil_log2(nhsize);
            if lsize as u32 > MAXHBITS || (1u32 << lsize) > MAXHSIZE {
                return Err(LuaError::runtime(format_args!("table overflow")));
            }
            let actual_size = 1u32 << lsize;
            (alloc_node_slice(lsize as u8), lsize as u8, actual_size)
        };

        if new_asize < old_asize {
            let migrate_end = (old_asize as usize).min(self.array.len());
            let detached: Vec<(i64, LuaValue)> = ((new_asize as usize)..migrate_end)
                .filter(|&i| !matches!(self.array[i], LuaValue::Nil))
                .map(|i| ((i + 1) as i64, self.array[i].clone()))
                .collect();
            self.set_array_size(new_asize as usize);
            self.alimit = new_asize;

            std::mem::swap(&mut self.node, &mut new_hash_node);
            std::mem::swap(&mut self.lsizenode, &mut new_hash_lsize);
            std::mem::swap(&mut self.lastfree, &mut new_hash_lastfree);

            for (key, v) in detached {
                self.set_int(key, v)?;
            }

            self.alimit = old_asize;
            std::mem::swap(&mut self.node, &mut new_hash_node);
            std::mem::swap(&mut self.lsizenode, &mut new_hash_lsize);
            std::mem::swap(&mut self.lastfree, &mut new_hash_lastfree);
        }

        self.set_array_size(new_asize as usize);

        std::mem::swap(&mut self.node, &mut new_hash_node);
        std::mem::swap(&mut self.lsizenode, &mut new_hash_lsize);
        std::mem::swap(&mut self.lastfree, &mut new_hash_lastfree);
        self.alimit = new_asize;

        for n in new_hash_node.iter() {
            if !n.val_is_nil() {
                let k = n.key_value();
                let v = n.value();
                self.set(&k, v)?;
            }
        }
        if !new_hash_node.is_empty() {
            recycle_node_slice(new_hash_node, new_hash_lsize);
        }

        Ok(())
    }

    fn rehash(&mut self, extra_key: &LuaValue) -> Result<(), LuaError> {
        let mut nums = [0u32; MAXABITS as usize + 1];
        self.set_limit_to_size();

        let na = self.num_use_array(&mut nums);
        let mut na = na;
        let mut totaluse = na as i32;

        totaluse += self.num_use_hash(&mut nums, &mut na);

        if let LuaValue::Int(ek) = extra_key {
            if Self::count_int(*ek, &mut nums) {
                na += 1;
            }
        }
        totaluse += 1;

        let asize = Self::compute_sizes(&nums, &mut na);

        let nh = (totaluse - na as i32).max(0) as u32;
        self.resize(asize, nh)
    }

    fn get_free_pos(&mut self) -> Option<usize> {
        if self.is_dummy() {
            return None;
        }
        loop {
            if self.lastfree == NO_LASTFREE {
                return None;
            }
            if self.lastfree == 0 {
                self.lastfree = NO_LASTFREE;
                return None;
            }
            let idx = (self.lastfree - 1) as usize;
            self.lastfree = idx as u32;
            if self.node[idx].key_is_nil() {
                return Some(idx);
            }
        }
    }

    fn find_chain_predecessor(&self, idx: usize) -> Option<usize> {
        self.node
            .iter()
            .enumerate()
            .find(|(prev, node)| {
                node.next != 0 && (*prev as isize + node.next as isize) == idx as isize
            })
            .map(|(prev, _)| prev)
    }

    fn clear_node(&mut self, idx: usize) {
        self.node[idx] = TableNode::empty();
    }

    fn remove_hash_node(&mut self, idx: usize) {
        if let Some(prev) = self.find_chain_predecessor(idx) {
            let next = self.node[idx].next;
            self.node[prev].next = if next == 0 {
                0
            } else {
                let target = idx as isize + next as isize;
                (target - prev as isize) as i32
            };
            self.clear_node(idx);
            return;
        }

        let next = self.node[idx].next;
        if next == 0 {
            self.clear_node(idx);
            return;
        }

        let next_idx = (idx as isize + next as isize) as usize;
        let moved = self.node[next_idx];
        self.node[idx].copy_entry_from(&moved);
        self.node[idx].next = if moved.next == 0 {
            0
        } else {
            let target = next_idx as isize + moved.next as isize;
            (target - idx as isize) as i32
        };
        self.clear_node(next_idx);
    }

    fn clear_dead_hash_node(&mut self, idx: usize) {
        self.remove_hash_node(idx);
    }

    fn new_key(&mut self, key: &LuaValue, value: LuaValue) -> Result<(), LuaError> {
        if matches!(key, LuaValue::Nil) {
            return Err(LuaError::runtime(format_args!("table index is nil")));
        }
        let normalised_key;
        let key = if let LuaValue::Float(f) = key {
            let f = *f;
            if f.is_nan() {
                return Err(LuaError::runtime(format_args!("table index is NaN")));
            }
            let k = f as i64;
            if k as f64 == f {
                normalised_key = LuaValue::Int(k);
                &normalised_key
            } else {
                key
            }
        } else {
            key
        };

        if matches!(value, LuaValue::Nil) {
            return Ok(());
        }

        if self.is_dummy() && !matches!(key, LuaValue::Int(_)) {
            self.set_node_vector(DUMMY_TABLE_INIT_HASH_NODES)?;
            let mp = self.main_position(key);
            self.node[mp].set_key(key);
            self.node[mp].set_value(value);
            return Ok(());
        }

        let mp = self.main_position(key);
        let mp_occupied = self.is_dummy() || !self.node[mp].val_is_nil();
        if mp_occupied {
            let f = self.get_free_pos();
            let f = match f {
                None => {
                    self.rehash(key)?;
                    return self.set(key, value);
                }
                Some(idx) => idx,
            };

            debug_assert!(!self.is_dummy());
            let othern = self.main_position_from_node(mp);

            if othern != mp {
                let mut prev = othern;
                let mut steps = 0usize;
                while (prev as isize + self.node[prev].next as isize) as usize != mp {
                    steps += 1;
                    if steps > self.node.len() {
                        panic!(
                            "table hash chain invariant broken: node {} unreachable from main position {} \
                             ({} nodes; usually a missing GC key barrier — see ltable.c:717 parity note)",
                            mp,
                            othern,
                            self.node.len()
                        );
                    }
                    prev = (prev as isize + self.node[prev].next as isize) as usize;
                }
                self.node[prev].next = (f as isize - prev as isize) as i32;
                let mp_node = self.node[mp];
                self.node[f].copy_entry_from(&mp_node);
                if mp_node.next != 0 {
                    self.node[f].next = mp_node.next + (mp as isize - f as isize) as i32;
                    self.node[mp].next = 0;
                } else {
                    self.node[f].next = 0;
                }
                self.node[mp].set_value_nil();
            } else {
                if self.node[mp].next != 0 {
                    let target = (mp as isize + self.node[mp].next as isize) as usize;
                    self.node[f].next = (target as isize - f as isize) as i32;
                } else {
                    debug_assert!(self.node[f].next == 0);
                }
                self.node[mp].next = (f as isize - mp as isize) as i32;
                self.node[f].set_key(key);
                debug_assert!(self.node[f].val_is_nil());
                self.node[f].set_value(value);
                return Ok(());
            }
        }
        self.node[mp].set_key(key);
        debug_assert!(self.node[mp].val_is_nil());
        self.node[mp].set_value(value);
        Ok(())
    }

    fn get_int_slot(&self, key: i64) -> TableSlotRef {
        let alimit = self.alimit as u64;
        let uk = key as u64;
        if uk.wrapping_sub(1) < alimit {
            return TableSlotRef::Array((key - 1) as usize);
        }
        if !self.is_real_asize() && alimit > 0 {
            let masked = (uk.wrapping_sub(1)) & !(alimit.wrapping_sub(1));
            if masked < alimit {
                return TableSlotRef::Array((key - 1) as usize);
            }
        }
        if self.is_dummy() {
            return TableSlotRef::Absent;
        }
        let mut n = self.hash_idx_for_int(key);
        loop {
            if self.node[n].key_is_int() && self.node[n].key_int() == key {
                return TableSlotRef::Hash(n);
            }
            let nx = self.node[n].next;
            if nx == 0 {
                break;
            }
            n = (n as isize + nx as isize) as usize;
        }
        TableSlotRef::Absent
    }

    /// Read an integer key directly to a [`LuaValue`], mirroring C's
    /// `luaH_getint`. The array-part fast path returns the slot in a
    /// single bounds-checked load without constructing an intermediate
    /// [`TableSlotRef`] enum; only when the key falls through to the
    /// hash part do we walk the chain. Equivalent in observable
    /// behaviour to `slot_value(get_int_slot(key))`.
    #[inline(always)]
    fn get_int_value(&self, key: i64) -> LuaValue {
        let idx = (key as u64).wrapping_sub(1) as usize;
        if let Some(slot) = self.array.get(idx) {
            return slot.clone();
        }
        self.get_int_value_cold(key)
    }

    #[inline(always)]
    fn get_int_into(&self, key: i64, dst: &mut LuaValue) -> bool {
        let idx = (key as u64).wrapping_sub(1) as usize;
        if let Some(slot) = self.array.get(idx) {
            if matches!(slot, LuaValue::Nil) {
                return false;
            }
            *dst = slot.load();
            return true;
        }
        let v = self.get_int_value_cold(key);
        if matches!(v, LuaValue::Nil) {
            return false;
        }
        *dst = v;
        true
    }

    #[cold]
    #[inline(never)]
    fn get_int_value_cold(&self, key: i64) -> LuaValue {
        let nodes = &*self.node;
        let len = nodes.len();
        if len == 0 {
            return LuaValue::Nil;
        }
        let mask = len - 1;
        let modulo = mask | 1;
        let mut n = ((key as u64 as usize) % modulo) & mask;
        loop {
            let node = &nodes[n];
            if node.key_is_int() && node.key_int() == key {
                return node.value();
            }
            let nx = node.next;
            if nx == 0 {
                break;
            }
            n = n.wrapping_add_signed(nx as isize) & mask;
        }
        LuaValue::Nil
    }

    #[inline(always)]
    fn get_short_str_slot(&self, key: &GcRef<LuaString>) -> TableSlotRef {
        debug_assert!(key.is_short());
        if self.is_dummy() {
            return TableSlotRef::Absent;
        }
        let mut n = self.hashpow2_idx(key.hash());
        loop {
            if let Some(ks) = self.node[n].key_short_str() {
                if lua_string_content_eq(&ks, key) {
                    return TableSlotRef::Hash(n);
                }
            }
            let nx = self.node[n].next;
            if nx == 0 {
                return TableSlotRef::Absent;
            }
            n = (n as isize + nx as isize) as usize;
        }
    }

    #[inline(always)]
    fn buffer_bytes(&self) -> usize {
        self.array.len() * std::mem::size_of::<LuaValue>()
            + self.node.len() * std::mem::size_of::<TableNode>()
    }

    /// Insert a short-string key that the caller already verified is absent
    /// from the hash chain (e.g. after `try_update_short_str` returned `Err`).
    fn insert_absent_short_str(
        &mut self,
        key: GcRef<LuaString>,
        value: &LuaValue,
    ) -> Result<ShortStrSetOutcome, LuaError> {
        debug_assert!(key.is_short());
        if matches!(value, LuaValue::Nil) {
            return Ok(ShortStrSetOutcome::Updated);
        }
        if self.array.len() + self.node.len() >= TOTAL_GROW_CAP {
            return Err(LuaError::Memory);
        }
        if self.is_dummy() {
            let before = self.buffer_bytes();
            self.set_node_vector(DUMMY_TABLE_INIT_HASH_NODES)?;
            let mp = self.hashpow2_idx(key.hash());
            let slot = &mut self.node[mp];
            slot.set_short_str_key(key);
            slot.set_value(value.load());
            let delta = self.buffer_bytes() as isize - before as isize;
            return Ok(ShortStrSetOutcome::InsertedResized(delta));
        }
        let mp = self.hashpow2_idx(key.hash());
        if self.node[mp].val_is_nil() {
            let slot = &mut self.node[mp];
            slot.set_short_str_key(key);
            slot.set_value(value.load());
            return Ok(ShortStrSetOutcome::InsertedNoResize);
        }
        let f = match self.get_free_pos() {
            Some(idx) => idx,
            None => return self.rehash_and_set_short_str(key, value.load()),
        };
        let othern = self.main_position_from_node(mp);
        if othern != mp {
            let mut prev = othern;
            let mut steps = 0usize;
            while (prev as isize + self.node[prev].next as isize) as usize != mp {
                steps += 1;
                if steps > self.node.len() {
                    panic!(
                        "table hash chain invariant broken: node {} unreachable from main position {} \
                         ({} nodes; usually a missing GC key barrier — see ltable.c:717 parity note)",
                        mp,
                        othern,
                        self.node.len()
                    );
                }
                prev = (prev as isize + self.node[prev].next as isize) as usize;
            }
            self.node[prev].next = (f as isize - prev as isize) as i32;
            let mp_node = self.node[mp];
            self.node[f].copy_entry_from(&mp_node);
            if mp_node.next != 0 {
                self.node[f].next = mp_node.next + (mp as isize - f as isize) as i32;
                self.node[mp].next = 0;
            } else {
                self.node[f].next = 0;
            }
            let slot = &mut self.node[mp];
            slot.set_short_str_key(key);
            slot.set_value(value.load());
        } else {
            if self.node[mp].next != 0 {
                let target = (mp as isize + self.node[mp].next as isize) as usize;
                self.node[f].next = (target as isize - f as isize) as i32;
            } else {
                debug_assert!(self.node[f].next == 0);
            }
            self.node[mp].next = (f as isize - mp as isize) as i32;
            let slot = &mut self.node[f];
            slot.set_short_str_key(key);
            debug_assert!(slot.val_is_nil());
            slot.set_value(value.load());
        }
        Ok(ShortStrSetOutcome::InsertedNoResize)
    }

    #[cold]
    #[inline(never)]
    fn rehash_and_set_short_str(
        &mut self,
        key: GcRef<LuaString>,
        value: LuaValue,
    ) -> Result<ShortStrSetOutcome, LuaError> {
        let before = self.buffer_bytes();
        let k = LuaValue::Str(key);
        self.rehash(&k)?;
        self.set(&k, value)?;
        let delta = self.buffer_bytes() as isize - before as isize;
        Ok(if delta == 0 {
            ShortStrSetOutcome::InsertedNoResize
        } else {
            ShortStrSetOutcome::InsertedResized(delta)
        })
    }

    #[cold]
    #[inline(never)]
    fn set_short_str_cold(
        &mut self,
        key: GcRef<LuaString>,
        value: LuaValue,
    ) -> Result<ShortStrSetOutcome, LuaError> {
        let k = LuaValue::Str(key);
        let absent = matches!(self.get_slot(&k), TableSlotRef::Absent);
        if absent && self.array.len() + self.node.len() >= TOTAL_GROW_CAP {
            return Err(LuaError::Memory);
        }
        let before = self.buffer_bytes();
        self.set(&k, value)?;
        let delta = self.buffer_bytes() as isize - before as isize;
        if !absent {
            Ok(ShortStrSetOutcome::Updated)
        } else if delta == 0 {
            Ok(ShortStrSetOutcome::InsertedNoResize)
        } else {
            Ok(ShortStrSetOutcome::InsertedResized(delta))
        }
    }

    #[inline(always)]
    fn try_update_short_str(
        &mut self,
        key: &GcRef<LuaString>,
        value: LuaValue,
    ) -> Result<(), LuaValue> {
        debug_assert!(key.is_short());
        let nodes = &mut *self.node;
        let len = nodes.len();
        if len == 0 {
            return Err(value);
        }
        let mask = len - 1;
        let kh = key.hash();
        let mut n = (kh as usize) & mask;
        loop {
            let node = &mut nodes[n];
            if let Some(ks) = node.key_short_str() {
                if lua_string_content_eq_with_hash(&ks, key, kh) {
                    node.set_value(value);
                    return Ok(());
                }
            }
            let nx = node.next;
            if nx == 0 {
                return Err(value);
            }
            n = n.wrapping_add_signed(nx as isize) & mask;
        }
    }

    #[inline(always)]
    fn try_update_int(&mut self, key: i64, value: LuaValue) -> Result<(), LuaValue> {
        let idx = (key as u64).wrapping_sub(1) as usize;
        if let Some(slot) = self.array.get_mut(idx) {
            *slot = value;
            return Ok(());
        }
        let nodes = &mut *self.node;
        let len = nodes.len();
        if len != 0 {
            let mask = len - 1;
            let modulo = mask | 1;
            let mut n = ((key as u64 as usize) % modulo) & mask;
            loop {
                let node = &mut nodes[n];
                if node.key_is_int() && node.key_int() == key {
                    node.set_value(value);
                    return Ok(());
                }
                let nx = node.next;
                if nx == 0 {
                    break;
                }
                n = n.wrapping_add_signed(nx as isize) & mask;
            }
        }
        Err(value)
    }

    #[inline(always)]
    fn try_set_short_str_fast(
        &mut self,
        key: &GcRef<LuaString>,
        value: &LuaValue,
        self_addr: usize,
        is_young_white: impl FnOnce() -> bool,
    ) -> bool {
        debug_assert!(key.is_short());
        let no_newindex = |mt: Option<GcRef<LuaTable>>| match mt {
            None => true,
            Some(m) => ((&*m as *const LuaTable) as usize) != self_addr && m.has_no_newindex(),
        };
        let arr_len = self.array.len();
        let mt = self.metatable;
        let nodes = &mut *self.node;
        let len = nodes.len();
        if len == 0 {
            return false;
        }
        let mask = len - 1;
        let kh = key.hash();
        let mp = (kh as usize) & mask;
        let node = &mut nodes[mp];
        if let Some(ks) = node.key_short_str() {
            if lua_string_content_eq_with_hash(&ks, key, kh) {
                if node.val_is_nil() && !no_newindex(mt) {
                    return false;
                }
                node.set_value(value.load());
                return true;
            }
        } else if node.key_is_nil()
            && node.next == 0
            && !matches!(value, LuaValue::Nil)
            && arr_len + len < TOTAL_GROW_CAP
            && no_newindex(mt)
            && is_young_white()
        {
            node.set_short_str_key(*key);
            node.set_value(value.load());
            return true;
        }
        let mut nx = node.next;
        let mut n = mp;
        while nx != 0 {
            n = n.wrapping_add_signed(nx as isize) & mask;
            let node = &mut nodes[n];
            if let Some(ks) = node.key_short_str() {
                if lua_string_content_eq_with_hash(&ks, key, kh) {
                    if node.val_is_nil() && !no_newindex(mt) {
                        return false;
                    }
                    node.set_value(value.load());
                    return true;
                }
            }
            nx = node.next;
        }
        false
    }

    #[inline(always)]
    fn try_update_nonnil_short_str(
        &mut self,
        key: &GcRef<LuaString>,
        value: &LuaValue,
    ) -> bool {
        debug_assert!(key.is_short());
        let nodes = &mut *self.node;
        let len = nodes.len();
        if len == 0 {
            return false;
        }
        let mask = len - 1;
        let kh = key.hash();
        let mut n = (kh as usize) & mask;
        loop {
            let node = &mut nodes[n];
            if let Some(ks) = node.key_short_str() {
                if lua_string_content_eq_with_hash(&ks, key, kh) {
                    if node.val_is_nil() {
                        return false;
                    }
                    node.set_value(value.load());
                    return true;
                }
            }
            let nx = node.next;
            if nx == 0 {
                return false;
            }
            n = n.wrapping_add_signed(nx as isize) & mask;
        }
    }

    #[inline(always)]
    fn try_update_nonnil_int(&mut self, key: i64, value: &LuaValue) -> bool {
        let idx = (key as u64).wrapping_sub(1) as usize;
        if let Some(slot) = self.array.get_mut(idx) {
            if self.metatable.is_some() && matches!(slot, LuaValue::Nil) {
                return false;
            }
            *slot = value.load();
            return true;
        }
        self.try_update_nonnil_int_hash(key, value)
    }

    #[cold]
    #[inline(never)]
    fn try_update_nonnil_int_hash(&mut self, key: i64, value: &LuaValue) -> bool {
        let nodes = &mut *self.node;
        let len = nodes.len();
        if len != 0 {
            let mask = len - 1;
            let modulo = mask | 1;
            let mut n = ((key as u64 as usize) % modulo) & mask;
            loop {
                let node = &mut nodes[n];
                if node.key_is_int() && node.key_int() == key {
                    if node.val_is_nil() {
                        return false;
                    }
                    node.set_value(value.load());
                    return true;
                }
                let nx = node.next;
                if nx == 0 {
                    break;
                }
                n = n.wrapping_add_signed(nx as isize) & mask;
            }
        }
        false
    }

    #[inline(always)]
    fn get_str_into(&self, key: &GcRef<LuaString>, dst: &mut LuaValue) -> bool {
        debug_assert!(key.is_short());
        let nodes = &*self.node;
        let len = nodes.len();
        if len == 0 {
            return false;
        }
        let mask = len - 1;
        let kh = key.hash();
        let mut n = (kh as usize) & mask;
        loop {
            let node = &nodes[n];
            if let Some(ks) = node.key_short_str() {
                if lua_string_content_eq_with_hash(&ks, key, kh) {
                    if node.val_is_nil() {
                        return false;
                    }
                    *dst = node.value.load();
                    return true;
                }
            }
            let nx = node.next;
            if nx == 0 {
                return false;
            }
            n = n.wrapping_add_signed(nx as isize) & mask;
        }
    }

    #[inline]
    fn get_str_value(&self, key: &GcRef<LuaString>) -> LuaValue {
        debug_assert!(key.is_short());
        let nodes = &*self.node;
        let len = nodes.len();
        if len == 0 {
            return LuaValue::Nil;
        }
        let mask = len - 1;
        let kh = key.hash();
        let mut n = (kh as usize) & mask;
        loop {
            let node = &nodes[n];
            if let Some(ks) = node.key_short_str() {
                if lua_string_content_eq_with_hash(&ks, key, kh) {
                    return node.value();
                }
            }
            let nx = node.next;
            if nx == 0 {
                return LuaValue::Nil;
            }
            n = n.wrapping_add_signed(nx as isize) & mask;
        }
    }

    /// Cold fallback for keys that miss the integer- and short-string
    /// fast paths in [`LuaTable::get`] (long strings, booleans,
    /// non-integer floats, table / function keys, light userdata, …).
    /// Routes through the existing `get_slot` + `slot_value` pair.
    #[cold]
    #[inline(never)]
    fn get_generic_value(&self, key: &LuaValue) -> LuaValue {
        let slot = self.get_slot(key);
        self.slot_value(slot)
    }

    fn get_str_slot(&self, key: &GcRef<LuaString>) -> TableSlotRef {
        if key.is_short() {
            self.get_short_str_slot(key)
        } else {
            let ko = LuaValue::Str(key.clone());
            self.get_generic_slot(&ko)
        }
    }

    fn get_slot(&self, key: &LuaValue) -> TableSlotRef {
        match key {
            LuaValue::Str(s) if s.is_short() => self.get_short_str_slot(s),
            LuaValue::Int(i) => self.get_int_slot(*i),
            LuaValue::Nil => TableSlotRef::Absent,
            LuaValue::Float(f) => {
                let f = *f;
                let k = f as i64;
                if k as f64 == f {
                    self.get_int_slot(k)
                } else {
                    self.get_generic_slot(key)
                }
            }
            _ => self.get_generic_slot(key),
        }
    }

    fn slot_value(&self, slot: TableSlotRef) -> LuaValue {
        match slot {
            TableSlotRef::Array(i) => self.array[i].clone(),
            TableSlotRef::Hash(i) => self.node[i].value(),
            TableSlotRef::Absent => LuaValue::Nil,
        }
    }

    fn finish_set(
        &mut self,
        key: &LuaValue,
        slot: TableSlotRef,
        value: LuaValue,
    ) -> Result<(), LuaError> {
        match slot {
            TableSlotRef::Absent => self.new_key(key, value),
            TableSlotRef::Array(i) => {
                self.array[i] = value;
                Ok(())
            }
            TableSlotRef::Hash(i) => {
                self.node[i].set_value(value);
                Ok(())
            }
        }
    }

    fn set(&mut self, key: &LuaValue, value: LuaValue) -> Result<(), LuaError> {
        let slot = self.get_slot(key);
        self.finish_set(key, slot, value)
    }

    /// Set by integer key. May grow the array part up to
    /// [`ARRAY_GROW_CAP`] for keys just past `alimit` to amortise the
    /// common `t[#t+1] = v` pattern.
    fn set_int(&mut self, key: i64, value: LuaValue) -> Result<(), LuaError> {
        let slot = self.get_int_slot(key);
        if matches!(slot, TableSlotRef::Absent) {
            if key > 0 && (key as u64) <= ARRAY_GROW_CAP as u64 {
                let cur = self.alimit as i64;
                if key == cur + 1 && !matches!(value, LuaValue::Nil) {
                    let new_size = (key as u32).next_power_of_two().max(4);
                    let capped = new_size.min(ARRAY_GROW_CAP);
                    if capped > self.alimit {
                        let nsize = self.alloc_sizenode();
                        self.resize(capped, nsize)?;
                        let new_slot = self.get_int_slot(key);
                        return self.finish_set(&LuaValue::Int(key), new_slot, value);
                    }
                }
            }
        }
        match slot {
            TableSlotRef::Absent => {
                let k = LuaValue::Int(key);
                self.new_key(&k, value)
            }
            TableSlotRef::Array(i) => {
                self.array[i] = value;
                Ok(())
            }
            TableSlotRef::Hash(i) => {
                self.node[i].set_value(value);
                Ok(())
            }
        }
    }

    /// Integer-key entry used by [`LuaTable::try_raw_set`] /
    /// [`LuaTable::try_raw_set_int`]. The array fast path writes
    /// directly into a slot that is by definition already allocated
    /// (it lives inside the `Vec` at offset `key-1 < alimit`), so the
    /// `TOTAL_GROW_CAP` guard cannot apply. Only the cold path can
    /// allocate; the guard runs there.
    #[inline]
    fn try_raw_set_int_fast(&mut self, key: i64, value: LuaValue) -> Result<(), LuaError> {
        let alimit = self.alimit as u64;
        let uk = key as u64;
        if uk.wrapping_sub(1) < alimit {
            self.array[(key - 1) as usize] = value;
            return Ok(());
        }
        self.try_raw_set_int_cold(key, value)
    }

    #[cold]
    #[inline(never)]
    fn try_raw_set_int_cold(&mut self, key: i64, value: LuaValue) -> Result<(), LuaError> {
        if self.array.len() + self.node.len() >= TOTAL_GROW_CAP
            && matches!(self.get_int_slot(key), TableSlotRef::Absent)
        {
            return Err(LuaError::Memory);
        }
        self.set_int_value_cold(key, value)
    }

    /// Cold fallback for [`Self::set_int_value`]: handles the
    /// alimit-aliased slot (non-real-`asize` tables), hash-part lookup
    /// + in-place store, the array-grow-on-`#t+1` heuristic, and
    /// `new_key` insertion. Split into a `#[cold] #[inline(never)]`
    /// helper so LLVM lays out the array fast path as straight-line
    /// code in the inlined caller.
    #[cold]
    #[inline(never)]
    fn set_int_value_cold(&mut self, key: i64, value: LuaValue) -> Result<(), LuaError> {
        let alimit = self.alimit as u64;
        let uk = key as u64;
        if !self.is_real_asize() && alimit > 0 {
            let masked = (uk.wrapping_sub(1)) & !(alimit.wrapping_sub(1));
            if masked < alimit {
                self.array[(key - 1) as usize] = value;
                return Ok(());
            }
        }
        if !self.is_dummy() {
            let mut n = self.hash_idx_for_int(key);
            loop {
                if self.node[n].key_is_int() && self.node[n].key_int() == key {
                    self.node[n].set_value(value);
                    return Ok(());
                }
                let nx = self.node[n].next;
                if nx == 0 {
                    break;
                }
                n = (n as isize + nx as isize) as usize;
            }
        }
        if key > 0 && (key as u64) <= ARRAY_GROW_CAP as u64 {
            let cur = self.alimit as i64;
            if key == cur + 1 && !matches!(value, LuaValue::Nil) {
                let new_size = (key as u32).next_power_of_two().max(4);
                let capped = new_size.min(ARRAY_GROW_CAP);
                if capped > self.alimit {
                    let nsize = self.alloc_sizenode();
                    self.resize(capped, nsize)?;
                    let new_slot = self.get_int_slot(key);
                    return self.finish_set(&LuaValue::Int(key), new_slot, value);
                }
            }
        }
        let k = LuaValue::Int(key);
        self.new_key(&k, value)
    }

    // ── boundary search ────────────────────────────────────────────────────

    fn hash_search(&self, mut j: u64) -> u64 {
        let mut i: u64;
        if j == 0 {
            j = 1;
        }
        loop {
            i = j;
            if j <= (i64::MAX as u64) / 2 {
                j *= 2;
            } else {
                j = i64::MAX as u64;
                let s = self.get_int_slot(j as i64);
                if matches!(s, TableSlotRef::Absent) || matches!(self.slot_value(s), LuaValue::Nil)
                {
                    break;
                } else {
                    return j;
                }
            }
            let s = self.get_int_slot(j as i64);
            if matches!(s, TableSlotRef::Absent) {
                break;
            }
            if matches!(self.slot_value(s), LuaValue::Nil) {
                break;
            }
        }
        while j - i > 1 {
            let m = i / 2 + j / 2;
            let s = self.get_int_slot(m as i64);
            let empty =
                matches!(s, TableSlotRef::Absent) || matches!(self.slot_value(s), LuaValue::Nil);
            if empty {
                j = m;
            } else {
                i = m;
            }
        }
        i
    }

    fn bin_search(array: &[LuaValue], mut i: u32, mut j: u32) -> u32 {
        while j - i > 1 {
            let m = (i + j) / 2;
            if matches!(array[(m - 1) as usize], LuaValue::Nil) {
                j = m;
            } else {
                i = m;
            }
        }
        i
    }

    /// Find a boundary `i` such that `t[i]` is present and `t[i+1]` is absent,
    /// or 0 if `t[1]` is absent. C: `luaH_getn`.
    fn getn(&mut self) -> u64 {
        let limit = self.alimit;
        if limit > 0 && matches!(self.array[(limit - 1) as usize], LuaValue::Nil) {
            if limit >= 2 && !matches!(self.array[(limit - 2) as usize], LuaValue::Nil) {
                if self.is_pow2_real_asize() && !Self::is_pow2(limit - 1) {
                    self.alimit = limit - 1;
                    self.flags.set_no_real_asize();
                }
                return (limit - 1) as u64;
            } else {
                let boundary = Self::bin_search(&self.array, 0, limit);
                if self.is_pow2_real_asize() && boundary > self.real_asize() / 2 {
                    self.alimit = boundary;
                    self.flags.set_no_real_asize();
                }
                return boundary as u64;
            }
        }
        if !self.limit_equals_asize() {
            if matches!(self.array[limit as usize], LuaValue::Nil) {
                return limit as u64;
            }
            let real = self.real_asize();
            if limit + 1 < real && matches!(self.array[(limit + 1) as usize], LuaValue::Nil) {
                self.alimit = limit + 1;
                return (limit + 1) as u64;
            }
            if matches!(self.array[(real - 1) as usize], LuaValue::Nil) {
                let old_alimit = self.alimit;
                let boundary = Self::bin_search(&self.array, old_alimit, real);
                self.alimit = boundary;
                return boundary as u64;
            }
        }
        let limit = self.real_asize();
        debug_assert!(
            limit == self.real_asize()
                && (limit == 0 || !matches!(self.array[(limit - 1) as usize], LuaValue::Nil))
        );
        if self.is_dummy() {
            return limit as u64;
        }
        let next_key = (limit as i64).saturating_add(1);
        let next_slot = self.get_int_slot(next_key);
        let next_empty = matches!(next_slot, TableSlotRef::Absent)
            || matches!(self.slot_value(next_slot), LuaValue::Nil);
        if next_empty {
            return limit as u64;
        }
        self.hash_search(limit as u64)
    }
}

// ── TableCell ──────────────────────────────────────────────────────────────────

/// Single-threaded interior-mutability cell for [`TableInner`].
///
/// `LuaTable` is `!Sync` and its non-callback methods never re-enter `self`, so
/// release builds avoid `RefCell`'s per-access borrow counter updates and drop
/// guards (which also spilled `LuaValue` returns to the stack across `Ref::drop`).
/// Debug builds retain a live borrow counter to trap any accidental re-entry.
struct TableCell {
    value: UnsafeCell<TableInner>,
    #[cfg(debug_assertions)]
    borrows: Cell<isize>,
}

#[cfg(debug_assertions)]
struct TableRef<'a> {
    ptr: &'a TableInner,
    borrows: &'a Cell<isize>,
}

#[cfg(debug_assertions)]
impl std::ops::Deref for TableRef<'_> {
    type Target = TableInner;
    #[inline(always)]
    fn deref(&self) -> &TableInner {
        self.ptr
    }
}

#[cfg(debug_assertions)]
impl Drop for TableRef<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        self.borrows.set(self.borrows.get() - 1);
    }
}

#[cfg(debug_assertions)]
struct TableRefMut<'a> {
    ptr: &'a mut TableInner,
    borrows: &'a Cell<isize>,
}

#[cfg(debug_assertions)]
impl std::ops::Deref for TableRefMut<'_> {
    type Target = TableInner;
    #[inline(always)]
    fn deref(&self) -> &TableInner {
        self.ptr
    }
}

#[cfg(debug_assertions)]
impl std::ops::DerefMut for TableRefMut<'_> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut TableInner {
        self.ptr
    }
}

#[cfg(debug_assertions)]
impl Drop for TableRefMut<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        self.borrows.set(0);
    }
}

#[cfg(not(debug_assertions))]
struct TableRef<'a>(&'a TableInner);

#[cfg(not(debug_assertions))]
impl std::ops::Deref for TableRef<'_> {
    type Target = TableInner;
    #[inline(always)]
    fn deref(&self) -> &TableInner {
        self.0
    }
}

#[cfg(not(debug_assertions))]
struct TableRefMut<'a>(&'a mut TableInner);

#[cfg(not(debug_assertions))]
impl std::ops::Deref for TableRefMut<'_> {
    type Target = TableInner;
    #[inline(always)]
    fn deref(&self) -> &TableInner {
        self.0
    }
}

#[cfg(not(debug_assertions))]
impl std::ops::DerefMut for TableRefMut<'_> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut TableInner {
        self.0
    }
}

impl TableCell {
    #[inline(always)]
    fn new(inner: TableInner) -> Self {
        TableCell {
            value: UnsafeCell::new(inner),
            #[cfg(debug_assertions)]
            borrows: Cell::new(0),
        }
    }

    #[allow(unsafe_code)]
    #[inline(always)]
    fn borrow(&self) -> TableRef<'_> {
        #[cfg(debug_assertions)]
        {
            let b = self.borrows.get();
            assert!(b >= 0, "TableCell::borrow while mutably borrowed");
            self.borrows.set(b + 1);
        }
        // SAFETY: `LuaTable` is `!Sync`, no `LuaTable` method holds a
        // `TableCell` borrow across user-supplied callbacks or re-entrant
        // calls back into `LuaTable`, and debug builds enforce the borrow
        // counter above.
        let ptr = unsafe { &*self.value.get() };
        #[cfg(debug_assertions)]
        {
            TableRef {
                ptr,
                borrows: &self.borrows,
            }
        }
        #[cfg(not(debug_assertions))]
        {
            TableRef(ptr)
        }
    }

    #[allow(unsafe_code)]
    #[inline(always)]
    fn borrow_mut(&self) -> TableRefMut<'_> {
        #[cfg(debug_assertions)]
        {
            let b = self.borrows.get();
            assert!(b == 0, "TableCell::borrow_mut while already borrowed ({b})");
            self.borrows.set(-1);
        }
        // SAFETY: `LuaTable` is `!Sync`, no `LuaTable` method holds a
        // `TableCell` borrow across user-supplied callbacks or re-entrant
        // calls back into `LuaTable`, and debug builds enforce the borrow
        // counter above.
        let ptr = unsafe { &mut *self.value.get() };
        #[cfg(debug_assertions)]
        {
            TableRefMut {
                ptr,
                borrows: &self.borrows,
            }
        }
        #[cfg(not(debug_assertions))]
        {
            TableRefMut(ptr)
        }
    }
}

impl std::fmt::Debug for TableCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&*self.borrow(), f)
    }
}

// ── LuaTable (outer handle) ────────────────────────────────────────────────────

/// A Lua table: hybrid array + hash map.
///
/// All public methods take `&self` so the type works through
/// `GcRef<LuaTable>` (which only dereferences to a shared borrow).
#[derive(Debug)]
pub struct LuaTable {
    inner: TableCell,
}

impl std::fmt::Debug for TableInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TableInner")
            .field("alimit", &self.alimit)
            .field("array_len", &self.array.len())
            .field("node_len", &self.node.len())
            .finish()
    }
}

impl Default for LuaTable {
    fn default() -> Self {
        LuaTable {
            inner: TableCell::new(TableInner::new()),
        }
    }
}

impl LuaTable {
    /// Construct an empty table. Used as a placeholder by callers that
    /// will populate it via the normal API.
    pub fn placeholder() -> Self {
        Self::default()
    }

    /// Initialize a fresh table with pre-sized array and hash parts directly
    /// into `slot`, returning the allocated backing buffer byte count.
    #[inline(always)]
    pub fn init_with_sizes(
        slot: &mut std::mem::MaybeUninit<Self>,
        array_size: u32,
        hash_size: u32,
    ) -> Result<usize, LuaError> {
        let array = alloc_array_slice(array_size as usize);
        let (node, lsizenode, lastfree) = if hash_size == 0 {
            (Box::default(), 0u8, NO_LASTFREE)
        } else {
            let lsize = ceil_log2(hash_size);
            if lsize as u32 > MAXHBITS || (1u32 << lsize) > MAXHSIZE {
                return Err(LuaError::runtime(format_args!("table overflow")));
            }
            let actual_size = 1u32 << lsize;
            (alloc_node_slice(lsize as u8), lsize as u8, actual_size)
        };
        let extra_bytes = array.len() * std::mem::size_of::<LuaValue>()
            + node.len() * std::mem::size_of::<TableNode>();
        slot.write(LuaTable {
            inner: TableCell::new(TableInner {
                node,
                lastfree,
                alimit: array_size,
                flags: TableFlags(0x7F),
                lsizenode,
                weak_mode: 0,
                metatable: None,
                array,
            }),
        });
        Ok(extra_bytes)
    }

    /// Bytes of heap-allocated buffer backing this table's array and node
    /// parts. The array and node parts are boxed slices, so their length is
    /// exactly the number of slots reserved from the allocator (`cap == len`);
    /// `len()` is therefore the precise reserved-byte count. Read-only; used
    /// by the GC pacer-accounting path to charge these buffers against the
    /// heap.
    pub fn buffer_bytes(&self) -> usize {
        let inner = self.inner.borrow();
        inner.array.len() * std::mem::size_of::<LuaValue>()
            + inner.node.len() * std::mem::size_of::<TableNode>()
    }

    /// Read a key. Returns `LuaValue::Nil` if absent or if `k` is nil.
    /// Integer keys take the direct array-part fast path used by
    /// [`LuaTable::get_int`]; short-string keys take the analogous
    /// hash-chain fast path used by [`LuaTable::get_short_str`]; every
    /// other key shape falls through to the cold generic slot lookup.
    /// Marked `#[inline(always)]` so the dispatch folds into the
    /// caller (the hot `state::fast_get` / `state::table_get_with_tm`
    /// frames in the VM); profiling at #[inline] showed LLVM was still
    /// emitting a cross-crate function call here.
    #[inline(always)]
    pub fn get(&self, k: &LuaValue) -> LuaValue {
        let inner = self.inner.borrow();
        match k {
            LuaValue::Nil => LuaValue::Nil,
            LuaValue::Int(i) => inner.get_int_value(*i),
            LuaValue::Str(s) if s.is_short() => inner.get_str_value(s),
            _ => inner.get_generic_value(k),
        }
    }

    /// Read by integer key. Hot path: callers like `state.fast_get_int`
    /// and `state.table_get_with_tm` dispatch here on every integer-key
    /// access in user code (`t[1]`, `OP_GETI`, ipairs loops, etc.). The
    /// array-part lookup folds into a single bounds-checked load,
    /// matching C's `luaH_getint`.
    #[inline(always)]
    pub fn get_int(&self, key: i64) -> LuaValue {
        let inner = self.inner.borrow();
        inner.get_int_value(key)
    }

    /// Write the non-nil value at integer key `key` directly into `dst`,
    /// returning `true` on hit and `false` when the slot is nil/absent.
    #[inline(always)]
    pub fn try_get_int_into(&self, key: i64, dst: &mut LuaValue) -> bool {
        let inner = self.inner.borrow();
        inner.get_int_into(key, dst)
    }

    /// Read by string key. Despite the name (kept for compatibility
    /// with the old API), this dispatches internally to either the
    /// short- or long-string path; passing a long string is safe. The
    /// short-string branch (the common case — all interned identifiers
    /// and most table-field keys are short) takes the folded hash-walk
    /// in [`TableInner::get_str_value`]; long strings still go through
    /// the slot indirection.
    #[inline(always)]
    pub fn get_short_str(&self, k: &GcRef<LuaString>) -> LuaValue {
        let inner = self.inner.borrow();
        if k.is_short() {
            inner.get_str_value(k)
        } else {
            let slot = inner.get_str_slot(k);
            inner.slot_value(slot)
        }
    }

    /// Write the non-nil value at string key `k` directly into `dst`,
    /// returning `true` on hit and `false` when the slot is nil/absent.
    #[inline(always)]
    pub fn try_get_short_str_into(&self, k: &GcRef<LuaString>, dst: &mut LuaValue) -> bool {
        let inner = self.inner.borrow();
        if k.is_short() {
            inner.get_str_into(k, dst)
        } else {
            let slot = inner.get_str_slot(k);
            let v = inner.slot_value(slot);
            if matches!(v, LuaValue::Nil) {
                false
            } else {
                *dst = v;
                true
            }
        }
    }

    /// Read by raw byte-string key. Linear scan over the hash part —
    /// rarely-used helper for callers that don't have a `GcRef<LuaString>`
    /// handle.
    pub fn get_str_bytes(&self, key_bytes: &[u8]) -> LuaValue {
        let mut found = LuaValue::Nil;
        self.for_each_entry_internal(|k, v| {
            if !matches!(found, LuaValue::Nil) {
                return;
            }
            if let LuaValue::Str(s) = k {
                if s.as_bytes() == key_bytes {
                    found = v.clone();
                }
            }
        });
        found
    }

    /// Raw set without metamethod dispatch. Nil keys are an error;
    /// NaN-float keys are an error. Setting `v == Nil` clears the slot.
    pub fn raw_set(&self, k: LuaValue, v: LuaValue) {
        if matches!(k, LuaValue::Nil) {
            return;
        }
        if let LuaValue::Float(f) = &k {
            if f.is_nan() {
                return;
            }
        }
        if matches!(k, LuaValue::Str(_)) {
            self.clear_index_self();
        }
        let mut inner = self.inner.borrow_mut();
        let _ = inner.set(&k, v);
    }

    /// Raw set with explicit error returns; preferred path used by
    /// `LuaTableRefExt::raw_set` in `lua-vm`. Integer keys (and floats
    /// that are exact integers) take the same direct array-part fast
    /// path used by [`LuaTable::try_raw_set_int`]; other key shapes
    /// fall through to the generic slot lookup.
    #[inline]
    pub fn try_raw_set(&self, k: LuaValue, v: LuaValue) -> Result<(), LuaError> {
        match &k {
            LuaValue::Nil => Err(LuaError::runtime(format_args!("table index is nil"))),
            LuaValue::Float(f) if f.is_nan() => {
                Err(LuaError::runtime(format_args!("table index is NaN")))
            }
            LuaValue::Int(i) => {
                let key = *i;
                let mut inner = self.inner.borrow_mut();
                inner.try_raw_set_int_fast(key, v)
            }
            LuaValue::Float(f) => {
                let f = *f;
                let k_int = f as i64;
                if k_int as f64 == f {
                    let mut inner = self.inner.borrow_mut();
                    inner.try_raw_set_int_fast(k_int, v)
                } else {
                    self.try_raw_set_generic(k, v)
                }
            }
            _ => self.try_raw_set_generic(k, v),
        }
    }

    /// Update an existing short-string slot without routing through the
    /// generic cold setter. Returns the value to the caller when the key is
    /// absent so the insertion/rehash path can account buffer growth.
    #[inline(always)]
    pub fn try_update_short_str(&self, k: &GcRef<LuaString>, v: LuaValue) -> Result<(), LuaValue> {
        if !k.is_short() {
            return Err(v);
        }
        self.clear_index_self();
        let mut inner = self.inner.borrow_mut();
        inner.try_update_short_str(k, v)
    }

    /// Insert a string key that `try_update_short_str` already verified absent
    /// (for short strings), or fall back to full set for long strings.
    #[inline(always)]
    pub fn try_insert_absent_short_str(
        &self,
        k: GcRef<LuaString>,
        v: &LuaValue,
    ) -> Result<ShortStrSetOutcome, LuaError> {
        self.clear_index_self();
        let mut inner = self.inner.borrow_mut();
        if k.is_short() {
            inner.insert_absent_short_str(k, v)
        } else {
            inner.set_short_str_cold(k, v.load())
        }
    }

    /// Update an existing integer slot without buffer accounting. This covers
    /// the stable `SETI` hot path; absent keys still fall back to the normal
    /// set path so array growth and hash insertion remain accounted.
    #[inline(always)]
    pub fn try_update_int(&self, k: i64, v: LuaValue) -> Result<(), LuaValue> {
        let mut inner = self.inner.borrow_mut();
        inner.try_update_int(k, v)
    }

    /// Update an existing non-nil short-string slot, or insert directly into
    /// an empty main-position slot when `is_young_white()` and `!has_metatable()`.
    /// Both guards are evaluated lazily only on an empty main-position slot so
    /// updates to existing keys pay zero metatable or GC-header checks.
    #[inline(always)]
    pub fn try_set_short_str_fast(
        &self,
        k: &GcRef<LuaString>,
        v: &LuaValue,
        is_young_white: impl FnOnce() -> bool,
    ) -> bool {
        if !k.is_short() {
            return false;
        }
        let mut inner = self.inner.borrow_mut();
        if (inner.weak_mode & MT_CACHE_MASK) != 0 {
            inner.weak_mode &= !MT_CACHE_MASK;
        }
        inner.try_set_short_str_fast(k, v, (self as *const LuaTable) as usize, is_young_white)
    }

    /// Overwrite an existing non-nil short-string slot in one borrow so
    /// tables with metatables can bypass `__newindex` without a separate probe.
    #[inline(always)]
    pub fn try_update_nonnil_short_str(
        &self,
        k: &GcRef<LuaString>,
        v: &LuaValue,
    ) -> bool {
        if !k.is_short() {
            return false;
        }
        let mut inner = self.inner.borrow_mut();
        if (inner.weak_mode & MT_CACHE_MASK) != 0 {
            inner.weak_mode &= !MT_CACHE_MASK;
        }
        inner.try_update_nonnil_short_str(k, v)
    }

    /// Add `imm` in place to an existing integer short-string slot in one
    /// borrow and one hash lookup, returning the new integer on hit.
    #[inline(always)]
    pub fn try_add_int_short_str(&self, k: &GcRef<LuaString>, imm: i64) -> Option<i64> {
        if !k.is_short() {
            return None;
        }
        let mut inner = self.inner.borrow_mut();
        let nodes = &mut *inner.node;
        let len = nodes.len();
        if len == 0 {
            return None;
        }
        let mut n = (k.hash() as usize) & (len - 1);
        loop {
            let node = &mut nodes[n];
            if let Some(ks) = node.key_short_str() {
                if GcRef::ptr_eq(&ks, k) || lua_string_bytes_eq_cold(&ks, k) {
                    if let LuaValue::Int(iv) = node.value {
                        let next = iv.wrapping_add(imm);
                        node.value = LuaValue::Int(next);
                        return Some(next);
                    }
                    return None;
                }
            }
            let nx = node.next;
            if nx == 0 {
                return None;
            }
            n = (n as isize + nx as isize) as usize;
        }
    }

    /// Overwrite an existing non-nil integer slot in one borrow so tables
    /// with metatables can bypass `__newindex` without a separate probe.
    #[inline(always)]
    pub fn try_update_nonnil_int(&self, k: i64, v: &LuaValue) -> bool {
        let mut inner = self.inner.borrow_mut();
        inner.try_update_nonnil_int(k, v)
    }

    /// Generic-key path for [`Self::try_raw_set`]. Split out so the
    /// integer fast path stays branch-light and inlineable.
    #[cold]
    #[inline(never)]
    fn try_raw_set_generic(&self, k: LuaValue, v: LuaValue) -> Result<(), LuaError> {
        if matches!(k, LuaValue::Str(_)) {
            self.clear_index_self();
        }
        let mut inner = self.inner.borrow_mut();
        if inner.array.len() + inner.node.len() >= TOTAL_GROW_CAP
            && matches!(inner.get_slot(&k), TableSlotRef::Absent)
        {
            return Err(LuaError::Memory);
        }
        inner.set(&k, v)
    }

    /// Raw set by integer key with explicit error returns. Routes the
    /// array-part fast path through [`TableInner::set_int_value`] — a
    /// single bounds-checked store with no intermediate
    /// [`TableSlotRef`] indirection — and only consults the
    /// `TOTAL_GROW_CAP` allocation guard when the key would create a
    /// new slot.
    #[inline]
    pub fn try_raw_set_int(&self, k: i64, v: LuaValue) -> Result<(), LuaError> {
        let mut inner = self.inner.borrow_mut();
        inner.try_raw_set_int_fast(k, v)
    }

    /// Resize the table to new array and hash sizes (sizing hint from
    /// the bytecode's `OP_NEWTABLE`).
    pub fn resize(&self, new_asize: u32, new_hsize: u32) -> Result<(), LuaError> {
        let mut inner = self.inner.borrow_mut();
        inner.resize(new_asize, new_hsize)
    }

    /// Number of array-part slots currently allocated. Cheap counter
    /// for sizing decisions; NOT the Lua `#t` length operator.
    pub fn array_len(&self) -> usize {
        self.inner.borrow().array.len()
    }

    /// Invoke `f` with each element in `array[start..end]` under a single borrow.
    #[inline]
    pub fn visit_array_range(&self, start: usize, end: usize, mut f: impl FnMut(LuaValue)) {
        let inner = self.inner.borrow();
        for v in &inner.array[start..end] {
            f(v.load());
        }
    }

    /// Shift 1-based array slots `pos..end` up by one into `pos+1..=end`
    /// when the entire range lies in the array part. Returns `false` if any
    /// slot lies outside the array part.
    pub fn try_shift_array_up(&self, pos: i64, end: i64) -> bool {
        if pos < 1 || end < pos {
            return false;
        }
        let Ok(end_u) = usize::try_from(end) else {
            return false;
        };
        let mut inner = self.inner.borrow_mut();
        if end_u > inner.array.len() {
            return false;
        }
        if end_u as u32 > inner.alimit {
            inner.set_limit_to_size();
        }
        let start = (pos - 1) as usize;
        inner.array.copy_within(start..end_u - 1, start + 1);
        true
    }

    /// Remove 1-based slot `pos`, shift `pos+1..=size` down by one, and write
    /// `nil` to slot `size` when the entire range lies in the array part.
    pub fn try_shift_array_down(&self, pos: i64, size: i64) -> Option<LuaValue> {
        if pos < 1 || size < pos {
            return None;
        }
        let Ok(size_u) = usize::try_from(size) else {
            return None;
        };
        let mut inner = self.inner.borrow_mut();
        if size_u > inner.array.len() {
            return None;
        }
        if size_u as u32 > inner.alimit {
            inner.set_limit_to_size();
        }
        let start = (pos - 1) as usize;
        let removed = inner.array[start].load();
        inner.array.copy_within(start + 1..size_u, start);
        inner.array[size_u - 1] = LuaValue::Nil;
        Some(removed)
    }

    /// Sort 1-based array slots `1..=n` in place under Lua's default `<`
    /// ordering when all elements are plain comparable values (all integers,
    /// all non-NaN numbers, or all strings) and lie inside the array part.
    /// Returns `false` when any element needs metamethods, NaN error checks,
    /// or hash-part access.
    pub fn try_sort_array_default(&self, n: usize) -> bool {
        let mut inner = self.inner.borrow_mut();
        if n > inner.array.len() {
            return false;
        }
        if n as u32 > inner.alimit {
            inner.set_limit_to_size();
        }
        let slice = &mut inner.array[..n];
        let mut all_int = true;
        let mut all_num = true;
        let mut all_str = true;
        for v in slice.iter() {
            match v {
                LuaValue::Int(_) => {
                    all_str = false;
                }
                LuaValue::Float(f) if !f.is_nan() => {
                    all_int = false;
                    all_str = false;
                }
                LuaValue::Str(_) => {
                    all_int = false;
                    all_num = false;
                }
                _ => return false,
            }
            if !all_num && !all_str {
                return false;
            }
        }
        if all_int {
            slice.sort_unstable_by_key(|v| match *v {
                LuaValue::Int(i) => i,
                _ => unreachable!(),
            });
            true
        } else if all_num {
            slice.sort_unstable_by(cmp_lua_numbers);
            true
        } else if all_str {
            slice.sort_unstable_by(|a, b| match (a, b) {
                (LuaValue::Str(s1), LuaValue::Str(s2)) => cmp_lua_bytes(s1.as_bytes(), s2.as_bytes()),
                _ => unreachable!(),
            });
            true
        } else {
            false
        }
    }

    /// Total occupied slots (array + hash) — used for legacy
    /// `len()` callers; prefer `getn` for the Lua `#` operator.
    pub fn len(&self) -> usize {
        let inner = self.inner.borrow();
        let mut n = 0usize;
        for v in inner.array.iter() {
            if !matches!(v, LuaValue::Nil) {
                n += 1;
            }
        }
        for node in inner.node.iter() {
            if !node.val_is_nil() {
                n += 1;
            }
        }
        n
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `#t` boundary (C: `luaH_getn`). Mutates internal caching state.
    pub fn getn(&self) -> u64 {
        let mut inner = self.inner.borrow_mut();
        inner.getn()
    }

    /// Returns true iff `k` resolves to a slot in this table (array or
    /// hash). Used by `next` to validate the resumption key.
    pub fn contains_key(&self, k: &LuaValue) -> bool {
        if matches!(k, LuaValue::Nil) {
            return false;
        }
        let inner = self.inner.borrow();
        let slot = inner.get_slot(k);
        !matches!(slot, TableSlotRef::Absent)
    }

    #[inline(always)]
    pub fn metatable(&self) -> Option<GcRef<LuaTable>> {
        self.inner.borrow().metatable
    }

    #[inline(always)]
    pub fn has_metatable(&self) -> bool {
        self.inner.borrow().metatable.is_some()
    }

    /// True when this table has neither `__gc` nor `__mode` entries, caching
    /// the negative result in `weak_mode` until the next string-key mutation.
    #[inline(always)]
    pub fn has_no_gc_or_mode_cached(
        &self,
        gc_name: &GcRef<LuaString>,
        mode_name: &GcRef<LuaString>,
    ) -> bool {
        let mut inner = self.inner.borrow_mut();
        if (inner.weak_mode & NO_GC_OR_MODE) != 0 {
            return true;
        }
        if matches!(inner.get_str_value(gc_name), LuaValue::Nil)
            && matches!(inner.get_str_value(mode_name), LuaValue::Nil)
        {
            inner.weak_mode |= NO_GC_OR_MODE;
            return true;
        }
        false
    }

    /// True when this table has a single hash node whose key is `key` (the
    /// `{__index = Class}` metatable shape). Allows callers to skip `__mode`
    /// and `__gc` probes and hash lookups.
    #[inline(always)]
    pub fn is_only_short_str_key(&self, key: &GcRef<LuaString>) -> bool {
        let inner = self.inner.borrow();
        let nodes = &*inner.node;
        nodes.len() == 1
            && nodes[0]
                .key_short_str()
                .is_some_and(|ks| GcRef::ptr_eq(&ks, key))
    }

    /// Fast lookup for `"__index"` on a metatable, checking the common 1-node
    /// `{__index = Class}` layout directly before hashing.
    #[inline(always)]
    pub fn get_index_field(&self, idx_name: &GcRef<LuaString>) -> LuaValue {
        let inner = self.inner.borrow();
        let nodes = &*inner.node;
        if nodes.len() == 1 {
            if let Some(ks) = nodes[0].key_short_str() {
                if GcRef::ptr_eq(&ks, idx_name) {
                    return nodes[0].value.load();
                }
            }
        }
        if idx_name.is_short() {
            inner.get_str_value(idx_name)
        } else {
            let slot = inner.get_str_slot(idx_name);
            inner.slot_value(slot)
        }
    }

    /// Install a metatable. Inspects its `__mode` field eagerly so the
    /// GC trace impl can read [`weak_mode`] without touching the metatable
    /// cell again.
    pub fn set_metatable(&self, mt: Option<GcRef<LuaTable>>) {
        let mode = mt.as_ref().map(|t| extract_weak_mode(t)).unwrap_or(0);
        let mut inner = self.inner.borrow_mut();
        let kept = inner.weak_mode & MT_CACHE_MASK;
        inner.weak_mode = kept | mode;
        inner.metatable = mt;
    }

    /// Install a metatable already known to have no `__mode` field (strong).
    #[inline(always)]
    pub fn set_metatable_known_strong(&self, mt: Option<GcRef<LuaTable>>) {
        let mut inner = self.inner.borrow_mut();
        inner.weak_mode &= MT_CACHE_MASK;
        inner.metatable = mt;
    }

    #[inline(always)]
    pub fn weak_mode(&self) -> u8 {
        self.inner.borrow().weak_mode & WEAK_MASK
    }

    #[inline(always)]
    pub fn is_index_self(&self) -> bool {
        (self.inner.borrow().weak_mode & INDEX_IS_SELF) != 0
    }

    #[inline(always)]
    pub fn set_index_self(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.weak_mode |= INDEX_IS_SELF;
    }

    #[inline(always)]
    pub fn has_no_newindex(&self) -> bool {
        (self.inner.borrow().weak_mode & NO_NEWINDEX) != 0
    }

    #[inline(always)]
    pub fn set_no_newindex(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.weak_mode |= NO_NEWINDEX;
    }

    #[inline(always)]
    fn clear_index_self(&self) {
        let mut inner = self.inner.borrow_mut();
        if (inner.weak_mode & MT_CACHE_MASK) != 0 {
            inner.weak_mode &= !MT_CACHE_MASK;
        }
    }

    /// Implements Lua's `next(t, k)`.
    pub fn next_pair(&self, k: &LuaValue) -> Option<(LuaValue, LuaValue)> {
        let inner = self.inner.borrow();
        inner.next_pair(k).ok().flatten()
    }

    /// Like [`next_pair`] but reports the `"invalid key to 'next'"`
    /// error when `k` is non-nil and not present.
    pub fn try_next_pair(&self, k: &LuaValue) -> Result<Option<(LuaValue, LuaValue)>, LuaError> {
        let inner = self.inner.borrow();
        inner.next_pair(k)
    }

    /// Walk every live (key, value) pair via the given closure.
    /// Used by the GC trace impl to avoid the overhead of repeatedly
    /// re-entering `find_index` from `next_pair`.
    /// GC traversal of a STRONG (non-weak) table, mirroring C's
    /// `traversehashpart` (`lgc.c`): live entries get key and value
    /// traced; an entry whose value is nil gets its collectable key
    /// TOMBSTONED (`clearkey`) so the collector may free the key object.
    /// The tombstone keeps the raw pointer bits for `next`-position
    /// matching but is never dereferenced again. Takes the inner borrow
    /// mutably; safe because the marker queues children instead of
    /// recursing, so a table's own trace never re-enters it.
    #[inline]
    pub(crate) fn trace_entries_with_clearkey(&self, m: &mut lua_gc::Marker) -> Option<GcRef<LuaTable>> {
        use lua_gc::Trace;
        let mut inner = self.inner.borrow_mut();
        for node in inner.node.iter_mut() {
            if node.val_is_nil() {
                node.mark_dead_if_collectable();
            } else {
                if let Some(ks) = node.key_short_str() {
                    m.mark(ks.0);
                } else if node.key_is_collectable() {
                    let k = node.key_value();
                    k.trace(m);
                }
                if node.value.is_collectable() {
                    node.value.trace(m);
                }
            }
        }
        if inner.alimit != 0 || !inner.flags.is_real_asize() {
            for v in inner.array.iter() {
                if v.is_collectable() {
                    v.trace(m);
                }
            }
        }
        inner.metatable
    }

    pub(crate) fn for_each_entry_internal(&self, mut f: impl FnMut(&LuaValue, &LuaValue)) {
        let inner = self.inner.borrow();
        for (i, v) in inner.array.iter().enumerate() {
            if !matches!(v, LuaValue::Nil) {
                let k = LuaValue::Int((i + 1) as i64);
                f(&k, v);
            }
        }
        for node in inner.node.iter() {
            if !node.val_is_nil() {
                let k = node.key_value();
                let v = node.value();
                f(&k, &v);
            }
        }
    }

    /// Visit every non-nil `(key, value)` entry. Snapshots entries before
    /// invoking `f` so arbitrary caller callbacks may safely inspect or mutate
    /// the table without aliasing `TableInner`.
    pub fn for_each_entry(&self, mut f: impl FnMut(&LuaValue, &LuaValue)) {
        let snapshot: Vec<(LuaValue, LuaValue)> = {
            let inner = self.inner.borrow();
            let mut entries = Vec::new();
            for (i, v) in inner.array.iter().enumerate() {
                if !matches!(v, LuaValue::Nil) {
                    entries.push((LuaValue::Int((i + 1) as i64), v.load()));
                }
            }
            for node in inner.node.iter() {
                if !node.val_is_nil() {
                    entries.push((node.key_value(), node.value()));
                }
            }
            entries
        };
        for (k, v) in &snapshot {
            f(k, v);
        }
    }

    /// Drop weak entries whose weakly-tracked target is unreachable,
    /// and return the list of values whose strings must still be
    /// marked by the caller.
    pub fn prune_weak_dead(&self, is_reachable: &dyn Fn(usize) -> bool) -> Vec<LuaValue> {
        self.prune_weak_dead_with(is_reachable, is_reachable)
    }

    /// Variant of [`Self::prune_weak_dead`] that allows key and value sides to
    /// use different liveness predicates. Lua keeps objects pending finalization
    /// visible as weak keys until their `__gc` runs, but clears them from weak
    /// values before the finalizer.
    pub fn prune_weak_dead_with(
        &self,
        is_key_reachable: &dyn Fn(usize) -> bool,
        is_value_reachable: &dyn Fn(usize) -> bool,
    ) -> Vec<LuaValue> {
        self.prune_weak_dead_with_value(
            &|v| collectable_identity(v).map_or(true, is_key_reachable),
            &|v| collectable_identity(v).map_or(true, is_value_reachable),
        )
    }

    /// Value-aware weak cleanup. Generational minor collection uses this to
    /// treat unmarked old values as live, because young sweep will not free
    /// them even when the minor marker skipped their subgraph.
    ///
    /// Hash nodes whose value is already nil (manually erased entries) get
    /// their collectable key TOMBSTONED, mirroring C's unconditional
    /// `clearkey` of empty entries in `clearbykeys`/`clearbyvalues`
    /// (`lgc.c`). Skipping them leaves a never-again-traced key ref in the
    /// node; once the key object is swept, a later probe content-compares
    /// freed memory (found by the rooting battery on gc.lua, 2026-06-10).
    pub fn prune_weak_dead_with_value(
        &self,
        is_key_reachable: &dyn Fn(&LuaValue) -> bool,
        is_value_reachable: &dyn Fn(&LuaValue) -> bool,
    ) -> Vec<LuaValue> {
        let mode = self.weak_mode();
        if mode == 0 {
            return Vec::new();
        }
        self.clear_index_self();
        let weak_k = (mode & WEAK_KEYS) != 0;
        let weak_v = (mode & WEAK_VALUES) != 0;
        let mut to_mark: Vec<LuaValue> = Vec::new();
        let mut inner = self.inner.borrow_mut();
        for i in 0..inner.array.len() {
            let v = inner.array[i].clone();
            if matches!(v, LuaValue::Nil) {
                continue;
            }
            if weak_v && value_is_dead_collectable(&v, is_value_reachable) {
                inner.array[i] = LuaValue::Nil;
                continue;
            }
            if weak_v {
                if matches!(v, LuaValue::Str(_)) {
                    to_mark.push(v);
                }
            }
        }
        let mut i = 0;
        while i < inner.node.len() {
            if inner.node[i].val_is_nil() {
                inner.node[i].mark_dead_if_collectable();
                i += 1;
                continue;
            }
            let v = inner.node[i].value();
            let k = inner.node[i].key_value();
            if weak_v && value_is_dead_collectable(&v, is_value_reachable) {
                inner.clear_dead_hash_node(i);
                continue;
            }
            if weak_k && value_is_dead_collectable(&k, is_key_reachable) {
                inner.clear_dead_hash_node(i);
                continue;
            }
            if weak_k {
                if matches!(k, LuaValue::Str(_)) {
                    to_mark.push(k);
                }
            }
            if weak_v {
                if matches!(v, LuaValue::Str(_)) {
                    to_mark.push(v);
                }
            }
            i += 1;
        }
        to_mark
    }

    /// Ephemeron-convergence helper for pure `__mode = "k"` tables.
    pub fn ephemeron_values_to_mark(&self, is_reachable: &dyn Fn(usize) -> bool) -> Vec<LuaValue> {
        self.ephemeron_values_to_mark_with_value(&|v| {
            collectable_identity(v).map_or(true, is_reachable)
        })
    }

    /// Value-aware ephemeron helper for minor collections, where unmarked old
    /// keys are still live.
    pub fn ephemeron_values_to_mark_with_value(
        &self,
        is_reachable: &dyn Fn(&LuaValue) -> bool,
    ) -> Vec<LuaValue> {
        let inner = self.inner.borrow();
        let mode = inner.weak_mode;
        if (mode & WEAK_KEYS) == 0 || (mode & WEAK_VALUES) != 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for node in inner.node.iter() {
            if node.val_is_nil() {
                continue;
            }
            let k = node.key_value();
            if !value_is_dead_collectable(&k, is_reachable) {
                out.push(node.value());
            }
        }
        for (i, v) in inner.array.iter().enumerate() {
            if matches!(v, LuaValue::Nil) {
                continue;
            }
            let k = LuaValue::Int((i + 1) as i64);
            if !value_is_dead_collectable(&k, is_reachable) {
                out.push(v.clone());
            }
        }
        out
    }
}

// ── Free helpers ──────────────────────────────────────────────────────────────

#[inline]
fn cmp_int_float(i: i64, f: f64) -> std::cmp::Ordering {
    const MIN_I64_F: f64 = -9223372036854775808.0;
    const MAX_I64_PLUS1_F: f64 = 9223372036854775808.0;
    if f < MIN_I64_F {
        return std::cmp::Ordering::Greater;
    }
    if f >= MAX_I64_PLUS1_F {
        return std::cmp::Ordering::Less;
    }
    let fl = f.floor();
    let fi = fl as i64;
    match i.cmp(&fi) {
        std::cmp::Ordering::Equal => {
            if f > fl {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        }
        ord => ord,
    }
}

#[inline]
fn cmp_lua_numbers(a: &LuaValue, b: &LuaValue) -> std::cmp::Ordering {
    match (*a, *b) {
        (LuaValue::Int(x), LuaValue::Int(y)) => x.cmp(&y),
        (LuaValue::Float(x), LuaValue::Float(y)) => {
            if x < y {
                std::cmp::Ordering::Less
            } else if x > y {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        }
        (LuaValue::Int(i), LuaValue::Float(f)) => cmp_int_float(i, f),
        (LuaValue::Float(f), LuaValue::Int(i)) => cmp_int_float(i, f).reverse(),
        _ => unreachable!(),
    }
}

#[inline]
fn cmp_lua_bytes(mut s1: &[u8], mut s2: &[u8]) -> std::cmp::Ordering {
    loop {
        let z1 = s1.iter().position(|&b| b == 0).unwrap_or(s1.len());
        let z2 = s2.iter().position(|&b| b == 0).unwrap_or(s2.len());
        let ord = s1[..z1].cmp(&s2[..z2]);
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
        if z2 == s2.len() {
            return if z1 == s1.len() {
                std::cmp::Ordering::Equal
            } else {
                std::cmp::Ordering::Greater
            };
        }
        if z1 == s1.len() {
            return std::cmp::Ordering::Less;
        }
        s1 = &s1[z1 + 1..];
        s2 = &s2[z2 + 1..];
    }
}

/// True iff `v` is a collectable non-string LuaValue whose target was
/// unreached during the mark phase. Strings are explicitly excluded.
fn value_is_dead_collectable(v: &LuaValue, is_reachable: &dyn Fn(&LuaValue) -> bool) -> bool {
    collectable_identity(v).is_some() && !is_reachable(v)
}

/// Raw pointer bits of any collectable value, WITHOUT dereferencing the
/// target — safe to call on a dead-key tombstone whose object was freed.
fn gc_identity_bits(v: &LuaValue) -> Option<usize> {
    match v {
        LuaValue::Str(x) => Some(x.identity()),
        LuaValue::Table(x) => Some(x.identity()),
        LuaValue::UserData(x) => Some(x.identity()),
        LuaValue::Thread(x) => Some(x.identity()),
        LuaValue::LuaFn(x) => Some(x.identity()),
        LuaValue::CFn(x) => Some(x.identity()),
        LuaValue::LightCFn(_)
        | LuaValue::Nil
        | LuaValue::Bool(_)
        | LuaValue::Int(_)
        | LuaValue::Float(_)
        | LuaValue::LightUserData(_) => None,
    }
}

fn collectable_identity(v: &LuaValue) -> Option<usize> {
    match v {
        LuaValue::Table(t) => Some(t.identity()),
        LuaValue::UserData(u) => Some(u.identity()),
        LuaValue::Thread(th) => Some(th.identity()),
        LuaValue::LuaFn(x) => Some(x.identity()),
        LuaValue::CFn(x) => Some(x.identity()),
        LuaValue::LightCFn(_)
        | LuaValue::Str(_)
        | LuaValue::Nil
        | LuaValue::Bool(_)
        | LuaValue::Int(_)
        | LuaValue::Float(_)
        | LuaValue::LightUserData(_) => None,
    }
}

/// Inspect a metatable's `__mode` field and produce the corresponding
/// `WEAK_KEYS | WEAK_VALUES` bitmask. Returns 0 when no `__mode` is
/// set or it is not a string.
fn extract_weak_mode(mt: &LuaTable) -> u8 {
    let inner = mt.inner.borrow();
    for node in inner.node.iter() {
        if node.key_is_dead() {
            continue;
        }
        if let LuaValue::Str(ks) = node.key_value() {
            if ks.as_bytes() == b"__mode" {
                if let LuaValue::Str(vs) = node.value() {
                    let bytes = vs.as_bytes();
                    let mut mode = 0u8;
                    if bytes.iter().any(|b| *b == b'k') {
                        mode |= WEAK_KEYS;
                    }
                    if bytes.iter().any(|b| *b == b'v') {
                        mode |= WEAK_VALUES;
                    }
                    return mode;
                }
                return 0;
            }
        }
    }
    0
}
