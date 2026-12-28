//! Imports of the C functions that a program calls.

use crate::{CodeGen, CompileError};
use cranelift::codegen::binemit::Reloc;
use cranelift::prelude::*;
use cranelift_module::{FuncId, Linkage, Module, ModuleReloc, ModuleRelocTarget, ModuleResult};
use pith_backend_shared::externs::{extern_functions, ExternFunction, MachineType};
use std::collections::HashMap;

/// The value C passes for a machine type, which says how the bits above a
/// narrow one are filled. None for void.
fn abi_param(ty: MachineType) -> Option<AbiParam> {
    let (bits, signed) = match ty {
        MachineType::Void => return None,
        MachineType::Float { bits: 32 } => return Some(AbiParam::new(types::F32)),
        MachineType::Float { .. } => return Some(AbiParam::new(types::F64)),
        MachineType::Bool => (8, false),
        MachineType::Int { bits, signed } => (bits, signed),
    };
    let param = AbiParam::new(Type::int(bits.into())?);
    Some(match (bits, signed) {
        (64, _) => param,
        (_, true) => param.sext(),
        (_, false) => param.uext(),
    })
}

/// Import the functions that the IR's `extern` lines declare, keyed by what
/// the IR calls them.
pub(super) fn declare_externs<'a>(
    codegen: &mut CodeGen,
    lines: &[&'a str],
) -> Result<HashMap<String, (FuncId, ExternFunction<'a>)>, CompileError> {
    let mut externs = HashMap::new();
    for function in extern_functions(lines.iter().copied()).map_err(CompileError::ModuleError)? {
        let id = match function.fixed {
            Some(fixed) => define_variadic_stub(codegen, &function, fixed),
            None => {
                let sig = signature(codegen, &function.params, function.result);
                codegen.module.declare_function(function.name, Linkage::Import, &sig)
            }
        }
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
        externs.insert(function.callee(), (id, function));
    }
    Ok(externs)
}

fn signature(codegen: &CodeGen, params: &[MachineType], result: MachineType) -> Signature {
    let mut sig = codegen.module.make_signature();
    sig.params.extend(params.iter().copied().filter_map(abi_param));
    sig.returns.extend(abi_param(result));
    sig
}

/// Apple's AArch64 has the arguments in the place of `...` on the stack, eight bytes
/// each. Elsewhere they go where other arguments do.
const VARIADIC_ON_STACK: bool = cfg!(all(target_arch = "aarch64", target_vendor = "apple"));

/// How many integer arguments go in registers on AArch64.
const INTEGER_REGISTERS: usize = 8;

/// How many zeros to pass ahead of the arguments in the place of `...`, which fill the
/// integer registers so that the arguments go on the stack.
pub(super) fn variadic_padding(function: &ExternFunction<'_>) -> usize {
    let is_integer = |ty: &&MachineType| !matches!(ty, MachineType::Float { .. });
    match function.fixed {
        Some(fixed) if VARIADIC_ON_STACK => {
            INTEGER_REGISTERS.saturating_sub(function.params[..fixed].iter().filter(is_integer).count())
        }
        _ => 0,
    }
}

/// Jump to a function: its code, and where in it the target goes. x86-64 wants to know
/// in `al` how many vector registers hold arguments, which Cranelift has no way to say.
/// Any number up to 8 will do when it isn't too low.
const JUMP: (&[u8], u32, Reloc, i64) = if cfg!(target_arch = "aarch64") {
    // b target
    (&[0, 0, 0, 0x14], 0, Reloc::Arm64Call, 0)
} else {
    // mov eax, 8; jmp target
    (&[0xb8, 8, 0, 0, 0, 0xe9, 0, 0, 0, 0], 6, Reloc::X86CallPLTRel4, -4)
};

/// Define a function that goes on to one that takes `...`, for one list of argument
/// types.
fn define_variadic_stub(codegen: &mut CodeGen, function: &ExternFunction<'_>, fixed: usize) -> ModuleResult<FuncId> {
    let word = MachineType::Int { bits: 64, signed: true };
    let mut params = function.params.clone();
    if VARIADIC_ON_STACK {
        params[fixed..].fill(word);
        params.splice(fixed..fixed, vec![word; variadic_padding(function)]);
    }
    let sig = signature(codegen, &params, function.result);
    let stub = codegen.module.declare_function(function.name, Linkage::Local, &sig)?;
    let empty = codegen.module.make_signature();
    let target = codegen.module.declare_function(function.symbol(), Linkage::Import, &empty)?;
    let (code, offset, kind, addend) = JUMP;
    let name = ModuleRelocTarget::user(0, target.as_u32());
    codegen.module.define_function_bytes(stub, 16, code, &[ModuleReloc { offset, kind, name, addend }])?;
    Ok(stub)
}
