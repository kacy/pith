//! Imports of the C functions that a program calls.

use crate::{CodeGen, CompileError};
use cranelift::prelude::*;
use cranelift_module::{FuncId, Linkage, Module};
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
        let mut sig = codegen.module.make_signature();
        sig.params.extend(function.params.iter().copied().filter_map(abi_param));
        sig.returns.extend(abi_param(function.result));
        let id = codegen
            .module
            .declare_function(function.name, Linkage::Import, &sig)
            .map_err(|e| CompileError::ModuleError(e.to_string()))?;
        externs.insert(function.callee(), (id, function));
    }
    Ok(externs)
}
