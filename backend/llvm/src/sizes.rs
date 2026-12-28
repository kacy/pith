//! How large the values in a counted loop can get in one batch.
//!
//! An operation whose result has a bound needs no overflow check once a test ahead
//! of the batch shows that the bound fits. An element access at a fixed distance
//! from the counter needs no bounds check in the same way.

use crate::loops::{definitions, Counted, Defs};
use crate::program::Program;
use crate::runtime_info::{element_call, length_call, runtime_call, Kind};
use std::collections::{HashMap, HashSet};

/// Most passes between two polls. After a pass that calls something there is
/// always one.
pub(crate) const BATCH: usize = 512;

/// How large a value can get during one batch, as a recipe the outer loop
/// evaluates on the values it holds when the batch starts.
#[derive(Clone, Debug)]
pub(crate) enum Size {
    Const(u64),
    /// a variable's size now
    Now(String),
    /// the larger of the counter now and the batch's stop
    Counter,
    /// the largest element this batch reads at counter + offset in a list
    /// variable, found by reading them all first
    Scan(String, i64),
    Add(Box<Size>, Box<Size>),
    Mul(Box<Size>, Box<Size>),
    Max(Box<Size>, Box<Size>),
}

impl Size {
    /// The scans this recipe reads.
    pub(crate) fn scans<'s>(&'s self, found: &mut std::collections::BTreeSet<(&'s str, i64)>) {
        match self {
            Size::Scan(var, offset) => drop(found.insert((var, *offset))),
            Size::Add(a, b) | Size::Mul(a, b) | Size::Max(a, b) => {
                a.scans(found);
                b.scans(found);
            }
            Size::Const(_) | Size::Now(_) | Size::Counter => {}
        }
    }
}

/// What a counted loop's unchecked copy may leave out.
pub(crate) struct Copied<'a> {
    /// what its labels start with: "F" when some operations keep their checks,
    /// "V" when a scan of the elements showed that none needs one
    pub(crate) kind: &'static str,
    pub(crate) labels: HashSet<&'a str>,
    /// checked operations that fit, by result register
    pub(crate) fits: HashSet<&'a str>,
    /// element reads and stores that are in bounds, by line: the elements' address
    pub(crate) inside: HashMap<usize, String>,
}

/// An element read or store at `counter + offset` in a list, bytes or string
/// variable the loop does not reassign.
pub(crate) struct Access<'a> {
    pub(crate) line: usize,
    pub(crate) var: &'a str,
    pub(crate) offset: i64,
    pub(crate) kind: Kind,
    pub(crate) store: bool,
}

/// Bounds the values in one counted loop. A value with no bound has none
/// (`None`), and an operation that needs it keeps its check.
pub(crate) struct Sizes<'t, 'a> {
    pub(crate) region: &'t [Vec<&'a str>],
    pub(crate) counted: &'t Counted<'a>,
    pub(crate) defs: Defs<'a>,
    /// this function's variables. another task may write a global mid-batch.
    pub(crate) vars: &'t HashSet<String>,
    pub(crate) program: &'t Program<'t>,
    busy: Vec<&'a str>,
    /// element reads whose size a scan can find: the list variable and offset
    pub(crate) scans: HashMap<&'a str, (&'a str, i64)>,
}

impl<'t, 'a> Sizes<'t, 'a> {
    pub(crate) fn new(region: &'t [Vec<&'a str>], counted: &'t Counted<'a>, vars: &'t HashSet<String>, program: &'t Program<'t>) -> Self {
        Sizes { region, counted, defs: definitions(region), vars, program, busy: Vec::new(), scans: HashMap::new() }
    }

    pub(crate) fn join(a: Size, b: Size, how: fn(Box<Size>, Box<Size>) -> Size) -> Size {
        how(Box::new(a), Box::new(b))
    }

    fn def(&self, r: &str) -> Option<&'t Vec<&'a str>> {
        self.region.get(self.defs.get(r).copied().flatten()?)
    }

    fn constant(&self, r: &str) -> Option<i64> {
        self.def(r).filter(|d| d[0] == "iconst").and_then(|d| d[2].parse().ok())
    }

    pub(crate) fn reg(&mut self, r: &str) -> Option<Size> {
        let t = self.def(r)?;
        match t[0] {
            "iconst" => Some(Size::Const(t[2].parse::<i64>().ok()?.unsigned_abs())),
            "load" => self.var(t[2]),
            "shl" => {
                let by = self.constant(t[3]).filter(|k| (0..63).contains(k))?;
                Some(Self::join(self.reg(t[2])?, Size::Const(1 << by), Size::Mul))
            }
            "addc" | "subc" | "addnsw" => Some(Self::join(self.reg(t[2])?, self.reg(t[3])?, Size::Add)),
            "mulc" => Some(Self::join(self.reg(t[2])?, self.reg(t[3])?, Size::Mul)),
            "div" => self.reg(t[2]),
            "mod" => self.reg(t[3]),
            "band" | "and" => {
                // a mask that is a constant with a clear sign bit
                let mask = [t[2], t[3]].iter().find_map(|r| {
                    let d = self.def(r)?;
                    let k = if d[0] == "iconst" { d[2].parse::<i64>().ok()? } else { -1 };
                    (k >= 0).then_some(k as u64)
                })?;
                Some(Size::Const(mask))
            }
            "eq" | "neq" | "lt" | "gt" | "lte" | "gte" | "ult" | "ugt" | "ulte" | "ugte" => Some(Size::Const(1)),
            "call" if self.scans.contains_key(r) => {
                let (var, offset) = self.scans[r];
                Some(Size::Scan(var.to_string(), offset))
            }
            "call" if !self.program.is_builtin(t[2], self.vars) => None,
            "call" => match t[2] {
                "bytes_get" | "bytes_get_strict" | "byte_at" | "pith_cstring_byte_at" | "pith_cstring_byte_at_strict" => {
                    Some(Size::Const(256))
                }
                "min" | "max" => Some(Self::join(self.reg(t[5])?, self.reg(t[6])?, Size::Max)),
                _ => None,
            },
            _ => None,
        }
    }

    fn stores(&self, v: &str) -> impl Iterator<Item = (usize, &'t Vec<&'a str>)> + use<'t, 'a, '_> {
        let v = v.to_string();
        self.region.iter().enumerate().filter(move |(_, t)| t.first() == Some(&"store") && t[1] == v)
    }

    /// `k` when the register holds counter + k at line `at` of the region, for
    /// the counter the pass began with.
    fn offset(&self, r: &str, at: usize) -> Option<i64> {
        let t = self.def(r)?;
        let k = match t[0] {
            "load" if t[2] == self.counted.iv => self.counted.moved[self.defs[r]?]?,
            "load" if self.vars.contains(t[2]) => {
                // a copy of the counter, made on every pass ahead of this read. a
                // store of the variable to itself is not one.
                let mut stores = self.stores(t[2]);
                let (line, store) = stores.next()?;
                let entry = self.region.iter().position(|t| t.first() == Some(&"label") && t[1] == self.counted.stay)?;
                let entry = if self.counted.exit.is_some() { entry } else { 0 };
                let straight = line > entry && !self.region[entry + 1..line].iter().any(|t| t.first() == Some(&"label"));
                if stores.next().is_some() || !straight || line >= at {
                    return None;
                }
                self.offset(store[2], line)?
            }
            "addc" | "add" | "addnsw" => self.offset(t[2], at)?.checked_add(self.constant(t[3])?)?,
            "subc" | "sub" => self.offset(t[2], at)?.checked_sub(self.constant(t[3])?)?,
            _ => return None,
        };
        (k.unsigned_abs() < 1 << 20).then_some(k)
    }

    /// The accesses one test per batch can cover.
    pub(crate) fn accesses(&self) -> Vec<Access<'a>> {
        let mut found = Vec::new();
        let mut releases = false;
        for (line, t) in self.region.iter().enumerate() {
            let Some((name, args)) = runtime_call(t) else { continue };
            let Some((kind, store)) = element_call(name).filter(|_| self.program.is_builtin(name, self.vars)) else { continue };
            let from = self.def(args[0]).filter(|d| d[0] == "load" && self.vars.contains(d[2]) && self.stores(d[2]).next().is_none());
            match from.and_then(|d| Some((d[2], self.offset(args[1], line)?))) {
                Some((var, offset)) => found.push(Access { line, var, offset, kind, store }),
                // a store that may release the old element could free a list this
                // loop only borrows, unless the test shows that it holds plain words
                None => releases |= store && !name.contains("scalar"),
            }
        }
        if releases { Vec::new() } else { found }
    }

    /// The checked operations with a bound, and the bounds.
    pub(crate) fn covered(&mut self) -> (HashSet<&'a str>, Vec<Size>) {
        let region = self.region;
        let steps = self.counted.steps.clone();
        let checked = region.iter().filter(|t| matches!(t.first(), Some(&("addc" | "subc" | "mulc"))) && !steps.contains(&t[1]));
        checked.filter_map(|t| Some((t[1], self.reg(t[1])?))).unzip()
    }

    /// Whether reading a batch's integers first could leave the loop with no
    /// check at all, so that it can run as vector code. If so, `scans` is
    /// filled in and the result names the lists scanned and the lists stored to,
    /// which must differ. A list both read and stored to keeps its scanned
    /// values only when each pass reads an element before it stores the same one.
    pub(crate) fn scan(&mut self, accesses: &[Access<'a>]) -> Option<Vec<(&'a str, &'a str)>> {
        let covers = |line: usize| accesses.iter().any(|a| a.line == line);
        // a function of the program's own with one of these names can do anything
        let computes = |name: &str| self.program.is_builtin(name, self.vars) && (matches!(name, "min" | "max") || length_call(name).is_some());
        let simple = self.region.iter().enumerate().all(|(line, t)| match t.first().copied() {
            Some("call") => covers(line) || computes(t[2]),
            Some("rcall") => covers(line),
            Some("sstore" | "div" | "mod") => false,
            _ => true,
        });
        let region = self.region;
        let ints: Vec<&Access<'a>> =
            accesses.iter().filter(|a| a.kind == Kind::List && !a.store && region[a.line][3] != "float" && region[a.line][0] == "call").collect();
        let stores = || accesses.iter().filter(|a| a.store);
        let kept = |a: &Access<'a>| stores().filter(|s| s.var == a.var).all(|s| s.offset == a.offset && s.line > a.line);
        if !simple || ints.is_empty() || !ints.iter().all(|a| kept(a)) {
            return None;
        }
        let steps = &self.counted.steps;
        let checks = region.iter().filter(|t| matches!(t.first(), Some(&("addc" | "subc" | "mulc"))) && !steps.contains(&t[1])).count();
        if self.covered().0.len() == checks {
            return None;
        }
        self.scans = ints.iter().map(|a| (region[a.line][1], (a.var, a.offset))).collect();
        let (covered, tests) = self.covered();
        let mut needed = std::collections::BTreeSet::new();
        tests.iter().for_each(|t| t.scans(&mut needed));
        // two words at a time, only a straight loop from one list into another
        // makes up for reading the list twice
        let straight = region.iter().filter(|t| t.first() == Some(&"brif")).count() == 1;
        let worth = self.program.wide || needed.len() == 1 && straight && stores().next().is_some();
        if covered.len() != checks || !worth {
            self.scans.clear();
            return None;
        }
        Some(ints.iter().flat_map(|a| stores().filter(|s| s.var != a.var).map(|s| (a.var, s.var))).collect())
    }

    fn var(&mut self, v: &'a str) -> Option<Size> {
        if v == self.counted.iv {
            return Some(Size::Counter);
        }
        if self.busy.contains(&v) || !self.vars.contains(v) {
            return None;
        }
        let region = self.region;
        let mut held = Size::Now(v.to_string());
        let mut grows: Option<Size> = None;
        self.busy.push(v);
        for t in region.iter().filter(|t| t.first() == Some(&"store") && t[1] == v) {
            let d = self.def(t[2]);
            // `v = v + step`, once a pass, moves v by at most BATCH steps
            let step = d.filter(|d| matches!(d[0], "addc" | "subc")).and_then(|d| {
                let own = |r: &str| self.def(r).is_some_and(|l| l[0] == "load" && l[2] == v);
                if own(d[2]) { Some(d[3]) } else if d[0] == "addc" && own(d[3]) { Some(d[2]) } else { None }
            });
            let size = self.reg(step.unwrap_or(t[2]));
            let Some(size) = size else {
                self.busy.pop();
                return None;
            };
            if step.is_some() {
                let all = Self::join(size, Size::Const(BATCH as u64), Size::Mul);
                grows = Some(match grows { Some(g) => Self::join(g, all, Size::Add), None => all });
            } else {
                held = Self::join(held, size, Size::Max);
            }
        }
        self.busy.pop();
        Some(match grows { Some(g) => Self::join(held, g, Size::Add), None => held })
    }
}
