//! Compile-time environment configuration for the backends.
//!
//! Reads every `PITH_*` compiler knob once per `compile_from_ir` invocation
//! instead of scattering `std::env::var` reads across lowering, inlining, and
//! instrumentation modules.

use crate::CompileError;

/// Build-time compiler flags resolved from the process environment.
#[derive(Clone, Copy, Debug)]
pub struct CompileOptions {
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
    /// Emit DWARF debug info in the LLVM backend (`PITH_DEBUG_INFO=1`, default `false`).
    pub debug_info: bool,
    /// How many cores the compiler can use. The object is the same for any number.
    pub cores: usize,
}

impl CompileOptions {
    /// Snapshot all compiler knobs from the environment once at module entry.
    pub fn from_env() -> Result<Self, CompileError> {
        let green_preempt =
            preempt_from_env(std::env::var("PITH_GREEN_PREEMPT").ok().as_deref());
        let quarantine =
            pith_runtime::quarantine::enabled_by(std::env::var("PITH_QUARANTINE").ok().as_deref());
        let sanitize_hooks = sanitize_hook_names(std::env::var("PITH_SANITIZE").ok().as_deref())
            .map_err(CompileError::ModuleError)?;
        let inline_small_fns = std::env::var("PITH_INLINE").map_or(true, |v| v != "0");
        let debug_info = debug_info_from_env(std::env::var("PITH_DEBUG_INFO").ok().as_deref());
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        Ok(Self {
            green_preempt,
            quarantine,
            sanitize_hooks,
            inline_small_fns,
            debug_info,
            cores,
        })
    }

    /// Whether a program can use the library, which is compiled with the usual options.
    pub fn fit_library(&self) -> bool {
        self.green_preempt && self.inline_small_fns && self.fast_paths()
    }

    /// Whether a backend may do the work of a runtime function in place. Quarantine and the
    /// hooks of a sanitizer need the call, since they check every handle there.
    pub fn fast_paths(&self) -> bool {
        self.sanitize_hooks.is_none() && !self.quarantine
    }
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
fn preempt_from_env(value: Option<&str>) -> bool {
    !matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0") | Some("off") | Some("false") | Some("no") | Some("n")
    )
}

/// Whether this build should emit DWARF debug information in the LLVM backend.
/// Off by default; enabled by `-g` / `--debug` or `PITH_DEBUG_INFO=1`.
fn debug_info_from_env(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1") | Some("on") | Some("true") | Some("yes")
    )
}

/// The hook symbols `PITH_SANITIZE` names: `thread` or `address`. Unset,
/// empty or `0` means none.
fn sanitize_hook_names(
    value: Option<&str>,
) -> Result<Option<(&'static str, &'static str)>, String> {
    match value.map(str::trim) {
        None | Some("") | Some("0") => Ok(None),
        Some("thread") => Ok(Some(("__tsan_read8", "__tsan_write8"))),
        Some("address") => Ok(Some(("__asan_load8", "__asan_store8"))),
        Some(other) => Err(format!("PITH_SANITIZE={other}: expected thread or address")),
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_points_are_on_unless_the_build_asks_them_off() {
        // unset, and anything that is not an off spelling, emits the check.
        assert!(preempt_from_env(None));
        assert!(preempt_from_env(Some("1")));
        assert!(preempt_from_env(Some("")));
        assert!(preempt_from_env(Some("please")));

        // the opt-out is as generous as PITH_GREEN's, for the same reason: a
        // build reaching for it must not silently keep the safe-points.
        for off in ["0", "off", "false", "no", "n", " OFF ", "False"] {
            assert!(!preempt_from_env(Some(off)), "{off} should turn them off");
        }
    }

    #[test]
    fn sanitize_names_its_checks_and_rejects_unknown_values() {
        for off in [None, Some(""), Some("0")] {
            assert_eq!(sanitize_hook_names(off), Ok(None));
        }
        assert_eq!(
            sanitize_hook_names(Some("thread")),
            Ok(Some(("__tsan_read8", "__tsan_write8")))
        );
        assert_eq!(
            sanitize_hook_names(Some(" address ")),
            Ok(Some(("__asan_load8", "__asan_store8")))
        );
        // a typo must not quietly build without the checks
        assert!(sanitize_hook_names(Some("1")).is_err());
        assert!(sanitize_hook_names(Some("tsan")).is_err());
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
    fn debug_info_is_off_by_default_and_parses_truthy_values() {
        for off in [None, Some(""), Some("0"), Some("off"), Some("false"), Some("no")] {
            assert!(!debug_info_from_env(off), "{off:?} should leave debug info off");
        }
        for on in ["1", "on", "true", "yes", " 1 ", "TRUE", "Yes"] {
            assert!(debug_info_from_env(Some(on)), "{on} should turn debug info on");
        }
    }
}
