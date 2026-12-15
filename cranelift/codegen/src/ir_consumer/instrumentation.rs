//! Build-mode instrumentation hooks (green preemption safe-points, quarantine
//! checks, ASan/TSan hooks) and per-function FuncRef caching.

use crate::{CodeGen, CompileError};
use cranelift::codegen::ir::{FuncRef, GlobalValue};
use cranelift::prelude::*;
use cranelift_module::{DataId, FuncId, Linkage, Module};
use pith_runtime::abi::{
    STRUCT_DEAD_MASK, STRUCT_FLAGS_FROM_DATA, STRUCT_HEADER, STRUCT_MAGIC,
};
use std::collections::HashMap;

/// The `GlobalValue` the function being built addresses `data_id` through,
/// declared in it on first use so Cranelift can CSE/GVN repeated references
/// to the same global, sentinel, runtime switches byte, or string literal.
pub(super) fn cached_data_gv(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    data_gv_cache: &mut HashMap<DataId, GlobalValue>,
    data_id: DataId,
) -> GlobalValue {
    *data_gv_cache.entry(data_id).or_insert_with(|| {
        let gv = codegen.module.declare_data_in_func(data_id, builder.func);
        // All Pith runtime globals (PITH_PREEMPT_REQUESTED, PITH_RUNTIME_SWITCHES,
        // PITH_INVALID_SENTINEL) and module globals/strings are linked statically
        // into the final image, so PC-relative addressing avoids a GOT load.
        if let cranelift::codegen::ir::GlobalValueData::Symbol { colocated, .. } =
            &mut builder.func.global_values[gv]
        {
            *colocated = true;
        }
        gv
    })
}

/// The reference the function being built calls `fid` through, declared in
/// it on first use. A `FuncRef` belongs to one function, so the cache lives
/// as long as one body does.
///
/// Marks the `ExtFuncData` colocated so calls emit direct PC-relative
/// instructions (`R_X86_64_PLT32` / `R_AARCH64_CALL26` / Mach-O branch) rather
/// than indirect GOT loads (`call *sym@GOTPCREL(%rip)`). All Pith runtime
/// symbols are linked statically from `libpith_runtime.a`, and PLT32/branch
/// relocations also work transparently for dynamically linked libc/sanitizer
/// hooks (imported functions are only ever called, never passed to `func_addr`).
pub(super) fn cached_func_ref(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    func_ref_cache: &mut HashMap<FuncId, FuncRef>,
    fid: FuncId,
) -> FuncRef {
    *func_ref_cache.entry(fid).or_insert_with(|| {
        let fref = codegen.module.declare_func_in_func(fid, builder.func);
        builder.func.dfg.ext_funcs[fref].colocated = true;
        fref
    })
}

/// `cached_func_ref` for a runtime function named by its import key, which
/// must exist.
pub(super) fn runtime_func_ref(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    func_ref_cache: &mut HashMap<FuncId, FuncRef>,
    runtime_funcs: &HashMap<String, FuncId>,
    name: &str,
) -> Result<FuncRef, CompileError> {
    let fid = runtime_funcs.get(name).copied().ok_or_else(|| {
        CompileError::ModuleError(format!("IR consumer: missing runtime function '{name}'"))
    })?;
    Ok(cached_func_ref(codegen, builder, func_ref_cache, fid))
}


/// Whether this build should emit green-preemption safe-points. On by default:
/// green is the default backend, and without safe-points a task that loops on a
/// value another task has to publish never gives up its worker, so it starves the
/// tasks it is waiting for and the program hangs.
///
/// `PITH_GREEN_PREEMPT=0` is the escape hatch for a build that will never run
/// green and does not want to pay for a check that cannot fire. The off spellings
/// are as generous as `PITH_GREEN`'s, and for the same reason: someone reaching
/// for the opt-out who writes `no` must not silently keep the safe-points.
pub(crate) fn preempt_from_env(value: Option<&str>) -> bool {
    !matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0") | Some("off") | Some("false") | Some("no") | Some("n")
    )
}

/// Coerce i64 IR call arguments to match the callee's ABI parameter types:
/// bitcast floats (`F64`) and narrow integer arguments (`I8`/`I16`/`I32`).
pub(super) fn coerce_call_args(
    builder: &mut FunctionBuilder<'_>,
    fref: FuncRef,
    args: &mut [Value],
) {
    let sig_ref = builder.func.dfg.ext_funcs[fref].signature;
    let param_types: Vec<Type> = builder.func.dfg.signatures[sig_ref]
        .params
        .iter()
        .map(|p| p.value_type)
        .collect();
    for (arg, ty) in args.iter_mut().zip(param_types) {
        if ty == types::F64 {
            *arg = builder.ins().bitcast(types::F64, MemFlags::new(), *arg);
        } else if ty == types::I32 || ty == types::I16 || ty == types::I8 {
            *arg = builder.ins().ireduce(ty, *arg);
        }
    }
}

/// The checks a struct field read or store makes before it touches memory:
/// the quarantine test of the object, when quarantine is on, and the
/// sanitizer hook for the field's address. A default build emits neither.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_struct_access_checks(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    func_ref_cache: &mut HashMap<FuncId, FuncRef>,
    runtime_funcs: &HashMap<String, FuncId>,
    quarantine: bool,
    sanitize: Option<SanitizeHooks>,
    write: bool,
    obj: Value,
    offset: i32,
) -> Result<(), CompileError> {
    if quarantine {
        let check = runtime_func_ref(
            codegen,
            builder,
            func_ref_cache,
            runtime_funcs,
            "pith_quarantine_check_struct",
        )?;
        emit_quarantine_struct_check(builder, check, obj);
    }
    emit_sanitize_check(codegen, builder, func_ref_cache, sanitize, write, obj, offset);
    Ok(())
}

/// The struct test a quarantine build makes before generated code touches a
/// field of `obj`: a header that is not a live struct's (another magic, or
/// the dead bit set) goes to the runtime, which reports a freed or dead
/// struct and lets any other pointer through.
pub(super) fn emit_quarantine_struct_check(builder: &mut FunctionBuilder<'_>, check: FuncRef, obj: Value) {
    let magic = builder
        .ins()
        .load(types::I32, MemFlags::new(), obj, -(STRUCT_HEADER as i32));
    let flags = builder
        .ins()
        .load(types::I32, MemFlags::new(), obj, STRUCT_FLAGS_FROM_DATA);
    let foreign = builder
        .ins()
        .icmp_imm(IntCC::NotEqual, magic, STRUCT_MAGIC as i64);
    let dead_bit = builder.ins().band_imm(flags, STRUCT_DEAD_MASK as i64);
    let dead = builder.ins().icmp_imm(IntCC::NotEqual, dead_bit, 0);
    let bad = builder.ins().bor(foreign, dead);
    let slow = builder.create_block();
    let done = builder.create_block();
    builder.set_cold_block(slow);
    builder.ins().brif(bad, slow, &[], done, &[]);
    builder.switch_to_block(slow);
    builder.ins().call(check, &[obj]);
    builder.ins().jump(done, &[]);
    builder.switch_to_block(done);
}

/// The sanitizer's checks for one 8-byte read and one 8-byte write, for a
/// build linked against a sanitized runtime.
#[derive(Clone, Copy)]
pub(super) struct SanitizeHooks {
    pub(super) read: FuncId,
    pub(super) write: FuncId,
}

/// The hook symbols `PITH_SANITIZE` names: `thread` or `address`. Unset,
/// empty or `0` means none.
pub(crate) fn sanitize_hook_names(
    value: Option<&str>,
) -> Result<Option<(&'static str, &'static str)>, String> {
    match value.map(str::trim) {
        None | Some("") | Some("0") => Ok(None),
        Some("thread") => Ok(Some(("__tsan_read8", "__tsan_write8"))),
        Some("address") => Ok(Some(("__asan_load8", "__asan_store8"))),
        Some(other) => Err(format!("PITH_SANITIZE={other}: expected thread or address")),
    }
}

/// Declare the sanitizer 8-byte read/write hooks configured in `CompileOptions`.
pub(super) fn declare_sanitize_hooks(
    codegen: &mut CodeGen,
    names: Option<(&'static str, &'static str)>,
) -> Result<Option<SanitizeHooks>, CompileError> {
    let Some((read, write)) = names else {
        return Ok(None);
    };
    let mut sig = codegen.module.make_signature();
    sig.params.push(AbiParam::new(types::I64));
    let mut declare = |name: &str| {
        codegen
            .module
            .declare_function(name, Linkage::Import, &sig)
            .map_err(|e| CompileError::ModuleError(e.to_string()))
    };
    Ok(Some(SanitizeHooks {
        read: declare(read)?,
        write: declare(write)?,
    }))
}

/// Report an 8-byte access at `addr + offset` to the sanitizer, when the
/// build has one.
pub(super) fn emit_sanitize_check(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    func_ref_cache: &mut HashMap<FuncId, FuncRef>,
    hooks: Option<SanitizeHooks>,
    write: bool,
    addr: Value,
    offset: i32,
) {
    let Some(hooks) = hooks else {
        return;
    };
    let hook = if write { hooks.write } else { hooks.read };
    let fref = cached_func_ref(codegen, builder, func_ref_cache, hook);
    let at = builder.ins().iadd_imm(addr, offset as i64);
    builder.ins().call(fref, &[at]);
}

/// Declare the module-local `CallConv::PreserveAll` trampoline around
/// `pith_green_maybe_yield`.
///
/// Calling this stub at loop safepoints tells Cranelift's register allocator
/// that the cold yield call clobbers zero caller-saved registers, so hot inner
/// loops keep all live loop variables in registers instead of spilling beyond
/// the 5 System V callee-saved registers. Because the stub itself uses
/// `CallConv::PreserveAll`, Cranelift generates the exact target-native
/// save/restore prologue and epilogue around the C-ABI call on both x86-64 and
/// aarch64.
///
/// The stub is declared lazily on first promotion and defined at the end of
/// `define_with_inlining` so it is emitted after user functions rather than
/// shifting `.text` layout at offset 0.
///
/// Note: Cranelift's aarch64 `PreserveAll` prologue saves 64-bit FP registers
/// (`d0..d31`), which covers all Pith scalar floating-point types (`f32`/`f64`).
/// Revisit this if Pith codegen ever introduces live 128-bit SIMD values across
/// loop safepoints.
pub(super) fn declare_preempt_yield_stub(codegen: &mut CodeGen) -> Result<FuncId, CompileError> {
    let stub_sig = Signature::new(cranelift::codegen::isa::CallConv::PreserveAll);
    codegen
        .module
        .declare_function("__pith_safepoint_yield", Linkage::Local, &stub_sig)
        .map_err(|e| CompileError::ModuleError(e.to_string()))
}

/// Define the body of a previously declared `__pith_safepoint_yield` stub.
pub(super) fn define_preempt_yield_stub(
    codegen: &mut CodeGen,
    stub_id: FuncId,
    yield_id: FuncId,
) -> Result<(), CompileError> {
    let stub_sig = Signature::new(cranelift::codegen::isa::CallConv::PreserveAll);
    let mut ctx = codegen.module.make_context();
    ctx.func.signature = stub_sig;
    let mut bctx = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut bctx);
        let entry = builder.create_block();
        builder.switch_to_block(entry);
        let yield_ref = codegen.module.declare_func_in_func(yield_id, builder.func);
        builder.func.dfg.ext_funcs[yield_ref].colocated = true;
        builder.ins().call(yield_ref, &[]);
        builder.ins().return_(&[]);
        builder.seal_all_blocks();
        builder.finalize();
    }
    codegen
        .module
        .define_function(stub_id, &mut ctx)
        .map_err(|e| CompileError::ModuleError(format!("__pith_safepoint_yield: {e}")))?;
    Ok(())
}

/// Emit a cooperative-preemption safe-point inline, just before a loop back-edge
/// branch. Loads the `PITH_PREEMPT_REQUESTED` doorbell word (declared in
/// the runtime, see `concurrency/green/preempt.rs`); on the hot path, with the word clear, this is a
/// single i32 load and a predicted-not-taken branch, no call. Only when a worker
/// has been armed by the green monitor (or a GC stop is active) do we call
/// `pith_green_maybe_yield` (via `__pith_safepoint_yield` when available), which
/// decides whether the running task must actually yield (and is a no-op off the
/// green backend, so this is inert under os threads even when reached).
///
/// Leaves the builder positioned on a fresh continuation block; the caller then
/// emits the original back-edge branch there.
pub(super) fn emit_preempt_safepoint(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    func_ref_cache: &mut HashMap<FuncId, FuncRef>,
    runtime_funcs: &HashMap<String, FuncId>,
    preempt_flag: DataId,
    preempt_flag_gv: &mut Option<GlobalValue>,
) -> Result<(), CompileError> {
    // Reuse a single GlobalValue per function so Cranelift GVN/regalloc does
    // not pin a separate register per loop back-edge for the same symbol.
    let gv = *preempt_flag_gv
        .get_or_insert_with(|| codegen.module.declare_data_in_func(preempt_flag, builder.func));
    let addr = builder.ins().global_value(types::I64, gv);
    let flag = builder
        .ins()
        .load(types::I32, MemFlags::new(), addr, 0);
    let requested = builder.ins().icmp_imm(IntCC::NotEqual, flag, 0);

    let yield_block = builder.create_block();
    let cont_block = builder.create_block();
    // the flag is almost never set, so the call goes out of line: placed
    // after the loop and kept from shaping the loop's register assignment.
    builder.set_cold_block(yield_block);
    // flag set -> slow path; clear -> straight to the continuation.
    builder
        .ins()
        .brif(requested, yield_block, &[], cont_block, &[]);

    // Slow path: call into the runtime, then fall through to the continuation.
    // Call-free loops later promote this call to the PreserveAll trampoline
    // `__pith_safepoint_yield` in `inliner::promote_call_free_loop_safepoints`.
    builder.switch_to_block(yield_block);
    let yield_ref = runtime_func_ref(
        codegen,
        builder,
        func_ref_cache,
        runtime_funcs,
        "pith_green_maybe_yield",
    )?;
    builder.ins().call(yield_ref, &[]);
    builder.ins().jump(cont_block, &[]);

    // Continuation: the caller emits the original back-edge branch here. Blocks
    // are sealed en masse at the end of the function, so no seal is needed now.
    builder.switch_to_block(cont_block);
    Ok(())
}

pub(super) fn emit_runtime_error_value(
    codegen: &mut CodeGen,
    builder: &mut FunctionBuilder<'_>,
    func_ref_cache: &mut HashMap<FuncId, FuncRef>,
    runtime_funcs: &HashMap<String, FuncId>,
    code: i64,
) -> Result<Value, CompileError> {
    let error_ref = runtime_func_ref(
        codegen,
        builder,
        func_ref_cache,
        runtime_funcs,
        "pith_runtime_error",
    )?;
    let code_value = builder.ins().iconst(types::I64, code);
    let call = builder.ins().call(error_ref, &[code_value]);
    Ok(builder.func.dfg.first_result(call))
}

