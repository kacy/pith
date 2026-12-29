//! The names and prefixes that `compiler/ir_*.pith` gives the functions and globals
//! it makes, as the Rust side of the backends knows them.

/// Prefix prepended to a module global's linker symbol when its source name
/// collides with a function name in the same binary.
pub const GLOBAL_SHADOW_PREFIX: &str = "__g_";

/// Substring identifying per-module cycle-collector tracer registration functions.
pub const CC_REGISTER_TRACERS: &str = "__cc_register_tracers";

/// Name of the main module's global-initializer function.
pub const INIT_GLOBALS: &str = "__init_globals";

/// Prefix of imported modules' global-initializer functions (`__init_globals_0`, ...).
pub const INIT_GLOBALS_PREFIX: &str = "__init_globals_";

/// The function of the library that a program's `main` calls ahead of its own globals.
pub const LIBRARY_START: &str = "library.start";

/// Whether a function is a thunk the compiler made for a function value or an
/// interface method. A stack trace leaves these out. The module's own prefix
/// can come first.
pub fn is_thunk(name: &str) -> bool {
    ["__fnval_", "__iface_", "__callback_"].iter().any(|kind| {
        name.match_indices(kind).any(|(at, _)| at == 0 || name[..at].ends_with('_'))
    })
}
