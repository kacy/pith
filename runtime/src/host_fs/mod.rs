//! What Pith code needs from Rust for files and directories.
//!
//! The functions of `std.fs` are Pith code, in `std/runtime/{fd,files,directory}.pith`,
//! which calls the C library. What is left here is what depends on the platform's headers:
//! the layout of `stat`'s struct and of a directory entry, and the flags of `open`.

mod directory;
mod info;

pub use directory::*;
pub use info::*;
