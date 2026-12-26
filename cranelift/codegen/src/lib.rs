//! Cranelift code generation for Pith.
//!
//! # Architecture & Pipeline
//!
//! ```text
//!   Pith text IR (`self-host/ir_*.pith`, see `docs/ir-contract.md`)
//!     │
//!     ├──► `count_check`          optional static RC balance, loop-borrow & untagged-store analysis
//!     ├──► `ir_consumer::ir`      wire contract validation (`validate_combined_ir_contract`) & parsing
//!     ├──► `ir_consumer::dce`     reachability from `main` / startup inits; dead fn/global/string pruning
//!     ├──► `ir_consumer::passes`  closure inlining/promotion/devirt, known-closure scan, `nonneg`
//!     ├──► `ir_consumer::lower`   Cranelift lowering (`fast_paths`, `arith`, `instrumentation`)
//!     ├──► `ir_consumer::post_passes`  small-function inlining, jump-chain merging, stack-slot elimination & loop header hoisting
//!     └──► `linker`               links `.o` with `libpith_runtime.a` into a native executable
//! ```
//!
//! # Runtime ABI Contract
//!
//! - `runtime_imports`: generated from `cranelift/runtime-abi/runtime_functions.txt` (sorted SSOT).
//! - `runtime_ownership`: generated from `cranelift/runtime-abi/runtime_ownership.txt`.
//! - `pith_runtime::abi`: shared heap object offsets, magic words, trap codes, and `child_kind` tags.
//! - `ir_symbols`: emitter-mangled internal symbol names and prefixes (`__g_`, `__init_globals`, ...).

use cranelift::prelude::*;
use cranelift_module::Module;
use cranelift_object::{ObjectBuilder, ObjectModule};
use pith_runtime::abi::{CSTRING_ALIGN, CSTRING_HEADER_SIZE, CSTRING_STATIC_MAGIC};

pub mod count_check;
pub mod ir_consumer;
pub mod llvm_consumer;
pub(crate) mod ir_symbols;
pub mod linker;
pub mod options;
pub mod runtime_imports;
pub mod runtime_ownership;

pub use runtime_imports::declare_runtime_functions;

// --- CodeGen + errors ---

pub struct CodeGen {
    pub module: ObjectModule,
    /// The first two bytes of each string literal (its terminator included),
    /// so a comparison against one can test them inline.
    pub(crate) literal_prefixes: std::collections::HashMap<cranelift_module::DataId, [u8; 2]>,
}

#[derive(Debug)]
pub enum CompileError {
    ModuleError(String),
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompileError::ModuleError(e) => write!(f, "Module error: {}", e),
        }
    }
}

impl std::error::Error for CompileError {}

/// Which CPUs a compiled program runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetCpu {
    /// Any CPU of this architecture. The compiler Pith ships and the programs
    /// it builds get copied to other machines, so this is the default.
    Baseline,
    /// This machine's CPU and newer ones.
    Native,
}

impl TargetCpu {
    /// Read `PITH_CPU`: `native`, `baseline`, or unset for the default.
    pub fn from_env() -> Result<Self, CompileError> {
        Self::parse(std::env::var_os("PITH_CPU").as_deref())
    }

    fn parse(value: Option<&std::ffi::OsStr>) -> Result<Self, CompileError> {
        match value.map(|v| v.to_string_lossy()).as_deref() {
            None | Some("" | "baseline") => Ok(Self::Baseline),
            Some("native") => Ok(Self::Native),
            Some(other) => Err(CompileError::ModuleError(format!(
                "PITH_CPU is '{other}'; it can be 'native' or 'baseline'"
            ))),
        }
    }
}

pub fn create_codegen() -> Result<CodeGen, CompileError> {
    create_codegen_for(TargetCpu::from_env()?)
}

pub fn create_codegen_for(cpu: TargetCpu) -> Result<CodeGen, CompileError> {
    let isa_builder = cranelift_native::builder_with_options(cpu == TargetCpu::Native)
        .map_err(|e| CompileError::ModuleError(format!("Unsupported target: {:?}", e)))?;
    // cranelift defaults to opt_level "none"; without this the generated
    // code keeps every redundant load and dead value the lowering emits.
    let mut flag_builder = settings::builder();
    flag_builder
        .set("opt_level", "speed")
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
    // keep frame pointers in every compiled function so runtime errors,
    // overflow traps, and stack-overflow signal handlers can walk the call
    // chain with bounds-checked rbp/x29 loads and zero DWARF tables.
    flag_builder
        .set("preserve_frame_pointers", "true")
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
    // start every function on a cache line. unaligned, a function's hot loop
    // lands wherever the code before it happens to end, so growing an
    // unrelated function moved tight_loop's loop across a line boundary and
    // made it 50% slower with identical machine code. the runtime is aligned
    // the same way (.cargo/config.toml).
    flag_builder
        .set("log2_min_function_alignment", "6")
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
    // a frame larger than the guard page below a green task's stack could
    // step over it, and a write past the guard lands in whatever memory sits
    // below instead of faulting. probes touch each page of a large frame on the
    // way down, so the overflow hits the guard and is reported. inline, because
    // the outline strategy calls a probe function the link does not provide;
    // frames under the 4 KiB guard size get no probe at all.
    flag_builder
        .set("enable_probestack", "true")
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
    flag_builder
        .set("probestack_strategy", "inline")
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
    // Always emit position-independent code so PIE binaries on Linux x86-64,
    // macOS, and aarch64 never carry DT_TEXTREL relocations in `.text` (which
    // break W^X, SELinux execmod, and `-Wl,-z,text` linkers such as lld).
    flag_builder
        .set("is_pic", "true")
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
    // Emit PC-relative direct calls (PLT32 on ELF, BRANCH26 on Mach-O/AArch64)
    // for Cranelift libcalls instead of indirect GOT calls.
    flag_builder
        .set("use_colocated_libcalls", "true")
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
    let builder = ObjectBuilder::new(
        isa,
        "pith_module",
        cranelift_module::default_libcall_names(),
    )
    .map_err(|e| CompileError::ModuleError(e.to_string()))?;
    Ok(CodeGen {
        module: ObjectModule::new(builder),
        literal_prefixes: std::collections::HashMap::new(),
    })
}

/// Declare a string literal in the data section, behind the 16-byte header a
/// heap cstring carries (`CSTRING_HEADER_SIZE`, `CSTRING_STATIC_MAGIC`).
pub fn declare_string_data(
    module: &mut ObjectModule,
    name: &str,
    content: &str,
) -> Result<cranelift_module::DataId, CompileError> {
    use cranelift_module::DataDescription;

    // A sixteen-byte header precedes the characters, laid out like a heap
    // cstring's: [magic: u32][0: u32][length: u64]. Its magic is
    // `CSTRING_STATIC_MAGIC`, never the heap one, so retain and release still
    // leave a literal alone, while every length reader takes it from the header.
    let mut data = Vec::with_capacity(CSTRING_HEADER_SIZE + content.len() + 1);
    data.extend_from_slice(&CSTRING_STATIC_MAGIC.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());
    data.extend_from_slice(&(content.len() as u64).to_le_bytes());
    data.extend_from_slice(content.as_bytes());
    data.push(0); // Null terminator

    let mut data_desc = DataDescription::new();
    data_desc.define(data.into_boxed_slice());
    data_desc.set_align(CSTRING_ALIGN as u64);

    let data_id = module
        .declare_data(name, cranelift_module::Linkage::Local, false, false)
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;

    module
        .define_data(data_id, &data_desc)
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;

    Ok(data_id)
}

/// Finalize the module and return object bytes.
pub fn finalize_module(module: ObjectModule) -> Result<Vec<u8>, CompileError> {
    let object = module.finish();
    let bytes = object
        .emit()
        .map_err(|e| CompileError::ModuleError(e.to_string()))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_codegen() {
        assert!(create_codegen().is_ok());
    }

    /// A program built here has to run on an older CPU than this one, so the
    /// default build must not pick up any feature found on this machine.
    /// Every Apple silicon Mac has the features this would leave out, but the
    /// default is the same there.
    #[test]
    fn default_build_uses_no_detected_cpu_feature() {
        use cranelift::codegen::settings::SettingKind;
        let codegen = create_codegen_for(TargetCpu::Baseline).expect("codegen");
        let detected: Vec<_> = codegen
            .module
            .isa()
            .isa_flags()
            .into_iter()
            .filter(|flag| flag.kind() == SettingKind::Bool && flag.as_bool() == Some(true))
            .filter(|flag| flag.name.starts_with("has_"))
            .map(|flag| flag.name)
            .collect();
        assert!(detected.is_empty(), "{detected:?}");
    }

    #[test]
    fn target_cpu_values() {
        let parse = |text: &str| TargetCpu::parse(Some(std::ffi::OsStr::new(text)));
        assert_eq!(TargetCpu::parse(None).unwrap(), TargetCpu::Baseline);
        assert_eq!(parse("baseline").unwrap(), TargetCpu::Baseline);
        assert_eq!(parse("native").unwrap(), TargetCpu::Native);
        assert!(parse("haswell").is_err());
    }

    #[test]
    fn large_frames_are_probed_inline() {
        use cranelift::codegen::settings::ProbestackStrategy;
        let codegen = create_codegen().expect("codegen");
        let flags = codegen.module.isa().flags();
        assert!(flags.enable_probestack());
        assert_eq!(flags.probestack_strategy(), ProbestackStrategy::Inline);
        assert_eq!(flags.probestack_size_log2(), 12);
    }

    #[test]
    fn pic_enables_colocated_libcalls() {
        let codegen = create_codegen().expect("codegen");
        let flags = codegen.module.isa().flags();
        assert!(flags.is_pic());
        assert!(flags.use_colocated_libcalls());
    }
}
