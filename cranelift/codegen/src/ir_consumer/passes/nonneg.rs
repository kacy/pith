//! Which named variables of a function never hold a negative Int.
//!
//! A checked `+`, `-` or `*` needs less of a check when an operand is known
//! to be at least zero (see `emit_checked_int_arith`): `a - b` of two such
//! operands cannot overflow, `x * 3` can only overflow upward, and `a + b`
//! with `b >= 0` overflows exactly when the wrapped sum comes out below `a`.
//! These operands are mostly loads of loop counters, indexes, lengths and the
//! sums built from them, so the analysis works on variables.
//!
//! A variable is written only by `store` (and a parameter on entry), so it is
//! never negative when every value stored to it is not: a constant of at
//! least zero, a length, a load of a variable that is never negative, or a
//! checked or exact sum or product of two such values. A checked op that
//! would leave the range stops the program instead, and an exact op
//! (`addnsw`) is one the front end proved stays in range. Variables that
//! feed one another are settled together: start from every variable, drop
//! each one with a store not shown to be non-negative, and repeat until
//! nothing drops.

use std::collections::{HashMap, HashSet};

/// Closed signed 64-bit integer interval `[lo, hi]` (`lo <= hi`).
/// Every concrete non-trapping value of a register or local variable with this
/// bound satisfies `lo <= v <= hi` as a signed `i64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IntRange {
    pub(crate) lo: i64,
    pub(crate) hi: i64,
}

impl IntRange {
    pub(crate) const ANY: Self = Self {
        lo: i64::MIN,
        hi: i64::MAX,
    };
    pub(crate) const NONNEG: Self = Self {
        lo: 0,
        hi: i64::MAX,
    };

    #[inline]
    pub(crate) const fn exact(c: i64) -> Self {
        Self { lo: c, hi: c }
    }

    #[inline]
    pub(crate) const fn is_nonneg(self) -> bool {
        self.lo >= 0
    }

    #[inline]
    pub(crate) const fn is_any(self) -> bool {
        self.lo == i64::MIN && self.hi == i64::MAX
    }

    #[inline]
    pub(crate) fn join(self, other: Self) -> Self {
        Self {
            lo: self.lo.min(other.lo),
            hi: self.hi.max(other.hi),
        }
    }

    /// Whether the exact signed sum `self + other` fits in `i64`.
    #[inline]
    pub(crate) fn checked_add_fits(self, other: Self) -> bool {
        let lo = self.lo as i128 + other.lo as i128;
        let hi = self.hi as i128 + other.hi as i128;
        lo >= i64::MIN as i128 && hi <= i64::MAX as i128
    }

    /// Whether the exact signed difference `self - other` fits in `i64`.
    #[inline]
    pub(crate) fn checked_sub_fits(self, other: Self) -> bool {
        let lo = self.lo as i128 - other.hi as i128;
        let hi = self.hi as i128 - other.lo as i128;
        lo >= i64::MIN as i128 && hi <= i64::MAX as i128
    }

    /// Whether the exact signed product `self * other` fits in `i64`.
    #[inline]
    pub(crate) fn checked_mul_fits(self, other: Self) -> bool {
        let products = [
            self.lo as i128 * other.lo as i128,
            self.lo as i128 * other.hi as i128,
            self.hi as i128 * other.lo as i128,
            self.hi as i128 * other.hi as i128,
        ];
        products
            .into_iter()
            .all(|p| (i64::MIN as i128..=i64::MAX as i128).contains(&p))
    }

    /// Sound signed range of `a & b`. If either operand is known non-negative
    /// (`bit 63 == 0`), the result is non-negative and bounded above by that
    /// operand's upper bound (since every 1-bit of `a & b` is present in both).
    pub(crate) fn band(self, other: Self) -> Self {
        if self.lo == self.hi && other.lo == other.hi {
            return Self::exact(self.lo & other.lo);
        }
        match (self.lo >= 0, other.lo >= 0) {
            (true, true) => Self {
                lo: 0,
                hi: self.hi.min(other.hi),
            },
            (true, false) => Self { lo: 0, hi: self.hi },
            (false, true) => Self {
                lo: 0,
                hi: other.hi,
            },
            (false, false) => Self::ANY,
        }
    }

    /// Sound signed range of `a | b` or `a ^ b`. When both operands are
    /// non-negative, no bit above the highest bit of `a.hi | b.hi` can be set.
    pub(crate) fn bor_or_bxor(self, other: Self) -> Self {
        if self.lo >= 0 && other.lo >= 0 {
            let mask = self.hi | other.hi;
            let hi = i64::MAX >> (mask.leading_zeros() - 1);
            Self { lo: 0, hi }
        } else {
            Self::ANY
        }
    }

    /// Sound signed range of logical right shift `ushr(self, shift)`.
    pub(crate) fn ushr(self, shift: Self) -> Self {
        if shift.lo == shift.hi {
            if shift.lo == 0 {
                return self;
            }
            if (1..=63).contains(&shift.lo) {
                let s = shift.lo as u32;
                return if self.lo >= 0 {
                    Self {
                        lo: ((self.lo as u64) >> s) as i64,
                        hi: ((self.hi as u64) >> s) as i64,
                    }
                } else {
                    Self {
                        lo: 0,
                        hi: (u64::MAX >> s) as i64,
                    }
                };
            }
            return Self::ANY;
        }
        if shift.lo >= 1 {
            let min_s = (shift.lo as u32).min(63);
            let hi = if self.lo >= 0 {
                ((self.hi as u64) >> min_s) as i64
            } else {
                (u64::MAX >> min_s) as i64
            };
            return Self { lo: 0, hi };
        }
        if self.lo >= 0 {
            return Self { lo: 0, hi: self.hi };
        }
        Self::ANY
    }

    /// Sound signed range of `shl(self, shift)` when non-negative and guaranteed
    /// not to shift into the sign bit or lose high bits.
    pub(crate) fn shl(self, shift: Self) -> Self {
        if self.lo >= 0 && shift.lo >= 0 && shift.hi <= 62 {
            let hi128 = (self.hi as i128) << (shift.hi as u32);
            if hi128 <= i64::MAX as i128 {
                return Self {
                    lo: self.lo << (shift.lo as u32),
                    hi: hi128 as i64,
                };
            }
        }
        Self::ANY
    }

    /// Sound signed range of `self + other`. When `traps_on_overflow` is true
    /// (`addc` or exact `addnsw`), any non-trapping result is clamped to
    /// `[i64::MIN, i64::MAX]`; plain wrapping `add` stays bounded only when the
    /// exact `i128` interval already fits in `i64`.
    pub(crate) fn add(self, other: Self, traps_on_overflow: bool) -> Self {
        let lo = self.lo as i128 + other.lo as i128;
        let hi = self.hi as i128 + other.hi as i128;
        Self::from_i128(lo, hi, traps_on_overflow)
    }

    /// Sound signed range of `self - other`.
    pub(crate) fn sub(self, other: Self, traps_on_overflow: bool) -> Self {
        let lo = self.lo as i128 - other.hi as i128;
        let hi = self.hi as i128 - other.lo as i128;
        Self::from_i128(lo, hi, traps_on_overflow)
    }

    /// Sound signed range of `self * other`.
    pub(crate) fn mul(self, other: Self, traps_on_overflow: bool) -> Self {
        let p1 = self.lo as i128 * other.lo as i128;
        let p2 = self.lo as i128 * other.hi as i128;
        let p3 = self.hi as i128 * other.lo as i128;
        let p4 = self.hi as i128 * other.hi as i128;
        let lo = p1.min(p2).min(p3).min(p4);
        let hi = p1.max(p2).max(p3).max(p4);
        Self::from_i128(lo, hi, traps_on_overflow)
    }

    /// Sound signed range of signed division `self / other`.
    pub(crate) fn sdiv(self, other: Self) -> Self {
        if self.lo >= 0 && other.lo >= 0 && other.hi >= 1 {
            let min_b = other.lo.max(1);
            Self {
                lo: self.lo / other.hi,
                hi: self.hi / min_b,
            }
        } else {
            Self::ANY
        }
    }

    /// Sound signed range of signed remainder `self % other`.
    pub(crate) fn srem(self, other: Self) -> Self {
        if self.lo >= 0 && other.lo >= 0 && other.hi >= 1 {
            Self {
                lo: 0,
                hi: self.hi.min(other.hi - 1),
            }
        } else {
            Self::ANY
        }
    }

    /// Sound signed range of unsigned remainder `urem(self, other)` when the
    /// divisor is non-negative and non-zero.
    pub(crate) fn urem(self, other: Self) -> Self {
        if other.lo >= 0 && other.hi >= 1 {
            let hi = if self.lo >= 0 {
                self.hi.min(other.hi - 1)
            } else {
                other.hi - 1
            };
            Self { lo: 0, hi }
        } else {
            Self::ANY
        }
    }

    fn from_i128(lo: i128, hi: i128, traps_on_overflow: bool) -> Self {
        let min = i64::MIN as i128;
        let max = i64::MAX as i128;
        if lo >= min && hi <= max {
            Self {
                lo: lo as i64,
                hi: hi as i64,
            }
        } else if traps_on_overflow && lo <= max && hi >= min {
            Self {
                lo: lo.clamp(min, max) as i64,
                hi: hi.clamp(min, max) as i64,
            }
        } else {
            Self::ANY
        }
    }

    /// Fixed result range of an unshadowed runtime builtin call, when known.
    pub(crate) fn call_result(fname: &str) -> Option<Self> {
        if LENGTH_CALLS.contains(&fname) {
            return Some(Self::NONNEG);
        }
        match fname {
            "bytes_get"
            | "bytes_get_strict"
            | "pith_load_u8"
            | "UInt8"
            | "pith_wrapping_uint8" => Some(Self {
                lo: 0,
                hi: u8::MAX as i64,
            }),
            "pith_load_u16" | "UInt16" | "pith_wrapping_uint16" => Some(Self {
                lo: 0,
                hi: u16::MAX as i64,
            }),
            "pith_load_u32"
            | "UInt32"
            | "pith_wrapping_uint32"
            | "bit_rotl32"
            | "bit_rotr32" => Some(Self {
                lo: 0,
                hi: u32::MAX as i64,
            }),
            "Int8" | "pith_wrapping_int8" => Some(Self {
                lo: i8::MIN as i64,
                hi: i8::MAX as i64,
            }),
            "Int16" | "pith_wrapping_int16" => Some(Self {
                lo: i16::MIN as i64,
                hi: i16::MAX as i64,
            }),
            "Int32" | "pith_wrapping_int32" => Some(Self {
                lo: i32::MIN as i64,
                hi: i32::MAX as i64,
            }),
            "UInt" | "UInt64" => Some(Self::NONNEG),
            // `pith_cstring_byte_at` returns -1 on out-of-bounds, 0..=255 in bounds.
            "byte_at" | "pith_cstring_byte_at" => Some(Self { lo: -1, hi: 255 }),
            _ => None,
        }
    }
}

/// Runtime calls whose result is a length or a count, never below zero.
/// Every entry must be a real key in `cranelift/runtime-abi/runtime_functions.txt`.
pub(crate) const LENGTH_CALLS: &[&str] = &[
    "pith_cstring_len",
    "string_len",
    "pith_list_len",
    "pith_auto_len",
    "bytes_len",
];

/// Whether `op`'s result is at least zero when both operands are: a checked
/// add or multiply (which stops the program rather than wrap), an exact add,
/// or signed division/remainder (where non-negative operands yield a
/// non-negative quotient and remainder, and divisor zero traps).
pub(crate) fn keeps_nonneg(op: &str) -> bool {
    matches!(op, "addc" | "mulc" | "addnsw" | "div" | "mod")
}

/// How a register gets its value, as far as its sign goes.
#[derive(Clone, Copy)]
enum Def<'a> {
    /// A constant of at least zero, or a length.
    NonNeg,
    /// A load of the named variable.
    Load(&'a str),
    /// A checked or exact sum or product of two registers.
    Both(usize, usize),
    /// Anything else.
    Unknown,
}

fn reg_of(token: &str) -> Option<usize> {
    token.parse::<usize>().ok()
}

/// The variables of a function body that never hold a negative value.
/// `tokenized` is the function's pre-tokenized instruction stream.
pub(crate) fn nonneg_vars(
    tokenized: &[Vec<&str>],
    param_names: &[String],
    is_global: impl Fn(&str) -> bool,
    is_user_function: impl Fn(&str) -> bool,
) -> HashSet<String> {
    let mut local_names: HashSet<&str> = param_names.iter().map(String::as_str).collect();
    for parts in tokenized {
        if parts.first() == Some(&"store") && parts.len() >= 3 {
            local_names.insert(parts[1]);
        }
    }
    let mut defs: HashMap<usize, Vec<Def>> = HashMap::new();
    let mut stores: Vec<(&str, Option<usize>)> = Vec::new();
    for i in 0..param_names.len() {
        defs.entry(i).or_default().push(Def::Unknown);
    }
    for parts in tokenized {
        let Some(&op) = parts.first() else { continue };
        let first = parts.get(1).and_then(|t| reg_of(t));
        let def = match op {
            "store" if parts.len() >= 3 => {
                stores.push((parts[1], reg_of(parts[2])));
                continue;
            }
            // count marks and source locations define no registers
            "mark" | "loc" => continue,
            "iconst" if parts.len() >= 3 => match parts[2].parse::<i64>() {
                Ok(v) if v >= 0 => Def::NonNeg,
                _ => Def::Unknown,
            },
            "load" if parts.len() >= 3 => Def::Load(parts[2]),
            "call"
                if parts.len() >= 3
                    && LENGTH_CALLS.contains(&parts[2])
                    && !is_user_function(parts[2])
                    && !is_global(parts[2])
                    && !local_names.contains(parts[2]) =>
            {
                Def::NonNeg
            }
            op if keeps_nonneg(op) && parts.len() >= 4 => {
                match (reg_of(parts[2]), reg_of(parts[3])) {
                    (Some(a), Some(b)) => Def::Both(a, b),
                    _ => Def::Unknown,
                }
            }
            _ => {
                for reg in parts[1..].iter().filter_map(|t| reg_of(t)) {
                    defs.entry(reg).or_default().push(Def::Unknown);
                }
                continue;
            }
        };
        if let Some(reg) = first {
            defs.entry(reg).or_default().push(def);
        }
    }

    let mut vars: HashSet<String> = stores
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| !param_names.iter().any(|p| p == name) && !is_global(name))
        .map(str::to_string)
        .collect();
    let mut memo: HashMap<usize, bool> = HashMap::new();
    let mut visiting: HashSet<usize> = HashSet::new();
    loop {
        memo.clear();
        let dropped: Vec<&str> = stores
            .iter()
            .filter(|(name, reg)| {
                vars.contains(*name)
                    && !reg.is_some_and(|r| {
                        visiting.clear();
                        reg_nonneg(r, &defs, &vars, &mut memo, &mut visiting)
                    })
            })
            .map(|(name, _)| *name)
            .collect();
        if dropped.is_empty() {
            return vars;
        }
        for name in dropped {
            vars.remove(name);
        }
    }
}

fn reg_nonneg(
    reg: usize,
    defs: &HashMap<usize, Vec<Def>>,
    vars: &HashSet<String>,
    memo: &mut HashMap<usize, bool>,
    visiting: &mut HashSet<usize>,
) -> bool {
    if let Some(&known) = memo.get(&reg) {
        return known;
    }
    if !visiting.insert(reg) {
        return false;
    }
    let result = match defs.get(&reg) {
        None => false,
        Some(list) => list.iter().all(|def| match *def {
            Def::NonNeg => true,
            Def::Load(name) => vars.contains(name),
            Def::Both(a, b) => {
                reg_nonneg(a, defs, vars, memo, visiting)
                    && reg_nonneg(b, defs, vars, memo, visiting)
            }
            Def::Unknown => false,
        }),
    };
    visiting.remove(&reg);
    memo.insert(reg, result);
    result
}

#[derive(Clone, Copy)]
enum RangeDef<'a> {
    Const(i64),
    Bounded(IntRange),
    Load(&'a str),
    Band(usize, usize),
    BorOrBxor(usize, usize),
    Shr(usize, usize),
    Shl(usize, usize),
    Add(usize, usize, bool),
    Sub(usize, usize, bool),
    Mul(usize, usize, bool),
    SDiv(usize, usize),
    SRem(usize, usize),
    URem(usize, usize),
    Unknown,
}

fn is_single_dest_ir_op(op: &str) -> bool {
    matches!(
        op,
        "fconst"
            | "strref"
            | "bnot"
            | "rotl64"
            | "rotr64"
            | "and"
            | "or"
            | "fadd"
            | "fsub"
            | "fmul"
            | "fdiv"
            | "feq"
            | "fneq"
            | "flt"
            | "fgt"
            | "flte"
            | "fgte"
            | "uaddc"
            | "usubc"
            | "umulc"
            | "udiv"
            | "eq"
            | "neq"
            | "lt"
            | "gt"
            | "lte"
            | "gte"
            | "ult"
            | "ugt"
            | "ulte"
            | "ugte"
            | "concat"
            | "concatn"
            | "appendn"
            | "callc"
            | "calli"
            | "salloc"
            | "optflag"
            | "optval"
            | "field"
            | "funcref"
            | "closure_ref"
            | "closure_stack"
            | "tuple_stack"
    )
}

fn is_no_dest_ir_op(op: &str) -> bool {
    matches!(
        op,
        "sstore" | "ret" | "ret2" | "brif" | "jmp" | "label" | "mark" | "loc"
    ) || op.starts_with(';')
        || op.starts_with('#')
        || op.starts_with("//")
}

/// Compute provable signed `[lo, hi]` bounds for local variables in a function
/// body using forward abstract interpretation with widening. Every non-param
/// local starts at `0` (matching `FuncLowerer`'s zero-init prologue) and joins
/// all stored values; after two updates to a variable, growing bounds widen to
/// `0`/`i64::MIN` or `i64::MAX` so loop accumulators converge in O(V) steps.
pub(crate) fn var_ranges(
    tokenized: &[Vec<&str>],
    param_names: &[String],
    nonneg_names: &HashSet<String>,
    is_global: impl Fn(&str) -> bool,
    is_user_function: impl Fn(&str) -> bool,
) -> HashMap<String, IntRange> {
    let mut local_names: HashSet<&str> = param_names.iter().map(String::as_str).collect();
    for parts in tokenized {
        if parts.first() == Some(&"store") && parts.len() >= 3 {
            local_names.insert(parts[1]);
        }
    }

    let mut defs: HashMap<usize, Vec<RangeDef>> = HashMap::new();
    let mut stores: Vec<(&str, Option<usize>)> = Vec::new();
    for i in 0..param_names.len() {
        defs.entry(i).or_default().push(RangeDef::Unknown);
    }

    for parts in tokenized {
        let Some(&op) = parts.first() else { continue };
        if op == "store" && parts.len() >= 3 {
            stores.push((parts[1], reg_of(parts[2])));
            continue;
        }
        if is_no_dest_ir_op(op) {
            continue;
        }
        if op == "rcall" {
            for idx in [1usize, 2usize] {
                if let Some(reg) = parts.get(idx).and_then(|t| reg_of(t)) {
                    defs.entry(reg).or_default().push(RangeDef::Unknown);
                }
            }
            continue;
        }
        let first = parts.get(1).and_then(|t| reg_of(t));
        let def = match op {
            "iconst" if parts.len() >= 3 => match parts[2].parse::<i64>() {
                Ok(v) => RangeDef::Const(v),
                Err(_) => RangeDef::Unknown,
            },
            "load" if parts.len() >= 3 => RangeDef::Load(parts[2]),
            "band" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::Band(a, b),
                _ => RangeDef::Unknown,
            },
            "bor" | "bxor" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::BorOrBxor(a, b),
                _ => RangeDef::Unknown,
            },
            "shr" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::Shr(a, b),
                _ => RangeDef::Unknown,
            },
            "shl" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::Shl(a, b),
                _ => RangeDef::Unknown,
            },
            "rotl32" | "rotr32" if parts.len() >= 4 => RangeDef::Bounded(IntRange {
                lo: 0,
                hi: u32::MAX as i64,
            }),
            "addc" | "addnsw" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::Add(a, b, true),
                _ => RangeDef::Unknown,
            },
            "add" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::Add(a, b, false),
                _ => RangeDef::Unknown,
            },
            "subc" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::Sub(a, b, true),
                _ => RangeDef::Unknown,
            },
            "sub" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::Sub(a, b, false),
                _ => RangeDef::Unknown,
            },
            "mulc" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::Mul(a, b, true),
                _ => RangeDef::Unknown,
            },
            "mul" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::Mul(a, b, false),
                _ => RangeDef::Unknown,
            },
            "div" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::SDiv(a, b),
                _ => RangeDef::Unknown,
            },
            "mod" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::SRem(a, b),
                _ => RangeDef::Unknown,
            },
            "urem" if parts.len() >= 4 => match (reg_of(parts[2]), reg_of(parts[3])) {
                (Some(a), Some(b)) => RangeDef::URem(a, b),
                _ => RangeDef::Unknown,
            },
            "call" if parts.len() >= 4 => {
                let fname = parts[2];
                let shadowed =
                    is_user_function(fname) || is_global(fname) || local_names.contains(fname);
                if !shadowed {
                    IntRange::call_result(fname).map_or(RangeDef::Unknown, RangeDef::Bounded)
                } else {
                    RangeDef::Unknown
                }
            }
            op if is_single_dest_ir_op(op) => RangeDef::Unknown,
            _ => {
                for reg in parts[1..].iter().filter_map(|t| reg_of(t)) {
                    defs.entry(reg).or_default().push(RangeDef::Unknown);
                }
                continue;
            }
        };
        if let Some(reg) = first {
            defs.entry(reg).or_default().push(def);
        }
    }

    let mut state: HashMap<&str, IntRange> = HashMap::new();
    for &(name, _) in &stores {
        if !param_names.iter().any(|p| p == name) && !is_global(name) {
            state.entry(name).or_insert(IntRange::exact(0));
        }
    }
    let mut changes: HashMap<&str, u8> = HashMap::new();
    let mut visiting: HashSet<usize> = HashSet::new();

    loop {
        let mut changed = false;
        for &(name, reg) in &stores {
            let Some(&old) = state.get(name) else {
                continue;
            };
            let rhs = match reg {
                Some(r) => {
                    visiting.clear();
                    eval_range(r, &defs, &state, &mut visiting)
                }
                None => IntRange::ANY,
            };
            let mut joined = old.join(rhs);
            if joined == old {
                continue;
            }
            let cnt = changes.entry(name).or_insert(0);
            *cnt = cnt.saturating_add(1);
            if *cnt > 2 {
                if joined.lo < old.lo {
                    joined.lo = if nonneg_names.contains(name) {
                        0
                    } else {
                        i64::MIN
                    };
                }
                if joined.hi > old.hi {
                    joined.hi = i64::MAX;
                }
            }
            if nonneg_names.contains(name) && joined.lo < 0 {
                joined.lo = 0;
            }
            if joined != old {
                state.insert(name, joined);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut out = HashMap::new();
    for (name, mut range) in state {
        if nonneg_names.contains(name) && range.lo < 0 {
            range.lo = 0;
        }
        if !range.is_any() {
            out.insert(name.to_string(), range);
        }
    }
    for name in nonneg_names {
        out.entry(name.clone()).or_insert(IntRange::NONNEG);
    }
    out
}

fn eval_range(
    reg: usize,
    defs: &HashMap<usize, Vec<RangeDef>>,
    state: &HashMap<&str, IntRange>,
    visiting: &mut HashSet<usize>,
) -> IntRange {
    if !visiting.insert(reg) {
        return IntRange::ANY;
    }
    let result = match defs.get(&reg) {
        None => IntRange::ANY,
        Some(list) if list.is_empty() => IntRange::ANY,
        Some(list) => {
            let mut acc: Option<IntRange> = None;
            for &def in list {
                let r = match def {
                    RangeDef::Const(c) => IntRange::exact(c),
                    RangeDef::Bounded(b) => b,
                    RangeDef::Load(name) => state.get(name).copied().unwrap_or(IntRange::ANY),
                    RangeDef::Band(a, b) => {
                        let ra = eval_range(a, defs, state, visiting);
                        let rb = eval_range(b, defs, state, visiting);
                        ra.band(rb)
                    }
                    RangeDef::BorOrBxor(a, b) => {
                        let ra = eval_range(a, defs, state, visiting);
                        let rb = eval_range(b, defs, state, visiting);
                        ra.bor_or_bxor(rb)
                    }
                    RangeDef::Shr(a, b) => {
                        let ra = eval_range(a, defs, state, visiting);
                        let rb = eval_range(b, defs, state, visiting);
                        ra.ushr(rb)
                    }
                    RangeDef::Shl(a, b) => {
                        let ra = eval_range(a, defs, state, visiting);
                        let rb = eval_range(b, defs, state, visiting);
                        ra.shl(rb)
                    }
                    RangeDef::Add(a, b, traps) => {
                        let ra = eval_range(a, defs, state, visiting);
                        let rb = eval_range(b, defs, state, visiting);
                        ra.add(rb, traps)
                    }
                    RangeDef::Sub(a, b, traps) => {
                        let ra = eval_range(a, defs, state, visiting);
                        let rb = eval_range(b, defs, state, visiting);
                        ra.sub(rb, traps)
                    }
                    RangeDef::Mul(a, b, traps) => {
                        let ra = eval_range(a, defs, state, visiting);
                        let rb = eval_range(b, defs, state, visiting);
                        ra.mul(rb, traps)
                    }
                    RangeDef::SDiv(a, b) => {
                        let ra = eval_range(a, defs, state, visiting);
                        let rb = eval_range(b, defs, state, visiting);
                        ra.sdiv(rb)
                    }
                    RangeDef::SRem(a, b) => {
                        let ra = eval_range(a, defs, state, visiting);
                        let rb = eval_range(b, defs, state, visiting);
                        ra.srem(rb)
                    }
                    RangeDef::URem(a, b) => {
                        let ra = eval_range(a, defs, state, visiting);
                        let rb = eval_range(b, defs, state, visiting);
                        ra.urem(rb)
                    }
                    RangeDef::Unknown => IntRange::ANY,
                };
                acc = Some(match acc {
                    Some(prev) => prev.join(r),
                    None => r,
                });
                if acc == Some(IntRange::ANY) {
                    break;
                }
            }
            acc.unwrap_or(IntRange::ANY)
        }
    };
    visiting.remove(&reg);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(body: &str, params: &[&str]) -> Vec<String> {
        let tokenized: Vec<Vec<&str>> = body
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<&str>>())
            .filter(|p| !p.is_empty())
            .collect();
        let params: Vec<String> = params.iter().map(|p| p.to_string()).collect();
        let mut out: Vec<String> = nonneg_vars(
            &tokenized,
            &params,
            |name| name.starts_with("__g_"),
            |name| name == "pith_auto_len",
        )
        .into_iter()
        .collect();
        out.sort();
        out
    }

    #[test]
    fn counter_and_sum_are_nonneg() {
        let body = "
            iconst 1 0
            store sum 1
            iconst 2 0
            store i 2
            label L11
            load 3 i
            load 4 n
            lt 5 3 4
            brif 5 L12 L13
            label L12
            load 6 sum
            load 7 i
            iconst 8 3
            mulc 9 7 8
            addc 10 6 9
            store sum 10
            load 11 i
            iconst 12 1
            addnsw 13 11 12
            store i 13
            jmp L11
            label L13
            load 14 sum
            ret 14
        ";
        assert_eq!(vars(body, &["n"]), ["i", "sum"]);
    }

    #[test]
    fn plain_add_is_unknown() {
        let body = "
            iconst 1 0
            store i 1
            load 2 i
            iconst 3 1
            add 4 2 3
            store i 4
        ";
        assert!(vars(body, &[]).is_empty());
    }

    #[test]
    fn negative_store_drops_dependents() {
        let body = "
            iconst 1 0
            store x 1
            load 2 x
            store y 2
            ret 2
            iconst 3 -5
            store x 3
        ";
        assert!(vars(body, &[]).is_empty());
    }

    #[test]
    fn unknown_sources() {
        let body = "
            load 1 n
            store a 1
            load 2 __g_total
            store b 2
            iconst 3 4
            iconst 4 1
            subc 5 3 4
            store c 5
            call 6 parse int 0
            store d 6
            call 7 pith_list_len int 1 0
            store e 7
            call 8 pith_auto_len int 1 0
            store f 8
            iconst 9 2
            store __g_total 9
        ";
        assert_eq!(vars(body, &["n"]), ["e"]);
    }

    #[test]
    fn parameter_register_is_unknown() {
        let body = "
            store a 0
            iconst 0 1
            store b 0
        ";
        assert!(vars(body, &["n"]).is_empty());
    }

    #[test]
    fn register_named_elsewhere_is_unknown() {
        let body = "
            iconst 1 7
            rcall 2 1 f int 0
            store a 1
            iconst 3 7
            store b 3
        ";
        assert_eq!(vars(body, &[]), ["b"]);
    }

    #[test]
    fn mutual_dependence() {
        let body = "
            iconst 1 0
            store a 1
            load 2 b
            iconst 3 2
            mulc 4 2 3
            store a 4
            load 5 a
            load 6 a
            addc 7 5 6
            store b 7
        ";
        assert_eq!(vars(body, &[]), ["a", "b"]);
        let poisoned = format!("{body}\niconst 8 -1\nstore b 8");
        assert!(vars(&poisoned, &[]).is_empty());
    }

    #[test]
    fn short_bytes_and_string_len_keys_are_nonneg() {
        let body = "
            call 1 bytes_len int 1 0
            store blen 1
            call 2 string_len int 1 0
            store slen 2
        ";
        assert_eq!(vars(body, &[]), ["blen", "slen"]);
    }

    #[test]
    fn div_and_mod_preserve_nonneg_for_nonneg_operands() {
        let body = "
            iconst 1 0
            store i 1
            load 2 i
            iconst 3 13
            mod 4 2 3
            store r 4
            load 5 i
            iconst 6 7
            div 7 5 6
            store q 7
            load 8 i
            iconst 9 -5
            mod 10 8 9
            store neg_div 10
        ";
        assert_eq!(vars(body, &[]), ["i", "q", "r"]);
    }

    fn ranges(body: &str, params: &[&str]) -> HashMap<String, IntRange> {
        let tokenized: Vec<Vec<&str>> = body
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<&str>>())
            .filter(|p| !p.is_empty())
            .collect();
        let params: Vec<String> = params.iter().map(|p| p.to_string()).collect();
        let nn = nonneg_vars(
            &tokenized,
            &params,
            |name| name.starts_with("__g_"),
            |name| name == "pith_auto_len",
        );
        var_ranges(
            &tokenized,
            &params,
            &nn,
            |name| name.starts_with("__g_"),
            |name| name == "pith_auto_len",
        )
    }

    #[test]
    fn interval_bounds_track_masks_shifts_and_widening() {
        let body = "
            load 1 x
            iconst 2 255
            band 3 1 2
            store masked 3
            load 4 x
            iconst 5 56
            shr 6 4 5
            store shifted 6
            load 7 x
            iconst 8 0
            shr 9 7 8
            store shift0 9
            load 10 masked
            load 11 shifted
            addc 12 10 11
            store sum 12
            subc 13 10 11
            store diff 13
            rotl32 14 1 5
            store rotated32 14
            iconst 15 0
            store ctr 15
            load 16 ctr
            iconst 17 1
            addc 18 16 17
            store ctr 18
            iconst 19 0
            store wrap 19
            load 20 wrap
            iconst 21 1
            add 22 20 21
            store wrap 22
        ";
        let r = ranges(body, &["x"]);
        assert_eq!(r.get("masked"), Some(&IntRange { lo: 0, hi: 255 }));
        assert_eq!(r.get("shifted"), Some(&IntRange { lo: 0, hi: 255 }));
        assert_eq!(r.get("shift0"), None);
        assert_eq!(r.get("sum"), Some(&IntRange { lo: 0, hi: 510 }));
        assert_eq!(r.get("diff"), Some(&IntRange { lo: -255, hi: 255 }));
        assert_eq!(
            r.get("rotated32"),
            Some(&IntRange {
                lo: 0,
                hi: u32::MAX as i64,
            })
        );
        assert_eq!(r.get("ctr"), Some(&IntRange::NONNEG));
        assert_eq!(r.get("wrap"), None);
    }
}
