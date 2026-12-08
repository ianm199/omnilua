//! Lua virtual machine — port of `lvm.c`.
//!
//! This module implements:
//! - Number coercion helpers (tonumber_, flttointeger, tointegerns, tointeger)
//! - Numeric `for`-loop preparation and stepping (forlimit, forprep, floatforloop)
//! - Table get/set with metamethod chaining (finishget, finishset)
//! - String comparison respecting embedded NULs (l_strcmp)
//! - Relational operators: lessthan, lessequal, equalobj (with metamethods)
//! - String concatenation (concat)
//! - Object length operator (objlen)
//! - Integer arithmetic: idiv, mod, modf, shiftl
//! - Closure creation (pushclosure)
//! - Yield-resume bridge (finishOp)
//! - Main interpreter loop (execute) — the Lua bytecode dispatch engine.
//!
//! # Control flow note
//! The C source uses `goto startfunc` / `goto returning` / `goto ret` across
//! labelled points in `luaV_execute`. These are modelled with Rust's labelled
//! loops (`'startfunc`, `'returning`, `'dispatch`) and `continue`/`break`
//! on those labels.

#[allow(unused_imports)]
use crate::prelude::*;
use crate::state::LuaState;
use lua_types::opcode::Instruction;
use lua_types::tagmethod::TagMethod;
use lua_types::{CallInfoIdx, GcRef, LuaError, LuaString, LuaValue, StackIdx};

/// TODO(multiversion, Step 0 deferred): this `OpCode` is a DUPLICATE of the
/// canonical one in `lua-code/src/opcodes.rs:87`. The Step-0 plan wanted them
/// consolidated to one owner (`lua-code`) with `lua-vm` depending on it, but
/// that creates a DEPENDENCY CYCLE: `lua-code/Cargo.toml` already depends on
/// `lua-vm`, so `lua-vm` cannot depend back on `lua-code`. Consolidating
/// therefore requires moving the canonical `OpCode`/`OP_MODES`/`Instruction`
/// definitions DOWN into `lua-types` (which `lua-types/src/opcode.rs` already
/// reserves) and pointing both `lua-vm` and `lua-code` at it — plus reconciling
/// variant-name skew between the two copies (`lua-vm` uses `BXOrK`/`BXOr`,
/// `lua-code` uses `BXorK`/`BXor`; `lua-vm` also has `LoadKx`/`GetUpval`
/// aliases) and the `InstructionExt` decode trait that lives here. That is a
/// larger refactor than the Step-0 scaffold; deferred to keep 5.4 green.
/// Duplicate sites: `lua-vm/src/vm.rs:45` (this enum) vs
/// `lua-code/src/opcodes.rs:87` (canonical).
///
/// Original note: Stubbed locally with all 5.4 opcodes so call sites in
/// vm.rs/debug.rs resolve; the real numeric values and per-opcode mode flags
/// live in `lua-types/src/opcode.rs` once translated.
///
/// `#[repr(u8)]` with explicit discriminants matching C-Lua's `lopcodes.h`
/// numbering (0=OP_MOVE, 1=OP_LOADI, ..., 82=OP_EXTRAARG). The ordered, dense
/// 0..=82 layout lets LLVM compile `opcode()` to a bounds-checked cast on the
/// low 7 bits of the instruction word and fuse it with the dispatch `match`
/// downstream. Discriminant order intentionally matches the integer keys in
/// `InstructionExt::opcode`, not the prior compile-order grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[allow(non_camel_case_types)]
#[repr(u8)]
pub enum OpCode {
    Move = 0,
    LoadI = 1,
    LoadF = 2,
    LoadK = 3,
    LoadKX = 4,
    LoadFalse = 5,
    LFalseSkip = 6,
    LoadTrue = 7,
    LoadNil = 8,
    GetUpVal = 9,
    SetUpVal = 10,
    GetTabUp = 11,
    GetTable = 12,
    GetI = 13,
    GetField = 14,
    SetTabUp = 15,
    SetTable = 16,
    SetI = 17,
    SetField = 18,
    NewTable = 19,
    Self_ = 20,
    AddI = 21,
    AddK = 22,
    SubK = 23,
    MulK = 24,
    ModK = 25,
    PowK = 26,
    DivK = 27,
    IDivK = 28,
    BAndK = 29,
    BOrK = 30,
    BXOrK = 31,
    ShrI = 32,
    ShlI = 33,
    Add = 34,
    Sub = 35,
    Mul = 36,
    Mod = 37,
    Pow = 38,
    Div = 39,
    IDiv = 40,
    BAnd = 41,
    BOr = 42,
    BXOr = 43,
    Shl = 44,
    Shr = 45,
    MmBin = 46,
    MmBinI = 47,
    MmBinK = 48,
    Unm = 49,
    BNot = 50,
    Not = 51,
    Len = 52,
    Concat = 53,
    Close = 54,
    Tbc = 55,
    Jmp = 56,
    Eq = 57,
    Lt = 58,
    Le = 59,
    EqK = 60,
    EqI = 61,
    LtI = 62,
    LeI = 63,
    GtI = 64,
    GeI = 65,
    Test = 66,
    TestSet = 67,
    Call = 68,
    TailCall = 69,
    Return = 70,
    Return0 = 71,
    Return1 = 72,
    ForLoop = 73,
    ForPrep = 74,
    TForPrep = 75,
    TForCall = 76,
    TForLoop = 77,
    SetList = 78,
    Closure = 79,
    VarArg = 80,
    VarArgPrep = 81,
    ExtraArg = 82,
    /// Lua 5.5 `global name = expr` guard. Reads register A (the current value
    /// of the global), and if it is non-nil raises `global '<name>' already
    /// defined`. Bx encodes the name: 0 means "?", otherwise Bx-1 is the index
    /// into the constant table of the name string. Mirrors upstream
    /// `OP_ERRNNIL` (`ldebug.c:luaG_errnnil`). 5.5-only; no other version emits
    /// it. Appended after `ExtraArg` so existing opcode indices are unchanged.
    ErrNNil = 83,
    /// Lua 5.5 named-varargs (`function f(...t)`) support. Packs all extra
    /// varargs of the current frame into a fresh table stored in register A,
    /// with `table.pack` semantics: a 1-based sequence of all extra args plus
    /// an integer `.n` field counting them (including nil holes). Emitted once
    /// at function entry (right after `VarArgPrep`) when a vararg name is bound.
    /// 5.5-only; no other version's parser emits it. Appended after `ErrNNil`
    /// so existing opcode indices are unchanged.
    VarArgPack = 84,
    /// Lua 5.5 virtual named-vararg indexed read. Reads key register C from the
    /// named vararg parameter in register B without materializing its table.
    GetVArg = 85,
}

/// Number of distinct opcodes (matches C-Lua's `NUM_OPCODES`). Held for
/// downstream debug/dump callers that count opcodes by name; the dispatch
/// hot path in `InstructionExt::opcode` does its own per-arm match.
#[allow(dead_code)]
const NUM_OPCODES: u8 = 86;

impl OpCode {
    /// Legacy alias retained because the prior duplicate enum variant
    /// `LoadKx` (case-typo of `LoadKX`) is still referenced from
    /// `crates/lua-vm/src/debug.rs`. Both names denote the same C
    /// `OP_LOADKX` opcode. Kept as an associated `const` so existing call
    /// sites compile unchanged while the enum remains a clean 0..=82 dense
    /// discriminant set required by `#[repr(u8)]`.
    #[allow(non_upper_case_globals)]
    pub const LoadKx: OpCode = OpCode::LoadKX;

    /// Legacy alias for `GetUpVal` retained for the same reason as `LoadKx`.
    #[allow(non_upper_case_globals)]
    pub const GetUpval: OpCode = OpCode::GetUpVal;

    /// Decode a raw opcode field value to an `OpCode`, or `None` if out of
    /// range (`v >= 83`). This is the canonical decoder; `lua-code` re-exports
    /// `OpCode` and uses this rather than carrying its own duplicate enum.
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Move),
            1 => Some(Self::LoadI),
            2 => Some(Self::LoadF),
            3 => Some(Self::LoadK),
            4 => Some(Self::LoadKX),
            5 => Some(Self::LoadFalse),
            6 => Some(Self::LFalseSkip),
            7 => Some(Self::LoadTrue),
            8 => Some(Self::LoadNil),
            9 => Some(Self::GetUpVal),
            10 => Some(Self::SetUpVal),
            11 => Some(Self::GetTabUp),
            12 => Some(Self::GetTable),
            13 => Some(Self::GetI),
            14 => Some(Self::GetField),
            15 => Some(Self::SetTabUp),
            16 => Some(Self::SetTable),
            17 => Some(Self::SetI),
            18 => Some(Self::SetField),
            19 => Some(Self::NewTable),
            20 => Some(Self::Self_),
            21 => Some(Self::AddI),
            22 => Some(Self::AddK),
            23 => Some(Self::SubK),
            24 => Some(Self::MulK),
            25 => Some(Self::ModK),
            26 => Some(Self::PowK),
            27 => Some(Self::DivK),
            28 => Some(Self::IDivK),
            29 => Some(Self::BAndK),
            30 => Some(Self::BOrK),
            31 => Some(Self::BXOrK),
            32 => Some(Self::ShrI),
            33 => Some(Self::ShlI),
            34 => Some(Self::Add),
            35 => Some(Self::Sub),
            36 => Some(Self::Mul),
            37 => Some(Self::Mod),
            38 => Some(Self::Pow),
            39 => Some(Self::Div),
            40 => Some(Self::IDiv),
            41 => Some(Self::BAnd),
            42 => Some(Self::BOr),
            43 => Some(Self::BXOr),
            44 => Some(Self::Shl),
            45 => Some(Self::Shr),
            46 => Some(Self::MmBin),
            47 => Some(Self::MmBinI),
            48 => Some(Self::MmBinK),
            49 => Some(Self::Unm),
            50 => Some(Self::BNot),
            51 => Some(Self::Not),
            52 => Some(Self::Len),
            53 => Some(Self::Concat),
            54 => Some(Self::Close),
            55 => Some(Self::Tbc),
            56 => Some(Self::Jmp),
            57 => Some(Self::Eq),
            58 => Some(Self::Lt),
            59 => Some(Self::Le),
            60 => Some(Self::EqK),
            61 => Some(Self::EqI),
            62 => Some(Self::LtI),
            63 => Some(Self::LeI),
            64 => Some(Self::GtI),
            65 => Some(Self::GeI),
            66 => Some(Self::Test),
            67 => Some(Self::TestSet),
            68 => Some(Self::Call),
            69 => Some(Self::TailCall),
            70 => Some(Self::Return),
            71 => Some(Self::Return0),
            72 => Some(Self::Return1),
            73 => Some(Self::ForLoop),
            74 => Some(Self::ForPrep),
            75 => Some(Self::TForPrep),
            76 => Some(Self::TForCall),
            77 => Some(Self::TForLoop),
            78 => Some(Self::SetList),
            79 => Some(Self::Closure),
            80 => Some(Self::VarArg),
            81 => Some(Self::VarArgPrep),
            82 => Some(Self::ExtraArg),
            83 => Some(Self::ErrNNil),
            84 => Some(Self::VarArgPack),
            85 => Some(Self::GetVArg),
            _ => None,
        }
    }
}

/// Instruction accessor extension trait. Per-mode decode helpers, with
/// bodies derived from `lopcodes.h` macro shapes.
pub trait InstructionExt {
    fn opcode(&self) -> OpCode;
    fn arg_a(&self) -> i32;
    fn arg_b(&self) -> i32;
    fn arg_c(&self) -> i32;
    fn arg_k(&self) -> i32;
    fn arg_ax(&self) -> i32;
    fn arg_bx(&self) -> i32;
    fn arg_s_b(&self) -> i32;
    fn arg_s_c(&self) -> i32;
    fn arg_s_j(&self) -> i32;
    fn arg_s_bx(&self) -> i32;
    fn test_k(&self) -> bool;
    fn test_a_mode(&self) -> bool;
    fn is_mm_mode(&self) -> bool;
    fn is_vararg_prep(&self) -> bool;
    fn is_in_top(&self) -> bool;
}

impl InstructionExt for Instruction {
    ///
    /// The 83-arm match looks expensive, but because `OpCode` is
    /// `#[repr(u8)]` with explicit discriminants 0..=82 matching each match
    /// arm's integer key exactly, LLVM compiles this to a single bounds
    /// check + identity cast — no jump table, no memory indirection. The
    /// previous array-lookup form forced an extra `OPCODE_TABLE` byte load
    /// per dispatch tick that LLVM could not see through.
    #[inline(always)]
    fn opcode(&self) -> OpCode {
        match (self.raw() & 0x7F) as u8 {
            0 => OpCode::Move,
            1 => OpCode::LoadI,
            2 => OpCode::LoadF,
            3 => OpCode::LoadK,
            4 => OpCode::LoadKX,
            5 => OpCode::LoadFalse,
            6 => OpCode::LFalseSkip,
            7 => OpCode::LoadTrue,
            8 => OpCode::LoadNil,
            9 => OpCode::GetUpVal,
            10 => OpCode::SetUpVal,
            11 => OpCode::GetTabUp,
            12 => OpCode::GetTable,
            13 => OpCode::GetI,
            14 => OpCode::GetField,
            15 => OpCode::SetTabUp,
            16 => OpCode::SetTable,
            17 => OpCode::SetI,
            18 => OpCode::SetField,
            19 => OpCode::NewTable,
            20 => OpCode::Self_,
            21 => OpCode::AddI,
            22 => OpCode::AddK,
            23 => OpCode::SubK,
            24 => OpCode::MulK,
            25 => OpCode::ModK,
            26 => OpCode::PowK,
            27 => OpCode::DivK,
            28 => OpCode::IDivK,
            29 => OpCode::BAndK,
            30 => OpCode::BOrK,
            31 => OpCode::BXOrK,
            32 => OpCode::ShrI,
            33 => OpCode::ShlI,
            34 => OpCode::Add,
            35 => OpCode::Sub,
            36 => OpCode::Mul,
            37 => OpCode::Mod,
            38 => OpCode::Pow,
            39 => OpCode::Div,
            40 => OpCode::IDiv,
            41 => OpCode::BAnd,
            42 => OpCode::BOr,
            43 => OpCode::BXOr,
            44 => OpCode::Shl,
            45 => OpCode::Shr,
            46 => OpCode::MmBin,
            47 => OpCode::MmBinI,
            48 => OpCode::MmBinK,
            49 => OpCode::Unm,
            50 => OpCode::BNot,
            51 => OpCode::Not,
            52 => OpCode::Len,
            53 => OpCode::Concat,
            54 => OpCode::Close,
            55 => OpCode::Tbc,
            56 => OpCode::Jmp,
            57 => OpCode::Eq,
            58 => OpCode::Lt,
            59 => OpCode::Le,
            60 => OpCode::EqK,
            61 => OpCode::EqI,
            62 => OpCode::LtI,
            63 => OpCode::LeI,
            64 => OpCode::GtI,
            65 => OpCode::GeI,
            66 => OpCode::Test,
            67 => OpCode::TestSet,
            68 => OpCode::Call,
            69 => OpCode::TailCall,
            70 => OpCode::Return,
            71 => OpCode::Return0,
            72 => OpCode::Return1,
            73 => OpCode::ForLoop,
            74 => OpCode::ForPrep,
            75 => OpCode::TForPrep,
            76 => OpCode::TForCall,
            77 => OpCode::TForLoop,
            78 => OpCode::SetList,
            79 => OpCode::Closure,
            80 => OpCode::VarArg,
            81 => OpCode::VarArgPrep,
            82 => OpCode::ExtraArg,
            83 => OpCode::ErrNNil,
            84 => OpCode::VarArgPack,
            85 => OpCode::GetVArg,
            _ => OpCode::ExtraArg,
        }
    }
    #[inline]
    fn arg_a(&self) -> i32 {
        ((self.raw() >> 7) & 0xFF) as i32
    }
    #[inline]
    fn arg_b(&self) -> i32 {
        ((self.raw() >> 16) & 0xFF) as i32
    }
    #[inline]
    fn arg_c(&self) -> i32 {
        ((self.raw() >> 24) & 0xFF) as i32
    }
    #[inline]
    fn arg_k(&self) -> i32 {
        ((self.raw() >> 15) & 0x1) as i32
    }
    #[inline]
    fn arg_ax(&self) -> i32 {
        (self.raw() >> 7) as i32
    }
    #[inline]
    fn arg_bx(&self) -> i32 {
        (self.raw() >> 15) as i32
    }
    #[inline]
    fn arg_s_b(&self) -> i32 {
        self.arg_b() - 0x7F
    }
    #[inline]
    fn arg_s_c(&self) -> i32 {
        self.arg_c() - 0x7F
    }
    #[inline]
    fn arg_s_j(&self) -> i32 {
        self.arg_ax() - 0xFFFFFF
    }
    #[inline]
    fn arg_s_bx(&self) -> i32 {
        self.arg_bx() - 0xFFFF
    }
    #[inline]
    fn test_k(&self) -> bool {
        (self.raw() & (1 << 15)) != 0
    }
    #[inline]
    fn test_a_mode(&self) -> bool {
        (op_mode_byte(self.opcode()) & (1 << 3)) != 0
    }
    #[inline]
    fn is_mm_mode(&self) -> bool {
        (op_mode_byte(self.opcode()) & (1 << 7)) != 0
    }
    #[inline]
    fn is_vararg_prep(&self) -> bool {
        matches!(self.opcode(), OpCode::VarArgPrep)
    }
    #[inline]
    fn is_in_top(&self) -> bool {
        (op_mode_byte(self.opcode()) & (1 << 5)) != 0 && self.arg_b() == 0
    }
}

///
/// Layout (from lopcodes.h `opmode` macro):
///   bit 7: MM (metamethod call)
///   bit 6: OT (instruction sets `L->top` for next when C == 0)
///   bit 5: IT (instruction reads `L->top` from prev when B == 0)
///   bit 4: T  (test; next instruction must be a jump)
///   bit 3: A  (instruction writes register A)
///   bits 0-2: op format mode (iABC, iABx, iAsBx, iAx, isJ)
///
/// lua-types does not yet expose the canonical `OP_MODES` table; this
/// is a local stand-in keyed off the vm.rs `OpCode` copy so the four mode
/// predicates above can answer correctly until the real table lands (see
/// the `OpCode` duplication note above the `OpCode` definition).
const OP_MODE_BYTES: [u8; NUM_OPCODES as usize] = [
    0x08, // Move
    0x0a, // LoadI
    0x0a, // LoadF
    0x09, // LoadK
    0x09, // LoadKX
    0x08, // LoadFalse
    0x08, // LFalseSkip
    0x08, // LoadTrue
    0x08, // LoadNil
    0x08, // GetUpVal
    0x00, // SetUpVal
    0x08, // GetTabUp
    0x08, // GetTable
    0x08, // GetI
    0x08, // GetField
    0x00, // SetTabUp
    0x00, // SetTable
    0x00, // SetI
    0x00, // SetField
    0x08, // NewTable
    0x08, // Self_
    0x08, // AddI
    0x08, // AddK
    0x08, // SubK
    0x08, // MulK
    0x08, // ModK
    0x08, // PowK
    0x08, // DivK
    0x08, // IDivK
    0x08, // BAndK
    0x08, // BOrK
    0x08, // BXOrK
    0x08, // ShrI
    0x08, // ShlI
    0x08, // Add
    0x08, // Sub
    0x08, // Mul
    0x08, // Mod
    0x08, // Pow
    0x08, // Div
    0x08, // IDiv
    0x08, // BAnd
    0x08, // BOr
    0x08, // BXOr
    0x08, // Shl
    0x08, // Shr
    0x80, // MmBin
    0x80, // MmBinI
    0x80, // MmBinK
    0x08, // Unm
    0x08, // BNot
    0x08, // Not
    0x08, // Len
    0x08, // Concat
    0x00, // Close
    0x00, // Tbc
    0x04, // Jmp
    0x10, // Eq
    0x10, // Lt
    0x10, // Le
    0x10, // EqK
    0x10, // EqI
    0x10, // LtI
    0x10, // LeI
    0x10, // GtI
    0x10, // GeI
    0x10, // Test
    0x18, // TestSet
    0x68, // Call
    0x68, // TailCall
    0x20, // Return
    0x00, // Return0
    0x00, // Return1
    0x09, // ForLoop
    0x09, // ForPrep
    0x01, // TForPrep
    0x00, // TForCall
    0x09, // TForLoop
    0x20, // SetList
    0x09, // Closure
    0x48, // VarArg
    0x28, // VarArgPrep
    0x03, // ExtraArg
    0x01, // ErrNNil (iABx, no A-write, no test)
    0x08, // VarArgPack (iABC, sets register A)
    0x08, // GetVArg (iABC, sets register A)
];

#[inline(always)]
fn op_mode_byte(op: OpCode) -> u8 {
    OP_MODE_BYTES[op as usize]
}

// ─── Constants ───────────────────────────────────────────────────────────────

/// Limit for tag-method chains to avoid infinite loops.
const MAX_TAG_LOOP: i32 = 2000;

const NBITS: u32 = 64;

// ─── F2Imod — float-to-integer rounding mode ────────────────────────────────

/// Rounding mode for float→integer coercions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum F2Imod {
    /// Accept only exact integral values (no rounding).
    Eq,
    /// Round toward negative infinity.
    Floor,
    /// Round toward positive infinity.
    Ceil,
}

// ─── Integer-overflow-safe helpers ──────────────────────────────────────────

#[inline]
fn intop_add(a: i64, b: i64) -> i64 {
    (a as u64).wrapping_add(b as u64) as i64
}

#[inline]
fn intop_sub(a: i64, b: i64) -> i64 {
    (a as u64).wrapping_sub(b as u64) as i64
}

#[inline]
fn intop_mul(a: i64, b: i64) -> i64 {
    (a as u64).wrapping_mul(b as u64) as i64
}

/// Shifts via unsigned intermediate to get logical (not arithmetic) semantics.
#[inline]
fn intop_shr(x: i64, n: u32) -> i64 {
    // PERF(port): logical right shift via unsigned; matches C unsigned semantics
    (x as u64 >> n) as i64
}

#[inline]
fn intop_shl(x: i64, n: u32) -> i64 {
    (x as u64).wrapping_shl(n) as i64
}

#[inline]
fn intop_band(a: i64, b: i64) -> i64 {
    ((a as u64) & (b as u64)) as i64
}
#[inline]
fn intop_bor(a: i64, b: i64) -> i64 {
    ((a as u64) | (b as u64)) as i64
}
#[inline]
fn intop_bxor(a: i64, b: i64) -> i64 {
    ((a as u64) ^ (b as u64)) as i64
}

// ─── l_intfitsf ─────────────────────────────────────────────────────────────

/// f64 has 53 bits of mantissa (including implicit leading 1).
/// All i64 values with |i| <= 2^53 are exactly representable.
#[inline]
fn int_fits_float(i: i64) -> bool {
    const MAXINTFITSF: u64 = 1u64 << f64::MANTISSA_DIGITS;
    (MAXINTFITSF.wrapping_add(i as u64)) <= 2 * MAXINTFITSF
}

// ─── Private helper: string-to-number coercion ──────────────────────────────

/// Attempt to convert a string value to a number in-place.
/// Returns `Some(LuaValue)` with the numeric result, or `None` if the
/// value is not a string or cannot be parsed as a numeral.
fn str_to_number(obj: &LuaValue) -> Option<LuaValue> {
    // cvt2num(o) = matches!(o, LuaValue::Str(_))
    let s = match obj {
        LuaValue::Str(ts) => ts.as_bytes().to_vec(),
        _ => return None,
    };
    // Trim whitespace as Lua allows spaces around numerals in coercions.
    let trimmed = trim_whitespace(&s);
    if trimmed.is_empty() {
        return None;
    }
    let mut result = LuaValue::Nil;
    if crate::object::str2num(trimmed, &mut result) != 0 {
        return Some(result);
    }
    None
}

fn trim_whitespace(s: &[u8]) -> &[u8] {
    let start = s
        .iter()
        .position(|&b| !b.is_ascii_whitespace())
        .unwrap_or(s.len());
    let end = s
        .iter()
        .rposition(|&b| !b.is_ascii_whitespace())
        .map(|i| i + 1)
        .unwrap_or(0);
    if start <= end {
        &s[start..end]
    } else {
        &s[0..0]
    }
}

// ─── Number coercion (public API matching lvm.h exports) ────────────────────

/// Convert `obj` to f64, with string coercion.  Returns `Some(f64)` on
/// success.  The fast path (already float) is handled by the caller's
/// `tonumber` macro (inlined at call sites).
pub(crate) fn tonumber_(obj: &LuaValue) -> Option<f64> {
    if let LuaValue::Int(i) = obj {
        return Some(*i as f64);
    }
    if let Some(v) = str_to_number(obj) {
        return match v {
            LuaValue::Float(f) => Some(f),
            LuaValue::Int(i) => Some(i as f64),
            _ => None,
        };
    }
    None
}

/// Full numeric coercion including the float fast-path that `tonumber_` omits.
fn tonumber(obj: &LuaValue) -> Option<f64> {
    if let LuaValue::Float(f) = obj {
        return Some(*f);
    }
    tonumber_(obj)
}

/// Convert float `n` to an integer according to `mode`.
/// Returns `Some(i64)` on success.
pub(crate) fn flt_to_integer(n: f64, mode: F2Imod) -> Option<i64> {
    let f = n.floor();
    if n != f {
        match mode {
            F2Imod::Eq => return None,
            F2Imod::Ceil => {
                // f = floor(n) + 1 = ceil(n) since n is not integral
                let f = f + 1.0;
                // lua_numbertointeger checks i64::MIN <= f <= i64::MAX
                if f >= i64::MIN as f64 && f < (i64::MAX as f64 + 1.0) {
                    return Some(f as i64);
                }
                return None;
            }
            F2Imod::Floor => { /* f is already floor(n) */ }
        }
    }
    if f >= i64::MIN as f64 && f < (i64::MAX as f64 + 1.0) {
        Some(f as i64)
    } else {
        None
    }
}

/// Convert a value to integer without string coercion.
pub(crate) fn to_integer_ns(obj: &LuaValue, mode: F2Imod) -> Option<i64> {
    if let LuaValue::Float(f) = obj {
        return flt_to_integer(*f, mode);
    }
    if let LuaValue::Int(i) = obj {
        return Some(*i);
    }
    None
}

/// Convert a value to integer, with string coercion.
pub(crate) fn to_integer(obj: &LuaValue, mode: F2Imod) -> Option<i64> {
    let coerced;
    let obj = if let Some(v) = str_to_number(obj) {
        coerced = v;
        &coerced
    } else {
        obj
    };
    to_integer_ns(obj, mode)
}

// ─── for-loop helpers ────────────────────────────────────────────────────────

/// lua_Integer *p, lua_Integer step)`
/// Compute the integer loop limit.  Returns `Ok(true)` to skip the loop,
/// `Ok(false)` with `*p` set to the limit, or `Err` if the limit is not a
/// number at all.
fn forlimit(
    state: &mut LuaState,
    init: i64,
    lim: &LuaValue,
    step: i64,
) -> Result<(bool, i64), LuaError> {
    let round = if step < 0 {
        F2Imod::Ceil
    } else {
        F2Imod::Floor
    };
    if let Some(p) = to_integer(lim, round) {
        let skip = if step > 0 { init > p } else { init < p };
        return Ok((skip, p));
    }
    let flim = match tonumber(lim) {
        Some(f) => f,
        None => return Err(crate::debug::for_error(state, lim, b"limit")),
    };
    if 0.0_f64 < flim {
        // positive → too large
        if step < 0 {
            return Ok((true, 0));
        }
        Ok((false, i64::MAX))
    } else {
        // negative → less than min integer
        if step > 0 {
            return Ok((true, 0));
        }
        Ok((false, i64::MIN))
    }
}

/// Prepare a numeric `for` loop (OP_FORPREP).
/// Stack layout at `ra`:
///   ra+0: init, ra+1: limit, ra+2: step, ra+3: control variable (written here)
/// Returns `Ok(true)` to skip the loop body entirely.
pub(crate) fn forprep(state: &mut LuaState, ra: StackIdx) -> Result<bool, LuaError> {
    let pinit = state.get_at(ra);
    let plimit = state.get_at(ra + 1);
    let pstep = state.get_at(ra + 2);

    if let (LuaValue::Int(init), LuaValue::Int(step)) = (&pinit, &pstep) {
        let init = *init;
        let step = *step;
        if step == 0 {
            return Err(LuaError::runtime(format_args!("'for' step is zero")));
        }
        state.set_at(ra + 3, LuaValue::Int(init));

        let (skip, limit) = forlimit(state, init, &plimit, step)?;
        if skip {
            return Ok(true);
        }
        let count: u64 = if step > 0 {
            let c = (limit as u64).wrapping_sub(init as u64);
            if step != 1 {
                c / (step as u64)
            } else {
                c
            }
        } else {
            let c = (init as u64).wrapping_sub(limit as u64);
            c / (((-(step + 1)) as u64).wrapping_add(1))
        };
        state.set_at(ra + 1, LuaValue::Int(count as i64));
        Ok(false)
    } else {
        let limit_f = match tonumber(&plimit) {
            Some(f) => f,
            None => return Err(crate::debug::for_error(state, &plimit, b"limit")),
        };
        let step_f = match tonumber(&pstep) {
            Some(f) => f,
            None => return Err(crate::debug::for_error(state, &pstep, b"step")),
        };
        let init_f = match tonumber(&pinit) {
            Some(f) => f,
            None => return Err(crate::debug::for_error(state, &pinit, b"initial value")),
        };
        if step_f == 0.0 {
            return Err(LuaError::runtime(format_args!("'for' step is zero")));
        }
        let skip = if step_f > 0.0 {
            limit_f < init_f
        } else {
            init_f < limit_f
        };
        if skip {
            return Ok(true);
        }
        //    setfltvalue(s2v(ra), init); setfltvalue(s2v(ra+3), init);
        state.set_at(ra + 1, LuaValue::Float(limit_f));
        state.set_at(ra + 2, LuaValue::Float(step_f));
        state.set_at(ra, LuaValue::Float(init_f));
        state.set_at(ra + 3, LuaValue::Float(init_f));
        Ok(false)
    }
}

/// `forlimit` for the legacy (<=5.3) numeric `for`. Mirrors 5.3.6 `forlimit`:
/// returns `Some((clamped_limit, stopnow))` when `obj` is a number — clamping an
/// out-of-integer-range float limit to `i64::MAX`/`MIN` and flagging `stopnow`
/// when that means the loop must not run — or `None` when `obj` is not a number
/// (the caller then falls through to the float path / error).
fn forlimit_legacy(obj: &LuaValue, step: i64) -> Option<(i64, bool)> {
    let round = if step < 0 {
        F2Imod::Ceil
    } else {
        F2Imod::Floor
    };
    if let Some(p) = to_integer(obj, round) {
        return Some((p, false));
    }
    let n = tonumber(obj)?;
    if 0.0 < n {
        Some((i64::MAX, step < 0))
    } else {
        Some((i64::MIN, step >= 0))
    }
}

/// Prepare a legacy (<=5.3) numeric `for` (OP_FORPREP). Mirrors 5.3.6
/// `OP_FORPREP`: subtract the step from the initial value and let the caller
/// always jump forward to OP_FORLOOP (which performs the first test). This is
/// what makes iteration 1 enter the body via a backward jump — the source of
/// the extra per-iteration line-hook event on <=5.3 (issue #92). Note there is
/// deliberately **no** "'for' step is zero" check (that was added in 5.4): on
/// 5.3 a zero step simply fails FORLOOP's test and the loop runs zero times.
pub(crate) fn forprep_legacy(state: &mut LuaState, ra: StackIdx) -> Result<(), LuaError> {
    let init = state.get_at(ra);
    let plimit = state.get_at(ra + 1);
    let pstep = state.get_at(ra + 2);

    // 5.1/5.2 `OP_FORPREP` coerce in source order init → limit → step, so the
    // *initial value* is the first reported when several operands are
    // non-numeric (`for i='a','b'` blames the initial value, not the limit).
    // 5.3 reordered the checks to limit → step → init (it clamps the limit
    // first via `forlimit`), which the shared path below already mirrors.
    if matches!(
        state.global().lua_version,
        lua_types::LuaVersion::V51 | lua_types::LuaVersion::V52
    ) && !matches!(init, LuaValue::Int(_))
        && tonumber(&init).is_none()
    {
        return Err(crate::debug::for_error(state, &init, b"initial value"));
    }

    if let (LuaValue::Int(initv), LuaValue::Int(stepv)) = (&init, &pstep) {
        let (initv, stepv) = (*initv, *stepv);
        if let Some((ilimit, stopnow)) = forlimit_legacy(&plimit, stepv) {
            let base = if stopnow { 0 } else { initv };
            state.set_at(ra + 1, LuaValue::Int(ilimit));
            state.set_at(ra, LuaValue::Int(intop_sub(base, stepv)));
            return Ok(());
        }
        // limit is not a number: fall through so the float path raises
        // "'for' limit must be a number" in upstream source order.
    }

    let nlimit = match tonumber(&plimit) {
        Some(f) => f,
        None => return Err(crate::debug::for_error(state, &plimit, b"limit")),
    };
    let nstep = match tonumber(&pstep) {
        Some(f) => f,
        None => return Err(crate::debug::for_error(state, &pstep, b"step")),
    };
    let ninit = match tonumber(&init) {
        Some(f) => f,
        None => return Err(crate::debug::for_error(state, &init, b"initial value")),
    };
    state.set_at(ra + 1, LuaValue::Float(nlimit));
    state.set_at(ra + 2, LuaValue::Float(nstep));
    state.set_at(ra, LuaValue::Float(ninit - nstep));
    Ok(())
}

/// One iteration of a legacy (<=5.3) numeric `for` (OP_FORLOOP). Adds the step
/// to the index and tests against the already-clamped limit; returns `true`
/// when the loop continues (the caller jumps back to the body). Mirrors 5.3.6
/// `OP_FORLOOP` — compare-based, no precomputed count.
#[cold]
#[inline(never)]
fn forloop_legacy(state: &mut LuaState, ra: StackIdx) -> bool {
    if let LuaValue::Int(step) = state.get_at(ra + 2) {
        let idx = intop_add(
            match state.get_at(ra) {
                LuaValue::Int(x) => x,
                _ => 0,
            },
            step,
        );
        let limit = match state.get_at(ra + 1) {
            LuaValue::Int(l) => l,
            _ => 0,
        };
        let cont = if step > 0 { idx <= limit } else { limit <= idx };
        if cont {
            state.set_at(ra, LuaValue::Int(idx));
            state.set_at(ra + 3, LuaValue::Int(idx));
        }
        cont
    } else {
        let step = match state.get_at(ra + 2) {
            LuaValue::Float(f) => f,
            _ => return false,
        };
        let idx = match state.get_at(ra) {
            LuaValue::Float(f) => f,
            _ => return false,
        } + step;
        let limit = match state.get_at(ra + 1) {
            LuaValue::Float(f) => f,
            _ => return false,
        };
        let cont = if step > 0.0 {
            idx <= limit
        } else {
            limit <= idx
        };
        if cont {
            state.set_at(ra, LuaValue::Float(idx));
            state.set_at(ra + 3, LuaValue::Float(idx));
        }
        cont
    }
}

/// Increments the float loop index and returns `true` if the loop continues.
fn float_for_loop(state: &mut LuaState, ra: StackIdx) -> bool {
    //    idx  = fltvalue(s2v(ra));
    let step = match state.get_at(ra + 2) {
        LuaValue::Float(f) => f,
        _ => return false,
    };
    let limit = match state.get_at(ra + 1) {
        LuaValue::Float(f) => f,
        _ => return false,
    };
    let idx = match state.get_at(ra) {
        LuaValue::Float(f) => f,
        _ => return false,
    };
    let idx = idx + step;
    if if step > 0.0 {
        idx <= limit
    } else {
        limit <= idx
    } {
        state.set_at(ra, LuaValue::Float(idx));
        state.set_at(ra + 3, LuaValue::Float(idx));
        true
    } else {
        false
    }
}

// ─── Table get/set with metamethod chains ────────────────────────────────────

/// StkId val, const TValue *slot)`
/// Finish a table-get with metamethod lookup.  `slot_was_none = true` means
/// `t` is not a table and we should look for `__index` on `t` itself.
pub(crate) fn finish_get(
    state: &mut LuaState,
    t_val: LuaValue,
    key: LuaValue,
    result_idx: StackIdx,
    slot_empty: bool,
    t_idx: Option<StackIdx>,
    var_hint: Option<(&[u8], &[u8])>,
) -> Result<(), LuaError> {
    let mut t = t_val.load();
    let mut t_idx = t_idx;
    let index_name = state.global().tmname[TagMethod::Index as usize];
    for _loop in 0..MAX_TAG_LOOP {
        let tm: LuaValue;
        if let LuaValue::Table(tbl) = t {
            tm = match tbl.metatable() {
                Some(mt) => mt.get_short_str(&index_name),
                None => LuaValue::Nil,
            };
            if matches!(tm, LuaValue::Nil) {
                state.set_at(result_idx, LuaValue::Nil);
                return Ok(());
            }
        } else if slot_empty {
            tm = state.get_tm_by_obj(&t, TagMethod::Index);
            if matches!(tm, LuaValue::Nil) {
                return Err(match (t_idx, var_hint) {
                    (Some(idx), _) => crate::debug::type_error(state, &t, idx, b"index"),
                    (None, Some((kind, name))) => {
                        crate::debug::type_error_with_hint(state, &t, b"index", kind, name)
                    }
                    (None, None) => LuaError::type_error(&t, "index"),
                });
            }
        } else {
            state.set_at(result_idx, LuaValue::Nil);
            return Ok(());
        }
        if matches!(tm, LuaValue::LuaFn(_) | LuaValue::CFn(_) | LuaValue::LightCFn(_)) {
            state.call_tm_res(tm, &t, &key, result_idx)?;
            return Ok(());
        }
        t = tm.load();
        t_idx = None;
        if let LuaValue::Table(tbl) = t {
            let v = match &key {
                LuaValue::Str(s) if s.is_short() => tbl.get_short_str(s),
                LuaValue::Int(n) => tbl.get_int(*n),
                _ => tbl.get(&key),
            };
            if !matches!(v, LuaValue::Nil) {
                state.set_at(result_idx, v);
                return Ok(());
            }
        }
    }
    Err(LuaError::runtime(format_args!(
        "'__index' chain too long; possible loop"
    )))
}

/// TValue *val, const TValue *slot)`
/// Finish a table-set with `__newindex` metamethod lookup.
///
/// `var_hint` carries a `(kind, name)` pair (e.g. `(b"upvalue", b"a")`) used
/// only when `t_idx` is None and the target is non-indexable — typically
/// when the LHS is an upvalue (OP_SETTABUP). Pointer-identifying var_info
/// won't recover the upvalue's name in that case, so the caller passes it
/// in directly.
pub(crate) fn finish_set(
    state: &mut LuaState,
    t_val: LuaValue,
    key: LuaValue,
    val: LuaValue,
    _slot_present: bool,
    t_idx: Option<StackIdx>,
    var_hint: Option<(&[u8], &[u8])>,
) -> Result<(), LuaError> {
    let mut t = t_val;
    let mut t_idx = t_idx;
    for _loop in 0..MAX_TAG_LOOP {
        let tm: LuaValue;
        if matches!(t, LuaValue::Table(_)) {
            let mt = state.table_metatable(&t);
            tm = state.fast_tm_table(mt.as_ref(), TagMethod::NewIndex);
            if matches!(tm, LuaValue::Nil) {
                if let Some(mt_tbl) = mt.as_ref() {
                    mt_tbl.set_no_newindex();
                }
                state.table_raw_set(&t, key, val.clone())?;
                state.gc_value_barrier_back(&t, &val);
                return Ok(());
            }
        } else {
            tm = state.get_tm_by_obj(&t, TagMethod::NewIndex);
            if matches!(tm, LuaValue::Nil) {
                return Err(match (t_idx, var_hint) {
                    (Some(idx), _) => crate::debug::type_error(state, &t, idx, b"index"),
                    (None, Some((kind, name))) => {
                        crate::debug::type_error_with_hint(state, &t, b"index", kind, name)
                    }
                    (None, None) => LuaError::type_error(&t, "index"),
                });
            }
        }
        if matches!(tm, LuaValue::LuaFn(_) | LuaValue::CFn(_) | LuaValue::LightCFn(_)) {
            state.call_tm(tm, &t, &key, &val)?;
            return Ok(());
        }
        t = tm.clone();
        t_idx = None;
        if state.fast_get(&t, &key)?.is_some() {
            state.table_raw_set(&t, key.clone(), val.clone())?;
            state.gc_value_barrier_back(&t, &val);
            return Ok(());
        }
    }
    Err(LuaError::runtime(format_args!(
        "'__newindex' chain too long; possible loop"
    )))
}

// ─── String comparison ───────────────────────────────────────────────────────

/// Lexicographic string comparison that handles embedded NULs by segmenting.
/// Returns negative / zero / positive like `strcmp`.
///
/// C uses `strcoll` for locale-aware comparison within each NUL-free
/// segment. There is no locale support here, so `slice::cmp` is used instead
/// (byte-by-byte lexicographic order, equivalent to `memcmp`). This means
/// locale-specific ordering (e.g. accented characters) differs from the C
/// reference.
fn str_cmp(s1: &[u8], s2: &[u8]) -> std::cmp::Ordering {
    let mut s1 = s1;
    let mut s2 = s2;
    loop {
        // Find the first NUL in each slice to delimit a segment.
        let z1 = s1.iter().position(|&b| b == 0).unwrap_or(s1.len());
        let z2 = s2.iter().position(|&b| b == 0).unwrap_or(s2.len());
        // Compare segment up to first NUL using byte order (not strcoll).
        let seg_cmp = s1[..z1].cmp(&s2[..z2]);
        if seg_cmp != std::cmp::Ordering::Equal {
            return seg_cmp;
        }
        // Both segments compare equal up to the NUL position.
        if z2 == s2.len() {
            // s2 is finished
            if z1 == s1.len() {
                return std::cmp::Ordering::Equal;
            }
            return std::cmp::Ordering::Greater; // s1 has more
        }
        if z1 == s1.len() {
            return std::cmp::Ordering::Less; // s1 finished, s2 has more
        }
        // Both have NULs; advance past them.
        s1 = &s1[z1 + 1..];
        s2 = &s2[z2 + 1..];
    }
}

// ─── Comparison helpers (int vs float mixed comparisons) ────────────────────

#[inline]
fn lt_int_float(i: i64, f: f64) -> bool {
    if int_fits_float(i) {
        (i as f64) < f
    } else {
        match flt_to_integer(f, F2Imod::Ceil) {
            Some(fi) => i < fi,
            None => f > 0.0, // f is out of integer range; positive means i < f
        }
    }
}

#[inline]
fn le_int_float(i: i64, f: f64) -> bool {
    if int_fits_float(i) {
        (i as f64) <= f
    } else {
        match flt_to_integer(f, F2Imod::Floor) {
            Some(fi) => i <= fi,
            None => f > 0.0,
        }
    }
}

#[inline]
fn lt_float_int(f: f64, i: i64) -> bool {
    if int_fits_float(i) {
        f < (i as f64)
    } else {
        match flt_to_integer(f, F2Imod::Floor) {
            Some(fi) => fi < i,
            None => f < 0.0,
        }
    }
}

#[inline]
fn le_float_int(f: f64, i: i64) -> bool {
    if int_fits_float(i) {
        f <= (i as f64)
    } else {
        match flt_to_integer(f, F2Imod::Ceil) {
            Some(fi) => fi <= i,
            None => f < 0.0,
        }
    }
}

#[inline]
fn lt_num(l: &LuaValue, r: &LuaValue) -> bool {
    debug_assert!(matches!(l, LuaValue::Int(_) | LuaValue::Float(_)));
    debug_assert!(matches!(r, LuaValue::Int(_) | LuaValue::Float(_)));
    match (l, r) {
        (LuaValue::Int(li), LuaValue::Int(ri)) => li < ri,
        (LuaValue::Int(li), LuaValue::Float(rf)) => lt_int_float(*li, *rf),
        (LuaValue::Float(lf), LuaValue::Float(rf)) => lf < rf,
        (LuaValue::Float(lf), LuaValue::Int(ri)) => lt_float_int(*lf, *ri),
        _ => false,
    }
}

#[inline]
fn le_num(l: &LuaValue, r: &LuaValue) -> bool {
    debug_assert!(matches!(l, LuaValue::Int(_) | LuaValue::Float(_)));
    debug_assert!(matches!(r, LuaValue::Int(_) | LuaValue::Float(_)));
    match (l, r) {
        (LuaValue::Int(li), LuaValue::Int(ri)) => li <= ri,
        (LuaValue::Int(li), LuaValue::Float(rf)) => le_int_float(*li, *rf),
        (LuaValue::Float(lf), LuaValue::Float(rf)) => lf <= rf,
        (LuaValue::Float(lf), LuaValue::Int(ri)) => le_float_int(*lf, *ri),
        _ => false,
    }
}

/// `l < r` for non-numbers (strings or metamethod).
fn less_than_others(state: &mut LuaState, l: &LuaValue, r: &LuaValue) -> Result<bool, LuaError> {
    debug_assert!(
        !(matches!(l, LuaValue::Int(_) | LuaValue::Float(_))
            && matches!(r, LuaValue::Int(_) | LuaValue::Float(_)))
    );
    match (l, r) {
        (LuaValue::Str(ts1), LuaValue::Str(ts2)) => {
            Ok(str_cmp(ts1.as_bytes(), ts2.as_bytes()) == std::cmp::Ordering::Less)
        }
        _ => state.call_order_tm(l, r, TagMethod::Lt),
    }
}

pub(crate) fn less_than(
    state: &mut LuaState,
    l: &LuaValue,
    r: &LuaValue,
) -> Result<bool, LuaError> {
    if matches!(l, LuaValue::Int(_) | LuaValue::Float(_))
        && matches!(r, LuaValue::Int(_) | LuaValue::Float(_))
    {
        Ok(lt_num(l, r))
    } else {
        less_than_others(state, l, r)
    }
}

fn less_equal_others(state: &mut LuaState, l: &LuaValue, r: &LuaValue) -> Result<bool, LuaError> {
    match (l, r) {
        (LuaValue::Str(ts1), LuaValue::Str(ts2)) => {
            Ok(str_cmp(ts1.as_bytes(), ts2.as_bytes()) != std::cmp::Ordering::Greater)
        }
        _ => state.call_order_tm(l, r, TagMethod::Le),
    }
}

pub(crate) fn less_equal(
    state: &mut LuaState,
    l: &LuaValue,
    r: &LuaValue,
) -> Result<bool, LuaError> {
    if matches!(l, LuaValue::Int(_) | LuaValue::Float(_))
        && matches!(r, LuaValue::Int(_) | LuaValue::Float(_))
    {
        Ok(le_num(l, r))
    } else {
        less_equal_others(state, l, r)
    }
}

// ─── Equality ────────────────────────────────────────────────────────────────

/// `luaO_rawequalObj`: primitive equality with no metamethod dispatch.
///
/// Calling `equal_obj` with a `None` state suppresses every metamethod, so the
/// result is the raw tag+value/pointer comparison and can never raise. Used by
/// the 5.1 same-reference comparison rule to test whether two handler functions
/// are the identical reference.
pub(crate) fn raw_equal_values(t1: &LuaValue, t2: &LuaValue) -> bool {
    matches!(equal_obj(None, t1, t2), Ok(true))
}

/// Select the `__eq` metamethod for two table/userdata operands.
///
/// 5.2+ consult the left operand's handler, then the right's (left-then-right).
/// 5.1 honours `__eq` only when both operands resolve to the SAME handler
/// reference (`get_equalTM`), returning `Nil` (i.e. "not equal") otherwise. The
/// caller has already established that the operands are the same kind and not
/// the identical object.
fn equal_tm(state: &mut LuaState, t1: &LuaValue, t2: &LuaValue) -> LuaValue {
    let eq = crate::tagmethods::TagMethod::Eq;
    if state.global().lua_version == lua_types::LuaVersion::V51 {
        return crate::tagmethods::get_comp_tm_51(state, t1, t2, eq);
    }
    let tm1 = crate::tagmethods::get_tm_by_obj(state, t1, eq);
    if tm1.is_nil() {
        crate::tagmethods::get_tm_by_obj(state, t2, eq)
    } else {
        tm1
    }
}

/// Main equality test.  `raw = true` means no metamethods (L == NULL in C).
pub(crate) fn equal_obj(
    state: Option<&mut LuaState>,
    t1: &LuaValue,
    t2: &LuaValue,
) -> Result<bool, LuaError> {
    // In Rust, same variant = same tag.  If variant differs, check the number
    // special case (Int and Float can be equal).
    let same_variant = std::mem::discriminant(t1) == std::mem::discriminant(t2);
    if !same_variant {
        let t1_is_num = matches!(t1, LuaValue::Int(_) | LuaValue::Float(_));
        let t2_is_num = matches!(t2, LuaValue::Int(_) | LuaValue::Float(_));
        if !(t1_is_num && t2_is_num) {
            return Ok(false);
        }
        // luaV_tointegerns(t1, &i1, F2Ieq) && luaV_tointegerns(t2, &i2, F2Ieq) && i1==i2
        let i1 = to_integer_ns(t1, F2Imod::Eq);
        let i2 = to_integer_ns(t2, F2Imod::Eq);
        return Ok(i1.is_some() && i2.is_some() && i1 == i2);
    }

    match (t1, t2) {
        (LuaValue::Nil, LuaValue::Nil) => Ok(true),
        (LuaValue::Bool(b1), LuaValue::Bool(b2)) => Ok(b1 == b2),
        (LuaValue::Int(i1), LuaValue::Int(i2)) => Ok(i1 == i2),
        (LuaValue::Float(f1), LuaValue::Float(f2)) => Ok(f1 == f2),
        (LuaValue::LightUserData(p1), LuaValue::LightUserData(p2)) => Ok(p1 == p2),
        (LuaValue::LuaFn(a), LuaValue::LuaFn(b)) => Ok(GcRef::ptr_eq(a, b)),
        (LuaValue::CFn(a), LuaValue::CFn(b)) => Ok(GcRef::ptr_eq(a, b)),
        (LuaValue::LightCFn(a), LuaValue::LightCFn(b)) => Ok(a == b),
        (LuaValue::Str(s1), LuaValue::Str(s2)) => {
            //    luaS_eqlngstr for long strings (content eq).
            // In Rust, LuaString PartialEq handles both.
            Ok(s1 == s2)
        }
        (LuaValue::UserData(u1), LuaValue::UserData(u2)) => {
            //    else if (L == NULL) return 0;
            //    tm = fasttm(L, uvalue(t1)->metatable, TM_EQ);
            if std::ptr::eq(u1.as_ptr(), u2.as_ptr()) {
                return Ok(true);
            }
            let Some(state) = state else {
                return Ok(false);
            };
            let tm = equal_tm(state, t1, t2);
            if matches!(tm, LuaValue::Nil) {
                return Ok(false);
            }
            let result = state.call_tm_res_bool(tm, t1, t2)?;
            Ok(result)
        }
        (LuaValue::Table(h1), LuaValue::Table(h2)) => {
            if std::ptr::eq(h1.as_ptr(), h2.as_ptr()) {
                return Ok(true);
            }
            let Some(state) = state else {
                return Ok(false);
            };
            let tm = equal_tm(state, t1, t2);
            if matches!(tm, LuaValue::Nil) {
                return Ok(false);
            }
            let result = state.call_tm_res_bool(tm, t1, t2)?;
            Ok(result)
        }
        (LuaValue::Thread(a), LuaValue::Thread(b)) => Ok(GcRef::ptr_eq(a, b)),
        _ => Ok(std::ptr::eq(t1 as *const _, t2 as *const _)),
    }
}

// ─── Concatenation ───────────────────────────────────────────────────────────

/// Copy `n` strings from `top-n .. top-1` into `buff`.
fn copy_to_buf(state: &LuaState, top: StackIdx, n: u32, buf: &mut Vec<u8>) {
    buf.clear();
    let mut remaining = n;
    loop {
        let idx = top - remaining as i32;
        let v = state.get_at(idx);
        if let LuaValue::Str(ts) = v {
            buf.extend_from_slice(ts.as_bytes());
        }
        if remaining <= 1 {
            break;
        }
        remaining -= 1;
    }
}

/// Concatenate `total` values on the top of the stack, leaving one result.
pub(crate) fn concat(state: &mut LuaState, total: i32) -> Result<(), LuaError> {
    if total == 1 {
        return Ok(());
    }
    if total == 2 {
        let top = state.top_idx();
        let v_tm1 = state.get_at(top - 1);
        let v_tm2 = state.get_at(top - 2);
        if concat_pair_fast(state, top, v_tm2, v_tm1)? {
            return Ok(());
        }
    }
    let mut total = total;
    loop {
        let top = state.top_idx();
        let v_tm1 = state.get_at(top - 1); // top-1
        let v_tm2 = state.get_at(top - 2); // top-2

        //    luaT_tryconcatTM(L);
        let top2_coercible = matches!(v_tm2, LuaValue::Str(_))
            || matches!(v_tm2, LuaValue::Int(_) | LuaValue::Float(_));
        // tostring converts numbers to strings; we check top-1 too
        let top1_stringlike = matches!(v_tm1, LuaValue::Str(_))
            || matches!(v_tm1, LuaValue::Int(_) | LuaValue::Float(_));
        if !top2_coercible || !top1_stringlike {
            state.try_concat_tm(&v_tm1, &v_tm2)?;
            // at the bottom of the do-while runs for this branch too.
            // The metamethod writes its single result to top-2, leaving
            // top-1 stale; popping that stale slot is what makes the next
            // iteration see the just-computed result at the new top-1.
            total -= 1;
            let top = state.top_idx();
            state.set_top(top - 1);
            if total <= 1 {
                break;
            }
            continue;
        }

        let is_empty =
            |v: &LuaValue| -> bool { matches!(v, LuaValue::Str(s) if s.as_bytes().is_empty()) };

        let n: u32;
        if is_empty(&v_tm1) {
            state.coerce_to_string(top - 2)?;
            n = 2;
        } else if is_empty(&v_tm2) {
            // so top-1 is guaranteed to be a string here. We replicate that
            // conversion before the copy so numbers don't leak through.
            state.coerce_to_string(top - 1)?;
            let v = state.get_at(top - 1);
            state.set_at(top - 2, v);
            n = 2;
        } else {
            // Ensure top-1 is a string (coerce if number)
            state.coerce_to_string(top - 1)?;
            let s1 = match state.get_at(top - 1) {
                LuaValue::Str(ts) => ts.as_bytes().len(),
                _ => 0,
            };
            let mut total_len = s1;
            let mut count: u32 = 1;
            let top = state.top_idx();
            loop {
                if count as i32 >= total {
                    break;
                }
                let idx = top - (count as i32 + 1);
                let v = state.get_at(idx);
                if !matches!(v, LuaValue::Str(_) | LuaValue::Int(_) | LuaValue::Float(_)) {
                    break;
                }
                state.coerce_to_string(idx)?;
                let l = match state.get_at(idx) {
                    LuaValue::Str(ts) => ts.as_bytes().len(),
                    _ => 0,
                };
                if l >= usize::MAX - total_len {
                    // pop strings to avoid wasting stack
                    state.set_top(top - total as i32);
                    return Err(LuaError::runtime(format_args!("string length overflow")));
                }
                total_len += l;
                count += 1;
            }
            n = count;

            // Build concatenated result
            if let Some(err) = state.sandbox_reserve(total_len) {
                return Err(err);
            }
            let mut buf: Vec<u8> = Vec::with_capacity(total_len);
            let top = state.top_idx();
            copy_to_buf(state, top, n, &mut buf);
            let ts = state.intern_or_create_str(&buf)?;
            state.set_at(top - n as i32, LuaValue::Str(ts));
        }
        total -= n as i32 - 1;
        let top = state.top_idx();
        state.set_top(top - ((n - 1) as i32));

        if total <= 1 {
            break;
        }
    }
    Ok(())
}

enum ConcatPiece {
    Str(GcRef<LuaString>),
    Num(Vec<u8>),
}

impl ConcatPiece {
    #[inline]
    fn len(&self) -> usize {
        match self {
            ConcatPiece::Str(s) => s.as_bytes().len(),
            ConcatPiece::Num(bytes) => bytes.len(),
        }
    }

    #[inline]
    fn append_to(&self, out: &mut Vec<u8>) {
        match self {
            ConcatPiece::Str(s) => out.extend_from_slice(s.as_bytes()),
            ConcatPiece::Num(bytes) => out.extend_from_slice(bytes),
        }
    }
}

#[inline]
fn concat_piece(v: LuaValue, version: lua_types::LuaVersion) -> Option<ConcatPiece> {
    match v {
        LuaValue::Str(s) => Some(ConcatPiece::Str(s)),
        LuaValue::Int(_) | LuaValue::Float(_) => Some(ConcatPiece::Num(
            crate::object::number_to_str_buf(&v, version),
        )),
        _ => None,
    }
}

#[inline]
fn concat_pair_fast(
    state: &mut LuaState,
    top: StackIdx,
    left: LuaValue,
    right: LuaValue,
) -> Result<bool, LuaError> {
    let version = state.global().lua_version;
    let Some(left) = concat_piece(left, version) else {
        return Ok(false);
    };
    let Some(right) = concat_piece(right, version) else {
        return Ok(false);
    };
    let total_len = left
        .len()
        .checked_add(right.len())
        .ok_or_else(|| LuaError::runtime(format_args!("string length overflow")))?;
    if let Some(err) = state.sandbox_reserve(total_len) {
        return Err(err);
    }
    let mut buf = Vec::with_capacity(total_len);
    left.append_to(&mut buf);
    right.append_to(&mut buf);
    let ts = state.intern_or_create_str(&buf)?;
    state.set_at(top - 2, LuaValue::Str(ts));
    state.set_top(top - 1);
    Ok(true)
}

// ─── Object length ───────────────────────────────────────────────────────────

/// Main implementation of the `#` operator.
pub(crate) fn obj_len(
    state: &mut LuaState,
    ra: StackIdx,
    rb: LuaValue,
    rb_idx: StackIdx,
) -> Result<(), LuaError> {
    match &rb {
        LuaValue::Table(_) => {
            //    if (tm) break; else setivalue(s2v(ra), luaH_getn(h));
            // Lua 5.1 `#t` never consults a table `__len` metamethod (only
            // userdata can intercept `#` there); `__len` on tables was added in
            // 5.2. Under V51 we therefore always take the primitive length.
            let consult_len_tm = !matches!(state.global().lua_version, lua_types::LuaVersion::V51);
            let tm = if consult_len_tm {
                let mt = state.table_metatable(&rb);
                state.fast_tm_table(mt.as_ref(), TagMethod::Len)
            } else {
                LuaValue::Nil
            };
            if matches!(tm, LuaValue::Nil) {
                let n = state.table_length(&rb)?;
                state.set_at(ra, LuaValue::Int(n as i64));
                return Ok(());
            }
            // Fall through to call metamethod
            state.call_tm_res(tm, &rb, &rb, ra)?;
        }
        LuaValue::Str(ts) => {
            //    case LUA_VLNGSTR: setivalue(s2v(ra), tsvalue(rb)->u.lnglen);
            // Unified in Rust — just get length
            let n = ts.len();
            state.set_at(ra, LuaValue::Int(n as i64));
        }
        other => {
            //    if (notm(tm)) luaG_typeerror(L, rb, "get length of");
            let tm = state.get_tm_by_obj(other, TagMethod::Len);
            if matches!(tm, LuaValue::Nil) {
                return Err(crate::debug::type_error(
                    state,
                    other,
                    rb_idx,
                    b"get length of",
                ));
            }
            state.call_tm_res(tm, &rb, &rb, ra)?;
        }
    }
    Ok(())
}

// ─── Integer arithmetic ──────────────────────────────────────────────────────

/// Integer floor-division.
pub(crate) fn idiv(m: i64, n: i64) -> Result<i64, LuaError> {
    if (n as u64).wrapping_add(1) <= 1 {
        if n == 0 {
            return Err(LuaError::runtime(format_args!("attempt to divide by zero")));
        }
        return Ok(intop_sub(0, m));
    }
    let q = m / n;
    // Correct toward floor (C division truncates toward zero)
    if (m ^ n) < 0 && m % n != 0 {
        Ok(q - 1)
    } else {
        Ok(q)
    }
}

/// Integer modulus (Lua semantics: same sign as divisor).
pub(crate) fn imod(m: i64, n: i64) -> Result<i64, LuaError> {
    if (n as u64).wrapping_add(1) <= 1 {
        if n == 0 {
            return Err(LuaError::runtime(format_args!("attempt to perform 'n%0'")));
        }
        return Ok(0);
    }
    let r = m % n;
    if r != 0 && (r ^ n) < 0 {
        Ok(r + n)
    } else {
        Ok(r)
    }
}

/// Float modulus (Lua semantics).
pub(crate) fn fmodf(m: f64, n: f64) -> f64 {
    let r = m % n;
    let opposite_signs = if r > 0.0 { n < 0.0 } else { r < 0.0 && n > 0.0 };
    if opposite_signs {
        r + n
    } else {
        r
    }
}

/// Phase-B helper: map a u8 raw value to a `TagMethod`. Mirrors C's
/// `cast(TMS, x)` direct cast; out-of-range returns `TagMethod::Index`.
pub(crate) fn tagmethod_from_index(i: usize) -> TagMethod {
    use TagMethod::*;
    match i {
        0 => Index,
        1 => NewIndex,
        2 => Gc,
        3 => Mode,
        4 => Len,
        5 => Eq,
        6 => Add,
        7 => Sub,
        8 => Mul,
        9 => Mod,
        10 => Pow,
        11 => Div,
        12 => Idiv,
        13 => Band,
        14 => Bor,
        15 => Bxor,
        16 => Shl,
        17 => Shr,
        18 => Unm,
        19 => Bnot,
        20 => Lt,
        21 => Le,
        22 => Concat,
        23 => Call,
        24 => Close,
        _ => Index,
    }
}

/// Integer floor-mod: Lua's `%` operator on integers. Result has the same sign
/// as the divisor. Raises on `n == 0`.
pub(crate) fn int_floor_mod(_state: &mut LuaState, a: i64, b: i64) -> Result<i64, LuaError> {
    imod(a, b)
}

/// Integer floor-div: Lua's `//` operator on integers. Truncates toward
/// negative infinity. Raises on `n == 0`.
pub(crate) fn int_floor_div(_state: &mut LuaState, a: i64, b: i64) -> Result<i64, LuaError> {
    idiv(a, b)
}

/// Float floor-mod: Lua's `%` operator on floats. Result has the same sign as
/// the divisor.  NaN / division-by-zero behavior mirrors C `fmod`.
pub(crate) fn float_floor_mod(_state: &mut LuaState, a: f64, b: f64) -> Result<f64, LuaError> {
    Ok(fmodf(a, b))
}

/// Left shift; right shift is shift-left by negated count.
pub(crate) fn shiftl(x: i64, y: i64) -> i64 {
    if y < 0 {
        if y <= -(NBITS as i64) {
            0
        } else {
            intop_shr(x, (-y) as u32)
        }
    } else {
        if y >= NBITS as i64 {
            0
        } else {
            intop_shl(x, y as u32)
        }
    }
}

// ─── Closure creation ────────────────────────────────────────────────────────

/// Create a new Lua closure from prototype `p`, initialise its upvalues,
/// and push it onto the stack at `ra`.
///
/// Forwards to the `LuaState` method of the same name, which has access to
/// the enclosing closure's upvals and the child proto from the current frame.
fn push_closure(
    state: &mut LuaState,
    proto_idx: usize, // index into current closure's proto.p[]
    ci: CallInfoIdx,
    base: StackIdx,
    ra: StackIdx,
) -> Result<(), LuaError> {
    state.push_closure(proto_idx, ci, base, ra)
}

// ─── Yield recovery ──────────────────────────────────────────────────────────

/// Resume the opcode that was interrupted by a yield.
/// Called when a coroutine is resumed after yielding mid-instruction.
pub(crate) fn finish_op(state: &mut LuaState) -> Result<(), LuaError> {
    //    StkId base = ci->func.p + 1;
    //    Instruction inst = *(ci->u.l.savedpc - 1);
    //    OpCode op = GET_OPCODE(inst);
    let ci = state.current_ci_idx();
    let base = state.ci_base(ci);
    let inst = state.ci_prev_instruction(ci);
    let op = inst.opcode();

    match op {
        //    setobjs2s(L, base + GETARG_A(*(ci->u.l.savedpc - 2)), --L->top.p);
        OpCode::MmBin | OpCode::MmBinI | OpCode::MmBinK => {
            let prev_inst = state.ci_prev2_instruction(ci);
            let a = prev_inst.arg_a();
            state.dec_top();
            let top = state.top_idx();
            let v = state.get_at(top);
            state.set_at(base + a, v);
        }
        //    setobjs2s(L, base + GETARG_A(inst), --L->top.p);
        OpCode::Unm
        | OpCode::BNot
        | OpCode::Len
        | OpCode::GetTabUp
        | OpCode::GetTable
        | OpCode::GetI
        | OpCode::GetField
        | OpCode::Self_ => {
            let a = inst.arg_a();
            state.dec_top();
            let top = state.top_idx();
            let v = state.get_at(top);
            state.set_at(base + a, v);
        }
        //    case OP_GTI: case OP_GEI: case OP_EQ:
        //    int res = !l_isfalse(s2v(L->top.p - 1)); L->top.p--;
        //    if (res != GETARG_k(inst)) ci->u.l.savedpc++;
        OpCode::Lt
        | OpCode::Le
        | OpCode::LtI
        | OpCode::LeI
        | OpCode::GtI
        | OpCode::GeI
        | OpCode::Eq => {
            let top_minus1 = state.top_idx() - 1;
            let v = state.get_at(top_minus1);
            let mut res = !matches!(v, LuaValue::Nil | LuaValue::Bool(false));
            state.dec_top();
            // LUA_COMPAT_LT_LE: if this `__le` was derived from a `__lt` that
            // yielded (5.1–5.4), the result `b < a` must be negated back to
            // `a <= b`. The mark was set in `tagmethods::call_order_tm`.
            // C (lvm.c luaV_finishOp): `if (callstatus & CIST_LEQ) { ^= ; res = !res; }`
            if (state.get_ci(ci).callstatus & crate::state::CIST_LEQ) != 0 {
                state.get_ci_mut(ci).callstatus &= !crate::state::CIST_LEQ;
                res = !res;
            }
            if (res as i32) != inst.arg_k() {
                state.ci_skip_next_instruction(ci);
            }
        }
        //    StkId top = L->top.p - 1;
        //    int a = GETARG_A(inst);
        //    int total = cast_int(top - 1 - (base + a));
        //    setobjs2s(L, top - 2, top);  L->top.p = top - 1;
        //    luaV_concat(L, total);
        OpCode::Concat => {
            let top = state.top_idx() - 1; // top when luaT_tryconcatTM was called
            let a = inst.arg_a();
            let total_concat = (top - 1 - (base + a)) as i32;
            let v = state.get_at(top);
            state.set_at(top - 2, v);
            state.set_top(top - 1);
            concat(state, total_concat)?;
        }
        OpCode::Close => {
            state.ci_step_pc_back(ci);
        }
        //    StkId ra = base + GETARG_A(inst);
        //    L->top.p = ra + ci->u2.nres;
        //    ci->u.l.savedpc--;
        OpCode::Return => {
            let a = inst.arg_a();
            let ra = base + a;
            let nres = state.ci_nres(ci);
            state.set_top(ra + nres);
            state.ci_step_pc_back(ci);
        }
        other => {
            debug_assert!(
                matches!(
                    other,
                    OpCode::TForCall
                        | OpCode::Call
                        | OpCode::TailCall
                        | OpCode::SetTabUp
                        | OpCode::SetTable
                        | OpCode::SetI
                        | OpCode::SetField
                ),
                "unexpected opcode in finish_op: {:?}",
                other
            );
        }
    }
    Ok(())
}

// ─── Main interpreter loop ───────────────────────────────────────────────────

/// Main Lua bytecode interpreter loop.
///
/// # Control flow modelling
/// The C function uses goto labels: `startfunc`, `returning`, `ret`,
/// `l_tforcall`, `l_tforloop`.  These are modelled as follows:
/// - `'startfunc: loop { ... }` — outer loop; `continue 'startfunc` = goto startfunc
/// - `'returning: loop { ... }` — inner loop; `continue 'returning` = goto returning
/// - `break 'dispatch` from the inner dispatch loop → runs `ret:` logic
/// - `l_tforcall` / `l_tforloop` — inlined at TFORPREP / TFORCALL handlers
mod raw_op {
    use super::OpCode;
    pub const MOVE: u32 = OpCode::Move as u32;
    pub const LOADI: u32 = OpCode::LoadI as u32;
    pub const LOADF: u32 = OpCode::LoadF as u32;
    pub const LOADK: u32 = OpCode::LoadK as u32;
    pub const LOADKX: u32 = OpCode::LoadKX as u32;
    pub const LOADFALSE: u32 = OpCode::LoadFalse as u32;
    pub const LFALSESKIP: u32 = OpCode::LFalseSkip as u32;
    pub const LOADTRUE: u32 = OpCode::LoadTrue as u32;
    pub const LOADNIL: u32 = OpCode::LoadNil as u32;
    pub const GETUPVAL: u32 = OpCode::GetUpVal as u32;
    pub const SETUPVAL: u32 = OpCode::SetUpVal as u32;
    pub const GETTABUP: u32 = OpCode::GetTabUp as u32;
    pub const GETTABLE: u32 = OpCode::GetTable as u32;
    pub const GETI: u32 = OpCode::GetI as u32;
    pub const GETFIELD: u32 = OpCode::GetField as u32;
    pub const SETTABUP: u32 = OpCode::SetTabUp as u32;
    pub const SETTABLE: u32 = OpCode::SetTable as u32;
    pub const SETI: u32 = OpCode::SetI as u32;
    pub const SETFIELD: u32 = OpCode::SetField as u32;
    pub const NEWTABLE: u32 = OpCode::NewTable as u32;
    pub const SELF_: u32 = OpCode::Self_ as u32;
    pub const ADDI: u32 = OpCode::AddI as u32;
    pub const ADDK: u32 = OpCode::AddK as u32;
    pub const SUBK: u32 = OpCode::SubK as u32;
    pub const MULK: u32 = OpCode::MulK as u32;
    pub const MODK: u32 = OpCode::ModK as u32;
    pub const POWK: u32 = OpCode::PowK as u32;
    pub const DIVK: u32 = OpCode::DivK as u32;
    pub const IDIVK: u32 = OpCode::IDivK as u32;
    pub const BANDK: u32 = OpCode::BAndK as u32;
    pub const BORK: u32 = OpCode::BOrK as u32;
    pub const BXORK: u32 = OpCode::BXOrK as u32;
    pub const SHRI: u32 = OpCode::ShrI as u32;
    pub const SHLI: u32 = OpCode::ShlI as u32;
    pub const ADD: u32 = OpCode::Add as u32;
    pub const SUB: u32 = OpCode::Sub as u32;
    pub const MUL: u32 = OpCode::Mul as u32;
    pub const MOD: u32 = OpCode::Mod as u32;
    pub const POW: u32 = OpCode::Pow as u32;
    pub const DIV: u32 = OpCode::Div as u32;
    pub const IDIV: u32 = OpCode::IDiv as u32;
    pub const BAND: u32 = OpCode::BAnd as u32;
    pub const BOR: u32 = OpCode::BOr as u32;
    pub const BXOR: u32 = OpCode::BXOr as u32;
    pub const SHR: u32 = OpCode::Shr as u32;
    pub const SHL: u32 = OpCode::Shl as u32;
    pub const MMBIN: u32 = OpCode::MmBin as u32;
    pub const MMBINI: u32 = OpCode::MmBinI as u32;
    pub const MMBINK: u32 = OpCode::MmBinK as u32;
    pub const UNM: u32 = OpCode::Unm as u32;
    pub const BNOT: u32 = OpCode::BNot as u32;
    pub const NOT: u32 = OpCode::Not as u32;
    pub const LEN: u32 = OpCode::Len as u32;
    pub const CONCAT: u32 = OpCode::Concat as u32;
    pub const CLOSE: u32 = OpCode::Close as u32;
    pub const TBC: u32 = OpCode::Tbc as u32;
    pub const JMP: u32 = OpCode::Jmp as u32;
    pub const EQ: u32 = OpCode::Eq as u32;
    pub const LT: u32 = OpCode::Lt as u32;
    pub const LE: u32 = OpCode::Le as u32;
    pub const EQK: u32 = OpCode::EqK as u32;
    pub const EQI: u32 = OpCode::EqI as u32;
    pub const LTI: u32 = OpCode::LtI as u32;
    pub const LEI: u32 = OpCode::LeI as u32;
    pub const GTI: u32 = OpCode::GtI as u32;
    pub const GEI: u32 = OpCode::GeI as u32;
    pub const TEST: u32 = OpCode::Test as u32;
    pub const TESTSET: u32 = OpCode::TestSet as u32;
    pub const CALL: u32 = OpCode::Call as u32;
    pub const TAILCALL: u32 = OpCode::TailCall as u32;
    pub const RETURN: u32 = OpCode::Return as u32;
    pub const RETURN0: u32 = OpCode::Return0 as u32;
    pub const RETURN1: u32 = OpCode::Return1 as u32;
    pub const FORLOOP: u32 = OpCode::ForLoop as u32;
    pub const FORPREP: u32 = OpCode::ForPrep as u32;
    pub const TFORPREP: u32 = OpCode::TForPrep as u32;
    pub const TFORCALL: u32 = OpCode::TForCall as u32;
    pub const TFORLOOP: u32 = OpCode::TForLoop as u32;
    pub const SETLIST: u32 = OpCode::SetList as u32;
    pub const CLOSURE: u32 = OpCode::Closure as u32;
    pub const VARARG: u32 = OpCode::VarArg as u32;
    pub const VARARGPREP: u32 = OpCode::VarArgPrep as u32;
    pub const GETVARG: u32 = OpCode::GetVArg as u32;
    pub const EXTRAARG: u32 = OpCode::ExtraArg as u32;
    pub const ERRNNIL: u32 = OpCode::ErrNNil as u32;
    pub const VARARGPACK: u32 = OpCode::VarArgPack as u32;
}

pub(crate) const VM_FLAG_LEGACY_FOR: u8 = 1 << 0;
pub(crate) const VM_FLAG_TFOR_55: u8 = 1 << 1;

#[inline(always)]
pub(crate) fn vm_flags_for_version(version: lua_types::LuaVersion) -> u8 {
    let mut vm_flags = 0u8;
    if matches!(
        version,
        lua_types::LuaVersion::V51 | lua_types::LuaVersion::V52 | lua_types::LuaVersion::V53
    ) {
        vm_flags |= VM_FLAG_LEGACY_FOR;
    }
    if version == lua_types::LuaVersion::V55 {
        vm_flags |= VM_FLAG_TFOR_55;
    }
    vm_flags
}

#[cold]
#[inline(never)]
fn tforcall_slow(
    state: &mut LuaState,
    ci: CallInfoIdx,
    ra: StackIdx,
    nresults: i32,
    savedpc: u32,
    base: &mut StackIdx,
) -> Result<(), LuaError> {
    let tfor_55 = (state.vm_flags & VM_FLAG_TFOR_55) != 0;
    if tfor_55 {
        let src = ra.0 as usize;
        let func = state.stack[src].val.load();
        let state_val = state.stack[src + 1].val.load();
        let control = state.stack[src + 3].val.load();
        state.stack[src + 3].val = func;
        state.stack[src + 4].val = state_val;
        state.stack[src + 5].val = control;
        state.set_top(ra + 6);
        state.set_ci_savedpc(ci, savedpc);
        if !state.call_known_c_at(ra + 3, nresults)? {
            state.call_at(ra + 3, nresults)?;
        }
    } else {
        let src = ra.0 as usize;
        let dst = src + 4;
        for k in 0..3usize {
            state.stack[dst + k].val = state.stack[src + k].val.load();
        }
        state.set_top(ra + 4 + 3);
        state.set_ci_savedpc(ci, savedpc);
        if !state.call_known_c_at(ra + 4, nresults)? {
            state.call_at(ra + 4, nresults)?;
        }
    }
    if state.hookmask != 0 {
        state.refresh_vm_trap(ci);
    }
    *base = state.ci_base(ci);
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_tailcall(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    i: Instruction,
    pc: usize,
) -> Result<bool, LuaError> {
    let ra = base + i.arg_a();
    let b = i.arg_b();
    let nparams1 = i.arg_c();
    let delta = if nparams1 != 0 {
        state.ci_nextraargs(ci) + nparams1 as i32
    } else {
        0
    };
    let top_b: i32 = if b != 0 {
        state.set_top(ra + b);
        b
    } else {
        state.top_idx() - ra
    };
    state.set_ci_savedpc(ci, pc as u32);
    if i.test_k() {
        state.close_upvals_from_base(ci)?;
    }
    let n = state.pretailcall(ci, ra, top_b, delta)?;
    if n < 0 {
        state.note_lua_tailcall(ci);
        Ok(true) // continue 'startfunc
    } else {
        state.ci_adjust_func(ci, delta);
        state.poscall(ci, n as u32)?;
        if state.hookmask != 0 {
            state.refresh_vm_trap(ci);
        }
        Ok(false) // break 'dispatch (goto ret)
    }
}

#[inline(never)]
fn exec_return(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    i: Instruction,
    pc: usize,
) -> Result<(), LuaError> {
    let mut ra = base + i.arg_a();
    let n_raw = i.arg_b() as i32 - 1;
    let nparams1 = i.arg_c();
    let n: u32 = if n_raw < 0 {
        (state.top_idx() - ra) as u32
    } else {
        n_raw as u32
    };
    state.set_ci_savedpc(ci, pc as u32);
    if i.test_k() {
        state.ci_nres_set(ci, n as i32);
        let ci_top = state.ci_top(ci);
        if state.top_idx().0 < ci_top.0 {
            state.set_top(ci_top);
        }
        crate::func::close(state, base, crate::func::CLOSE_K_TOP, true)?;
        if state.hookmask != 0 {
            state.refresh_vm_trap(ci);
        }
        ra = state.ci_base(ci) + i.arg_a();
    }
    if nparams1 != 0 {
        let nextraargs = state.ci_nextraargs(ci) as u32;
        state.ci_adjust_func(ci, nextraargs as i32 + nparams1 as i32);
    }
    state.set_top(ra + n as i32);
    state.poscall(ci, n)?;
    if state.hookmask != 0 {
        state.refresh_vm_trap(ci);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_forprep(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    i: Instruction,
    pc: &mut usize,
) -> Result<(), LuaError> {
    let ra = base + i.arg_a();
    state.set_ci_savedpc(ci, *pc as u32);
    state.set_top(state.ci_top(ci));
    if (state.vm_flags & VM_FLAG_LEGACY_FOR) != 0 {
        forprep_legacy(state, ra)?;
        *pc = pc.wrapping_add(i.arg_bx() as usize);
    } else if forprep(state, ra)? {
        *pc = pc.wrapping_add(i.arg_bx() as usize + 1);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_tforprep(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: &mut StackIdx,
    code: &[Instruction],
    i: Instruction,
    pc: &mut usize,
) -> Result<(), LuaError> {
    let tfor_55 = (state.vm_flags & VM_FLAG_TFOR_55) != 0;
    let ra = *base + i.arg_a();
    state.set_ci_savedpc(ci, *pc as u32);
    state.set_top(state.ci_top(ci));
    if tfor_55 {
        let closing = state.get_at(ra + 3);
        let control = state.get_at(ra + 2);
        state.set_at(ra + 2, closing);
        state.set_at(ra + 3, control);
        state.new_tbc_upval(ra + 2)?;
    } else {
        state.new_tbc_upval(ra + 3)?;
    }
    *pc = pc.wrapping_add(i.arg_bx() as usize);
    let tfc_i = code[*pc];
    *pc += 1;
    debug_assert!(tfc_i.opcode() == OpCode::TForCall);
    let tfc_ra = *base + tfc_i.arg_a();
    tforcall_slow(state, ci, tfc_ra, tfc_i.arg_c() as i32, *pc as u32, base)?;
    let tfl_i = code[*pc];
    *pc += 1;
    debug_assert!(tfl_i.opcode() == OpCode::TForLoop);
    let tfl_ra = *base + tfl_i.arg_a();
    if tfor_55 {
        if !matches!(state.get_at(tfl_ra + 3), LuaValue::Nil) {
            *pc = pc.wrapping_sub(tfl_i.arg_bx() as usize);
        }
    } else if !matches!(state.get_at(tfl_ra + 4), LuaValue::Nil) {
        let v = state.get_at(tfl_ra + 4);
        state.set_at(tfl_ra + 2, v);
        *pc = pc.wrapping_sub(tfl_i.arg_bx() as usize);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_setlist(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    code: &[Instruction],
    i: Instruction,
    pc: &mut usize,
) -> Result<(), LuaError> {
    let ra = base + i.arg_a();
    let n_raw = i.arg_b();
    let mut last = i.arg_c();
    let t_val = state.get_at(ra);
    let n: i32 = if n_raw == 0 {
        state.top_idx() - ra - 1
    } else {
        state.set_top(state.ci_top(ci));
        n_raw
    };
    last += n;
    if i.test_k() {
        let extra = code[*pc];
        *pc += 1;
        const MAXARG_C: i32 = (1 << 8) - 1;
        last += extra.arg_ax() * (MAXARG_C + 1);
    }
    state.table_ensure_array(&t_val, last as usize)?;
    for k in (1..=n).rev() {
        let val = state.get_at(ra + k as i32);
        state.table_array_set(&t_val, (last - 1) as usize, val.clone())?;
        last -= 1;
        state.gc_value_barrier_back(&t_val, &val);
    }
    Ok(())
}

#[inline(never)]
fn exec_closure(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    i: Instruction,
    pc: usize,
) -> Result<(), LuaError> {
    let ra = base + i.arg_a();
    let proto_idx = i.arg_bx() as usize;
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    push_closure(state, proto_idx, ci, base, ra)?;
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(ra + 1);
    state.gc_cond_step();
    if state.hookmask != 0 {
        state.refresh_vm_trap(ci);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_concat(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    i: Instruction,
    pc: usize,
) -> Result<(), LuaError> {
    let ra = base + i.arg_a();
    let n = i.arg_b() as i32;
    state.set_top(ra + n);
    state.set_ci_savedpc(ci, pc as u32);
    concat(state, n)?;
    let top = state.top_idx();
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(top);
    state.gc_cond_step();
    if state.hookmask != 0 {
        state.refresh_vm_trap(ci);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_close(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    i: Instruction,
    pc: usize,
) -> Result<(), LuaError> {
    let ra = base + i.arg_a();
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    crate::func::close(
        state,
        ra,
        lua_types::status::LuaStatus::Ok as i32,
        true,
    )?;
    if state.hookmask != 0 {
        state.refresh_vm_trap(ci);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_getvarg(state: &mut LuaState, ci: CallInfoIdx, base: StackIdx, i: Instruction) {
    let ra = base + i.arg_a();
    let vararg_reg = base + i.arg_b();
    let key = state.get_at(base + i.arg_c()).clone();
    let val = if let LuaValue::Table(t) = state.get_at(vararg_reg) {
        t.get(&key)
    } else {
        let nextra = state.ci_nextraargs(ci);
        match key {
            LuaValue::Int(n) if n >= 1 && n <= nextra as i64 => {
                let ci_func = state.ci_base(ci) - 1;
                state.get_at(ci_func - nextra + n as i32 - 1)
            }
            LuaValue::Float(f)
                if f.is_finite()
                    && f.fract() == 0.0
                    && f >= 1.0
                    && f <= nextra as f64 =>
            {
                let ci_func = state.ci_base(ci) - 1;
                state.get_at(ci_func - nextra + f as i32 - 1)
            }
            LuaValue::Str(s) if s.as_bytes() == b"n" => LuaValue::Int(nextra as i64),
            _ => LuaValue::Nil,
        }
    };
    state.set_at(ra, val);
}

/// Read one bytecode instruction from a verified `pc` pointer.
#[inline(always)]
#[allow(unsafe_code)]
fn pc_read(pc: *const Instruction) -> Instruction {
    // SAFETY: `verify_proto` and `build_exec_code` guarantee every reachable PC
    // lies inside the frozen slice and every opcode is `<= MAX_EXEC_OP`.
    unsafe {
        let inst = *pc;
        debug_assert!((inst.raw() & 0x7F) <= crate::verify::MAX_EXEC_OP);
        if (inst.raw() & 0x7F) > crate::verify::MAX_EXEC_OP {
            core::hint::unreachable_unchecked();
        }
        inst
    }
}

/// Read a constant from a verified `k_ptr` pointer.
#[inline(always)]
#[allow(unsafe_code)]
fn k_read<'a>(k_ptr: *const LuaValue, idx: usize) -> &'a LuaValue {
    // SAFETY: `verify_proto` checks every constant operand is `< proto.k.len()`,
    // and `proto.k` is immutable while held in `GcRef<LuaProto>`.
    unsafe { &*k_ptr.add(idx) }
}

/// Read register `reg` relative to the current frame's `base_ptr`.
#[inline(always)]
#[allow(unsafe_code)]
fn reg_ref<'a>(base_ptr: *const crate::state::StackValue, reg: i32) -> &'a LuaValue {
    // SAFETY: `verify_proto` checks `reg < proto.maxstacksize`, frame entry
    // ensures `state.stack.len() >= base + maxstacksize`, and `base_ptr` is
    // re-derived after any call that takes `&mut LuaState`.
    unsafe { &(*base_ptr.add(reg as usize)).val }
}

/// Mutably access register `reg` relative to the current frame's `base_ptr`.
#[inline(always)]
#[allow(unsafe_code)]
fn reg_mut<'a>(base_ptr: *mut crate::state::StackValue, reg: i32) -> &'a mut LuaValue {
    // SAFETY: Same frame-stack bounds and re-derivation invariants as `reg_ref`.
    // Callers finish any `reg_ref` read before creating a `reg_mut` borrow.
    unsafe { &mut (*base_ptr.add(reg as usize)).val }
}

/// Mutably access the 4-register `OP_FORLOOP` window `[reg .. reg + 4]`.
#[inline(always)]
#[allow(unsafe_code)]
fn reg_window4<'a>(
    base_ptr: *mut crate::state::StackValue,
    reg: i32,
) -> &'a mut [crate::state::StackValue; 4] {
    // SAFETY: `verify_proto` checks `reg + 4 <= proto.maxstacksize`, and frame
    // entry ensures `state.stack.len() >= base + maxstacksize`.
    unsafe { &mut *(base_ptr.add(reg as usize) as *mut [crate::state::StackValue; 4]) }
}

#[inline(always)]
fn pc_to_idx(pc: *const Instruction, code_ptr: *const Instruction) -> usize {
    (pc as usize - code_ptr as usize) / core::mem::size_of::<Instruction>()
}

#[cold]
#[inline(never)]
fn get_tabup_miss(
    state: &mut LuaState,
    cl: &GcRef<lua_types::closure::LuaLClosure>,
    b: usize,
    ci: CallInfoIdx,
    pc: usize,
    key: LuaValue,
    ra: StackIdx,
) -> Result<(), LuaError> {
    let upval = state.upvalue_get(cl, b);
    if let (LuaValue::Table(tbl), LuaValue::Str(ks)) = (upval, key) {
        if !tbl.try_get_short_str_into(&ks, &mut state.stack[ra.0 as usize].val) {
            if let Some(mt) = tbl.metatable() {
                let idx_name = state.tm_index_name();
                if let Some((cur_tbl, _)) = fast_get_short_str_mt(
                    idx_name,
                    tbl,
                    mt,
                    &ks,
                    &mut state.stack[ra.0 as usize].val,
                ) {
                    finish_get_upval_slow(
                        state,
                        cl,
                        b,
                        ci,
                        pc,
                        LuaValue::Table(cur_tbl),
                        key,
                        ra,
                    )?;
                }
            } else {
                state.stack[ra.0 as usize].val = LuaValue::Nil;
            }
        }
    } else {
        finish_get_upval_slow(state, cl, b, ci, pc, upval, key, ra)?;
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn get_field_miss(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    rb_idx: StackIdx,
    key: LuaValue,
    ra: StackIdx,
) -> Result<(), LuaError> {
    let rb_v = state.stack[rb_idx.0 as usize].val.load();
    if let (LuaValue::Table(tbl), LuaValue::Str(ks)) = (rb_v, key) {
        if let Some(mt) = tbl.metatable() {
            let idx_name = state.tm_index_name();
            if let Some((cur_tbl, is_first)) = fast_get_short_str_mt(
                idx_name,
                tbl,
                mt,
                &ks,
                &mut state.stack[ra.0 as usize].val,
            ) {
                finish_get_slow(
                    state,
                    ci,
                    pc,
                    LuaValue::Table(cur_tbl),
                    key,
                    ra,
                    if is_first { Some(rb_idx) } else { None },
                )?;
            }
        } else {
            state.stack[ra.0 as usize].val = LuaValue::Nil;
        }
    } else {
        finish_get_slow(state, ci, pc, rb_v, key, ra, Some(rb_idx))?;
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn get_int_miss(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    rb_idx: StackIdx,
    c: i64,
    ra: StackIdx,
) -> Result<(), LuaError> {
    let rb_v = state.stack[rb_idx.0 as usize].val.load();
    if let LuaValue::Table(tbl) = rb_v {
        if !tbl.has_metatable() {
            state.stack[ra.0 as usize].val = LuaValue::Nil;
            return Ok(());
        }
    }
    finish_get_slow(state, ci, pc, rb_v, LuaValue::Int(c), ra, Some(rb_idx))
}

#[cold]
#[inline(never)]
fn set_tabup_miss(
    state: &mut LuaState,
    cl: &GcRef<lua_types::closure::LuaLClosure>,
    a: usize,
    ci: CallInfoIdx,
    pc: usize,
    key: LuaValue,
    rc_v: LuaValue,
) -> Result<(), LuaError> {
    let upval = state.upvalue_get(cl, a);
    if let LuaValue::Table(tbl) = upval {
        if !tbl.has_metatable() {
            if rc_v.is_collectable() {
                state.gc_table_barrier_back(&tbl, &rc_v);
            }
            if let LuaValue::Str(s) = key {
                tbl.raw_set_short_str(state, s, rc_v)?;
            } else {
                tbl.raw_set(state, key, rc_v)?;
            }
        } else if let LuaValue::Str(s) = key {
            if s.is_short() {
                if tbl.try_update_nonnil_short_str(&s, &rc_v) {
                    if rc_v.is_collectable() {
                        state.gc_table_barrier_back(&tbl, &rc_v);
                    }
                } else {
                    finish_set_upval_slow(state, cl, a, ci, pc, upval, key, rc_v)?;
                }
            } else {
                set_upval_mt_generic_slow(state, cl, a, ci, pc, tbl, key, rc_v)?;
            }
        } else {
            set_upval_mt_generic_slow(state, cl, a, ci, pc, tbl, key, rc_v)?;
        }
    } else {
        finish_set_upval_slow(state, cl, a, ci, pc, upval, key, rc_v)?;
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn set_table_miss(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    ra_idx: StackIdx,
    rb_v: LuaValue,
    rc_v: LuaValue,
) -> Result<(), LuaError> {
    let ra_v = state.stack[ra_idx.0 as usize].val.load();
    if let LuaValue::Table(tbl) = ra_v {
        if !tbl.has_metatable() {
            if rc_v.is_collectable() {
                state.gc_table_barrier_back(&tbl, &rc_v);
            }
            match rb_v {
                LuaValue::Int(n) => tbl.raw_set_int(state, n, rc_v)?,
                LuaValue::Str(s) if s.is_short() => tbl.raw_set_short_str(state, s, rc_v)?,
                _ => tbl.raw_set(state, rb_v, rc_v)?,
            }
        } else {
            match rb_v {
                LuaValue::Int(_) | LuaValue::Str(_) if matches!(&rb_v, LuaValue::Int(_)) || matches!(&rb_v, LuaValue::Str(s) if s.is_short()) => {
                    finish_set_slow(state, ci, pc, LuaValue::Table(tbl), rb_v, rc_v, ra_idx)?;
                }
                _ => {
                    set_table_mt_generic_slow(state, ci, pc, tbl, rb_v, rc_v, ra_idx)?;
                }
            }
        }
    } else {
        finish_set_slow(state, ci, pc, ra_v, rb_v, rc_v, ra_idx)?;
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn set_int_miss(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    ra_idx: StackIdx,
    c: i64,
    rc_v: LuaValue,
) -> Result<(), LuaError> {
    let ra_v = state.stack[ra_idx.0 as usize].val.load();
    if let LuaValue::Table(tbl) = ra_v {
        if !tbl.has_metatable() {
            if rc_v.is_collectable() {
                state.gc_table_barrier_back(&tbl, &rc_v);
            }
            tbl.raw_set_int(state, c, rc_v)?;
            return Ok(());
        }
    }
    finish_set_slow(state, ci, pc, ra_v, LuaValue::Int(c), rc_v, ra_idx)
}

#[cold]
#[inline(never)]
fn set_field_miss(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    ra_idx: StackIdx,
    key: LuaValue,
    rc_v: LuaValue,
) -> Result<(), LuaError> {
    let ra_v = state.stack[ra_idx.0 as usize].val.load();
    if let LuaValue::Table(tbl) = ra_v {
        if !tbl.has_metatable() {
            if rc_v.is_collectable() {
                state.gc_table_barrier_back(&tbl, &rc_v);
            }
            if let LuaValue::Str(s) = key {
                tbl.raw_set_short_str(state, s, rc_v)?;
            } else {
                tbl.raw_set(state, key, rc_v)?;
            }
        } else if matches!(&key, LuaValue::Str(s) if s.is_short()) {
            finish_set_slow(state, ci, pc, LuaValue::Table(tbl), key, rc_v, ra_idx)?;
        } else {
            set_table_mt_generic_slow(state, ci, pc, tbl, key, rc_v, ra_idx)?;
        }
    } else {
        finish_set_slow(state, ci, pc, ra_v, key, rc_v, ra_idx)?;
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn self_miss(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    rb_idx: StackIdx,
    rb_v: LuaValue,
    key: LuaValue,
    ra: StackIdx,
) -> Result<(), LuaError> {
    if let (LuaValue::Table(tbl), LuaValue::Str(ks)) = (rb_v, key) {
        if let Some(mt) = tbl.metatable() {
            let idx_name = state.tm_index_name();
            if let Some((cur_tbl, is_first)) = fast_get_short_str_mt(
                idx_name,
                tbl,
                mt,
                &ks,
                &mut state.stack[ra.0 as usize].val,
            ) {
                finish_get_slow(
                    state,
                    ci,
                    pc,
                    LuaValue::Table(cur_tbl),
                    key,
                    ra,
                    if is_first { Some(rb_idx) } else { None },
                )?;
            }
        } else {
            state.stack[ra.0 as usize].val = LuaValue::Nil;
        }
    } else if let (LuaValue::Str(_), LuaValue::Str(ks)) = (rb_v, key) {
        let (idx_name, str_mt) = {
            let g = state.global();
            (
                g.tmname[TagMethod::Index as usize],
                g.mt[lua_types::LuaType::String as usize],
            )
        };
        let resolved = if let Some(mt) = str_mt {
            if let LuaValue::Table(idx_tbl) = mt.get_short_str(&idx_name) {
                let v = idx_tbl.get_short_str(&ks);
                if !matches!(v, LuaValue::Nil) || !idx_tbl.has_metatable() {
                    state.stack[ra.0 as usize].val = v;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        if !resolved {
            finish_get_slow(state, ci, pc, rb_v, key, ra, Some(rb_idx))?;
        }
    } else {
        finish_get_slow(state, ci, pc, rb_v, key, ra, Some(rb_idx))?;
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_mmbin(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    code: &[Instruction],
    i: Instruction,
    pc: usize,
) -> Result<(), LuaError> {
    let ra_idx = base + i.arg_a();
    let rb_idx = base + i.arg_b();
    let ra_v = state.get_at(ra_idx);
    let rb_v = state.get_at(rb_idx);
    let tm = tagmethod_from_index(i.arg_c() as usize);
    let prev_inst = code[pc - 2];
    let result_idx = base + prev_inst.arg_a();
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    state.try_bin_tm(
        &ra_v,
        Some(ra_idx),
        &rb_v,
        Some(rb_idx),
        result_idx,
        tm,
    )?;
    if state.hookmask != 0 {
        state.refresh_vm_trap(ci);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_mmbini(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    code: &[Instruction],
    i: Instruction,
    pc: usize,
) -> Result<(), LuaError> {
    let ra_idx = base + i.arg_a();
    let ra_v = state.get_at(ra_idx);
    let imm = i.arg_s_b() as i64;
    let tm = tagmethod_from_index(i.arg_c() as usize);
    let flip = i.arg_k() != 0;
    let prev_inst = code[pc - 2];
    let result_idx = base + prev_inst.arg_a();
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    state.try_bin_i_tm(&ra_v, Some(ra_idx), imm, flip, result_idx, tm)?;
    if state.hookmask != 0 {
        state.refresh_vm_trap(ci);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_mmbink(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    code: &[Instruction],
    constants: &[LuaValue],
    i: Instruction,
    pc: usize,
) -> Result<(), LuaError> {
    let ra_idx = base + i.arg_a();
    let ra_v = state.get_at(ra_idx);
    let imm = constants[i.arg_b() as usize];
    let tm = tagmethod_from_index(i.arg_c() as usize);
    let flip = i.arg_k() != 0;
    let prev_inst = code[pc - 2];
    let result_idx = base + prev_inst.arg_a();
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    state.try_bin_assoc_tm(
        &ra_v,
        Some(ra_idx),
        &imm,
        None,
        flip,
        result_idx,
        tm,
    )?;
    if state.hookmask != 0 {
        state.refresh_vm_trap(ci);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn invalid_opcode(raw: u32) -> ! {
    panic!("invalid opcode: {}", raw);
}

pub(crate) fn execute(state: &mut LuaState, ci: CallInfoIdx) -> Result<(), LuaError> {
    if state.hookmask != 0 {
        return execute_hooked(state, ci);
    }
    execute_inner::<false>(state, ci)
}

#[cold]
#[inline(never)]
fn execute_hooked(state: &mut LuaState, ci: CallInfoIdx) -> Result<(), LuaError> {
    execute_inner::<true>(state, ci)
}

#[inline(always)]
fn execute_inner<const HOOKED: bool>(
    state: &mut LuaState,
    mut ci: CallInfoIdx,
) -> Result<(), LuaError> {
    let vm_flags = vm_flags_for_version(state.global().lua_version);
    state.vm_flags = vm_flags;
    let mode_bit = crate::verify::verified_mode_bit(vm_flags);
    let _ = state.tm_index_name();

    // Corresponds to C's `startfunc:` label — the entry point that (re)sets `vm_trap`.
    'startfunc: loop {
        if HOOKED {
            state.vm_trap = state.hook_mask() != 0;
        }

        // Corresponds to C's `returning:` label — the re-entry after a Lua
        // call returns, without resetting vm_trap.
        'returning: loop {
            let ci_slot = ci.as_usize();
            let (func_idx, saved_pc) = {
                let ci_ref = &state.call_info[ci_slot];
                (ci_ref.func, ci_ref.saved_pc() as usize)
            };
            let mut cl = match &state.stack[func_idx.0 as usize].val {
                LuaValue::LuaFn(c) => *c,
                _ => {
                    return Err(LuaError::runtime(format_args!(
                        "internal: execute called on non-Lua frame"
                    )));
                }
            };
            if !cl.proto.is_verified_for(mode_bit) {
                crate::verify::verify_proto(&cl.proto, state.vm_flags)?;
            }
            if saved_pc >= cl.proto.code.len() {
                return Err(LuaError::runtime(format_args!(
                    "internal: saved pc out of bounds"
                )));
            }

            let mut base: StackIdx = func_idx + 1;
            if HOOKED && state.vm_trap {
                state.vm_trap = state.trace_call(ci)?;
                base = state.ci_base(ci);
            }
            let frame_end = (base.0 as usize) + (cl.proto.maxstacksize as usize);
            if state.stack.len() < frame_end {
                state.check_stack(cl.proto.maxstacksize as i32)?;
            }

            macro_rules! code_base {
                () => {
                    if HOOKED {
                        cl.proto.code.as_ptr()
                    } else {
                        cl.proto.exec_code_ptr()
                    }
                };
            }

            let mut pc: *const Instruction = code_base!().wrapping_add(saved_pc);
            let mut k_ptr: *const LuaValue = cl.proto.k.as_ptr();
            #[allow(unused_assignments)]
            let mut base_ptr: *mut crate::state::StackValue =
                state.stack.as_mut_ptr().wrapping_add(base.0 as usize);

            macro_rules! reload_base {
                () => {{
                    if !HOOKED && state.hookmask != 0 {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        state.set_ci_savedpc(ci, pc_idx as u32);
                        return execute_hooked(state, ci);
                    }
                    base = state.ci_base(ci);
                    #[allow(unused_assignments)]
                    {
                        base_ptr = state.stack.as_mut_ptr().wrapping_add(base.0 as usize);
                    }
                }};
            }
            macro_rules! refresh_base_ptr {
                () => {{
                    #[allow(unused_assignments)]
                    {
                        base_ptr = state.stack.as_mut_ptr().wrapping_add(base.0 as usize);
                    }
                }};
            }

            // ── Main dispatch loop ──────────────────────────────────────────
            'dispatch: loop {
                if HOOKED && state.vm_trap {
                    let pc_idx = pc_to_idx(pc, code_base!());
                    state.vm_trap = state.trace_exec(ci, pc_idx as u32)?;
                    reload_base!();
                }
                let i: Instruction = pc_read(pc);
                pc = pc.wrapping_add(1);
                let raw_op = i.raw() & 0x7F;
                #[cfg(feature = "opcode-profile")]
                if raw_op <= 85 {
                    crate::opcode_profile::record(i.opcode());
                }

                #[cfg(debug_assertions)]
                {
                    debug_assert!(base == state.ci_base(ci));
                    debug_assert!(
                        (base.0 as usize) + (cl.proto.maxstacksize as usize) <= state.stack.len()
                    );
                    if raw_op <= 85 {
                        let op_mode = op_mode_byte(i.opcode());
                        if (op_mode & (1 << 5)) == 0 || i.arg_b() != 0 {
                            state.set_top(base);
                        }
                    }
                    refresh_base_ptr!();
                }

                let (call_cl, call_ra, call_b, call_nresults) = 'call_handoff: {
                    let ret_prev: CallInfoIdx = 'ret_handoff: {
                        let fl_inst: Instruction = 'forloop_handoff: {
                            match raw_op {
                    // ── OP_MOVE ──────────────────────────────────────────────
                    raw_op::MOVE => {
                        let v = reg_ref(base_ptr, i.arg_b()).load();
                        *reg_mut(base_ptr, i.arg_a()) = v;
                    }
                    // ── OP_LOADI ─────────────────────────────────────────────
                    raw_op::LOADI => {
                        *reg_mut(base_ptr, i.arg_a()) = LuaValue::Int(i.arg_s_bx() as i64);
                    }
                    // ── OP_LOADF ─────────────────────────────────────────────
                    raw_op::LOADF => {
                        *reg_mut(base_ptr, i.arg_a()) = LuaValue::Float(i.arg_s_bx() as f64);
                    }
                    // ── OP_LOADK ─────────────────────────────────────────────
                    raw_op::LOADK => {
                        *reg_mut(base_ptr, i.arg_a()) = *k_read(k_ptr, i.arg_bx() as usize);
                    }
                    // ── OP_LOADKX ────────────────────────────────────────────
                    raw_op::LOADKX => {
                        let extra = pc_read(pc);
                        pc = pc.wrapping_add(1);
                        *reg_mut(base_ptr, i.arg_a()) = *k_read(k_ptr, extra.arg_ax() as usize);
                    }
                    // ── OP_LOADFALSE ─────────────────────────────────────────
                    raw_op::LOADFALSE => {
                        *reg_mut(base_ptr, i.arg_a()) = LuaValue::Bool(false);
                    }
                    // ── OP_LFALSESKIP ────────────────────────────────────────
                    raw_op::LFALSESKIP => {
                        *reg_mut(base_ptr, i.arg_a()) = LuaValue::Bool(false);
                        pc = pc.wrapping_add(1);
                    }
                    // ── OP_LOADTRUE ──────────────────────────────────────────
                    raw_op::LOADTRUE => {
                        *reg_mut(base_ptr, i.arg_a()) = LuaValue::Bool(true);
                    }
                    // ── OP_LOADNIL ───────────────────────────────────────────
                    raw_op::LOADNIL => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        for k in 0..=b {
                            *reg_mut(base_ptr, a + k) = LuaValue::Nil;
                        }
                    }
                    // ── OP_GETUPVAL ──────────────────────────────────────────
                    raw_op::GETUPVAL => {
                        let a = i.arg_a();
                        let b = i.arg_b() as usize;
                        let uv = cl.upval(b);
                        match uv.try_open_payload() {
                            None => {
                                let v = uv.already_closed_value().load();
                                *reg_mut(base_ptr, a) = v;
                            }
                            Some((thread_id, idx)) if thread_id == state.cached_thread_id => {
                                let v = state.stack[idx.0 as usize].val.load();
                                *reg_mut(base_ptr, a) = v;
                            }
                            Some(_) => {
                                let v = state.upvalue_get(&cl, b);
                                refresh_base_ptr!();
                                *reg_mut(base_ptr, a) = v;
                            }
                        }
                    }
                    // ── OP_SETUPVAL ──────────────────────────────────────────
                    raw_op::SETUPVAL => {
                        let a = i.arg_a();
                        let b = i.arg_b() as usize;
                        let uv = cl.upval(b);
                        match uv.try_open_payload() {
                            None => {
                                let v = *reg_ref(base_ptr, a);
                                uv.set_already_closed_value(v);
                                if v.is_collectable() {
                                    state.gc_barrier_upval(&uv, &v);
                                    refresh_base_ptr!();
                                }
                            }
                            Some((thread_id, idx)) if thread_id == state.cached_thread_id => {
                                let v = reg_ref(base_ptr, a).load();
                                state.stack[idx.0 as usize].val = v;
                                if v.is_collectable() {
                                    state.gc_barrier_upval(&uv, &v);
                                }
                                refresh_base_ptr!();
                            }
                            _ => {
                                let v = reg_ref(base_ptr, a).load();
                                state.upvalue_set(&cl, b, v)?;
                                refresh_base_ptr!();
                            }
                        }
                    }
                    // ── OP_GETTABUP ──────────────────────────────────────────
                    raw_op::GETTABUP => {
                        let a = i.arg_a();
                        let b = i.arg_b() as usize;
                        let key = *k_read(k_ptr, i.arg_c() as usize);
                        let uv = cl.upval(b);
                        let upv = match uv.try_open_payload() {
                            None => Some(uv.already_closed_value()),
                            Some((tid, idx)) if tid == state.cached_thread_id => {
                                Some(state.stack[idx.0 as usize].val)
                            }
                            Some(_) => None,
                        };
                        let hit = if let (Some(LuaValue::Table(tbl)), LuaValue::Str(ks)) =
                            (upv, key)
                        {
                            tbl.try_get_short_str_into(&ks, reg_mut(base_ptr, a))
                        } else {
                            false
                        };
                        if !hit {
                            let pc_idx = pc_to_idx(pc, code_base!());
                            get_tabup_miss(state, &cl, b, ci, pc_idx, key, base + a)?;
                            reload_base!();
                        }
                    }
                    // ── OP_GETTABLE ──────────────────────────────────────────
                    raw_op::GETTABLE => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        let hit = if let (LuaValue::Table(tbl), LuaValue::Int(n)) =
                            (reg_ref(base_ptr, b), reg_ref(base_ptr, c))
                        {
                            let tbl = *tbl;
                            let n = *n;
                            tbl.try_get_int_into(n, reg_mut(base_ptr, a))
                        } else {
                            get_table_non_int(
                                reg_ref(base_ptr, b),
                                reg_ref(base_ptr, c),
                                reg_mut(base_ptr, a),
                            )
                        };
                        if !hit {
                            let rb_v = reg_ref(base_ptr, b).load();
                            let rc_v = reg_ref(base_ptr, c).load();
                            let pc_idx = pc_to_idx(pc, code_base!());
                            finish_get_slow(
                                state,
                                ci,
                                pc_idx,
                                rb_v,
                                rc_v,
                                base + a,
                                Some(base + b),
                            )?;
                            reload_base!();
                        }
                    }
                    // ── OP_GETI ──────────────────────────────────────────────
                    raw_op::GETI => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c() as i64;
                        let hit = if let LuaValue::Table(tbl) = reg_ref(base_ptr, b) {
                            let tbl = *tbl;
                            tbl.try_get_int_into(c, reg_mut(base_ptr, a))
                        } else {
                            false
                        };
                        if !hit {
                            let pc_idx = pc_to_idx(pc, code_base!());
                            get_int_miss(state, ci, pc_idx, base + b, c, base + a)?;
                            reload_base!();
                        }
                    }
                    // ── OP_GETFIELD ──────────────────────────────────────────
                    raw_op::GETFIELD => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let key = k_read(k_ptr, i.arg_c() as usize);
                        let hit = if let (LuaValue::Table(tbl), LuaValue::Str(ks)) =
                            (reg_ref(base_ptr, b), key)
                        {
                            let tbl = *tbl;
                            let ks = *ks;
                            if tbl.try_get_short_str_into(&ks, reg_mut(base_ptr, a)) {
                                true
                            } else if ks.is_short() {
                                if let (Some(mt), Some(idx_name)) =
                                    (tbl.metatable(), state.cached_tm_index)
                                {
                                    fast_get_short_str_mt(
                                        idx_name,
                                        tbl,
                                        mt,
                                        &ks,
                                        reg_mut(base_ptr, a),
                                    )
                                    .is_none()
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if !hit {
                            let pc_idx = pc_to_idx(pc, code_base!());
                            get_field_miss(state, ci, pc_idx, base + b, key.load(), base + a)?;
                            reload_base!();
                        }
                    }
                    // ── OP_SETTABUP ──────────────────────────────────────────
                    raw_op::SETTABUP => {
                        let a = i.arg_a() as usize;
                        let key = k_read(k_ptr, i.arg_b() as usize);
                        let rc_ref = if i.test_k() {
                            k_read(k_ptr, i.arg_c() as usize)
                        } else {
                            reg_ref(base_ptr, i.arg_c())
                        };
                        let uv = cl.upval(a);
                        let upv = match uv.try_open_payload() {
                            None => Some(uv.already_closed_value()),
                            Some((tid, idx)) if tid == state.cached_thread_id => {
                                Some(state.stack[idx.0 as usize].val)
                            }
                            Some(_) => None,
                        };
                        let hit = if let (Some(LuaValue::Table(tbl)), LuaValue::Str(s)) =
                            (upv, *key)
                        {
                            if tbl.try_update_nonnil_short_str(&s, rc_ref) {
                                if rc_ref.is_collectable() {
                                    let rc_v = rc_ref.load();
                                    state.gc_table_barrier_back(&tbl, &rc_v);
                                    refresh_base_ptr!();
                                }
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if !hit {
                            let rc_v = rc_ref.load();
                            let pc_idx = pc_to_idx(pc, code_base!());
                            set_tabup_miss(state, &cl, a, ci, pc_idx, key.load(), rc_v)?;
                            reload_base!();
                        }
                    }
                    // ── OP_SETTABLE ───────────────────────────────────────────
                    raw_op::SETTABLE => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let rc_ref = if i.test_k() {
                            k_read(k_ptr, i.arg_c() as usize)
                        } else {
                            reg_ref(base_ptr, i.arg_c())
                        };
                        let hit = if let LuaValue::Table(tbl) = *reg_ref(base_ptr, a) {
                            let key_ref = reg_ref(base_ptr, b);
                            if let LuaValue::Int(n) = *key_ref {
                                if tbl.try_update_nonnil_int(n, rc_ref) {
                                    if rc_ref.is_collectable() {
                                        let rc_v = rc_ref.load();
                                        state.gc_table_barrier_back(&tbl, &rc_v);
                                        refresh_base_ptr!();
                                    }
                                    true
                                } else {
                                    false
                                }
                            } else if let LuaValue::Str(s) = *key_ref {
                                if tbl.try_update_nonnil_short_str(&s, rc_ref) {
                                    if rc_ref.is_collectable() {
                                        let rc_v = rc_ref.load();
                                        state.gc_table_barrier_back(&tbl, &rc_v);
                                        refresh_base_ptr!();
                                    }
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if !hit {
                            let rb_v = reg_ref(base_ptr, b).load();
                            let rc_v = rc_ref.load();
                            let pc_idx = pc_to_idx(pc, code_base!());
                            set_table_miss(state, ci, pc_idx, base + a, rb_v, rc_v)?;
                            reload_base!();
                        }
                    }
                    // ── OP_SETI ───────────────────────────────────────────────
                    raw_op::SETI => {
                        let a = i.arg_a();
                        let c = i.arg_b() as i64;
                        let rc_ref = if i.test_k() {
                            k_read(k_ptr, i.arg_c() as usize)
                        } else {
                            reg_ref(base_ptr, i.arg_c())
                        };
                        let hit = if let LuaValue::Table(tbl) = *reg_ref(base_ptr, a) {
                            if tbl.try_update_nonnil_int(c, rc_ref) {
                                if rc_ref.is_collectable() {
                                    let rc_v = rc_ref.load();
                                    state.gc_table_barrier_back(&tbl, &rc_v);
                                    refresh_base_ptr!();
                                }
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if !hit {
                            let rc_v = rc_ref.load();
                            let pc_idx = pc_to_idx(pc, code_base!());
                            set_int_miss(state, ci, pc_idx, base + a, c, rc_v)?;
                            reload_base!();
                        }
                    }
                    // ── OP_SETFIELD ───────────────────────────────────────────
                    raw_op::SETFIELD => {
                        let a = i.arg_a();
                        let key = k_read(k_ptr, i.arg_b() as usize);
                        let rc_ref = if i.test_k() {
                            k_read(k_ptr, i.arg_c() as usize)
                        } else {
                            reg_ref(base_ptr, i.arg_c())
                        };
                        let hit = if let (LuaValue::Table(tbl), LuaValue::Str(s)) =
                            (reg_ref(base_ptr, a), key)
                        {
                            let tbl = *tbl;
                            let s = *s;
                            if tbl.try_set_short_str_fast(&s, rc_ref, || {
                                tbl.0.color() != lua_gc::Color::Black && !tbl.0.age().is_old()
                            }) {
                                if rc_ref.is_collectable() {
                                    let rc_v = rc_ref.load();
                                    state.gc_table_barrier_back(&tbl, &rc_v);
                                    refresh_base_ptr!();
                                }
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if !hit {
                            let rc_v = rc_ref.load();
                            let pc_idx = pc_to_idx(pc, code_base!());
                            set_field_miss(state, ci, pc_idx, base + a, key.load(), rc_v)?;
                            reload_base!();
                        }
                    }
                    // ── OP_NEWTABLE ───────────────────────────────────────────
                    raw_op::NEWTABLE => {
                        let ra = base + i.arg_a();
                        let mut b = i.arg_b();
                        let mut c = i.arg_c();
                        if b > 0 {
                            b = 1 << (b - 1);
                        }
                        if i.test_k() {
                            let extra = pc_read(pc);
                            pc = pc.wrapping_add(1);
                            const MAXARG_C: i32 = (1 << 8) - 1;
                            c += extra.arg_ax() * (MAXARG_C + 1);
                        } else {
                            pc = pc.wrapping_add(1);
                        }
                        state.set_top_idx(ra + 1);
                        let t = if b != 0 || c != 0 {
                            state.new_table_with_sizes(c as u32, b as u32)?
                        } else {
                            state.new_table()
                        };
                        state.stack[ra.0 as usize].val = LuaValue::Table(t);
                        let pc_idx = pc_to_idx(pc, code_base!());
                        state.set_ci_savedpc(ci, pc_idx as u32);
                        state.gc_cond_step();
                        if HOOKED && state.hookmask != 0 {
                            state.refresh_vm_trap(ci);
                        }
                        reload_base!();
                    }
                    // ── OP_SELF ───────────────────────────────────────────────
                    raw_op::SELF_ => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let key_ref = if i.test_k() {
                            k_read(k_ptr, i.arg_c() as usize)
                        } else {
                            reg_ref(base_ptr, i.arg_c())
                        };
                        let hit = if let (LuaValue::Table(tbl), LuaValue::Str(ks)) =
                            (reg_ref(base_ptr, b), key_ref)
                        {
                            let tbl = *tbl;
                            let ks = *ks;
                            *reg_mut(base_ptr, a + 1) = LuaValue::Table(tbl);
                            if tbl.try_get_short_str_into(&ks, reg_mut(base_ptr, a)) {
                                true
                            } else if let (Some(mt), Some(idx_name)) =
                                (tbl.metatable(), state.cached_tm_index)
                            {
                                if let LuaValue::Table(idx_tbl) = mt.get_short_str(&idx_name) {
                                    idx_tbl.try_get_short_str_into(&ks, reg_mut(base_ptr, a))
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            let rb_v = reg_ref(base_ptr, b).load();
                            *reg_mut(base_ptr, a + 1) = rb_v;
                            false
                        };
                        if !hit {
                            let rb_v = reg_ref(base_ptr, a + 1).load();
                            let key = key_ref.load();
                            let pc_idx = pc_to_idx(pc, code_base!());
                            self_miss(state, ci, pc_idx, base + b, rb_v, key, base + a)?;
                            reload_base!();
                        }
                    }
                    // ── Arithmetic immediates ──────────────────────────────────
                    raw_op::ADDI => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let imm = i.arg_s_c() as i64;
                        let rb = reg_ref(base_ptr, b);
                        if let LuaValue::Int(iv1) = *rb {
                            let res = intop_add(iv1, imm);
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(res);
                        } else if let LuaValue::Float(nb) = *rb {
                            let res = nb + imm as f64;
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Float(res);
                        }
                    }
                    // ── Arithmetic with K constant operand ─────────────────────
                    raw_op::ADDK => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let rb = reg_ref(base_ptr, b);
                        let kv = k_read(k_ptr, i.arg_c() as usize);
                        match (rb, kv) {
                            (LuaValue::Int(i1), LuaValue::Int(i2)) => {
                                let res = intop_add(*i1, *i2);
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Int(res);
                            }
                            (LuaValue::Float(f1), LuaValue::Float(f2)) => {
                                let res = *f1 + *f2;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (LuaValue::Int(i1), LuaValue::Float(f2)) => {
                                let res = *i1 as f64 + *f2;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (LuaValue::Float(f1), LuaValue::Int(i2)) => {
                                let res = *f1 + *i2 as f64;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            _ => {}
                        }
                    }
                    raw_op::SUBK => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let rb = reg_ref(base_ptr, b);
                        let kv = k_read(k_ptr, i.arg_c() as usize);
                        match (rb, kv) {
                            (LuaValue::Int(i1), LuaValue::Int(i2)) => {
                                let res = intop_sub(*i1, *i2);
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Int(res);
                            }
                            (LuaValue::Float(f1), LuaValue::Float(f2)) => {
                                let res = *f1 - *f2;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (LuaValue::Int(i1), LuaValue::Float(f2)) => {
                                let res = *i1 as f64 - *f2;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (LuaValue::Float(f1), LuaValue::Int(i2)) => {
                                let res = *f1 - *i2 as f64;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            _ => {}
                        }
                    }
                    raw_op::MULK => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let rb = reg_ref(base_ptr, b);
                        let kv = k_read(k_ptr, i.arg_c() as usize);
                        match (rb, kv) {
                            (LuaValue::Int(i1), LuaValue::Int(i2)) => {
                                let res = intop_mul(*i1, *i2);
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Int(res);
                            }
                            (LuaValue::Float(f1), LuaValue::Float(f2)) => {
                                let res = *f1 * *f2;
                                if !HOOKED {
                                    let pc_idx = pc_to_idx(pc, code_base!()) - 1;
                                    quicken_float_arith(&cl.proto, pc_idx, mode_bit);
                                }
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (LuaValue::Int(i1), LuaValue::Float(f2)) => {
                                let res = *i1 as f64 * *f2;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (LuaValue::Float(f1), LuaValue::Int(i2)) => {
                                let res = *f1 * *i2 as f64;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            _ => {}
                        }
                    }
                    raw_op::MODK => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let kidx = i.arg_c() as usize;
                        match (reg_ref(base_ptr, b), k_read(k_ptr, kidx)) {
                            (LuaValue::Int(m), LuaValue::Int(n))
                                if (*n as u64).wrapping_add(1) > 1 =>
                            {
                                let (m, n) = (*m, *n);
                                let mut r = m % n;
                                if r != 0 && (r ^ n) < 0 {
                                    r += n;
                                }
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Int(r);
                            }
                            _ => {
                                let v1 = reg_ref(base_ptr, b).load();
                                let v2 = k_read(k_ptr, kidx).load();
                                let code_ptr = code_base!();
                                let mut pc_idx = pc_to_idx(pc, code_ptr);
                                mod_slow(state, ci, base + a, v1, v2, &mut pc_idx)?;
                                pc = code_ptr.wrapping_add(pc_idx);
                                reload_base!();
                            }
                        }
                    }
                    raw_op::POWK => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let kv = k_read(k_ptr, i.arg_c() as usize);
                        if exec_pow_vals(reg_ref(base_ptr, b), kv, reg_mut(base_ptr, a)) {
                            pc = pc.wrapping_add(1);
                        }
                    }
                    raw_op::DIVK => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let kv = k_read(k_ptr, i.arg_c() as usize);
                        if let (Some(n1), Some(n2)) =
                            (number_value_ref(reg_ref(base_ptr, b)), number_value_ref(kv))
                        {
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Float(n1 / n2);
                        }
                    }
                    raw_op::IDIVK => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let kidx = i.arg_c() as usize;
                        match (reg_ref(base_ptr, b), k_read(k_ptr, kidx)) {
                            (LuaValue::Int(m), LuaValue::Int(n))
                                if (*n as u64).wrapping_add(1) > 1 =>
                            {
                                let (m, n) = (*m, *n);
                                let mut q = m / n;
                                if (m ^ n) < 0 && m % n != 0 {
                                    q -= 1;
                                }
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Int(q);
                            }
                            _ => {
                                let v1 = reg_ref(base_ptr, b).load();
                                let v2 = k_read(k_ptr, kidx).load();
                                let code_ptr = code_base!();
                                let mut pc_idx = pc_to_idx(pc, code_ptr);
                                idiv_slow(state, ci, base + a, v1, v2, &mut pc_idx)?;
                                pc = code_ptr.wrapping_add(pc_idx);
                                reload_base!();
                            }
                        }
                    }
                    raw_op::BANDK => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let kidx = i.arg_c() as usize;
                        if let (LuaValue::Int(i1), LuaValue::Int(i2)) =
                            (reg_ref(base_ptr, b), k_read(k_ptr, kidx))
                        {
                            let res = intop_band(*i1, *i2);
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(res);
                        } else {
                            let v1 = reg_ref(base_ptr, b).load();
                            let v2 = k_read(k_ptr, kidx).load();
                            let code_ptr = code_base!();
                            let mut pc_idx = pc_to_idx(pc, code_ptr);
                            bitwise_op_k(state, base + a, &v1, &v2, &mut pc_idx, intop_band);
                            pc = code_ptr.wrapping_add(pc_idx);
                            reload_base!();
                        }
                    }
                    raw_op::BORK => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let kidx = i.arg_c() as usize;
                        if let (LuaValue::Int(i1), LuaValue::Int(i2)) =
                            (reg_ref(base_ptr, b), k_read(k_ptr, kidx))
                        {
                            let res = intop_bor(*i1, *i2);
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(res);
                        } else {
                            let v1 = reg_ref(base_ptr, b).load();
                            let v2 = k_read(k_ptr, kidx).load();
                            let code_ptr = code_base!();
                            let mut pc_idx = pc_to_idx(pc, code_ptr);
                            bitwise_op_k(state, base + a, &v1, &v2, &mut pc_idx, intop_bor);
                            pc = code_ptr.wrapping_add(pc_idx);
                            reload_base!();
                        }
                    }
                    raw_op::BXORK => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let kidx = i.arg_c() as usize;
                        if let (LuaValue::Int(i1), LuaValue::Int(i2)) =
                            (reg_ref(base_ptr, b), k_read(k_ptr, kidx))
                        {
                            let res = intop_bxor(*i1, *i2);
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(res);
                        } else {
                            let v1 = reg_ref(base_ptr, b).load();
                            let v2 = k_read(k_ptr, kidx).load();
                            let code_ptr = code_base!();
                            let mut pc_idx = pc_to_idx(pc, code_ptr);
                            bitwise_op_k(state, base + a, &v1, &v2, &mut pc_idx, intop_bxor);
                            pc = code_ptr.wrapping_add(pc_idx);
                            reload_base!();
                        }
                    }
                    raw_op::SHRI => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let ic = i.arg_s_c() as i64;
                        let rb_v = reg_ref(base_ptr, b);
                        if let LuaValue::Int(ib) = *rb_v {
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(shiftl(ib, -ic));
                        } else if let Some(ib) = to_integer_ns(rb_v, F2Imod::Eq) {
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(shiftl(ib, -ic));
                        }
                    }
                    raw_op::SHLI => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let ic = i.arg_s_c() as i64;
                        let rb_v = reg_ref(base_ptr, b);
                        if let LuaValue::Int(ib) = *rb_v {
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(shiftl(ic, ib));
                        } else if let Some(ib) = to_integer_ns(rb_v, F2Imod::Eq) {
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(shiftl(ic, ib));
                        }
                    }
                    // ── Arithmetic with register operands ──────────────────────
                    raw_op::ADD => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        let rb = reg_ref(base_ptr, b);
                        let rc = reg_ref(base_ptr, c);
                        match (rb, rc) {
                            (LuaValue::Int(i1), LuaValue::Int(i2)) => {
                                let res = intop_add(*i1, *i2);
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Int(res);
                            }
                            (LuaValue::Float(f1), LuaValue::Float(f2)) => {
                                let res = *f1 + *f2;
                                if !HOOKED {
                                    let pc_idx = pc_to_idx(pc, code_base!()) - 1;
                                    quicken_float_arith(&cl.proto, pc_idx, mode_bit);
                                }
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (LuaValue::Int(i1), LuaValue::Float(f2)) => {
                                let res = *i1 as f64 + *f2;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (LuaValue::Float(f1), LuaValue::Int(i2)) => {
                                let res = *f1 + *i2 as f64;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            _ => {}
                        }
                    }
                    raw_op::SUB => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        let rb = reg_ref(base_ptr, b);
                        let rc = reg_ref(base_ptr, c);
                        match (rb, rc) {
                            (LuaValue::Int(i1), LuaValue::Int(i2)) => {
                                let res = intop_sub(*i1, *i2);
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Int(res);
                            }
                            (LuaValue::Float(f1), LuaValue::Float(f2)) => {
                                let res = *f1 - *f2;
                                if !HOOKED {
                                    let pc_idx = pc_to_idx(pc, code_base!()) - 1;
                                    quicken_float_arith(&cl.proto, pc_idx, mode_bit);
                                }
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (LuaValue::Int(i1), LuaValue::Float(f2)) => {
                                let res = *i1 as f64 - *f2;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (LuaValue::Float(f1), LuaValue::Int(i2)) => {
                                let res = *f1 - *i2 as f64;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            _ => {}
                        }
                    }
                    raw_op::MUL => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        let rb = reg_ref(base_ptr, b);
                        let rc = reg_ref(base_ptr, c);
                        match (rb, rc) {
                            (LuaValue::Int(i1), LuaValue::Int(i2)) => {
                                let res = intop_mul(*i1, *i2);
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Int(res);
                            }
                            (LuaValue::Float(f1), LuaValue::Float(f2)) => {
                                let res = *f1 * *f2;
                                if !HOOKED {
                                    let pc_idx = pc_to_idx(pc, code_base!()) - 1;
                                    quicken_float_arith(&cl.proto, pc_idx, mode_bit);
                                }
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (LuaValue::Int(i1), LuaValue::Float(f2)) => {
                                let res = *i1 as f64 * *f2;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (LuaValue::Float(f1), LuaValue::Int(i2)) => {
                                let res = *f1 * *i2 as f64;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            _ => {}
                        }
                    }
                    raw_op::MOD => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        match (reg_ref(base_ptr, b), reg_ref(base_ptr, c)) {
                            (LuaValue::Int(m), LuaValue::Int(n))
                                if (*n as u64).wrapping_add(1) > 1 =>
                            {
                                let (m, n) = (*m, *n);
                                let mut r = m % n;
                                if r != 0 && (r ^ n) < 0 {
                                    r += n;
                                }
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Int(r);
                            }
                            _ => {
                                let v1 = reg_ref(base_ptr, b).load();
                                let v2 = reg_ref(base_ptr, c).load();
                                let code_ptr = code_base!();
                                let mut pc_idx = pc_to_idx(pc, code_ptr);
                                mod_slow(state, ci, base + a, v1, v2, &mut pc_idx)?;
                                pc = code_ptr.wrapping_add(pc_idx);
                                reload_base!();
                            }
                        }
                    }
                    raw_op::POW => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        if exec_pow_vals(
                            reg_ref(base_ptr, b),
                            reg_ref(base_ptr, c),
                            reg_mut(base_ptr, a),
                        ) {
                            pc = pc.wrapping_add(1);
                        }
                    }
                    raw_op::DIV => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        match (reg_ref(base_ptr, b), reg_ref(base_ptr, c)) {
                            (LuaValue::Float(f1), LuaValue::Float(f2)) => {
                                let res = *f1 / *f2;
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            (v1, v2) => {
                                if let (Some(n1), Some(n2)) =
                                    (number_value_ref(v1), number_value_ref(v2))
                                {
                                    pc = pc.wrapping_add(1);
                                    *reg_mut(base_ptr, a) = LuaValue::Float(n1 / n2);
                                }
                            }
                        }
                    }
                    raw_op::IDIV => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        match (reg_ref(base_ptr, b), reg_ref(base_ptr, c)) {
                            (LuaValue::Int(m), LuaValue::Int(n))
                                if (*n as u64).wrapping_add(1) > 1 =>
                            {
                                let (m, n) = (*m, *n);
                                let mut q = m / n;
                                if (m ^ n) < 0 && m % n != 0 {
                                    q -= 1;
                                }
                                pc = pc.wrapping_add(1);
                                *reg_mut(base_ptr, a) = LuaValue::Int(q);
                            }
                            _ => {
                                let v1 = reg_ref(base_ptr, b).load();
                                let v2 = reg_ref(base_ptr, c).load();
                                let code_ptr = code_base!();
                                let mut pc_idx = pc_to_idx(pc, code_ptr);
                                idiv_slow(state, ci, base + a, v1, v2, &mut pc_idx)?;
                                pc = code_ptr.wrapping_add(pc_idx);
                                reload_base!();
                            }
                        }
                    }
                    // ── Bitwise with register operands ─────────────────────────
                    raw_op::BAND => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        if let (LuaValue::Int(i1), LuaValue::Int(i2)) =
                            (reg_ref(base_ptr, b), reg_ref(base_ptr, c))
                        {
                            let res = intop_band(*i1, *i2);
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(res);
                        } else {
                            let v1 = reg_ref(base_ptr, b).load();
                            let v2 = reg_ref(base_ptr, c).load();
                            let code_ptr = code_base!();
                            let mut pc_idx = pc_to_idx(pc, code_ptr);
                            bitwise_op_rr(state, base + a, &v1, &v2, &mut pc_idx, intop_band);
                            pc = code_ptr.wrapping_add(pc_idx);
                            reload_base!();
                        }
                    }
                    raw_op::BOR => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        if let (LuaValue::Int(i1), LuaValue::Int(i2)) =
                            (reg_ref(base_ptr, b), reg_ref(base_ptr, c))
                        {
                            let res = intop_bor(*i1, *i2);
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(res);
                        } else {
                            let v1 = reg_ref(base_ptr, b).load();
                            let v2 = reg_ref(base_ptr, c).load();
                            let code_ptr = code_base!();
                            let mut pc_idx = pc_to_idx(pc, code_ptr);
                            bitwise_op_rr(state, base + a, &v1, &v2, &mut pc_idx, intop_bor);
                            pc = code_ptr.wrapping_add(pc_idx);
                            reload_base!();
                        }
                    }
                    raw_op::BXOR => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        if let (LuaValue::Int(i1), LuaValue::Int(i2)) =
                            (reg_ref(base_ptr, b), reg_ref(base_ptr, c))
                        {
                            let res = intop_bxor(*i1, *i2);
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(res);
                        } else {
                            let v1 = reg_ref(base_ptr, b).load();
                            let v2 = reg_ref(base_ptr, c).load();
                            let code_ptr = code_base!();
                            let mut pc_idx = pc_to_idx(pc, code_ptr);
                            bitwise_op_rr(state, base + a, &v1, &v2, &mut pc_idx, intop_bxor);
                            pc = code_ptr.wrapping_add(pc_idx);
                            reload_base!();
                        }
                    }
                    raw_op::SHR => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        if let (LuaValue::Int(i1), LuaValue::Int(i2)) =
                            (reg_ref(base_ptr, b), reg_ref(base_ptr, c))
                        {
                            let res = shiftl(*i1, intop_sub(0, *i2));
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(res);
                        } else {
                            let v1 = reg_ref(base_ptr, b).load();
                            let v2 = reg_ref(base_ptr, c).load();
                            let code_ptr = code_base!();
                            let mut pc_idx = pc_to_idx(pc, code_ptr);
                            bitwise_shift_rr(state, base + a, &v1, &v2, &mut pc_idx, true);
                            pc = code_ptr.wrapping_add(pc_idx);
                            reload_base!();
                        }
                    }
                    raw_op::SHL => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        if let (LuaValue::Int(i1), LuaValue::Int(i2)) =
                            (reg_ref(base_ptr, b), reg_ref(base_ptr, c))
                        {
                            let res = shiftl(*i1, *i2);
                            pc = pc.wrapping_add(1);
                            *reg_mut(base_ptr, a) = LuaValue::Int(res);
                        } else {
                            let v1 = reg_ref(base_ptr, b).load();
                            let v2 = reg_ref(base_ptr, c).load();
                            let code_ptr = code_base!();
                            let mut pc_idx = pc_to_idx(pc, code_ptr);
                            bitwise_shift_rr(state, base + a, &v1, &v2, &mut pc_idx, false);
                            pc = code_ptr.wrapping_add(pc_idx);
                            reload_base!();
                        }
                    }
                    // ── OP_MMBIN / MMBINI / MMBINK ───────────────────────────
                    raw_op::MMBIN => {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        exec_mmbin(state, ci, base, &cl.proto.code, i, pc_idx)?;
                        reload_base!();
                    }
                    raw_op::MMBINI => {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        exec_mmbini(state, ci, base, &cl.proto.code, i, pc_idx)?;
                        reload_base!();
                    }
                    raw_op::MMBINK => {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        exec_mmbink(state, ci, base, &cl.proto.code, &cl.proto.k, i, pc_idx)?;
                        reload_base!();
                    }
                    // ── OP_UNM ───────────────────────────────────────────────
                    raw_op::UNM => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        match reg_ref(base_ptr, b) {
                            LuaValue::Int(ib) => {
                                let res = intop_sub(0, *ib);
                                *reg_mut(base_ptr, a) = LuaValue::Int(res);
                            }
                            LuaValue::Float(nb) => {
                                let res = -*nb;
                                *reg_mut(base_ptr, a) = LuaValue::Float(res);
                            }
                            _ => {
                                let pc_idx = pc_to_idx(pc, code_base!());
                                exec_unary_tm_slow(
                                    state,
                                    ci,
                                    pc_idx,
                                    base + a,
                                    base + b,
                                    TagMethod::Unm,
                                )?;
                                reload_base!();
                            }
                        }
                    }
                    // ── OP_BNOT ──────────────────────────────────────────────
                    raw_op::BNOT => {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        exec_bnot(state, ci, base, i, pc_idx)?;
                        reload_base!();
                    }
                    // ── OP_NOT ───────────────────────────────────────────────
                    raw_op::NOT => {
                        let falsy = matches!(
                            reg_ref(base_ptr, i.arg_b()),
                            LuaValue::Nil | LuaValue::Bool(false)
                        );
                        *reg_mut(base_ptr, i.arg_a()) = LuaValue::Bool(falsy);
                    }
                    // ── OP_LEN ───────────────────────────────────────────────
                    raw_op::LEN => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        match reg_ref(base_ptr, b) {
                            LuaValue::Str(s) => {
                                let len = s.as_bytes().len() as i64;
                                *reg_mut(base_ptr, a) = LuaValue::Int(len);
                            }
                            LuaValue::Table(tbl) if !tbl.has_metatable() => {
                                let len = tbl.getn() as i64;
                                *reg_mut(base_ptr, a) = LuaValue::Int(len);
                            }
                            _ => {
                                let rb_v = reg_ref(base_ptr, b).load();
                                let pc_idx = pc_to_idx(pc, code_base!());
                                obj_len_slow(state, ci, pc_idx, base + a, rb_v, base + b)?;
                                reload_base!();
                            }
                        }
                    }
                    // ── OP_CONCAT ─────────────────────────────────────────────
                    raw_op::CONCAT => {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        exec_concat(state, ci, base, i, pc_idx)?;
                        reload_base!();
                    }
                    // ── OP_CLOSE ──────────────────────────────────────────────
                    raw_op::CLOSE => {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        exec_close(state, ci, base, i, pc_idx)?;
                        reload_base!();
                    }
                    // ── OP_TBC ────────────────────────────────────────────────
                    raw_op::TBC => {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        exec_tbc(state, ci, base + i.arg_a(), pc_idx)?;
                        reload_base!();
                    }
                    // ── OP_JMP ────────────────────────────────────────────────
                    raw_op::JMP => {
                        pc = pc.wrapping_offset(i.arg_s_j() as isize);
                        if HOOKED && state.hookmask != 0 {
                            state.refresh_vm_trap(ci);
                            refresh_base_ptr!();
                        }
                    }
                    // ── OP_EQ ─────────────────────────────────────────────────
                    raw_op::EQ => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let fast_cond = match (reg_ref(base_ptr, a), reg_ref(base_ptr, b)) {
                            (LuaValue::Int(x), LuaValue::Int(y)) => Some(x == y),
                            (LuaValue::Float(x), LuaValue::Float(y)) => Some(x == y),
                            (LuaValue::Str(s1), LuaValue::Str(s2)) => {
                                Some(GcRef::ptr_eq(s1, s2) || s1 == s2)
                            }
                            (LuaValue::Bool(x), LuaValue::Bool(y)) => Some(x == y),
                            (LuaValue::Nil, LuaValue::Nil) => Some(true),
                            (LuaValue::Nil, _) | (_, LuaValue::Nil) => Some(false),
                            _ => None,
                        };
                        let cond = match fast_cond {
                            Some(c) => c,
                            None => {
                                let v1 = reg_ref(base_ptr, a).load();
                                let v2 = reg_ref(base_ptr, b).load();
                                let pc_idx = pc_to_idx(pc, code_base!());
                                let c = eq_slow(state, ci, pc_idx, v1, v2)?;
                                reload_base!();
                                c
                            }
                        };
                        if (cond as i32) != i.arg_k() {
                            pc = pc.wrapping_add(1);
                        } else {
                            let next = pc_read(pc);
                            pc = pc.wrapping_offset(next.arg_s_j() as isize + 1);
                            if HOOKED && state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                                refresh_base_ptr!();
                            }
                        }
                    }
                    // ── OP_LT ─────────────────────────────────────────────────
                    raw_op::LT => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let fast_cond = match (reg_ref(base_ptr, a), reg_ref(base_ptr, b)) {
                            (LuaValue::Int(ia), LuaValue::Int(ib)) => Some(*ia < *ib),
                            (LuaValue::Float(fa), LuaValue::Float(fb)) => Some(*fa < *fb),
                            (LuaValue::Int(ia), LuaValue::Float(fb)) => {
                                Some(lt_int_float(*ia, *fb))
                            }
                            (LuaValue::Float(fa), LuaValue::Int(ib)) => {
                                Some(lt_float_int(*fa, *ib))
                            }
                            _ => None,
                        };
                        let cond = match fast_cond {
                            Some(c) => c,
                            None => {
                                let v1 = reg_ref(base_ptr, a).load();
                                let v2 = reg_ref(base_ptr, b).load();
                                let pc_idx = pc_to_idx(pc, code_base!());
                                let c = lt_slow(state, ci, pc_idx, v1, v2)?;
                                reload_base!();
                                c
                            }
                        };
                        if (cond as i32) != i.arg_k() {
                            pc = pc.wrapping_add(1);
                        } else {
                            let next = pc_read(pc);
                            pc = pc.wrapping_offset(next.arg_s_j() as isize + 1);
                            if HOOKED && state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                                refresh_base_ptr!();
                            }
                        }
                    }
                    // ── OP_LE ─────────────────────────────────────────────────
                    raw_op::LE => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let fast_cond = match (reg_ref(base_ptr, a), reg_ref(base_ptr, b)) {
                            (LuaValue::Int(ia), LuaValue::Int(ib)) => Some(*ia <= *ib),
                            (LuaValue::Float(fa), LuaValue::Float(fb)) => Some(*fa <= *fb),
                            (LuaValue::Int(ia), LuaValue::Float(fb)) => {
                                Some(le_int_float(*ia, *fb))
                            }
                            (LuaValue::Float(fa), LuaValue::Int(ib)) => {
                                Some(le_float_int(*fa, *ib))
                            }
                            _ => None,
                        };
                        let cond = match fast_cond {
                            Some(c) => c,
                            None => {
                                let v1 = reg_ref(base_ptr, a).load();
                                let v2 = reg_ref(base_ptr, b).load();
                                let pc_idx = pc_to_idx(pc, code_base!());
                                let c = le_slow(state, ci, pc_idx, v1, v2)?;
                                reload_base!();
                                c
                            }
                        };
                        if (cond as i32) != i.arg_k() {
                            pc = pc.wrapping_add(1);
                        } else {
                            let next = pc_read(pc);
                            pc = pc.wrapping_offset(next.arg_s_j() as isize + 1);
                            if HOOKED && state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                                refresh_base_ptr!();
                            }
                        }
                    }
                    // ── OP_EQK ────────────────────────────────────────────────
                    raw_op::EQK => {
                        let kb = k_read(k_ptr, i.arg_b() as usize);
                        let cond = match (reg_ref(base_ptr, i.arg_a()), kb) {
                            (LuaValue::Str(s1), LuaValue::Str(s2)) => {
                                GcRef::ptr_eq(s1, s2) || s1 == s2
                            }
                            (LuaValue::Int(a), LuaValue::Int(b)) => a == b,
                            (LuaValue::Float(a), LuaValue::Float(b)) => a == b,
                            (LuaValue::Bool(a), LuaValue::Bool(b)) => a == b,
                            (LuaValue::Nil, LuaValue::Nil) => true,
                            (v1, v2) => equal_obj(None, v1, v2)?,
                        };
                        if (cond as i32) != i.arg_k() {
                            pc = pc.wrapping_add(1);
                        } else {
                            let next = pc_read(pc);
                            pc = pc.wrapping_offset(next.arg_s_j() as isize + 1);
                            if HOOKED && state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                                refresh_base_ptr!();
                            }
                        }
                    }
                    // ── OP_EQI ────────────────────────────────────────────────
                    raw_op::EQI => {
                        let im = i.arg_s_b() as i64;
                        let ra = reg_ref(base_ptr, i.arg_a());
                        let cond: bool = if let LuaValue::Int(iv) = *ra {
                            iv == im
                        } else if let LuaValue::Float(fv) = *ra {
                            fv == im as f64
                        } else {
                            false
                        };
                        if (cond as i32) != i.arg_k() {
                            pc = pc.wrapping_add(1);
                        } else {
                            let next = pc_read(pc);
                            pc = pc.wrapping_offset(next.arg_s_j() as isize + 1);
                            if HOOKED && state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                                refresh_base_ptr!();
                            }
                        }
                    }
                    // ── OP_LTI / OP_LEI / OP_GTI / OP_GEI ───────────────────
                    raw_op::LTI => {
                        let a = i.arg_a();
                        let im = i.arg_s_b() as i64;
                        let ra = reg_ref(base_ptr, a);
                        let cond = if let LuaValue::Int(ia) = *ra {
                            ia < im
                        } else if let LuaValue::Float(fa) = *ra {
                            fa < im as f64
                        } else {
                            let pc_idx = pc_to_idx(pc, code_base!());
                            let c = order_imm_slow(
                                state,
                                base + a,
                                pc_idx as u32,
                                ci,
                                i,
                                im,
                                false,
                                TagMethod::Lt,
                            )?;
                            reload_base!();
                            c
                        };
                        if (cond as i32) != i.arg_k() {
                            pc = pc.wrapping_add(1);
                        } else {
                            let next = pc_read(pc);
                            pc = pc.wrapping_offset(next.arg_s_j() as isize + 1);
                            if HOOKED && state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                                refresh_base_ptr!();
                            }
                        }
                    }
                    raw_op::LEI => {
                        let a = i.arg_a();
                        let im = i.arg_s_b() as i64;
                        let ra = reg_ref(base_ptr, a);
                        let cond = if let LuaValue::Int(ia) = *ra {
                            ia <= im
                        } else if let LuaValue::Float(fa) = *ra {
                            fa <= im as f64
                        } else {
                            let pc_idx = pc_to_idx(pc, code_base!());
                            let c = order_imm_slow(
                                state,
                                base + a,
                                pc_idx as u32,
                                ci,
                                i,
                                im,
                                false,
                                TagMethod::Le,
                            )?;
                            reload_base!();
                            c
                        };
                        if (cond as i32) != i.arg_k() {
                            pc = pc.wrapping_add(1);
                        } else {
                            let next = pc_read(pc);
                            pc = pc.wrapping_offset(next.arg_s_j() as isize + 1);
                            if HOOKED && state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                                refresh_base_ptr!();
                            }
                        }
                    }
                    raw_op::GTI => {
                        let a = i.arg_a();
                        let im = i.arg_s_b() as i64;
                        let ra = reg_ref(base_ptr, a);
                        let cond = if let LuaValue::Int(ia) = *ra {
                            ia > im
                        } else if let LuaValue::Float(fa) = *ra {
                            fa > im as f64
                        } else {
                            let pc_idx = pc_to_idx(pc, code_base!());
                            let c = order_imm_slow(
                                state,
                                base + a,
                                pc_idx as u32,
                                ci,
                                i,
                                im,
                                true,
                                TagMethod::Lt,
                            )?;
                            reload_base!();
                            c
                        };
                        if (cond as i32) != i.arg_k() {
                            pc = pc.wrapping_add(1);
                        } else {
                            let next = pc_read(pc);
                            pc = pc.wrapping_offset(next.arg_s_j() as isize + 1);
                            if HOOKED && state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                                refresh_base_ptr!();
                            }
                        }
                    }
                    raw_op::GEI => {
                        let a = i.arg_a();
                        let im = i.arg_s_b() as i64;
                        let ra = reg_ref(base_ptr, a);
                        let cond = if let LuaValue::Int(ia) = *ra {
                            ia >= im
                        } else if let LuaValue::Float(fa) = *ra {
                            fa >= im as f64
                        } else {
                            let pc_idx = pc_to_idx(pc, code_base!());
                            let c = order_imm_slow(
                                state,
                                base + a,
                                pc_idx as u32,
                                ci,
                                i,
                                im,
                                true,
                                TagMethod::Le,
                            )?;
                            reload_base!();
                            c
                        };
                        if (cond as i32) != i.arg_k() {
                            pc = pc.wrapping_add(1);
                        } else {
                            let next = pc_read(pc);
                            pc = pc.wrapping_offset(next.arg_s_j() as isize + 1);
                            if HOOKED && state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                                refresh_base_ptr!();
                            }
                        }
                    }
                    // ── OP_TEST ────────────────────────────────────────────────
                    raw_op::TEST => {
                        let cond = !matches!(
                            reg_ref(base_ptr, i.arg_a()),
                            LuaValue::Nil | LuaValue::Bool(false)
                        );
                        if (cond as i32) != i.arg_k() {
                            pc = pc.wrapping_add(1);
                        } else {
                            let next = pc_read(pc);
                            pc = pc.wrapping_offset(next.arg_s_j() as isize + 1);
                            if HOOKED && state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                                refresh_base_ptr!();
                            }
                        }
                    }
                    // ── OP_TESTSET ─────────────────────────────────────────────
                    raw_op::TESTSET => {
                        let b = i.arg_b();
                        let falsy = matches!(
                            reg_ref(base_ptr, b),
                            LuaValue::Nil | LuaValue::Bool(false)
                        );
                        if (falsy as i32) == i.arg_k() {
                            pc = pc.wrapping_add(1);
                        } else {
                            let v = reg_ref(base_ptr, b).load();
                            *reg_mut(base_ptr, i.arg_a()) = v;
                            let next = pc_read(pc);
                            pc = pc.wrapping_offset(next.arg_s_j() as isize + 1);
                            if HOOKED && state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                                refresh_base_ptr!();
                            }
                        }
                    }
                    // ── OP_CALL ────────────────────────────────────────────────
                    raw_op::CALL => {
                        let a = i.arg_a();
                        let ra = base + a;
                        let b = i.arg_b();
                        let nresults = i.arg_c() as i32 - 1;
                        if !HOOKED || state.hookmask == 0 {
                            if let LuaValue::LuaFn(callee_cl) = *reg_ref(base_ptr, a) {
                                break 'call_handoff (callee_cl, ra, b, nresults);
                            }
                            if let LuaValue::LightCFn(f) = *reg_ref(base_ptr, a) {
                                let pc_idx = pc_to_idx(pc, code_base!());
                                state.set_ci_savedpc(ci, pc_idx as u32);
                                if b != 0 {
                                    let new_top = ra + b;
                                    debug_assert!((new_top.0 as usize) <= state.stack.len());
                                    state.set_top_idx(new_top);
                                }
                                crate::do_::precall_c(state, ra, nresults, f, 0)?;
                                if HOOKED && state.hookmask != 0 {
                                    state.refresh_vm_trap(ci);
                                }
                                reload_base!();
                                continue 'dispatch;
                            }
                        }
                        let pc_idx = pc_to_idx(pc, code_base!());
                        state.set_ci_savedpc(ci, pc_idx as u32);
                        if b != 0 {
                            let new_top = ra + b;
                            debug_assert!((new_top.0 as usize) <= state.stack.len());
                            state.set_top_idx(new_top);
                        }
                        let had_hook = HOOKED && state.hookmask != 0;
                        match state.precall(ra, nresults)? {
                            None => {
                                if had_hook || (HOOKED && state.hookmask != 0) {
                                    state.refresh_vm_trap(ci);
                                }
                                reload_base!();
                            }
                            Some(new_ci) => {
                                if !HOOKED && state.hookmask != 0 {
                                    return execute_hooked(state, new_ci);
                                }
                                ci = new_ci;
                                if !HOOKED || state.hookmask == 0 {
                                    continue 'returning;
                                }
                                continue 'startfunc;
                            }
                        }
                    }
                    // ── OP_TAILCALL ────────────────────────────────────────────
                    raw_op::TAILCALL => {
                        if !HOOKED && !i.test_k() && i.arg_c() == 0 {
                            let a = i.arg_a();
                            let b = i.arg_b();
                            match *reg_ref(base_ptr, a) {
                                LuaValue::LuaFn(callee_cl) => {
                                    if GcRef::ptr_eq(&callee_cl, &cl)
                                        && !state.gc_check_needed
                                        && !callee_cl.proto.is_vararg
                                    {
                                        let count = if b != 0 {
                                            b
                                        } else {
                                            (state.top.0 as i32) - (base + a).0 as i32
                                        };
                                        if count > callee_cl.proto.numparams as i32
                                            && count <= callee_cl.proto.maxstacksize as i32
                                        {
                                            for k in 1..count {
                                                let v = reg_ref(base_ptr, a + k).load();
                                                *reg_mut(base_ptr, k - 1) = v;
                                            }
                                            state.set_top_idx(base + (count - 1));
                                            let frame = &mut state.call_info[ci.as_usize()];
                                            if (frame.callstatus & crate::state::CIST_TAIL) == 0 {
                                                frame.callstatus |= crate::state::CIST_TAIL;
                                            }
                                            pc = code_base!();
                                            if (state.vm_flags & VM_FLAG_LEGACY_FOR) != 0 {
                                                state.note_lua_tailcall(ci);
                                            }
                                            continue 'dispatch;
                                        }
                                    }
                                    if let Some(next_cl) = tailcall_lua_fast(
                                        state, ci, base, a, b, callee_cl, mode_bit,
                                    ) {
                                        cl = next_cl;
                                        pc = code_base!();
                                        k_ptr = cl.proto.k.as_ptr();
                                        continue 'dispatch;
                                    }
                                }
                                LuaValue::LightCFn(f) => {
                                    let pc_idx = pc_to_idx(pc, code_base!());
                                    match tailcall_c_fast(state, ci, base, a, b, f, pc_idx as u32)?
                                    {
                                        TailcallC::ReturnTo(prev) => break 'ret_handoff prev,
                                        TailcallC::Done => break 'dispatch,
                                        TailcallC::Fallback => {}
                                    }
                                }
                                _ => {}
                            }
                        }
                        let pc_idx = pc_to_idx(pc, code_base!());
                        if exec_tailcall(state, ci, base, i, pc_idx)? {
                            if !HOOKED && state.hookmask != 0 {
                                return execute_hooked(state, ci);
                            }
                            continue 'startfunc;
                        } else {
                            break 'dispatch;
                        }
                    }
                    // ── OP_RETURN ──────────────────────────────────────────────
                    raw_op::RETURN => {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        exec_return(state, ci, base, i, pc_idx)?;
                        break 'dispatch;
                    }
                    // ── OP_RETURN0 ─────────────────────────────────────────────
                    raw_op::RETURN0 => {
                        if !HOOKED || state.hookmask == 0 {
                            let frame = &state.call_info[ci.as_usize()];
                            let nres = frame.nresults as i32;
                            let is_fresh = (frame.callstatus & crate::state::CIST_FRESH) != 0;
                            let prev = frame
                                .previous
                                .expect("RETURN0: returning frame has no previous CallInfo");
                            state.ci = prev;
                            state.top = base - 1;
                            if nres > 0 {
                                for _ in 0..nres {
                                    state.push(LuaValue::Nil);
                                }
                            }
                            if is_fresh {
                                return Ok(());
                            }
                            break 'ret_handoff prev;
                        } else {
                            let pc_idx = pc_to_idx(pc, code_base!());
                            return0_hook(state, ci, base, i, pc_idx as u32)?;
                            break 'dispatch;
                        }
                    }
                    // ── OP_RETURN1 ─────────────────────────────────────────────
                    raw_op::RETURN1 => {
                        if !HOOKED || state.hookmask == 0 {
                            let frame = &state.call_info[ci.as_usize()];
                            let nres = frame.nresults as i32;
                            let is_fresh = (frame.callstatus & crate::state::CIST_FRESH) != 0;
                            let prev = frame
                                .previous
                                .expect("RETURN1: returning frame has no previous CallInfo");
                            if nres == 1 || nres < 0 {
                                let v = reg_ref(base_ptr, i.arg_a()).load();
                                *reg_mut(base_ptr.wrapping_sub(1), 0) = v;
                                state.ci = prev;
                                state.top = base;
                            } else if nres == 0 {
                                state.ci = prev;
                                state.top = base - 1;
                            } else {
                                let v = reg_ref(base_ptr, i.arg_a()).load();
                                *reg_mut(base_ptr.wrapping_sub(1), 0) = v;
                                state.ci = prev;
                                state.top = base;
                                for _ in 1..nres {
                                    state.push(LuaValue::Nil);
                                }
                            }
                            if is_fresh {
                                return Ok(());
                            }
                            break 'ret_handoff prev;
                        } else {
                            let pc_idx = pc_to_idx(pc, code_base!());
                            return1_hook(state, ci, base, i, pc_idx as u32)?;
                            break 'dispatch;
                        }
                    }
                    // ── OP_FORLOOP ─────────────────────────────────────────────
                    raw_op::FORLOOP => {
                        let a = i.arg_a();
                        if (state.vm_flags & VM_FLAG_LEGACY_FOR) != 0 {
                            if forloop_legacy(state, base + a) {
                                pc = pc.wrapping_sub(i.arg_bx() as usize);
                            }
                            if HOOKED && state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                            }
                            reload_base!();
                        } else if !HOOKED {
                            break 'forloop_handoff i;
                        } else {
                            let window = reg_window4(base_ptr, a);
                            if let LuaValue::Int(step) = window[2].val {
                                if let LuaValue::Int(ref mut count_ref) = window[1].val {
                                    let count = *count_ref as u64;
                                    if count > 0 {
                                        *count_ref = (count - 1) as i64;
                                        let new_idx = if let LuaValue::Int(ref mut idx_ref) =
                                            window[0].val
                                        {
                                            let next = intop_add(*idx_ref, step);
                                            *idx_ref = next;
                                            next
                                        } else {
                                            window[0].val = LuaValue::Int(step);
                                            step
                                        };
                                        window[3].val = LuaValue::Int(new_idx);
                                        pc = pc.wrapping_sub(i.arg_bx() as usize);
                                    }
                                }
                            } else {
                                if float_for_loop(state, base + a) {
                                    pc = pc.wrapping_sub(i.arg_bx() as usize);
                                }
                                reload_base!();
                            }
                            if state.hookmask != 0 {
                                state.refresh_vm_trap(ci);
                                refresh_base_ptr!();
                            }
                        }
                    }
                    // ── OP_FORPREP ─────────────────────────────────────────────
                    raw_op::FORPREP => {
                        if !HOOKED && (state.vm_flags & VM_FLAG_LEGACY_FOR) == 0 {
                            let window = reg_window4(base_ptr, i.arg_a());
                            if let (LuaValue::Int(init), LuaValue::Int(limit), LuaValue::Int(step)) =
                                (window[0].val, window[1].val, window[2].val)
                            {
                                if step == 1 {
                                    if limit < init {
                                        pc = pc.wrapping_add(i.arg_bx() as usize + 1);
                                    } else {
                                        window[3].val = LuaValue::Int(init);
                                        window[1].val = LuaValue::Int(
                                            (limit as u64).wrapping_sub(init as u64) as i64,
                                        );
                                    }
                                    continue 'dispatch;
                                } else if step != 0 {
                                    let skip = if step > 0 {
                                        limit < init
                                    } else {
                                        init < limit
                                    };
                                    if skip {
                                        pc = pc.wrapping_add(i.arg_bx() as usize + 1);
                                    } else {
                                        window[3].val = LuaValue::Int(init);
                                        let count: u64 = if step > 0 {
                                            (limit as u64).wrapping_sub(init as u64) / (step as u64)
                                        } else {
                                            (init as u64).wrapping_sub(limit as u64)
                                                / (((-(step + 1)) as u64).wrapping_add(1))
                                        };
                                        window[1].val = LuaValue::Int(count as i64);
                                    }
                                    continue 'dispatch;
                                }
                            }
                        }
                        let code_ptr = code_base!();
                        let mut pc_idx = pc_to_idx(pc, code_ptr);
                        exec_forprep(state, ci, base, i, &mut pc_idx)?;
                        pc = code_ptr.wrapping_add(pc_idx);
                        reload_base!();
                    }
                    // ── OP_TFORPREP ────────────────────────────────────────────
                    raw_op::TFORPREP => {
                        let code_ptr = code_base!();
                        let mut pc_idx = pc_to_idx(pc, code_ptr);
                        exec_tforprep(state, ci, &mut base, &cl.proto.code, i, &mut pc_idx)?;
                        pc = code_ptr.wrapping_add(pc_idx);
                        reload_base!();
                    }
                    // ── OP_TFORCALL ────────────────────────────────────────────
                    raw_op::TFORCALL => {
                        let a = i.arg_a();
                        let tfor_55 = (state.vm_flags & VM_FLAG_TFOR_55) != 0;
                        if !HOOKED || state.hookmask == 0 {
                            if let LuaValue::LightCFn(f) =
                                *reg_ref(base_ptr, a)
                            {
                                let is_ipairs = f == state.cached_ipairs_aux_id;
                                let is_ipairs_raw = f == state.cached_ipairs_aux_raw_id;
                                if is_ipairs || is_ipairs_raw {
                                    let ctrl_reg = if tfor_55 { a + 3 } else { a + 2 };
                                    if let (LuaValue::Table(tbl), LuaValue::Int(ctrl)) =
                                        (*reg_ref(base_ptr, a + 1), *reg_ref(base_ptr, ctrl_reg))
                                    {
                                        if is_ipairs_raw || !tbl.has_metatable() {
                                            let next_i = (ctrl as u64).wrapping_add(1u64) as i64;
                                            let val = tbl.get_int(next_i);
                                            let tfl_i = pc_read(pc);
                                            pc = pc.wrapping_add(1);
                                            debug_assert!(tfl_i.opcode() == OpCode::TForLoop);
                                            debug_assert_eq!(tfl_i.arg_a(), a);
                                            let dst = if tfor_55 { a + 3 } else { a + 4 };
                                            let c = i.arg_c();
                                            if !matches!(val, LuaValue::Nil) {
                                                let next_val = LuaValue::Int(next_i);
                                                if !tfor_55 {
                                                    *reg_mut(base_ptr, a + 2) = next_val;
                                                }
                                                if c >= 1 {
                                                    *reg_mut(base_ptr, dst) = next_val;
                                                }
                                                if c >= 2 {
                                                    *reg_mut(base_ptr, dst + 1) = val;
                                                }
                                                for k in 2..c {
                                                    *reg_mut(base_ptr, dst + k) = LuaValue::Nil;
                                                }
                                                pc = pc.wrapping_sub(tfl_i.arg_bx() as usize);
                                            } else {
                                                for k in 0..c {
                                                    *reg_mut(base_ptr, dst + k) = LuaValue::Nil;
                                                }
                                            }
                                            continue 'dispatch;
                                        }
                                    }
                                }
                            }
                        }
                        let pc_idx = pc_to_idx(pc, code_base!());
                        tforcall_slow(state, ci, base + a, i.arg_c() as i32, pc_idx as u32, &mut base)?;
                        reload_base!();
                        let tfl_i = pc_read(pc);
                        pc = pc.wrapping_add(1);
                        debug_assert!(tfl_i.opcode() == OpCode::TForLoop);
                        let tfl_a = tfl_i.arg_a();
                        if tfor_55 {
                            if !matches!(reg_ref(base_ptr, tfl_a + 3), LuaValue::Nil) {
                                pc = pc.wrapping_sub(tfl_i.arg_bx() as usize);
                            }
                        } else if !matches!(reg_ref(base_ptr, tfl_a + 4), LuaValue::Nil) {
                            let v = reg_ref(base_ptr, tfl_a + 4).load();
                            *reg_mut(base_ptr, tfl_a + 2) = v;
                            pc = pc.wrapping_sub(tfl_i.arg_bx() as usize);
                        }
                    }
                    // ── OP_TFORLOOP ────────────────────────────────────────────
                    raw_op::TFORLOOP => {
                        let a = i.arg_a();
                        if (state.vm_flags & VM_FLAG_TFOR_55) != 0 {
                            if !matches!(reg_ref(base_ptr, a + 3), LuaValue::Nil) {
                                pc = pc.wrapping_sub(i.arg_bx() as usize);
                            }
                        } else if !matches!(reg_ref(base_ptr, a + 4), LuaValue::Nil) {
                            let v = reg_ref(base_ptr, a + 4).load();
                            *reg_mut(base_ptr, a + 2) = v;
                            pc = pc.wrapping_sub(i.arg_bx() as usize);
                        }
                    }
                    // ── OP_SETLIST ─────────────────────────────────────────────
                    raw_op::SETLIST => {
                        let code_ptr = code_base!();
                        let mut pc_idx = pc_to_idx(pc, code_ptr);
                        exec_setlist(state, ci, base, &cl.proto.code, i, &mut pc_idx)?;
                        pc = code_ptr.wrapping_add(pc_idx);
                        reload_base!();
                    }
                    // ── OP_CLOSURE ─────────────────────────────────────────────
                    raw_op::CLOSURE => {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        exec_closure(state, ci, base, i, pc_idx)?;
                        reload_base!();
                    }
                    // ── OP_VARARG ──────────────────────────────────────────────
                    raw_op::VARARG => {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        exec_vararg(state, ci, base + i.arg_a(), i.arg_c() as i32 - 1, pc_idx)?;
                        reload_base!();
                    }
                    // ── OP_VARARGPREP ──────────────────────────────────────────
                    raw_op::VARARGPREP => {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        exec_varargprep(state, ci, i.arg_a(), &cl, pc_idx)?;
                        reload_base!();
                    }
                    // ── OP_GETVARG (Lua 5.5 virtual named-vararg read) ────────
                    raw_op::GETVARG => {
                        exec_getvarg(state, ci, base, i);
                        reload_base!();
                    }
                    // ── OP_EXTRAARG ────────────────────────────────────────────
                    raw_op::EXTRAARG => {
                        debug_assert!(false, "OP_EXTRAARG executed directly");
                    }
                    // ── OP_ERRNNIL (Lua 5.5 global-already-defined guard) ──────
                    raw_op::ERRNNIL => {
                        if !matches!(reg_ref(base_ptr, i.arg_a()), LuaValue::Nil) {
                            let pc_idx = pc_to_idx(pc, code_base!());
                            return Err(errnnil_slow(state, ci, pc_idx, &cl.proto.k, i));
                        }
                    }
                    raw_op::VARARGPACK => {
                        let pc_idx = pc_to_idx(pc, code_base!());
                        exec_varargpack(state, &cl, ci, base, i, pc_idx)?;
                        reload_base!();
                    }
                    // ── Wave 7 Quickened / Fused Superinstructions (!HOOKED) ─
                    crate::verify::QOP_FORLOOP_54 if !HOOKED => {
                        break 'forloop_handoff i;
                    }
                    crate::verify::QOP_MOVE_CALL if !HOOKED => {
                        let a = i.arg_a();
                        let v = reg_ref(base_ptr, i.arg_b()).load();
                        *reg_mut(base_ptr, a) = v;
                        if let LuaValue::LuaFn(callee_cl) =
                            v
                        {
                            let i2 = pc_read(pc);
                            pc = pc.wrapping_add(1);
                            break 'call_handoff (callee_cl, base + a, 1, i2.arg_c() as i32 - 1);
                        }
                    }
                    crate::verify::QOP_MOVE_FORLOOP if !HOOKED => {
                        let v = reg_ref(base_ptr, i.arg_b()).load();
                        *reg_mut(base_ptr, i.arg_a()) = v;
                        let i2 = pc_read(pc);
                        pc = pc.wrapping_add(1);
                        break 'forloop_handoff i2;
                    }
                    crate::verify::QOP_SETFIELD_FORLOOP if !HOOKED => {
                        let a = i.arg_a();
                        let key = k_read(k_ptr, i.arg_b() as usize);
                        let rc_ref = if i.test_k() {
                            k_read(k_ptr, i.arg_c() as usize)
                        } else {
                            reg_ref(base_ptr, i.arg_c())
                        };
                        let hit = if let (LuaValue::Table(tbl), LuaValue::Str(s)) =
                            (reg_ref(base_ptr, a), key)
                        {
                            let tbl = *tbl;
                            let s = *s;
                            if tbl.try_set_short_str_fast(&s, rc_ref, || {
                                tbl.0.color() != lua_gc::Color::Black && !tbl.0.age().is_old()
                            }) {
                                if rc_ref.is_collectable() {
                                    let rc_v = rc_ref.load();
                                    state.gc_table_barrier_back(&tbl, &rc_v);
                                    refresh_base_ptr!();
                                }
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if !hit {
                            let rc_v = rc_ref.load();
                            let pc_idx = pc_to_idx(pc, code_base!());
                            set_field_miss(state, ci, pc_idx, base + a, key.load(), rc_v)?;
                            reload_base!();
                        } else {
                            let i2 = pc_read(pc);
                            pc = pc.wrapping_add(1);
                            break 'forloop_handoff i2;
                        }
                    }
                    crate::verify::QOP_SETI_FORLOOP if !HOOKED => {
                        let a = i.arg_a();
                        let c = i.arg_b() as i64;
                        let rc_ref = if i.test_k() {
                            k_read(k_ptr, i.arg_c() as usize)
                        } else {
                            reg_ref(base_ptr, i.arg_c())
                        };
                        let hit = if let LuaValue::Table(tbl) = reg_ref(base_ptr, a) {
                            let tbl = *tbl;
                            if tbl.try_update_nonnil_int(c, rc_ref) {
                                if rc_ref.is_collectable() {
                                    let rc_v = rc_ref.load();
                                    state.gc_table_barrier_back(&tbl, &rc_v);
                                    refresh_base_ptr!();
                                }
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if !hit {
                            let rc_v = rc_ref.load();
                            let pc_idx = pc_to_idx(pc, code_base!());
                            set_int_miss(state, ci, pc_idx, base + a, c, rc_v)?;
                            reload_base!();
                        } else {
                            let i2 = pc_read(pc);
                            pc = pc.wrapping_add(1);
                            break 'forloop_handoff i2;
                        }
                    }
                    crate::verify::QOP_SETTABLE_FORLOOP if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let rc_ref = if i.test_k() {
                            k_read(k_ptr, i.arg_c() as usize)
                        } else {
                            reg_ref(base_ptr, i.arg_c())
                        };
                        let hit = if let LuaValue::Table(tbl) = reg_ref(base_ptr, a) {
                            let tbl = *tbl;
                            let updated = match reg_ref(base_ptr, b) {
                                LuaValue::Int(n) => tbl.try_update_nonnil_int(*n, rc_ref),
                                LuaValue::Str(s) => tbl.try_update_nonnil_short_str(s, rc_ref),
                                _ => false,
                            };
                            if updated {
                                if rc_ref.is_collectable() {
                                    let rc_v = rc_ref.load();
                                    state.gc_table_barrier_back(&tbl, &rc_v);
                                    refresh_base_ptr!();
                                }
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if hit {
                            let i2 = pc_read(pc);
                            pc = pc.wrapping_add(1);
                            break 'forloop_handoff i2;
                        }
                        let ra_v = reg_ref(base_ptr, a).load();
                        let rb_v = reg_ref(base_ptr, b).load();
                        let rc_v = rc_ref.load();
                        let pc_idx = pc_to_idx(pc, code_base!());
                        finish_set_slow(state, ci, pc_idx, ra_v, rb_v, rc_v, base + a)?;
                        reload_base!();
                    }
                    crate::verify::QOP_GETFIELD_TABLE if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let key = k_read(k_ptr, i.arg_c() as usize);
                        let hit = if let (LuaValue::Table(tbl), LuaValue::Str(ks)) =
                            (reg_ref(base_ptr, b), key)
                        {
                            let tbl = *tbl;
                            let ks = *ks;
                            tbl.try_get_short_str_into(&ks, reg_mut(base_ptr, a))
                        } else {
                            false
                        };
                        if hit {
                            let i2 = pc_read(pc);
                            if !i.test_k() {
                                if let (LuaValue::Table(tbl2), LuaValue::Int(n)) =
                                    (reg_ref(base_ptr, a), reg_ref(base_ptr, i2.arg_c()))
                                {
                                    let tbl2 = *tbl2;
                                    let n = *n;
                                    if tbl2.try_get_int_into(n, reg_mut(base_ptr, i2.arg_a())) {
                                        pc = pc.wrapping_add(1);
                                    }
                                }
                            } else {
                                let rc_ref = if i2.test_k() {
                                    k_read(k_ptr, i2.arg_c() as usize)
                                } else {
                                    reg_ref(base_ptr, i2.arg_c())
                                };
                                if let (LuaValue::Table(tbl2), LuaValue::Int(n)) =
                                    (reg_ref(base_ptr, a), reg_ref(base_ptr, i2.arg_b()))
                                {
                                    let tbl2 = *tbl2;
                                    let n = *n;
                                    if tbl2.try_update_nonnil_int(n, rc_ref) {
                                        if rc_ref.is_collectable() {
                                            let rc_v = rc_ref.load();
                                            state.gc_table_barrier_back(&tbl2, &rc_v);
                                            refresh_base_ptr!();
                                        }
                                        pc = pc.wrapping_add(1);
                                    }
                                }
                            }
                        } else {
                            let pc_idx = pc_to_idx(pc, code_base!());
                            get_field_miss(state, ci, pc_idx, base + b, key.load(), base + a)?;
                            reload_base!();
                        }
                    }
                    crate::verify::QOP_GETUPVAL_ADDI_CALL if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b() as usize;
                        let uv = cl.upval(b);
                        let callee_lua = match uv.try_open_payload() {
                            None => match uv.already_closed_value() {
                                LuaValue::LuaFn(c) => {
                                    *reg_mut(base_ptr, a) = LuaValue::LuaFn(c);
                                    Some(c)
                                }
                                other => {
                                    *reg_mut(base_ptr, a) = other;
                                    None
                                }
                            },
                            Some((thread_id, idx)) if thread_id == state.cached_thread_id => {
                                match &state.stack[idx.0 as usize].val {
                                    LuaValue::LuaFn(c) => {
                                        let c = *c;
                                        *reg_mut(base_ptr, a) = LuaValue::LuaFn(c);
                                        Some(c)
                                    }
                                    other => {
                                        *reg_mut(base_ptr, a) = other.load();
                                        None
                                    }
                                }
                            }
                            Some(_) => {
                                let v = state.upvalue_get(&cl, b);
                                refresh_base_ptr!();
                                *reg_mut(base_ptr, a) = v;
                                if let LuaValue::LuaFn(c) = v {
                                    Some(c)
                                } else {
                                    None
                                }
                            }
                        };
                        let i2 = pc_read(pc);
                        pc = pc.wrapping_add(1);
                        let b2 = i2.arg_b();
                        let imm = i2.arg_s_c() as i64;
                        let arg_ok = match reg_ref(base_ptr, b2) {
                            LuaValue::Int(iv1) => {
                                *reg_mut(base_ptr, a + 1) = LuaValue::Int(intop_add(*iv1, imm));
                                true
                            }
                            LuaValue::Float(nb) => {
                                *reg_mut(base_ptr, a + 1) = LuaValue::Float(*nb + imm as f64);
                                true
                            }
                            _ => false,
                        };
                        if arg_ok {
                            pc = pc.wrapping_add(1);
                            if let Some(callee_cl) = callee_lua {
                                let i3 = pc_read(pc);
                                pc = pc.wrapping_add(1);
                                break 'call_handoff (
                                    callee_cl,
                                    base + a,
                                    2,
                                    i3.arg_c() as i32 - 1,
                                );
                            }
                        }
                    }
                    crate::verify::QOP_GETUPVAL_ADDI_SETUPVAL if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b() as usize;
                        let uv = cl.upval(b);
                        let i2 = pc_read(pc);
                        let imm = i2.arg_s_c() as i64;
                        match uv.try_open_payload() {
                            None => {
                                if let LuaValue::Int(iv1) = uv.already_closed_value() {
                                    let next = LuaValue::Int(intop_add(iv1, imm));
                                    uv.set_already_closed_value(next);
                                    *reg_mut(base_ptr, a) = next;
                                    pc = pc.wrapping_add(3);
                                    continue 'dispatch;
                                }
                            }
                            Some((tid, idx)) if tid == state.cached_thread_id => {
                                if let LuaValue::Int(iv1) = state.stack[idx.0 as usize].val {
                                    let next = LuaValue::Int(intop_add(iv1, imm));
                                    state.stack[idx.0 as usize].val = next;
                                    *reg_mut(base_ptr, a) = next;
                                    pc = pc.wrapping_add(3);
                                    continue 'dispatch;
                                }
                            }
                            _ => {}
                        }
                        let v = state.upvalue_get(&cl, b);
                        refresh_base_ptr!();
                        *reg_mut(base_ptr, a) = v;
                    }
                    crate::verify::QOP_GETUPVAL_RET1 if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b() as usize;
                        let uv = cl.upval(b);
                        let frame = &state.call_info[ci.as_usize()];
                        if frame.nresults == 1
                            && (frame.callstatus & crate::state::CIST_FRESH) == 0
                        {
                            let prev = frame
                                .previous
                                .expect("GETUPVAL_RET1: returning frame has no previous CallInfo");
                            if !uv.is_open() {
                                let v = uv.already_closed_value().load();
                                *reg_mut(base_ptr.wrapping_sub(1), 0) = v;
                            } else {
                                let v = state.upvalue_get(&cl, b);
                                refresh_base_ptr!();
                                *reg_mut(base_ptr.wrapping_sub(1), 0) = v;
                            }
                            state.ci = prev;
                            state.top = base;
                            break 'ret_handoff prev;
                        }
                        let v = state.upvalue_get(&cl, b);
                        refresh_base_ptr!();
                        *reg_mut(base_ptr, a) = v;
                    }
                    crate::verify::QOP_GETFIELD_RET1 if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let key = k_read(k_ptr, i.arg_c() as usize);
                        let frame = &state.call_info[ci.as_usize()];
                        let nres = frame.nresults as i32;
                        let is_fresh = (frame.callstatus & crate::state::CIST_FRESH) != 0;
                        if let (LuaValue::Table(tbl), LuaValue::Str(ks)) =
                            (reg_ref(base_ptr, b), key)
                        {
                            let tbl = *tbl;
                            let ks = *ks;
                            if !is_fresh && nres == 1 {
                                let prev = frame.previous.expect(
                                    "GETFIELD_RET1: returning frame has no previous CallInfo",
                                );
                                if tbl.try_get_short_str_into(
                                    &ks,
                                    reg_mut(base_ptr.wrapping_sub(1), 0),
                                ) {
                                    state.ci = prev;
                                    state.top = base;
                                    break 'ret_handoff prev;
                                }
                            } else if !is_fresh && nres == 0 {
                                let prev = frame.previous.expect(
                                    "GETFIELD_RET1: returning frame has no previous CallInfo",
                                );
                                if tbl.try_get_short_str_into(&ks, reg_mut(base_ptr, a)) {
                                    state.ci = prev;
                                    state.top = base - 1;
                                    break 'ret_handoff prev;
                                }
                            } else if tbl.try_get_short_str_into(&ks, reg_mut(base_ptr, a)) {
                                continue 'dispatch;
                            }
                        }
                        let pc_idx = pc_to_idx(pc, code_base!());
                        get_field_miss(state, ci, pc_idx, base + b, key.load(), base + a)?;
                        reload_base!();
                    }
                    crate::verify::QOP_ADD_RET1 if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        let res = match (reg_ref(base_ptr, b), reg_ref(base_ptr, c)) {
                            (LuaValue::Int(i1), LuaValue::Int(i2)) => {
                                Some(LuaValue::Int(intop_add(*i1, *i2)))
                            }
                            (LuaValue::Float(f1), LuaValue::Float(f2)) => {
                                Some(LuaValue::Float(*f1 + *f2))
                            }
                            (v1, v2) => {
                                if let (Some(n1), Some(n2)) =
                                    (number_value_ref(v1), number_value_ref(v2))
                                {
                                    Some(LuaValue::Float(n1 + n2))
                                } else {
                                    None
                                }
                            }
                        };
                        if let Some(val) = res {
                            let frame = &state.call_info[ci.as_usize()];
                            if frame.nresults == 1
                                && (frame.callstatus & crate::state::CIST_FRESH) == 0
                            {
                                let prev = frame
                                    .previous
                                    .expect("ADD_RET1: returning frame has no previous CallInfo");
                                *reg_mut(base_ptr.wrapping_sub(1), 0) = val;
                                state.ci = prev;
                                state.top = base;
                                break 'ret_handoff prev;
                            }
                            *reg_mut(base_ptr, a) = val;
                            pc = pc.wrapping_add(1);
                        }
                    }
                    crate::verify::QOP_ADDI_JMP if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let imm = i.arg_s_c() as i64;
                        match *reg_ref(base_ptr, b) {
                            LuaValue::Int(iv1) => {
                                *reg_mut(base_ptr, a) = LuaValue::Int(intop_add(iv1, imm));
                                let jmp = pc_read(pc.wrapping_add(1));
                                pc = pc.wrapping_offset(jmp.arg_s_j() as isize + 2);
                            }
                            LuaValue::Float(nb) => {
                                *reg_mut(base_ptr, a) = LuaValue::Float(nb + imm as f64);
                                let jmp = pc_read(pc.wrapping_add(1));
                                pc = pc.wrapping_offset(jmp.arg_s_j() as isize + 2);
                            }
                            _ => {}
                        }
                    }
                    crate::verify::QOP_SELF_CALL
                    | crate::verify::QOP_SELF_LOADI_CALL
                    | crate::verify::QOP_SELF_MOVE_CALL
                    | crate::verify::QOP_SELF_MOVE2_CALL
                        if !HOOKED =>
                    {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let hit = if let (LuaValue::Table(tbl), LuaValue::Str(ks)) =
                            (reg_ref(base_ptr, b), k_read(k_ptr, i.arg_c() as usize))
                        {
                            let tbl = *tbl;
                            let ks = *ks;
                            *reg_mut(base_ptr, a + 1) = LuaValue::Table(tbl);
                            if tbl.try_get_short_str_into(&ks, reg_mut(base_ptr, a)) {
                                true
                            } else if let (Some(mt), Some(idx_name)) =
                                (tbl.metatable(), state.cached_tm_index)
                            {
                                if mt.is_index_self() {
                                    mt.try_get_short_str_into(&ks, reg_mut(base_ptr, a))
                                } else if let LuaValue::Table(idx_tbl) = mt.get_short_str(&idx_name)
                                {
                                    if GcRef::ptr_eq(&idx_tbl, &mt) {
                                        mt.set_index_self();
                                    }
                                    if idx_tbl.try_get_short_str_into(&ks, reg_mut(base_ptr, a)) {
                                        true
                                    } else if let Some(mt2) = idx_tbl.metatable() {
                                        fast_get_short_str_mt(
                                            idx_name,
                                            idx_tbl,
                                            mt2,
                                            &ks,
                                            reg_mut(base_ptr, a),
                                        )
                                        .is_none()
                                    } else {
                                        false
                                    }
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            let rb_v = reg_ref(base_ptr, b).load();
                            *reg_mut(base_ptr, a + 1) = rb_v;
                            false
                        };
                        if hit {
                            if let LuaValue::LuaFn(callee_cl) = reg_ref(base_ptr, a) {
                                let callee_cl = *callee_cl;
                                if raw_op == crate::verify::QOP_SELF_CALL {
                                    let i2 = pc_read(pc);
                                    pc = pc.wrapping_add(1);
                                    break 'call_handoff (
                                        callee_cl,
                                        base + a,
                                        2,
                                        i2.arg_c() as i32 - 1,
                                    );
                                } else if raw_op == crate::verify::QOP_SELF_LOADI_CALL {
                                    let i2 = pc_read(pc);
                                    *reg_mut(base_ptr, a + 2) = LuaValue::Int(i2.arg_s_bx() as i64);
                                    let i3 = pc_read(pc.wrapping_add(1));
                                    pc = pc.wrapping_add(2);
                                    break 'call_handoff (
                                        callee_cl,
                                        base + a,
                                        3,
                                        i3.arg_c() as i32 - 1,
                                    );
                                } else if raw_op == crate::verify::QOP_SELF_MOVE_CALL {
                                    let i2 = pc_read(pc);
                                    let v1 = reg_ref(base_ptr, i2.arg_b()).load();
                                    *reg_mut(base_ptr, a + 2) = v1;
                                    let i3 = pc_read(pc.wrapping_add(1));
                                    pc = pc.wrapping_add(2);
                                    break 'call_handoff (
                                        callee_cl,
                                        base + a,
                                        3,
                                        i3.arg_c() as i32 - 1,
                                    );
                                } else {
                                    let i2 = pc_read(pc);
                                    let v1 = reg_ref(base_ptr, i2.arg_b()).load();
                                    *reg_mut(base_ptr, a + 2) = v1;
                                    let i3 = pc_read(pc.wrapping_add(1));
                                    let v2 = reg_ref(base_ptr, i3.arg_b()).load();
                                    *reg_mut(base_ptr, a + 3) = v2;
                                    let i4 = pc_read(pc.wrapping_add(2));
                                    pc = pc.wrapping_add(3);
                                    break 'call_handoff (
                                        callee_cl,
                                        base + a,
                                        4,
                                        i4.arg_c() as i32 - 1,
                                    );
                                }
                            }
                        } else {
                            let rb_v = reg_ref(base_ptr, a + 1).load();
                            let key = k_read(k_ptr, i.arg_c() as usize).load();
                            let pc_idx = pc_to_idx(pc, code_base!());
                            self_miss(state, ci, pc_idx, base + b, rb_v, key, base + a)?;
                            reload_base!();
                        }
                    }
                    crate::verify::QOP_GETUPVAL_MOVE2_CALL if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b() as usize;
                        let uv = cl.upval(b);
                        let callee = match uv.try_open_payload() {
                            None => match uv.already_closed_value() {
                                LuaValue::LuaFn(c) => {
                                    *reg_mut(base_ptr, a) = LuaValue::LuaFn(c);
                                    Some(c)
                                }
                                other => {
                                    *reg_mut(base_ptr, a) = other;
                                    None
                                }
                            },
                            Some((tid, idx)) if tid == state.cached_thread_id => {
                                match &state.stack[idx.0 as usize].val {
                                    LuaValue::LuaFn(c) => {
                                        let c = *c;
                                        *reg_mut(base_ptr, a) = LuaValue::LuaFn(c);
                                        Some(c)
                                    }
                                    other => {
                                        *reg_mut(base_ptr, a) = other.load();
                                        None
                                    }
                                }
                            }
                            Some(_) => {
                                let v = state.upvalue_get(&cl, b);
                                refresh_base_ptr!();
                                *reg_mut(base_ptr, a) = v;
                                if let LuaValue::LuaFn(c) = v {
                                    Some(c)
                                } else {
                                    None
                                }
                            }
                        };
                        if let Some(callee_cl) = callee {
                            let i1 = pc_read(pc);
                            let v1 = reg_ref(base_ptr, i1.arg_b()).load();
                            *reg_mut(base_ptr, a + 1) = v1;
                            let i2 = pc_read(pc.wrapping_add(1));
                            let v2 = reg_ref(base_ptr, i2.arg_b()).load();
                            *reg_mut(base_ptr, a + 2) = v2;
                            let i3 = pc_read(pc.wrapping_add(2));
                            pc = pc.wrapping_add(3);
                            break 'call_handoff (
                                callee_cl,
                                base + a,
                                3,
                                i3.arg_c() as i32 - 1,
                            );
                        }
                    }
                    crate::verify::QOP_INCR_FIELD if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let key = k_read(k_ptr, i.arg_c() as usize);
                        let imm = pc_read(pc).arg_s_c() as i64;
                        let hit = if let (LuaValue::Table(tbl), LuaValue::Str(ks)) =
                            (reg_ref(base_ptr, b), key)
                        {
                            let tbl = *tbl;
                            let ks = *ks;
                            if let Some(next) = tbl.try_add_int_short_str(&ks, imm) {
                                *reg_mut(base_ptr, a) = LuaValue::Int(next);
                                pc = pc.wrapping_add(3);
                                true
                            } else {
                                tbl.try_get_short_str_into(&ks, reg_mut(base_ptr, a))
                            }
                        } else {
                            false
                        };
                        if !hit {
                            let pc_idx = pc_to_idx(pc, code_base!());
                            get_field_miss(state, ci, pc_idx, base + b, key.load(), base + a)?;
                            reload_base!();
                        }
                    }
                    crate::verify::QOP_ADD_FF if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        if let (LuaValue::Float(f1), LuaValue::Float(f2)) =
                            (reg_ref(base_ptr, b), reg_ref(base_ptr, c))
                        {
                            *reg_mut(base_ptr, a) = LuaValue::Float(*f1 + *f2);
                            pc = pc.wrapping_add(1);
                        } else if arith_ff_fallback(
                            state,
                            base + a,
                            *reg_ref(base_ptr, b),
                            *reg_ref(base_ptr, c),
                            0,
                        ) {
                            pc = pc.wrapping_add(1);
                        }
                    }
                    crate::verify::QOP_SUB_FF if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        if let (LuaValue::Float(f1), LuaValue::Float(f2)) =
                            (reg_ref(base_ptr, b), reg_ref(base_ptr, c))
                        {
                            *reg_mut(base_ptr, a) = LuaValue::Float(*f1 - *f2);
                            pc = pc.wrapping_add(1);
                        } else if arith_ff_fallback(
                            state,
                            base + a,
                            *reg_ref(base_ptr, b),
                            *reg_ref(base_ptr, c),
                            1,
                        ) {
                            pc = pc.wrapping_add(1);
                        }
                    }
                    crate::verify::QOP_MUL_FF if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        if let (LuaValue::Float(f1), LuaValue::Float(f2)) =
                            (reg_ref(base_ptr, b), reg_ref(base_ptr, c))
                        {
                            *reg_mut(base_ptr, a) = LuaValue::Float(*f1 * *f2);
                            pc = pc.wrapping_add(1);
                        } else if arith_ff_fallback(
                            state,
                            base + a,
                            *reg_ref(base_ptr, b),
                            *reg_ref(base_ptr, c),
                            2,
                        ) {
                            pc = pc.wrapping_add(1);
                        }
                    }
                    crate::verify::QOP_MULK_FF if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let kv = k_read(k_ptr, i.arg_c() as usize);
                        if let (LuaValue::Float(f1), LuaValue::Float(f2)) =
                            (reg_ref(base_ptr, b), kv)
                        {
                            *reg_mut(base_ptr, a) = LuaValue::Float(*f1 * *f2);
                            pc = pc.wrapping_add(1);
                        } else if arith_ff_fallback(state, base + a, *reg_ref(base_ptr, b), *kv, 2)
                        {
                            pc = pc.wrapping_add(1);
                        }
                    }
                    crate::verify::QOP_MUL_ADD_FF | crate::verify::QOP_MUL_SUB_FF if !HOOKED => {
                        let a = i.arg_a();
                        let b = i.arg_b();
                        let c = i.arg_c();
                        if let (LuaValue::Float(f1), LuaValue::Float(f2)) =
                            (reg_ref(base_ptr, b), reg_ref(base_ptr, c))
                        {
                            *reg_mut(base_ptr, a) = LuaValue::Float(*f1 * *f2);
                            let i2 = pc_read(pc.wrapping_add(1));
                            let b2 = i2.arg_b();
                            let c2 = i2.arg_c();
                            if let (LuaValue::Float(g1), LuaValue::Float(g2)) =
                                (reg_ref(base_ptr, b2), reg_ref(base_ptr, c2))
                            {
                                let res = if raw_op == crate::verify::QOP_MUL_ADD_FF {
                                    *g1 + *g2
                                } else {
                                    *g1 - *g2
                                };
                                *reg_mut(base_ptr, i2.arg_a()) = LuaValue::Float(res);
                                pc = pc.wrapping_add(3);
                                continue 'dispatch;
                            }
                            pc = pc.wrapping_add(1);
                        } else if arith_ff_fallback(
                            state,
                            base + a,
                            *reg_ref(base_ptr, b),
                            *reg_ref(base_ptr, c),
                            2,
                        ) {
                            pc = pc.wrapping_add(1);
                        }
                    }
                    _ => invalid_opcode(raw_op),
                } // end match opcode
                continue 'dispatch;
                        }; // end 'forloop_handoff
                        let fa = fl_inst.arg_a();
                        let window = reg_window4(base_ptr, fa);
                        if let LuaValue::Int(step) = window[2].val {
                            if let LuaValue::Int(ref mut count_ref) = window[1].val {
                                let count = *count_ref as u64;
                                if count > 0 {
                                    *count_ref = (count - 1) as i64;
                                    let new_idx =
                                        if let LuaValue::Int(ref mut idx_ref) = window[0].val {
                                            let next = intop_add(*idx_ref, step);
                                            *idx_ref = next;
                                            next
                                        } else {
                                            window[0].val = LuaValue::Int(step);
                                            step
                                        };
                                    window[3].val = LuaValue::Int(new_idx);
                                    pc = pc.wrapping_sub(fl_inst.arg_bx() as usize);
                                }
                            }
                        } else {
                            if float_for_loop(state, base + fa) {
                                pc = pc.wrapping_sub(fl_inst.arg_bx() as usize);
                            }
                            reload_base!();
                        }
                        continue 'dispatch;
                    }; // end 'ret_handoff
                    let prev_frame = &state.call_info[ret_prev.as_usize()];
                    let caller_func = prev_frame.func;
                    let caller_pc = prev_frame.saved_pc() as usize;
                    if let LuaValue::LuaFn(caller_cl) =
                        state.stack[caller_func.0 as usize].val
                    {
                        debug_assert!(caller_cl.proto.is_verified_for(mode_bit));
                        debug_assert!(caller_pc < caller_cl.proto.code.len());
                        ci = ret_prev;
                        cl = caller_cl;
                        base = caller_func + 1;
                        refresh_base_ptr!();
                        pc = code_base!().wrapping_add(caller_pc);
                        k_ptr = cl.proto.k.as_ptr();
                        continue 'dispatch;
                    }
                    ci = ret_prev;
                    continue 'returning;
                }; // end 'call_handoff
                let pc_idx = pc_to_idx(pc, code_base!());
                state.set_ci_savedpc(ci, pc_idx as u32);
                if call_b != 0 {
                    let new_top = call_ra + call_b;
                    debug_assert!((new_top.0 as usize) <= state.stack.len());
                    state.set_top_idx(new_top);
                }
                if !call_cl.proto.is_verified_for(mode_bit) {
                    crate::verify::verify_proto(&call_cl.proto, state.vm_flags)?;
                }
                let nfixparams = call_cl.proto.numparams as i32;
                let fsize = call_cl.proto.maxstacksize as i32;
                let narg = if call_b != 0 {
                    call_b - 1
                } else {
                    (state.top.0 as i32 - call_ra.0 as i32) - 1
                };
                state.check_stack(fsize)?;
                if state.gc_check_needed {
                    state.gc_check_step();
                }
                let new_ci = crate::do_::prep_call_info(
                    state,
                    call_ra,
                    call_nresults,
                    0,
                    call_ra + 1 + fsize,
                    0,
                );
                if narg < nfixparams {
                    crate::do_::fill_missing_params(state, narg, nfixparams);
                }
                ci = new_ci;
                cl = call_cl;
                base = call_ra + 1;
                refresh_base_ptr!();
                pc = code_base!();
                k_ptr = cl.proto.k.as_ptr();
            } // end 'dispatch loop

            // ── ret: label ──────────────────────────────────────────────────
            if state.ci_is_fresh(ci) {
                return Ok(());
            } else {
                ci = state
                    .ci_previous(ci)
                    .expect("ci_previous: not fresh frame must have previous");
                if !HOOKED && state.hookmask != 0 {
                    return execute_hooked(state, ci);
                }
                continue 'returning;
            }
        } // end 'returning loop
    } // end 'startfunc loop
}

// ─── Local opcode dispatch helpers ───────────────────────────────────────────

#[cold]
#[inline(never)]
fn get_table_non_int(tbl_v: &LuaValue, key_v: &LuaValue, dst: &mut LuaValue) -> bool {
    if let LuaValue::Table(tbl) = *tbl_v {
        match key_v {
            LuaValue::Str(s) => tbl.try_get_short_str_into(s, dst),
            other => {
                let v = tbl.get(other);
                if !matches!(v, LuaValue::Nil) || !tbl.has_metatable() {
                    *dst = v;
                    true
                } else {
                    false
                }
            }
        }
    } else {
        false
    }
}

#[inline(never)]
fn tailcall_lua_fast(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    a: i32,
    b: i32,
    callee_cl: GcRef<lua_types::closure::LuaLClosure>,
    mode_bit: u8,
) -> Option<GcRef<lua_types::closure::LuaLClosure>> {
    if state.gc_check_needed {
        return None;
    }
    let src_start = (base + a).0 as usize;
    let b = if b != 0 {
        b
    } else {
        state.top.0 as i32 - src_start as i32
    };
    if b <= 0 {
        return None;
    }
    let fsize = callee_cl.proto.maxstacksize as usize;
    let narg = b - 1;
    let new_ci_top = base + (fsize as i32);
    if callee_cl.proto.is_vararg
        || !callee_cl.proto.is_verified_for(mode_bit)
        || narg < callee_cl.proto.numparams as i32
        || (base.0 as usize) + fsize > state.stack.len()
    {
        return None;
    }
    let old_ci_top = state.call_info[ci.as_usize()].top;
    let dst_start = (base.0 - 1) as usize;
    let count = b as usize;
    let delta = src_start - dst_start;
    let slice = &mut state.stack[dst_start..src_start + count];
    for k in 0..count {
        let v = slice[delta + k].val.load();
        slice[k].val = v;
    }
    let live_top = base + narg;
    state.set_top_idx(live_top);
    if new_ci_top.0 > old_ci_top.0 {
        state.clear_stack_range(live_top, new_ci_top);
    }
    let frame = &mut state.call_info[ci.as_usize()];
    frame.top = new_ci_top;
    frame.set_saved_pc(0);
    if (frame.callstatus & crate::state::CIST_TAIL) == 0 {
        frame.callstatus |= crate::state::CIST_TAIL;
    }
    if (state.vm_flags & VM_FLAG_LEGACY_FOR) != 0 {
        state.note_lua_tailcall(ci);
    }
    Some(callee_cl)
}

enum TailcallC {
    ReturnTo(CallInfoIdx),
    Done,
    Fallback,
}

#[inline(never)]
fn tailcall_c_fast(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    a: i32,
    b: i32,
    f: lua_types::closure::LuaCFnPtr,
    pc_idx: u32,
) -> Result<TailcallC, LuaError> {
    if state.gc_check_needed {
        return Ok(TailcallC::Fallback);
    }
    let src_start = (base + a).0 as usize;
    let b = if b != 0 {
        b
    } else {
        state.top.0 as i32 - src_start as i32
    };
    if b <= 0 {
        return Ok(TailcallC::Fallback);
    }
    let Some(cfunc) = state.resolve_bare_c_fn(f) else {
        return Ok(TailcallC::Fallback);
    };
    let new_top_u = src_start + b as usize;
    let c_top_u = new_top_u + crate::state::LUA_MINSTACK;
    if c_top_u > state.stack_last.0 as usize {
        return Ok(TailcallC::Fallback);
    }
    let Some(c_ci) = state.call_info[ci.as_usize()].next else {
        return Ok(TailcallC::Fallback);
    };
    state.call_info[ci.as_usize()].set_saved_pc(pc_idx);
    state.top = StackIdx(new_top_u as u32);
    {
        let c_frame = &mut state.call_info[c_ci.as_usize()];
        c_frame.tailcalls = 0;
        c_frame.func = StackIdx(src_start as u32);
        c_frame.nresults = -1;
        c_frame.callstatus = crate::state::CIST_C;
        c_frame.call_metamethods = 0;
        c_frame.top = StackIdx(c_top_u as u32);
        c_frame.u.k = None;
    }
    state.ci = c_ci;
    let n = cfunc(state)?;
    if state.hookmask == 0 {
        let frame = &state.call_info[ci.as_usize()];
        let wanted = frame.nresults as i32;
        let is_fresh = (frame.callstatus & crate::state::CIST_FRESH) != 0;
        if !is_fresh && n == 1 && wanted == 1 {
            let prev = frame
                .previous
                .expect("TAILCALL LightCFn: returning frame has no previous CallInfo");
            let v = state.stack[state.top.0 as usize - 1].val.load();
            state.stack[base.0 as usize - 1].val = v;
            state.ci = prev;
            state.top = base;
            return Ok(TailcallC::ReturnTo(prev));
        }
    }
    state.ci = ci;
    state.poscall(ci, n as u32)?;
    if state.hookmask != 0 {
        state.refresh_vm_trap(ci);
    }
    Ok(TailcallC::Done)
}

#[cold]
#[inline(never)]
fn quicken_float_arith(
    proto: &GcRef<lua_types::proto::LuaProto>,
    pc_idx: usize,
    mode_bit: u8,
) {
    let Some(cells) = proto.exec_code_cells(mode_bit) else {
        return;
    };
    let inst = cells[pc_idx].get();
    let op = inst.raw() & 0x7F;
    match op {
        raw_op::ADD => {
            cells[pc_idx].set(Instruction::new(
                (inst.raw() & !0x7F) | crate::verify::QOP_ADD_FF,
            ));
        }
        raw_op::SUB => {
            cells[pc_idx].set(Instruction::new(
                (inst.raw() & !0x7F) | crate::verify::QOP_SUB_FF,
            ));
        }
        raw_op::MULK => {
            cells[pc_idx].set(Instruction::new(
                (inst.raw() & !0x7F) | crate::verify::QOP_MULK_FF,
            ));
        }
        raw_op::MUL => {
            let cleared = inst.raw() & !(0x7F | (1 << 15));
            if inst.test_k() && pc_idx + 2 < cells.len() {
                let i2 = cells[pc_idx + 2].get();
                let op2 = i2.raw() & 0x7F;
                if op2 == raw_op::ADD || op2 == crate::verify::QOP_ADD_FF {
                    cells[pc_idx]
                        .set(Instruction::new(cleared | crate::verify::QOP_MUL_ADD_FF));
                    cells[pc_idx + 2].set(Instruction::new(
                        (i2.raw() & !0x7F) | crate::verify::QOP_ADD_FF,
                    ));
                    return;
                }
                if op2 == raw_op::SUB || op2 == crate::verify::QOP_SUB_FF {
                    cells[pc_idx]
                        .set(Instruction::new(cleared | crate::verify::QOP_MUL_SUB_FF));
                    cells[pc_idx + 2].set(Instruction::new(
                        (i2.raw() & !0x7F) | crate::verify::QOP_SUB_FF,
                    ));
                    return;
                }
            }
            cells[pc_idx].set(Instruction::new(cleared | crate::verify::QOP_MUL_FF));
        }
        _ => {}
    }
}

#[cold]
#[inline(never)]
fn arith_ff_fallback(
    state: &mut LuaState,
    ra: StackIdx,
    v1: LuaValue,
    v2: LuaValue,
    kind: u8,
) -> bool {
    match (&v1, &v2) {
        (LuaValue::Int(i1), LuaValue::Int(i2)) => {
            let res = match kind {
                0 => intop_add(*i1, *i2),
                1 => intop_sub(*i1, *i2),
                _ => intop_mul(*i1, *i2),
            };
            state.set_at(ra, LuaValue::Int(res));
            true
        }
        _ => {
            if let (Some(n1), Some(n2)) = (number_value_ref(&v1), number_value_ref(&v2)) {
                let res = match kind {
                    0 => n1 + n2,
                    1 => n1 - n2,
                    _ => n1 * n2,
                };
                state.set_at(ra, LuaValue::Float(res));
                true
            } else {
                false
            }
        }
    }
}

#[inline(always)]
fn number_value_ref(v: &LuaValue) -> Option<f64> {
    match v {
        LuaValue::Float(f) => Some(*f),
        LuaValue::Int(i) => Some(*i as f64),
        _ => None,
    }
}

/// Increments `pc` on success (the `pc++` in the C macros).
#[allow(dead_code)]
#[inline]
fn arith_op_aux_rr(
    state: &mut LuaState,
    ra: StackIdx,
    v1: &LuaValue,
    v2: &LuaValue,
    pc: &mut usize,
    iop: fn(i64, i64) -> i64,
    fop: fn(f64, f64) -> f64,
) {
    if let (LuaValue::Int(i1), LuaValue::Int(i2)) = (v1, v2) {
        *pc += 1;
        state.set_at(ra, LuaValue::Int(iop(*i1, *i2)));
    } else {
        arith_float_aux(state, ra, v1, v2, pc, fop);
    }
}

#[allow(dead_code)]
#[inline]
fn arith_float_aux(
    state: &mut LuaState,
    ra: StackIdx,
    v1: &LuaValue,
    v2: &LuaValue,
    pc: &mut usize,
    fop: fn(f64, f64) -> f64,
) {
    let n1 = match v1 {
        LuaValue::Float(f) => Some(*f),
        LuaValue::Int(i) => Some(*i as f64),
        _ => None,
    };
    let n2 = match v2 {
        LuaValue::Float(f) => Some(*f),
        LuaValue::Int(i) => Some(*i as f64),
        _ => None,
    };
    if let (Some(n1), Some(n2)) = (n1, n2) {
        *pc += 1;
        state.set_at(ra, LuaValue::Float(fop(n1, n2)));
    }
}

#[allow(dead_code)]
#[inline]
fn arith_op_checked(
    state: &mut LuaState,
    ra: StackIdx,
    v1: &LuaValue,
    v2: &LuaValue,
    pc: &mut usize,
    iop: fn(i64, i64) -> Result<i64, LuaError>,
    fop: fn(f64, f64) -> f64,
) -> Result<(), LuaError> {
    if let (LuaValue::Int(i1), LuaValue::Int(i2)) = (v1, v2) {
        *pc += 1;
        let result = iop(*i1, *i2).map_err(|e| match e {
            LuaError::Runtime(LuaValue::Str(s)) => {
                crate::debug::prefixed_runtime_pub(state, s.as_bytes().to_vec())
            }
            LuaError::RuntimeMsg(b) => crate::debug::prefixed_runtime_pub(state, b.into_vec()),
            other => other,
        })?;
        state.set_at(ra, LuaValue::Int(result));
    } else {
        arith_float_aux(state, ra, v1, v2, pc, fop);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_pow_vals(v1: &LuaValue, v2: &LuaValue, dst: &mut LuaValue) -> bool {
    if let (Some(n1), Some(n2)) = (number_value_ref(v1), number_value_ref(v2)) {
        let r = if n2 == 2.0 { n1 * n1 } else { n1.powf(n2) };
        *dst = LuaValue::Float(r);
        true
    } else {
        false
    }
}

#[cold]
#[inline(never)]
fn exec_unary_tm_slow(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc_idx: usize,
    ra: StackIdx,
    rb_idx: StackIdx,
    tm: TagMethod,
) -> Result<(), LuaError> {
    let rb_v = state.get_at(rb_idx);
    state.set_ci_savedpc(ci, pc_idx as u32);
    state.set_top(state.ci_top(ci));
    state.try_bin_tm(&rb_v, Some(rb_idx), &rb_v, Some(rb_idx), ra, tm)?;
    if state.hookmask != 0 {
        state.refresh_vm_trap(ci);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_bnot(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    i: Instruction,
    pc_idx: usize,
) -> Result<(), LuaError> {
    let ra = base + i.arg_a();
    let rb_idx = base + i.arg_b();
    let rb_v = state.get_at(rb_idx);
    if let Some(ib) = to_integer_ns(&rb_v, F2Imod::Eq) {
        state.set_at(ra, LuaValue::Int(!ib));
        return Ok(());
    }
    exec_unary_tm_slow(state, ci, pc_idx, ra, rb_idx, TagMethod::Bnot)
}

#[cold]
#[inline(never)]
fn exec_tbc(
    state: &mut LuaState,
    ci: CallInfoIdx,
    ra: StackIdx,
    pc_idx: usize,
) -> Result<(), LuaError> {
    state.set_ci_savedpc(ci, pc_idx as u32);
    state.set_top(state.ci_top(ci));
    state.new_tbc_upval(ra)
}

#[cold]
#[inline(never)]
fn exec_vararg(
    state: &mut LuaState,
    ci: CallInfoIdx,
    ra: StackIdx,
    n: i32,
    pc_idx: usize,
) -> Result<(), LuaError> {
    state.set_ci_savedpc(ci, pc_idx as u32);
    state.set_top(state.ci_top(ci));
    state.get_varargs(ci, ra, n)?;
    if state.hookmask != 0 {
        state.refresh_vm_trap(ci);
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn exec_varargprep(
    state: &mut LuaState,
    ci: CallInfoIdx,
    nparams: i32,
    cl: &GcRef<lua_types::closure::LuaLClosure>,
    pc_idx: usize,
) -> Result<(), LuaError> {
    state.set_ci_savedpc(ci, pc_idx as u32);
    state.adjust_varargs(ci, nparams, cl)?;
    if state.hookmask != 0 {
        state.refresh_vm_trap(ci);
        if state.vm_trap {
            state.hook_call(ci)?;
            state.set_oldpc(1);
        }
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn bitwise_op_k(
    state: &mut LuaState,
    ra: StackIdx,
    v1: &LuaValue,
    v2: &LuaValue, // must be integer (K constant)
    pc: &mut usize,
    op: fn(i64, i64) -> i64,
) {
    let i2 = match v2 {
        LuaValue::Int(i) => *i,
        _ => return,
    };
    if let Some(i1) = to_integer_ns(v1, F2Imod::Eq) {
        *pc += 1;
        state.set_at(ra, LuaValue::Int(op(i1, i2)));
    }
}

#[cold]
#[inline(never)]
fn bitwise_op_rr(
    state: &mut LuaState,
    ra: StackIdx,
    v1: &LuaValue,
    v2: &LuaValue,
    pc: &mut usize,
    op: fn(i64, i64) -> i64,
) {
    if let (Some(i1), Some(i2)) = (to_integer_ns(v1, F2Imod::Eq), to_integer_ns(v2, F2Imod::Eq)) {
        *pc += 1;
        state.set_at(ra, LuaValue::Int(op(i1, i2)));
    }
}

/// `right = true` negates `y` for right-shift semantics.
#[cold]
#[inline(never)]
fn bitwise_shift_rr(
    state: &mut LuaState,
    ra: StackIdx,
    v1: &LuaValue,
    v2: &LuaValue,
    pc: &mut usize,
    right: bool,
) {
    if let (Some(i1), Some(i2)) = (to_integer_ns(v1, F2Imod::Eq), to_integer_ns(v2, F2Imod::Eq)) {
        let y = if right { intop_sub(0, i2) } else { i2 };
        *pc += 1;
        state.set_at(ra, LuaValue::Int(shiftl(i1, y)));
    }
}

/// Cold half of C's `op_orderI` macro: only reached when the operand is not a
/// plain integer/float and a metamethod lookup may be needed.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn order_imm_slow(
    state: &mut LuaState,
    ra: StackIdx,
    pc: u32,
    ci: CallInfoIdx,
    i: Instruction,
    im: i64,
    inv: bool,
    tm: TagMethod,
) -> Result<bool, LuaError> {
    let ra_v = state.get_at(ra);
    let isf = i.arg_c() != 0;
    state.set_ci_savedpc(ci, pc);
    state.set_top(state.ci_top(ci));
    let r = state.call_order_i_tm(&ra_v, im, inv, isf, tm)?;
    if state.hookmask != 0 { state.refresh_vm_trap(ci); }
    Ok(r)
}


#[cold]
#[inline(never)]
fn return0_hook(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    i: Instruction,
    pc: u32,
) -> Result<(), LuaError> {
    let ra = base + i.arg_a();
    state.set_top(ra);
    state.set_ci_savedpc(ci, pc);
    state.poscall(ci, 0)?;
    state.vm_trap = true;
    Ok(())
}

#[cold]
#[inline(never)]
fn return1_hook(
    state: &mut LuaState,
    ci: CallInfoIdx,
    base: StackIdx,
    i: Instruction,
    pc: u32,
) -> Result<(), LuaError> {
    let ra = base + i.arg_a();
    state.set_top(ra + 1);
    state.set_ci_savedpc(ci, pc);
    state.poscall(ci, 1)?;
    state.vm_trap = true;
    Ok(())
}

/// Walk pure-table `__index` chains for a short-string key without touching
/// savedpc, stack top, or hooks. Writes the resolved value (or `Nil`) to `out`
/// and returns `None` on completion, or returns `Some((cur_tbl, is_first))`
/// when a non-table `__index` handler or a deep/cyclic chain needs [`finish_get`].
#[inline]
fn fast_get_short_str_mt(
    idx_name: GcRef<lua_types::string::LuaString>,
    mut tbl: GcRef<lua_types::table::LuaTable>,
    mut mt: GcRef<lua_types::table::LuaTable>,
    ks: &GcRef<lua_types::string::LuaString>,
    out: &mut LuaValue,
) -> Option<(GcRef<lua_types::table::LuaTable>, bool)> {
    let mut first = true;
    for _ in 0..16 {
        let idx_tbl_opt = if mt.is_index_self() {
            Some(mt)
        } else {
            match mt.get_index_field(&idx_name) {
                LuaValue::Table(idx_tbl) => {
                    if GcRef::ptr_eq(&idx_tbl, &mt) {
                        mt.set_index_self();
                    }
                    Some(idx_tbl)
                }
                LuaValue::Nil => {
                    *out = LuaValue::Nil;
                    return None;
                }
                _ => return Some((tbl, first)),
            }
        };
        if let Some(idx_tbl) = idx_tbl_opt {
            if idx_tbl.try_get_short_str_into(ks, out) {
                return None;
            }
            match idx_tbl.metatable() {
                Some(next_mt) => {
                    tbl = idx_tbl;
                    mt = next_mt;
                    first = false;
                }
                None => {
                    *out = LuaValue::Nil;
                    return None;
                }
            }
        }
    }
    Some((tbl, first))
}

#[cold]
#[inline(never)]
fn obj_len_slow(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    ra: StackIdx,
    rb_v: LuaValue,
    rb_idx: StackIdx,
) -> Result<(), LuaError> {
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    obj_len(state, ra, rb_v, rb_idx)?;
    if state.hookmask != 0 { state.refresh_vm_trap(ci); }
    Ok(())
}

#[cold]
#[inline(never)]
fn eq_slow(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    ra_v: LuaValue,
    rb_v: LuaValue,
) -> Result<bool, LuaError> {
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    let r = equal_obj(Some(state), &ra_v, &rb_v)?;
    if state.hookmask != 0 { state.refresh_vm_trap(ci); }
    Ok(r)
}

#[cold]
#[inline(never)]
fn lt_slow(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    ra_v: LuaValue,
    rb_v: LuaValue,
) -> Result<bool, LuaError> {
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    let r = less_than_others(state, &ra_v, &rb_v)?;
    if state.hookmask != 0 { state.refresh_vm_trap(ci); }
    Ok(r)
}

#[cold]
#[inline(never)]
fn le_slow(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    ra_v: LuaValue,
    rb_v: LuaValue,
) -> Result<bool, LuaError> {
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    let r = less_equal_others(state, &ra_v, &rb_v)?;
    if state.hookmask != 0 { state.refresh_vm_trap(ci); }
    Ok(r)
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn finish_get_slow(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    t_val: LuaValue,
    key: LuaValue,
    ra: StackIdx,
    t_idx: Option<StackIdx>,
) -> Result<(), LuaError> {
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    finish_get(state, t_val, key, ra, true, t_idx, None)?;
    if state.hookmask != 0 { state.refresh_vm_trap(ci); }
    Ok(())
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn finish_get_upval_slow(
    state: &mut LuaState,
    cl: &GcRef<lua_types::closure::LuaLClosure>,
    upval_idx: usize,
    ci: CallInfoIdx,
    pc: usize,
    t_val: LuaValue,
    key: LuaValue,
    ra: StackIdx,
) -> Result<(), LuaError> {
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    let upval_name: Vec<u8> = cl
        .0
        .proto
        .upvalues
        .get(upval_idx)
        .and_then(|uv| uv.name.as_ref())
        .map(|s| s.as_bytes().to_vec())
        .unwrap_or_else(|| b"?".to_vec());
    let hint: Option<(&[u8], &[u8])> = Some((b"upvalue", &upval_name));
    finish_get(state, t_val, key, ra, true, None, hint)?;
    if state.hookmask != 0 { state.refresh_vm_trap(ci); }
    Ok(())
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn set_table_mt_generic_slow(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    tbl: GcRef<lua_types::table::LuaTable>,
    key: LuaValue,
    val: LuaValue,
    t_idx: StackIdx,
) -> Result<(), LuaError> {
    if !matches!(tbl.get(&key), LuaValue::Nil) {
        if val.is_collectable() {
            state.gc_table_barrier_back(&tbl, &val);
        }
        tbl.raw_set(state, key, val)
    } else {
        finish_set_slow(state, ci, pc, LuaValue::Table(tbl), key, val, t_idx)
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn set_upval_mt_generic_slow(
    state: &mut LuaState,
    cl: &GcRef<lua_types::closure::LuaLClosure>,
    upval_idx: usize,
    ci: CallInfoIdx,
    pc: usize,
    tbl: GcRef<lua_types::table::LuaTable>,
    key: LuaValue,
    val: LuaValue,
) -> Result<(), LuaError> {
    if !matches!(tbl.get(&key), LuaValue::Nil) {
        if val.is_collectable() {
            state.gc_table_barrier_back(&tbl, &val);
        }
        tbl.raw_set(state, key, val)
    } else {
        finish_set_upval_slow(
            state,
            cl,
            upval_idx,
            ci,
            pc,
            LuaValue::Table(tbl),
            key,
            val,
        )
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn finish_set_slow(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    t_val: LuaValue,
    key: LuaValue,
    val: LuaValue,
    t_idx: StackIdx,
) -> Result<(), LuaError> {
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    finish_set(state, t_val, key, val, false, Some(t_idx), None)?;
    if state.hookmask != 0 { state.refresh_vm_trap(ci); }
    Ok(())
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn finish_set_upval_slow(
    state: &mut LuaState,
    cl: &GcRef<lua_types::closure::LuaLClosure>,
    upval_idx: usize,
    ci: CallInfoIdx,
    pc: usize,
    t_val: LuaValue,
    key: LuaValue,
    val: LuaValue,
) -> Result<(), LuaError> {
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(state.ci_top(ci));
    let upval_name: Vec<u8> = cl
        .proto
        .upvalues
        .get(upval_idx)
        .and_then(|uv| uv.name.as_ref())
        .map(|s| s.as_bytes().to_vec())
        .unwrap_or_else(|| b"?".to_vec());
    let hint: Option<(&[u8], &[u8])> = Some((b"upvalue", &upval_name));
    finish_set(state, t_val, key, val, false, None, hint)?;
    if state.hookmask != 0 { state.refresh_vm_trap(ci); }
    Ok(())
}

#[cold]
#[inline(never)]
fn mod_slow(
    state: &mut LuaState,
    ci: CallInfoIdx,
    ra: StackIdx,
    v1: LuaValue,
    v2: LuaValue,
    pc: &mut usize,
) -> Result<(), LuaError> {
    state.set_ci_savedpc(ci, *pc as u32);
    state.set_top(state.ci_top(ci));
    arith_op_checked(state, ra, &v1, &v2, pc, imod, fmodf)
}

#[cold]
#[inline(never)]
fn idiv_slow(
    state: &mut LuaState,
    ci: CallInfoIdx,
    ra: StackIdx,
    v1: LuaValue,
    v2: LuaValue,
    pc: &mut usize,
) -> Result<(), LuaError> {
    state.set_ci_savedpc(ci, *pc as u32);
    state.set_top(state.ci_top(ci));
    arith_op_checked(state, ra, &v1, &v2, pc, idiv, |a, b| (a / b).floor())
}

#[cold]
#[inline(never)]
fn errnnil_slow(
    state: &mut LuaState,
    ci: CallInfoIdx,
    pc: usize,
    constants: &[LuaValue],
    i: Instruction,
) -> LuaError {
    let bx = i.arg_bx();
    let name: Vec<u8> = if bx == 0 {
        b"?".to_vec()
    } else {
        match constants[(bx - 1) as usize] {
            LuaValue::Str(s) => s.as_bytes().to_vec(),
            _ => b"?".to_vec(),
        }
    };
    let mut msg = Vec::with_capacity(name.len() + 24);
    msg.extend_from_slice(b"global '");
    msg.extend_from_slice(&name);
    msg.extend_from_slice(b"' already defined");
    state.set_ci_savedpc(ci, pc as u32);
    crate::debug::prefixed_runtime_pub(state, msg)
}

#[cold]
#[inline(never)]
fn exec_varargpack(
    state: &mut LuaState,
    cl: &GcRef<lua_types::closure::LuaLClosure>,
    ci: CallInfoIdx,
    base: StackIdx,
    i: Instruction,
    pc: usize,
) -> Result<(), LuaError> {
    if !cl.proto.vararg_table_needed && !i.test_k() {
        state.set_ci_savedpc(ci, pc as u32);
        return Ok(());
    }
    let ra = base + i.arg_a();
    let nextra = state.ci_nextraargs(ci);
    let ci_func: StackIdx = state.ci_base(ci) - 1;
    let t = if nextra > 0 {
        state.new_table_with_sizes(nextra as u32, 1)?
    } else {
        state.new_table()
    };
    for k in 0..nextra {
        let src: StackIdx = ci_func - nextra as i32 + k as i32;
        let val = state.get_at(src);
        t.raw_set_int(state, (k + 1) as i64, val)?;
    }
    let n_key = state.intern_str(b"n")?;
    t.raw_set(state, LuaValue::Str(n_key), LuaValue::Int(nextra as i64))?;
    state.set_at(ra, LuaValue::Table(t));
    state.set_ci_savedpc(ci, pc as u32);
    state.set_top(ra + 1);
    state.gc_cond_step();
    if state.hookmask != 0 {
        if state.hookmask != 0 { state.refresh_vm_trap(ci); }
    }
    Ok(())
}
