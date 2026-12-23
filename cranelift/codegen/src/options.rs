//! Compile-time environment configuration for `ir_consumer`.
//!
//! Reads every `PITH_*` compiler knob once per `compile_from_ir` invocation
//! instead of scattering `std::env::var` reads across lowering, inlining, and
//! instrumentation modules.

use crate::ir_consumer::instrumentation::{preempt_from_env, sanitize_hook_names};
use crate::CompileError;

/// Mode for the static reference-count balance checker (`PITH_CHECK_COUNTS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountCheckMode {
    Off,
    /// `PITH_CHECK_COUNTS=1`: print summary and problems, continue compiling.
    Summary,
    /// `PITH_CHECK_COUNTS=2`: also print per-function join details and undecided names.
    Verbose,
    /// `PITH_CHECK_COUNTS=only`: run count check and exit without compiling.
    Only,
}

impl CountCheckMode {
    pub fn from_env_str(value: Option<&str>) -> Self {
        match value {
            Some("1") => Self::Summary,
            Some("2") => Self::Verbose,
            Some("only") => Self::Only,
            _ => Self::Off,
        }
    }

    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }
}

/// When maps keep small structs in their table (`PITH_MAP_ROWS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapRows {
    /// `0`: every struct in a map is a box.
    Off,
    /// The default: for the types where it pays.
    On,
    /// `trace`: also say on stderr which types, and why not the others.
    Trace,
    /// `force`: also for types some read of which needs a box, so that tests
    /// can drive maps out of rows. Slower, and never wrong.
    Force,
}

impl MapRows {
    pub fn from_env_str(value: Option<&str>) -> Self {
        match value {
            Some("0") => Self::Off,
            Some("trace") => Self::Trace,
            Some("force") => Self::Force,
            _ => Self::On,
        }
    }
}

/// Build-time compiler flags resolved from the process environment.
#[derive(Clone, Copy, Debug)]
pub struct CompileOptions {
    pub count_check: CountCheckMode,
    /// Emit green-thread cooperative preemption safepoints on loop back-edges
    /// (`PITH_GREEN_PREEMPT`, default `true`).
    pub green_preempt: bool,
    /// Emit use-after-free quarantine checks and disable inline fast paths
    /// (`PITH_QUARANTINE`, default `false`).
    pub quarantine: bool,
    /// Sanitizer 8-byte read/write hook symbol pair (`PITH_SANITIZE=thread|address`).
    pub sanitize_hooks: Option<(&'static str, &'static str)>,
    /// Run post-lowering small-function inlining (`PITH_INLINE`, default `true`).
    pub inline_small_fns: bool,
    /// Keep small structs that are never written to inside their map
    /// (`PITH_MAP_ROWS`; off under quarantine, which audits every struct as a
    /// box).
    pub map_rows: MapRows,
}

impl CompileOptions {
    /// Snapshot all compiler knobs from the environment once at module entry.
    pub fn from_env() -> Result<Self, CompileError> {
        let count_check =
            CountCheckMode::from_env_str(std::env::var("PITH_CHECK_COUNTS").ok().as_deref());
        let green_preempt =
            preempt_from_env(std::env::var("PITH_GREEN_PREEMPT").ok().as_deref());
        let quarantine =
            pith_runtime::quarantine::enabled_by(std::env::var("PITH_QUARANTINE").ok().as_deref());
        let sanitize_hooks = sanitize_hook_names(std::env::var("PITH_SANITIZE").ok().as_deref())
            .map_err(CompileError::ModuleError)?;
        let inline_small_fns = std::env::var("PITH_INLINE").map_or(true, |v| v != "0");
        let map_rows = if quarantine {
            MapRows::Off
        } else {
            MapRows::from_env_str(std::env::var("PITH_MAP_ROWS").ok().as_deref())
        };
        Ok(Self {
            map_rows,
            count_check,
            green_preempt,
            quarantine,
            sanitize_hooks,
            inline_small_fns,
        })
    }

    /// Whether inline Cranelift fast paths may be emitted. Disabled whenever
    /// quarantine or sanitizer hooks need every handle access to cross a call.
    pub fn fast_paths(&self) -> bool {
        self.sanitize_hooks.is_none() && !self.quarantine
    }
}
