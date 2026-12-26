//! Static analyses of a function's tokenized IR (`scans`, `nonneg`), run just
//! before it is lowered.

pub(crate) mod nonneg;
pub(super) mod scans;
