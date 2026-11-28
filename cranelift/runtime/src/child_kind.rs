//! Child-edge kind tags shared by closure capture environments, cycle-collector
//! tracers (`pith_cc_visit`), and the task-sharing walker (`share`).
//!
//! These codes are part of the compiler/runtime ABI and **must not be
//! renumbered**. They are distinct from [`crate::collections::list::ListTypeTag`]
//! element tag codes (`4 = Struct`, `6 = Closure`, `7 = Set`), which appear on
//! container store instructions.

pub const STRING: u8 = 1;
pub const LIST: u8 = 2;
pub const MAP: u8 = 3;
pub const SET: u8 = 4;
pub const BYTES: u8 = 5;
pub const STRUCT: u8 = 6;
pub const CLOSURE: u8 = 7;
pub const WEAK: u8 = 8;
pub const CHANNEL: u8 = 9;
pub const SYNC: u8 = 10;
