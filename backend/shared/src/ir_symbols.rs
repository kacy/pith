//! Emitter-mangled IR symbol names and prefixes shared between `ir_consumer`
//! and `count_check`.
//!
//! Keeping these conventions in one module documents the exact naming contract
//! between `compiler/ir_*.pith` and the backends and prevents silent
//! string drift across lowering, DCE, and count-check passes.

/// Prefix prepended to a module global's linker symbol when its source name
/// collides with a function name in the same binary.
pub const GLOBAL_SHADOW_PREFIX: &str = "__g_";

/// Substring identifying per-module cycle-collector tracer registration functions.
pub const CC_REGISTER_TRACERS: &str = "__cc_register_tracers";

/// Name of the main module's global-initializer function.
pub const INIT_GLOBALS: &str = "__init_globals";

/// Prefix of imported modules' global-initializer functions (`__init_globals_0`, ...).
pub const INIT_GLOBALS_PREFIX: &str = "__init_globals_";

/// Prefix of synthesized heap-tuple cascading release helpers.
pub const TUPLE_CASCADE: &str = "__tuple_cascade_";

/// Prefix of synthesized stack-tuple cascading release helpers.
pub const TUPLE_STACK_CASCADE: &str = "__tuple_stack_cascade_";

/// Prefix of synthesized fallible-argument release helpers.
pub const RESULT_ARG_RELEASE: &str = "__result_arg_release_";

/// Prefix of synthesized runtime-tag-dispatched release helpers.
pub const KINDED_RELEASE: &str = "__kinded_release_m";

/// Prefix of synthesized result-box unsharing helpers (`ir_emit_result_box_unshare`).
pub const RESULT_UNSHARE: &str = "__result_unshare_";

/// Whether a function is a thunk the compiler made for a function value or an
/// interface method. A stack trace leaves these out. The module's own prefix
/// can come first.
pub fn is_thunk(name: &str) -> bool {
    ["__fnval_", "__iface_"].iter().any(|kind| {
        name.match_indices(kind).any(|(at, _)| at == 0 || name[..at].ends_with('_'))
    })
}
