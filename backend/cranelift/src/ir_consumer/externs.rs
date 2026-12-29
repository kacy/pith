//! Imports of the C functions that a program calls, and its own functions that C calls.

use super::ir_values::push_return_types;
use crate::{CodeGen, CompileError};
use cranelift::codegen::binemit::Reloc;
use cranelift::codegen::ir::ArgumentPurpose;
use cranelift::prelude::*;
use cranelift_module::{FuncId, FuncOrDataId, Linkage, Module, ModuleReloc, ModuleRelocTarget, ModuleResult};
use pith_backend_shared::externs::{c_functions, ExternFunction, MachineType};
use std::collections::HashMap;

const WORD: MachineType = MachineType::Int { bits: 64, signed: true };

/// The value C passes for a machine type, which says how the bits above a
/// narrow one are filled.
fn abi_param(ty: MachineType) -> Option<AbiParam> {
    let (bits, signed) = match ty {
        MachineType::ResultAddress => return Some(AbiParam::special(types::I64, ArgumentPurpose::StructReturn)),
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

/// The functions that C and the program call each other by.
#[derive(Default)]
pub(super) struct CFunctions<'a> {
    /// C functions, by what the IR calls them.
    pub(super) externs: HashMap<String, (FuncId, ExternFunction<'a>)>,
    /// The program's functions that C calls, by name.
    pub(super) callbacks: HashMap<&'a str, ExternFunction<'a>>,
}

impl CFunctions<'_> {
    /// The types of a function of the program: words, unless C calls it.
    pub(super) fn signature(&self, codegen: &CodeGen, name: &str, params: usize, retkind: &str) -> Result<Signature, CompileError> {
        if let Some(callback) = self.callbacks.get(name) {
            if callback.params.len() != params {
                return Err(CompileError::ModuleError(format!("callback {name} doesn't have the function's {params} parameters")));
            }
            // a function always returns something, which C doesn't look at when it wants nothing
            let results = if callback.results.is_empty() { &[WORD][..] } else { &callback.results };
            return Ok(signature(codegen, &callback.params, results));
        }
        let mut sig = codegen.module.make_signature();
        sig.params.resize(params, AbiParam::new(types::I64));
        push_return_types(&mut sig.returns, retkind);
        Ok(sig)
    }
}

/// Read the IR's `extern` and `callback` lines, and import the functions of the first.
pub(super) fn declare_c_functions<'a>(codegen: &mut CodeGen, lines: &[&'a str]) -> Result<CFunctions<'a>, CompileError> {
    let read = |kind| c_functions(lines.iter().copied(), kind).map_err(CompileError::ModuleError);
    let mut externs = HashMap::new();
    for function in read("extern")? {
        let id = if function.name == function.symbol() {
            let sig = signature(codegen, &function.params, &function.results);
            codegen.module.declare_function(function.name, Linkage::Import, &sig)
        } else {
            define_stub(codegen, &function)
        }
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
        externs.insert(function.callee(), (id, function));
    }
    let callbacks = read("callback")?.into_iter().map(|function| (function.name, function)).collect();
    Ok(CFunctions { externs, callbacks })
}

/// A value of a machine type as a word.
pub(super) fn word_of(builder: &mut FunctionBuilder<'_>, value: Value, ty: MachineType) -> Value {
    match ty {
        MachineType::Int { bits: 64, .. } => value,
        MachineType::Int { signed: true, .. } => builder.ins().sextend(types::I64, value),
        MachineType::Float { bits: 32 } => {
            let wide = builder.ins().fpromote(types::F64, value);
            builder.ins().bitcast(types::I64, MemFlags::new(), wide)
        }
        MachineType::Float { .. } => builder.ins().bitcast(types::I64, MemFlags::new(), value),
        _ => builder.ins().uextend(types::I64, value),
    }
}

fn signature(codegen: &CodeGen, params: &[MachineType], results: &[MachineType]) -> Signature {
    let mut sig = codegen.module.make_signature();
    sig.params.extend(params.iter().copied().filter_map(abi_param));
    sig.returns.extend(results.iter().copied().filter_map(abi_param));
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

/// Define a function that jumps to a C function which has more than one list of types: one
/// that takes `...`, or one that two modules declare with different types.
fn define_stub(codegen: &mut CodeGen, function: &ExternFunction<'_>) -> ModuleResult<FuncId> {
    let mut params = function.params.clone();
    if let (true, Some(fixed)) = (VARIADIC_ON_STACK, function.fixed) {
        params[fixed..].fill(WORD);
        params.splice(fixed..fixed, vec![WORD; variadic_padding(function)]);
    }
    let sig = signature(codegen, &params, &function.results);
    let stub = codegen.module.declare_function(function.name, Linkage::Local, &sig)?;
    let target = match codegen.module.get_name(function.symbol()) {
        Some(FuncOrDataId::Func(declared)) => declared,
        _ => {
            let empty = codegen.module.make_signature();
            codegen.module.declare_function(function.symbol(), Linkage::Import, &empty)?
        }
    };
    let (code, offset, kind, addend) = JUMP;
    let name = ModuleRelocTarget::user(0, target.as_u32());
    codegen.module.define_function_bytes(stub, 16, code, &[ModuleReloc { offset, kind, name, addend }])?;
    Ok(stub)
}
