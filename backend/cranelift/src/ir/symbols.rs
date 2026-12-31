//! The names and prefixes that `compiler/ir_*.pith` gives the functions and globals
//! it makes, as this crate knows them.
//! `backend/ir/reach.pith` knows most of them too, and `has_frame` is also in
//! `backend/llvm/pith/declarations.pith`.

/// Prefix prepended to a module global's linker symbol when its source name
/// collides with a function name in the same binary.
pub const GLOBAL_SHADOW_PREFIX: &str = "__g_";

/// Whether a function is one that tells the cycle collector about the types of a module. The
/// prefix of the module comes first in its name. A function of the program that is called the
/// same has a dot in front.
pub fn registers_tracers(name: &str) -> bool {
    name.rsplit('$').next().is_some_and(|own| own.starts_with("__cc_register_tracers"))
}

/// Name of the main module's global-initializer function.
pub const INIT_GLOBALS: &str = "__init_globals";

/// Prefix of imported modules' global-initializer functions (`__init_globals_0`, ...).
pub const INIT_GLOBALS_PREFIX: &str = "__init_globals_";

/// The function of the library that a program's `main` calls ahead of its own globals.
pub const LIBRARY_START: &str = "library.start";

/// Whether a stack trace has a frame for a function: `name` is what the trace calls it. There is
/// none for a thunk the compiler made for a function value or an interface method, where the
/// module's own prefix can come first in the symbol. There is none for `std.runtime` either, so
/// that a trace starts where the program calls a builtin.
pub fn has_frame(symbol: &str, name: &str) -> bool {
    let is_thunk = ["__fnval_", "__iface_", "__callback_"].iter().any(|kind| {
        symbol.match_indices(kind).any(|(at, _)| at == 0 || symbol[..at].ends_with('$'))
    });
    !is_thunk && !name.starts_with("std.runtime.")
}
