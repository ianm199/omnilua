//! Static bytecode verifier for [`LuaProto`].
//!
//! Validates every jump target, two-word instruction pair, register operand,
//! constant index, upvalue index, and child-prototype index once per
//! `(LuaProto, vm_flags)` pair before the proto can enter `vm::execute`.
//! Once a `LuaProto` is frozen inside a `GcRef<LuaProto>`, its `code`, `k`,
//! `p`, `upvalues`, and `maxstacksize` arrays are immutable, so a verified
//! proto remains valid for its entire lifetime.

use crate::vm::{InstructionExt, VM_FLAG_LEGACY_FOR, VM_FLAG_TFOR_55};
use lua_types::error::LuaError;
use lua_types::gc::GcRef;
use lua_types::opcode::Instruction;
use lua_types::proto::LuaProto;

const OP_MOVE: u32 = 0;
const OP_LOADI: u32 = 1;
const OP_LOADF: u32 = 2;
const OP_LOADK: u32 = 3;
const OP_LOADKX: u32 = 4;
const OP_LOADFALSE: u32 = 5;
const OP_LFALSESKIP: u32 = 6;
const OP_LOADTRUE: u32 = 7;
const OP_LOADNIL: u32 = 8;
const OP_GETUPVAL: u32 = 9;
const OP_SETUPVAL: u32 = 10;
const OP_GETTABUP: u32 = 11;
const OP_GETTABLE: u32 = 12;
const OP_GETI: u32 = 13;
const OP_GETFIELD: u32 = 14;
const OP_SETTABUP: u32 = 15;
const OP_SETTABLE: u32 = 16;
const OP_SETI: u32 = 17;
const OP_SETFIELD: u32 = 18;
const OP_NEWTABLE: u32 = 19;
const OP_SELF: u32 = 20;
const OP_ADDI: u32 = 21;
const OP_ADDK: u32 = 22;
const OP_SUBK: u32 = 23;
const OP_MULK: u32 = 24;
const OP_MODK: u32 = 25;
const OP_POWK: u32 = 26;
const OP_DIVK: u32 = 27;
const OP_IDIVK: u32 = 28;
const OP_BANDK: u32 = 29;
const OP_BORK: u32 = 30;
const OP_BXORK: u32 = 31;
const OP_SHRI: u32 = 32;
const OP_SHLI: u32 = 33;
const OP_ADD: u32 = 34;
const OP_SUB: u32 = 35;
const OP_MUL: u32 = 36;
const OP_MOD: u32 = 37;
const OP_POW: u32 = 38;
const OP_DIV: u32 = 39;
const OP_IDIV: u32 = 40;
const OP_BAND: u32 = 41;
const OP_BOR: u32 = 42;
const OP_BXOR: u32 = 43;
const OP_SHL: u32 = 44;
const OP_SHR: u32 = 45;
const OP_MMBIN: u32 = 46;
const OP_MMBINI: u32 = 47;
const OP_MMBINK: u32 = 48;
const OP_UNM: u32 = 49;
const OP_BNOT: u32 = 50;
const OP_NOT: u32 = 51;
const OP_LEN: u32 = 52;
const OP_CONCAT: u32 = 53;
const OP_CLOSE: u32 = 54;
const OP_TBC: u32 = 55;
const OP_JMP: u32 = 56;
const OP_EQ: u32 = 57;
const OP_LT: u32 = 58;
const OP_LE: u32 = 59;
const OP_EQK: u32 = 60;
const OP_EQI: u32 = 61;
const OP_LTI: u32 = 62;
const OP_LEI: u32 = 63;
const OP_GTI: u32 = 64;
const OP_GEI: u32 = 65;
const OP_TEST: u32 = 66;
const OP_TESTSET: u32 = 67;
const OP_CALL: u32 = 68;
const OP_TAILCALL: u32 = 69;
const OP_RETURN: u32 = 70;
const OP_RETURN0: u32 = 71;
const OP_RETURN1: u32 = 72;
const OP_FORLOOP: u32 = 73;
const OP_FORPREP: u32 = 74;
const OP_TFORPREP: u32 = 75;
const OP_TFORCALL: u32 = 76;
const OP_TFORLOOP: u32 = 77;
const OP_SETLIST: u32 = 78;
const OP_CLOSURE: u32 = 79;
const OP_VARARG: u32 = 80;
const OP_VARARGPREP: u32 = 81;
const OP_EXTRAARG: u32 = 82;
const OP_ERRNNIL: u32 = 83;
const OP_VARARGPACK: u32 = 84;
const OP_GETVARG: u32 = 85;

#[inline(always)]
pub(crate) fn verified_mode_bit(vm_flags: u8) -> u8 {
    if (vm_flags & VM_FLAG_TFOR_55) != 0 {
        1 << 2
    } else if (vm_flags & VM_FLAG_LEGACY_FOR) != 0 {
        1 << 1
    } else {
        1 << 0
    }
}

#[cold]
#[inline(never)]
fn bad_bytecode(reason: &'static str) -> LuaError {
    LuaError::syntax(format_args!("bad binary format ({})", reason))
}

#[inline(always)]
fn check_reg(r: i32, maxstack: usize) -> Result<(), LuaError> {
    if (r as usize) < maxstack {
        Ok(())
    } else {
        Err(bad_bytecode("register out of bounds"))
    }
}

#[inline(always)]
fn check_k(idx: i32, k_len: usize) -> Result<(), LuaError> {
    if (idx as usize) < k_len {
        Ok(())
    } else {
        Err(bad_bytecode("constant index out of bounds"))
    }
}

#[inline(always)]
fn check_uv(idx: i32, uv_len: usize) -> Result<(), LuaError> {
    if (idx as usize) < uv_len {
        Ok(())
    } else {
        Err(bad_bytecode("upvalue index out of bounds"))
    }
}

#[inline(always)]
fn check_jump(pc_after: usize, delta: isize, code_len: usize) -> Result<(), LuaError> {
    match pc_after.checked_add_signed(delta) {
        Some(target) if target < code_len => Ok(()),
        _ => Err(bad_bytecode("jump target out of bounds")),
    }
}

#[inline(always)]
fn check_cond_jump(code: &[Instruction], idx: usize, len: usize) -> Result<(), LuaError> {
    if idx + 2 >= len {
        return Err(bad_bytecode("conditional jump truncated"));
    }
    let next = code[idx + 1];
    if (next.raw() & 0x7F) != OP_JMP {
        return Err(bad_bytecode("expected JMP after conditional test"));
    }
    check_jump(idx + 2, next.arg_s_j() as isize, len)
}

/// Verify a single frozen prototype for `vm_flags` and set its verified bit.
#[cold]
#[inline(never)]
pub(crate) fn verify_proto(proto: &GcRef<LuaProto>, vm_flags: u8) -> Result<(), LuaError> {
    let mode_bit = verified_mode_bit(vm_flags);
    if proto.is_verified_for(mode_bit) {
        return Ok(());
    }
    let legacy_for = (vm_flags & VM_FLAG_LEGACY_FOR) != 0;
    let tfor_55 = (vm_flags & VM_FLAG_TFOR_55) != 0;

    let code = &proto.code;
    let len = code.len();
    if len == 0 || len > (i32::MAX as usize / 2) {
        return Err(bad_bytecode("empty or oversized code"));
    }
    let maxstack = proto.maxstacksize as usize;
    if maxstack == 0 {
        return Err(bad_bytecode("zero maxstacksize"));
    }
    let k_len = proto.k.len();
    let uv_len = proto.upvalues.len();
    let p_len = proto.p.len();

    let last_op = code[len - 1].raw() & 0x7F;
    if !matches!(
        last_op,
        OP_RETURN | OP_RETURN0 | OP_RETURN1 | OP_TAILCALL | OP_JMP
    ) {
        return Err(bad_bytecode("code missing terminator"));
    }

    for (idx, &inst) in code.iter().enumerate() {
        let op = inst.raw() & 0x7F;
        let a = inst.arg_a();
        let b = inst.arg_b();
        let c = inst.arg_c();

        match op {
            OP_MOVE | OP_UNM | OP_BNOT | OP_NOT | OP_LEN => {
                check_reg(a, maxstack)?;
                check_reg(b, maxstack)?;
            }
            OP_LOADI | OP_LOADF | OP_LOADFALSE | OP_LOADTRUE | OP_TBC | OP_RETURN1
            | OP_VARARGPACK => {
                check_reg(a, maxstack)?;
            }
            OP_LFALSESKIP => {
                check_reg(a, maxstack)?;
                if idx + 2 >= len {
                    return Err(bad_bytecode("LFALSESKIP truncated"));
                }
            }
            OP_LOADK => {
                check_reg(a, maxstack)?;
                check_k(inst.arg_bx(), k_len)?;
            }
            OP_LOADKX => {
                check_reg(a, maxstack)?;
                if idx + 2 >= len {
                    return Err(bad_bytecode("LOADKX truncated"));
                }
                let extra = code[idx + 1];
                if (extra.raw() & 0x7F) != OP_EXTRAARG {
                    return Err(bad_bytecode("LOADKX missing EXTRAARG"));
                }
                check_k(extra.arg_ax(), k_len)?;
            }
            OP_LOADNIL => {
                check_reg(a + b, maxstack)?;
            }
            OP_GETUPVAL | OP_SETUPVAL => {
                check_reg(a, maxstack)?;
                check_uv(b, uv_len)?;
            }
            OP_GETTABUP => {
                check_reg(a, maxstack)?;
                check_uv(b, uv_len)?;
                check_k(c, k_len)?;
            }
            OP_GETTABLE | OP_GETVARG => {
                check_reg(a, maxstack)?;
                check_reg(b, maxstack)?;
                check_reg(c, maxstack)?;
            }
            OP_GETI => {
                check_reg(a, maxstack)?;
                check_reg(b, maxstack)?;
            }
            OP_GETFIELD => {
                check_reg(a, maxstack)?;
                check_reg(b, maxstack)?;
                check_k(c, k_len)?;
            }
            OP_SETTABUP => {
                check_uv(a, uv_len)?;
                check_k(b, k_len)?;
                if inst.test_k() {
                    check_k(c, k_len)?;
                } else {
                    check_reg(c, maxstack)?;
                }
            }
            OP_SETTABLE => {
                check_reg(a, maxstack)?;
                check_reg(b, maxstack)?;
                if inst.test_k() {
                    check_k(c, k_len)?;
                } else {
                    check_reg(c, maxstack)?;
                }
            }
            OP_SETI => {
                check_reg(a, maxstack)?;
                if inst.test_k() {
                    check_k(c, k_len)?;
                } else {
                    check_reg(c, maxstack)?;
                }
            }
            OP_SETFIELD => {
                check_reg(a, maxstack)?;
                check_k(b, k_len)?;
                if inst.test_k() {
                    check_k(c, k_len)?;
                } else {
                    check_reg(c, maxstack)?;
                }
            }
            OP_NEWTABLE => {
                check_reg(a, maxstack)?;
                if idx + 2 >= len {
                    return Err(bad_bytecode("NEWTABLE truncated"));
                }
                if (code[idx + 1].raw() & 0x7F) != OP_EXTRAARG {
                    return Err(bad_bytecode("NEWTABLE missing EXTRAARG"));
                }
            }
            OP_SELF => {
                check_reg(a + 1, maxstack)?;
                check_reg(b, maxstack)?;
                if inst.test_k() {
                    check_k(c, k_len)?;
                } else {
                    check_reg(c, maxstack)?;
                }
            }
            OP_ADDI | OP_SHRI | OP_SHLI => {
                check_reg(a, maxstack)?;
                check_reg(b, maxstack)?;
                if idx + 2 >= len {
                    return Err(bad_bytecode("arith op truncated"));
                }
            }
            OP_ADDK | OP_SUBK | OP_MULK | OP_MODK | OP_POWK | OP_DIVK | OP_IDIVK | OP_BANDK
            | OP_BORK | OP_BXORK => {
                check_reg(a, maxstack)?;
                check_reg(b, maxstack)?;
                check_k(c, k_len)?;
                if idx + 2 >= len {
                    return Err(bad_bytecode("arith-k op truncated"));
                }
            }
            OP_ADD | OP_SUB | OP_MUL | OP_MOD | OP_POW | OP_DIV | OP_IDIV | OP_BAND | OP_BOR
            | OP_BXOR | OP_SHL | OP_SHR => {
                check_reg(a, maxstack)?;
                check_reg(b, maxstack)?;
                check_reg(c, maxstack)?;
                if idx + 2 >= len {
                    return Err(bad_bytecode("arith op truncated"));
                }
            }
            OP_MMBIN => {
                if idx == 0 {
                    return Err(bad_bytecode("MMBIN at pc 0"));
                }
                check_reg(a, maxstack)?;
                check_reg(b, maxstack)?;
                check_reg(code[idx - 1].arg_a(), maxstack)?;
            }
            OP_MMBINI => {
                if idx == 0 {
                    return Err(bad_bytecode("MMBINI at pc 0"));
                }
                check_reg(a, maxstack)?;
                check_reg(code[idx - 1].arg_a(), maxstack)?;
            }
            OP_MMBINK => {
                if idx == 0 {
                    return Err(bad_bytecode("MMBINK at pc 0"));
                }
                check_reg(a, maxstack)?;
                check_k(b, k_len)?;
                check_reg(code[idx - 1].arg_a(), maxstack)?;
            }
            OP_CONCAT => {
                if b == 0 {
                    check_reg(a, maxstack)?;
                } else if ((a + b) as usize) > maxstack {
                    return Err(bad_bytecode("CONCAT range out of bounds"));
                }
            }
            OP_CLOSE => {
                if (a as usize) > maxstack {
                    return Err(bad_bytecode("CLOSE register out of bounds"));
                }
            }
            OP_JMP => {
                check_jump(idx + 1, inst.arg_s_j() as isize, len)?;
            }
            OP_EQ | OP_LT | OP_LE | OP_TESTSET => {
                check_reg(a, maxstack)?;
                check_reg(b, maxstack)?;
                check_cond_jump(code, idx, len)?;
            }
            OP_EQK => {
                check_reg(a, maxstack)?;
                check_k(b, k_len)?;
                check_cond_jump(code, idx, len)?;
            }
            OP_EQI | OP_LTI | OP_LEI | OP_GTI | OP_GEI | OP_TEST => {
                check_reg(a, maxstack)?;
                check_cond_jump(code, idx, len)?;
            }
            OP_CALL => {
                check_reg(a, maxstack)?;
                if b != 0 && ((a + b) as usize) > maxstack {
                    return Err(bad_bytecode("CALL args out of bounds"));
                }
                if c > 1 && ((a + c - 1) as usize) > maxstack {
                    return Err(bad_bytecode("CALL results out of bounds"));
                }
            }
            OP_TAILCALL => {
                check_reg(a, maxstack)?;
                if b != 0 && ((a + b) as usize) > maxstack {
                    return Err(bad_bytecode("TAILCALL args out of bounds"));
                }
            }
            OP_RETURN => {
                if b <= 1 {
                    if (a as usize) > maxstack {
                        return Err(bad_bytecode("RETURN register out of bounds"));
                    }
                } else if ((a + b - 1) as usize) > maxstack {
                    return Err(bad_bytecode("RETURN range out of bounds"));
                }
            }
            OP_RETURN0 | OP_VARARGPREP | OP_EXTRAARG => {}
            OP_FORLOOP => {
                if ((a + 4) as usize) > maxstack {
                    return Err(bad_bytecode("FORLOOP registers out of bounds"));
                }
                let bx = inst.arg_bx() as usize;
                if bx > idx + 1 {
                    return Err(bad_bytecode("FORLOOP target out of bounds"));
                }
            }
            OP_FORPREP => {
                if ((a + 4) as usize) > maxstack {
                    return Err(bad_bytecode("FORPREP registers out of bounds"));
                }
                let bx = inst.arg_bx() as usize;
                let target = idx + 1 + bx + usize::from(!legacy_for);
                if target >= len {
                    return Err(bad_bytecode("FORPREP target out of bounds"));
                }
            }
            OP_TFORPREP => {
                if ((a + 4) as usize) > maxstack {
                    return Err(bad_bytecode("TFORPREP registers out of bounds"));
                }
                let tfc = idx + 1 + (inst.arg_bx() as usize);
                if tfc >= len || (code[tfc].raw() & 0x7F) != OP_TFORCALL {
                    return Err(bad_bytecode("TFORPREP target not TFORCALL"));
                }
            }
            OP_TFORCALL => {
                if idx + 2 >= len || (code[idx + 1].raw() & 0x7F) != OP_TFORLOOP {
                    return Err(bad_bytecode("TFORCALL not followed by TFORLOOP"));
                }
                let need = if tfor_55 {
                    (a + 3 + c.max(1)) as usize
                } else {
                    (a + 4 + c) as usize
                };
                if need > maxstack {
                    return Err(bad_bytecode("TFORCALL registers out of bounds"));
                }
            }
            OP_TFORLOOP => {
                let top_reg = if tfor_55 { a + 3 } else { a + 4 };
                check_reg(top_reg, maxstack)?;
                let bx = inst.arg_bx() as usize;
                if bx > idx + 1 {
                    return Err(bad_bytecode("TFORLOOP target out of bounds"));
                }
            }
            OP_SETLIST => {
                check_reg(a, maxstack)?;
                if b != 0 && ((a + b) as usize) > maxstack {
                    return Err(bad_bytecode("SETLIST range out of bounds"));
                }
                if inst.test_k() {
                    if idx + 2 >= len || (code[idx + 1].raw() & 0x7F) != OP_EXTRAARG {
                        return Err(bad_bytecode("SETLIST missing EXTRAARG"));
                    }
                }
            }
            OP_CLOSURE => {
                check_reg(a, maxstack)?;
                if (inst.arg_bx() as usize) >= p_len {
                    return Err(bad_bytecode("CLOSURE proto index out of bounds"));
                }
            }
            OP_VARARG => {
                if c <= 1 {
                    if (a as usize) > maxstack {
                        return Err(bad_bytecode("VARARG register out of bounds"));
                    }
                } else if ((a + c - 1) as usize) > maxstack {
                    return Err(bad_bytecode("VARARG range out of bounds"));
                }
            }
            OP_ERRNNIL => {
                check_reg(a, maxstack)?;
                let bx = inst.arg_bx();
                if bx > 0 {
                    check_k(bx - 1, k_len)?;
                }
            }
            _ => return Err(bad_bytecode("invalid opcode")),
        }
    }

    LuaProto::mark_verified(proto, mode_bit);
    Ok(())
}

/// Recursively verify a prototype tree (used by `undump` at load time).
pub(crate) fn verify_proto_tree(proto: &GcRef<LuaProto>, vm_flags: u8) -> Result<(), LuaError> {
    verify_proto(proto, vm_flags)?;
    for sub in &proto.p {
        verify_proto_tree(sub, vm_flags)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lua_types::proto::UpvalDesc;
    use lua_types::value::LuaValue;

    fn abc(op: u32, a: u32, b: u32, c: u32, k: bool) -> Instruction {
        Instruction::new(op | (a << 7) | ((k as u32) << 15) | (b << 16) | (c << 24))
    }

    fn abx(op: u32, a: u32, bx: u32) -> Instruction {
        Instruction::new(op | (a << 7) | (bx << 15))
    }

    fn sj(op: u32, offset: i32) -> Instruction {
        const OFFSET_SJ: i32 = (1 << 24) - 1;
        Instruction::new(op | (((offset + OFFSET_SJ) as u32) << 7))
    }

    fn make_proto(code: Vec<Instruction>, maxstacksize: u8) -> GcRef<LuaProto> {
        let mut p = LuaProto::placeholder();
        p.code = code;
        p.maxstacksize = maxstacksize;
        GcRef::new(p)
    }

    #[test]
    fn accepts_minimal_return0() {
        let state = crate::state::new_state().unwrap();
        let _guard = lua_gc::HeapGuard::push(&state.heap);
        let p = make_proto(vec![abc(OP_RETURN0, 0, 0, 0, false)], 2);
        assert!(verify_proto(&p, 0).is_ok());
        assert!(p.is_verified_for(verified_mode_bit(0)));
    }

    #[test]
    fn rejects_empty_code_and_missing_terminator() {
        let state = crate::state::new_state().unwrap();
        let _guard = lua_gc::HeapGuard::push(&state.heap);
        let empty = make_proto(vec![], 2);
        assert!(verify_proto(&empty, 0).is_err());

        let no_term = make_proto(vec![abc(OP_MOVE, 0, 1, 0, false)], 2);
        assert!(verify_proto(&no_term, 0).is_err());
    }

    #[test]
    fn rejects_oob_register_constant_upvalue_child_and_jump() {
        let state = crate::state::new_state().unwrap();
        let _guard = lua_gc::HeapGuard::push(&state.heap);
        let bad_reg = make_proto(
            vec![
                abc(OP_MOVE, 0, 2, 0, false),
                abc(OP_RETURN0, 0, 0, 0, false),
            ],
            2,
        );
        assert!(verify_proto(&bad_reg, 0).is_err());

        let bad_k = make_proto(
            vec![abx(OP_LOADK, 0, 0), abc(OP_RETURN0, 0, 0, 0, false)],
            2,
        );
        assert!(verify_proto(&bad_k, 0).is_err());

        let bad_uv = make_proto(
            vec![
                abc(OP_GETUPVAL, 0, 0, 0, false),
                abc(OP_RETURN0, 0, 0, 0, false),
            ],
            2,
        );
        assert!(verify_proto(&bad_uv, 0).is_err());

        let bad_child = make_proto(
            vec![abx(OP_CLOSURE, 0, 0), abc(OP_RETURN0, 0, 0, 0, false)],
            2,
        );
        assert!(verify_proto(&bad_child, 0).is_err());

        let bad_jmp = make_proto(vec![sj(OP_JMP, 5)], 2);
        assert!(verify_proto(&bad_jmp, 0).is_err());

        let bad_mmbin = make_proto(
            vec![
                abc(OP_MMBIN, 0, 1, 6, false),
                abc(OP_RETURN0, 0, 0, 0, false),
            ],
            2,
        );
        assert!(verify_proto(&bad_mmbin, 0).is_err());

        let bad_op = make_proto(
            vec![Instruction::new(127), abc(OP_RETURN0, 0, 0, 0, false)],
            2,
        );
        assert!(verify_proto(&bad_op, 0).is_err());
    }

    #[test]
    fn accepts_valid_k_uv_and_forloop() {
        let state = crate::state::new_state().unwrap();
        let _guard = lua_gc::HeapGuard::push(&state.heap);
        let mut p = LuaProto::placeholder();
        p.maxstacksize = 4;
        p.k.push(LuaValue::Int(42));
        p.upvalues.push(UpvalDesc {
            name: None,
            instack: true,
            idx: 0,
            kind: 0,
        });
        p.code = vec![
            abx(OP_LOADK, 0, 0),
            abc(OP_GETUPVAL, 1, 0, 0, false),
            abx(OP_FORPREP, 0, 0),
            abx(OP_FORLOOP, 0, 1),
            abc(OP_RETURN0, 0, 0, 0, false),
        ];
        let p = GcRef::new(p);
        assert!(verify_proto(&p, 0).is_ok());
    }
}
