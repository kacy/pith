//! The Rust side of the LLVM backend, which is the Pith program in
//! `backend/llvm/pith`.
//!
//! That program works from files, and `handoff` writes the ones that say what only the
//! runtime crate knows.

mod handoff;
mod runtime_info;

pub use handoff::{handoff, Handoff};
