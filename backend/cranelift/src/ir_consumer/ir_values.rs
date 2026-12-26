//! IR registers, labels and return kinds as Cranelift values.

use crate::runtime_imports::clif_type;
use crate::CompileError;
use cranelift::prelude::*;
use pith_backend_shared::ir::result_abi_payload_type;
use std::collections::HashMap;

/// Push the return AbiParams for a function's retkind: two values for the
/// register result ABI, one i64 otherwise.
pub(super) fn push_return_types(returns: &mut Vec<AbiParam>, retkind: &str) {
    match result_abi_payload_type(retkind) {
        Some(payload) => {
            returns.push(AbiParam::new(types::I64));
            returns.push(AbiParam::new(clif_type(payload)));
        }
        None => returns.push(AbiParam::new(types::I64)),
    }
}

pub(super) fn normalize_runtime_result(
    builder: &mut FunctionBuilder<'_>,
    value: Value,
    retkind: &str,
) -> Value {
    if retkind != "result_int" && retkind != "result_bool" {
        return value;
    }

    let zero = builder.ins().iconst(types::I64, 0);
    let one = builder.ins().iconst(types::I64, 1);
    let is_error = builder.ins().icmp(IntCC::Equal, value, zero);
    let encoded = builder.ins().iadd(value, one);
    builder.ins().select(is_error, zero, encoded)
}

pub(super) fn get_reg(regs: &HashMap<usize, Value>, s: &str) -> Result<Value, CompileError> {
    let reg = s.parse::<usize>().map_err(|_| {
        CompileError::ModuleError(format!("IR consumer: invalid register reference '{}'", s))
    })?;
    regs.get(&reg)
        .copied()
        .ok_or_else(|| CompileError::ModuleError(format!("IR consumer: missing register {}", reg)))
}

pub(super) fn get_label(
    labels: &HashMap<String, Block>,
    name: &str,
    func_name: &str,
) -> Result<Block, CompileError> {
    labels.get(name).copied().ok_or_else(|| {
        CompileError::ModuleError(format!(
            "IR consumer: unknown label '{}' in {}",
            name, func_name
        ))
    })
}
