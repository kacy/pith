//! Moves list header reads out of loops that cannot change a list.
//!
//! `xs[i]`, `xs[i] = v` and `xs.len()` read the list's header (magic word,
//! element size, length, data pointer) on every use. Cranelift hoists only
//! loads it may treat as constant for the whole function, and a list header
//! is not: a push changes its length and data pointer. Only the runtime
//! changes a header, though, and always inside a call, so in a loop that
//! makes no calls every header read gives the same answer on each pass. This
//! pass moves those reads, and the address arithmetic they need, to the block
//! that enters the loop. Cranelift's own loop-invariant motion then lifts the
//! checks built on them.
//!
//! The header reads are marked with `HEADER_FLAGS`: they cannot trap, because
//! the codegen points them at mapped memory whatever the handle holds, so
//! running one before its guard is safe. Some runtime calls are known to
//! leave every list header alone (see `keep_calls`), and a loop may make
//! those.
//!
//! A string is different: it never changes, so its header reads the same for
//! as long as it lives, whatever is called in between. In a loop that makes
//! other calls the pass moves string headers only.

use cranelift::codegen::cursor::{Cursor, FuncCursor};
use cranelift::codegen::dominator_tree::DominatorTree;
use cranelift::codegen::flowgraph::ControlFlowGraph;
use cranelift::codegen::ir::{
    condcodes::IntCC, instructions::BlockArg, AliasRegion, Block, ExternalName, Function, Inst,
    InstBuilder, InstructionData, MemFlags, Opcode, Type, Value, ValueDef,
};
#[cfg(test)]
use cranelift::codegen::ir::UserExternalName;
use cranelift::codegen::loop_analysis::{Loop, LoopAnalysis};
use pith_runtime::abi::{BYTES_MAGIC_OFFSET, CSTRING_MAGIC_OFFSET, CSTRING_STATIC_MAGIC, LIST_MAGIC};
use std::collections::{HashMap, HashSet};

/// The flags the codegen puts on a list or bytes header read, and the mark
/// this pass looks for. The table region keeps Cranelift's redundant-load pass
/// from treating element stores as writes to a header while still letting
/// releasing calls (`pith_bytes_release`, etc.) invalidate stale handles.
///
/// Deliberately omits `notrap` and `can_move`: header probes read from handles
/// that may only be valid inside a dominating branch (e.g. `Result[Bytes, String]`
/// `Ok` arm), so Cranelift's e-graph must never speculatively hoist them above
/// dominating guards. Only `hoist_list_headers` moves them, and only when the
/// load executes unconditionally on every loop entry OR its handle is already
/// proven dereferenceable before loop entry with no intervening releasing call.
pub(crate) const HEADER_FLAGS: MemFlags =
    MemFlags::new().with_alias_region(Some(AliasRegion::Table));

/// The flags on the read of a struct field whose value stays alive until the
/// function returns (`lasts` in docs/ir-contract.md), and the mark this pass
/// looks for. The compiler only says so of a field that nothing stores to once
/// the struct is made, so the read gets a region that no store uses.
///
/// The value is a list, bytes or a string when the function reads it as one.
/// Its header may then be read wherever the value is known, whatever has been
/// released or called since. That also holds once the function is inlined:
/// only its own code uses the value.
pub(crate) const LASTING_FLAGS: MemFlags =
    MemFlags::new().with_alias_region(Some(AliasRegion::Vmctx));

/// Runtime function-index sets used by `hoist_list_headers_with_calls`.
#[derive(Clone, Copy, Default)]
pub(crate) struct HoistCallSets<'a> {
    /// Calls that leave all list/bytes/cstring headers unchanged and never free handles.
    pub(crate) keep_calls: &'a [u32],
    /// Module-local user functions proven transitively header-preserving (no indirect
    /// calls, no `Table`-region stores, and every direct call stays in `keep_calls`).
    pub(crate) extra_keep_calls: Option<&'a HashSet<u32>>,
    /// Non-mutating constructors returning a live `List` handle (magic at offset 0).
    pub(crate) alloc_list: &'a [u32],
    /// Non-mutating constructors returning a live `Bytes` handle (magic at `BYTES_MAGIC_OFFSET`).
    pub(crate) alloc_bytes: &'a [u32],
    /// Non-mutating constructors returning a live `CString` handle (magic at `CSTRING_MAGIC_OFFSET`).
    pub(crate) alloc_cstring: &'a [u32],
    /// `List` retain calls (validate/dereference `arg0` at offset 0 and bump refcount).
    pub(crate) retain_list: &'a [u32],
    /// `Bytes` retain calls (validate/dereference `arg0` at `BYTES_MAGIC_OFFSET` and bump refcount).
    pub(crate) retain_bytes: &'a [u32],
    /// `CString` retain calls (validate/dereference `arg0` at `CSTRING_MAGIC_OFFSET` and bump refcount).
    pub(crate) retain_cstring: &'a [u32],
    /// `List` release calls (no-op on `0`, non-freeing when `delta >= 1`).
    pub(crate) release_list: &'a [u32],
    /// `Bytes` release calls (no-op on `0`, non-freeing when `delta >= 1`).
    pub(crate) release_bytes: &'a [u32],
    /// `CString` release calls (no-op on `0`, non-freeing when `delta >= 1`).
    pub(crate) release_cstring: &'a [u32],
    /// Other release calls that are guaranteed no-ops when passed `0`.
    pub(crate) release_other: &'a [u32],
    /// Calls that may mutate a list's length/data pointer (invalidating cached CSE
    /// field loads) without freeing any existing handle or consuming caller refs.
    pub(crate) preserve_live: &'a [u32],
}

impl HoistCallSets<'_> {
    #[inline]
    pub(crate) fn is_keep_call(&self, idx: u32) -> bool {
        self.keep_calls.contains(&idx)
            || self
                .extra_keep_calls
                .is_some_and(|extra| extra.contains(&idx))
    }

    /// Whether `idx` releases a handle of any kind.
    pub(crate) fn is_release(&self, idx: u32) -> bool {
        [self.release_list, self.release_bytes, self.release_cstring, self.release_other]
            .iter()
            .any(|set| set.contains(&idx))
    }
}

/// Hoist the list header reads in `func`'s loops that call nothing outside
/// `keep_calls`, the module indexes of runtime functions that never change a
/// list header.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn hoist_list_headers(func: &mut Function, keep_calls: &[u32]) {
    let calls = HoistCallSets {
        keep_calls,
        ..HoistCallSets::default()
    };
    hoist_list_headers_with_calls(func, &calls);
}

/// Hoist loop-invariant `HEADER_FLAGS` loads (from guaranteed entry blocks or
/// for handles already proven dereferenceable before loop entry) and CSE
/// dominating `HEADER_FLAGS` loads across header-preserving regions.
pub(crate) fn hoist_list_headers_with_calls(func: &mut Function, calls: &HoistCallSets<'_>) {
    func.dfg.resolve_all_aliases();
    let reads_a_header = func
        .layout
        .blocks()
        .any(|b| func.layout.block_insts(b).any(|inst| is_header_read(func, inst)));
    if !reads_a_header {
        return;
    }
    let cfg = ControlFlowGraph::with_function(func);
    let domtree = DominatorTree::with_function(func, &cfg);
    let mut loops = LoopAnalysis::new();
    loops.compute(func, &cfg, &domtree);
    let rpo: Vec<Block> = domtree.cfg_rpo().copied().collect();
    if rpo.is_empty() {
        return;
    }
    let trivial_copies = function_trivial_copies(func, &cfg, &domtree, &rpo);
    // which handles are live matters only where there is a loop to enter
    let has_loops = loops.loops().next().is_some();
    let (mut proven_out, safe_releases) =
        compute_proven_live(func, &cfg, &rpo, calls, &trivial_copies, has_loops);

    let body = |lp: Loop| -> Vec<Block> {
        rpo.iter()
            .copied()
            .filter(|&b| loops.is_in_loop(b, lp))
            .collect()
    };

    // inner loops first, so a read lifted out of an inner loop can then be
    // lifted out of the loop around it
    let mut order: Vec<Loop> = loops.loops().collect();
    order.sort_by_key(|&lp| std::cmp::Reverse(loops.loop_level(loops.loop_header(lp)).level()));
    for lp in order {
        let blocks = body(lp);
        let Some(entry) = single_entry(func, &cfg, &loops, lp) else {
            continue;
        };
        let movable = Movable::in_blocks(func, &blocks, calls, &safe_releases);
        let Some(at) = func.layout.last_inst(entry) else {
            continue;
        };
        let mut copies = loop_copies(func, &cfg, &domtree, &blocks);
        for (&k, &v) in &trivial_copies {
            copies.entry(k).or_insert(v);
        }
        // Transitive resolution so a loop phi copying a trivial outer phi maps
        // straight to the dominating canonical value.
        let resolved_copies: HashMap<Value, Value> = copies
            .keys()
            .map(|&k| (k, resolve_copy(func, &copies, k)))
            .collect();
        let copies = resolved_copies;
        let mut proven_at_entry = proven_out.get(&entry).cloned().unwrap_or_default();
        let guaranteed = guaranteed_entry_blocks(func, &loops, lp);
        let mut hoist = Hoist {
            func: &mut *func,
            loops: &loops,
            lp,
            at,
            copies,
            movable,
        };

        // Pass 1: guaranteed entry blocks (before any trap/call/branch). Any
        // header load hoisted here executes unconditionally on loop entry, so
        // it also proves its handle dereferenceable for the rest of the loop.
        'blocks: for block in guaranteed {
            let insts: Vec<Inst> = hoist.func.layout.block_insts(block).collect();
            for inst in insts {
                if is_header_read(hoist.func, inst) {
                    let proof = classify_header_load(hoist.func, inst, &hoist.copies)
                        .map(|a| a.proof_key());
                    if !hoist.try_inst(inst, &proven_at_entry, true) {
                        // This header read stayed in the block and may trap, so
                        // do not hoist any later header read past it.
                        break 'blocks;
                    }
                    if let Some(key) = proof {
                        proven_at_entry.insert(key);
                    }
                    continue;
                }
                let op = hoist.func.dfg.insts[inst].opcode();
                if op == Opcode::Jump {
                    break;
                }
                if op.can_trap() || op.is_call() || op.is_branch() || op.is_terminator() {
                    break 'blocks;
                }
            }
        }

        // Pass 2: all blocks of `lp`, hoisting ONLY header loads whose handle
        // is already proven dereferenceable at `entry` (either before loop
        // entry with no intervening releasing call, or via Pass 1).
        if !proven_at_entry.is_empty() {
            for &block in &blocks {
                let insts: Vec<Inst> = hoist.func.layout.block_insts(block).collect();
                for inst in insts {
                    if !is_header_read(hoist.func, inst) {
                        continue;
                    }
                    let Some(access) = classify_header_load(hoist.func, inst, &hoist.copies) else {
                        continue;
                    };
                    if !matches!(access, HeaderAccess::Direct { .. })
                        && proven_at_entry.contains(&access.proof_key())
                    {
                        let _ = hoist.try_inst(inst, &proven_at_entry, false);
                    }
                }
            }
        }

        if let Some(entry_set) = proven_out.get_mut(&entry) {
            entry_set.extend(proven_at_entry.iter().copied());
        }
    }

    // Pass 3: sound guarded preheaders for top-tested pure-header loops that
    // still have a loop-invariant HEADER_FLAGS load at the top of their loop
    // body (before any trap, call, or branch). Evaluating the loop header's
    // pure condition once in `entry` lets us place those loads in a new
    // `guarded_preheader` block that executes if and only if the loop enters
    // its first iteration — never speculatively on a 0-iteration loop.
    let mut cfg = cfg;
    let mut domtree = domtree;
    let mut rpo = rpo;
    let mut trivial_copies = trivial_copies;
    let mut attempted_headers: HashSet<Block> = HashSet::new();
    loop {
        let mut order: Vec<Loop> = loops.loops().collect();
        order.sort_by_key(|&lp| std::cmp::Reverse(loops.loop_level(loops.loop_header(lp)).level()));
        let mut did_one = false;
        for lp in order {
            let header = loops.loop_header(lp);
            if !attempted_headers.insert(header) {
                continue;
            }
            let blocks: Vec<Block> = rpo
                .iter()
                .copied()
                .filter(|&b| loops.is_in_loop(b, lp))
                .collect();
            let movable = Movable::in_blocks(func, &blocks, calls, &safe_releases);
            let Some(entry) = single_entry(func, &cfg, &loops, lp) else {
                continue;
            };
            let proven_at_entry = proven_out.get(&entry).cloned().unwrap_or_default();
            if try_guarded_preheader(
                func,
                &cfg,
                &domtree,
                &loops,
                lp,
                entry,
                &blocks,
                &trivial_copies,
                &proven_at_entry,
                movable,
            ) {
                did_one = true;
                break;
            }
        }
        if !did_one {
            break;
        }
        cfg = ControlFlowGraph::with_function(func);
        domtree = DominatorTree::with_function(func, &cfg);
        loops.compute(func, &cfg, &domtree);
        rpo = domtree.cfg_rpo().copied().collect();
        trivial_copies = function_trivial_copies(func, &cfg, &domtree, &rpo);
    }

    // Deduplicate identical HEADER_FLAGS loads across header-preserving
    // regions (in particular, hoisted preheaders and repeated accesses after
    // inline fast-path fallbacks).
    cse_header_loads(
        func,
        &cfg,
        &domtree,
        &rpo,
        calls,
        &safe_releases,
        &trivial_copies,
    );

    // No more headers move, so a check that is still in place, and that no
    // other access shares, need not be written for moving.
    super::handle_checks::branch_on_handles(func, &cfg, &domtree);
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum HeaderAccess {
    Magic {
        handle: Value,
        offset: i32,
        stand_in_off: i64,
        ty: Type,
    },
    Field {
        handle: Value,
        magic_off: i32,
        expected_magic: i64,
        offset: i32,
        ty: Type,
    },
    Direct {
        handle: Value,
        offset: i32,
        ty: Type,
    },
}

impl HeaderAccess {
    fn proof_key(self) -> (Value, i32) {
        match self {
            HeaderAccess::Magic { handle, offset, .. } => (handle, offset),
            HeaderAccess::Field {
                handle, magic_off, ..
            } => (handle, magic_off),
            HeaderAccess::Direct { handle, offset, .. } => (handle, offset),
        }
    }
}

pub(super) fn resolve_copy(func: &Function, copies: &HashMap<Value, Value>, mut v: Value) -> Value {
    for _ in 0..64 {
        let r = func.dfg.resolve_aliases(v);
        match copies.get(&r).copied() {
            Some(next) if next != r => v = next,
            _ => return r,
        }
    }
    func.dfg.resolve_aliases(v)
}

pub(super) fn const_i64(func: &Function, copies: &HashMap<Value, Value>, v: Value) -> Option<i64> {
    let v = resolve_copy(func, copies, v);
    let ValueDef::Result(inst, _) = func.dfg.value_def(v) else {
        return None;
    };
    match func.dfg.insts[inst] {
        InstructionData::UnaryImm {
            opcode: Opcode::Iconst,
            imm,
        } => Some(i64::from(imm)),
        _ => None,
    }
}

fn is_global_value(func: &Function, copies: &HashMap<Value, Value>, v: Value) -> bool {
    let v = resolve_copy(func, copies, v);
    let ValueDef::Result(inst, _) = func.dfg.value_def(v) else {
        return false;
    };
    matches!(
        func.dfg.insts[inst],
        InstructionData::UnaryGlobalValue {
            opcode: Opcode::GlobalValue | Opcode::SymbolValue,
            ..
        }
    )
}

/// If `v` is the `.rodata` sentinel address (`global_value` / legalized
/// `symbol_value`, or `iadd`/`iadd_imm` of it and a constant offset), return
/// the constant byte offset added to it.
fn sentinel_stand_in_offset(
    func: &Function,
    copies: &HashMap<Value, Value>,
    v: Value,
) -> Option<i64> {
    let v = resolve_copy(func, copies, v);
    let ValueDef::Result(inst, _) = func.dfg.value_def(v) else {
        return None;
    };
    match func.dfg.insts[inst] {
        InstructionData::UnaryGlobalValue {
            opcode: Opcode::GlobalValue | Opcode::SymbolValue,
            ..
        } => Some(0),
        InstructionData::BinaryImm64 {
            opcode: Opcode::IaddImm,
            arg,
            imm,
        } => {
            if is_global_value(func, copies, arg) {
                Some(i64::from(imm))
            } else {
                None
            }
        }
        InstructionData::Binary {
            opcode: Opcode::Iadd,
            args: [a, b],
        } => {
            if is_global_value(func, copies, a) {
                const_i64(func, copies, b)
            } else if is_global_value(func, copies, b) {
                const_i64(func, copies, a)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Match `icmp`/`icmp_imm(Equal, magic_or_folded, expected_magic)` where `magic`
/// is a `HEADER_FLAGS` magic load on `expected_handle`.
fn match_magic_cmp(
    func: &Function,
    copies: &HashMap<Value, Value>,
    val: Value,
    expected_handle: Value,
) -> Option<(i32, i64)> {
    let val = resolve_copy(func, copies, val);
    let ValueDef::Result(cmp_inst, _) = func.dfg.value_def(val) else {
        return None;
    };
    let (lhs, expected_magic) = match func.dfg.insts[cmp_inst] {
        InstructionData::IntCompareImm {
            opcode: Opcode::IcmpImm,
            cond: IntCC::Equal,
            arg,
            imm,
        } => (arg, i64::from(imm)),
        InstructionData::IntCompare {
            opcode: Opcode::Icmp,
            cond: IntCC::Equal,
            args: [a, b],
        } => {
            if let Some(imm) = const_i64(func, copies, b) {
                (a, imm)
            } else if let Some(imm) = const_i64(func, copies, a) {
                (b, imm)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let mut magic_val = resolve_copy(func, copies, lhs);
    if let ValueDef::Result(bor_inst, _) = func.dfg.value_def(magic_val) {
        match func.dfg.insts[bor_inst] {
            InstructionData::BinaryImm64 {
                opcode: Opcode::BorImm,
                arg: inner,
                imm: bor_imm,
            } if i64::from(bor_imm) == 1 => {
                magic_val = resolve_copy(func, copies, inner);
            }
            InstructionData::Binary {
                opcode: Opcode::Bor,
                args: [a, b],
            } => {
                if const_i64(func, copies, b) == Some(1) {
                    magic_val = resolve_copy(func, copies, a);
                } else if const_i64(func, copies, a) == Some(1) {
                    magic_val = resolve_copy(func, copies, b);
                }
            }
            _ => {}
        }
    }
    let ValueDef::Result(load_inst, _) = func.dfg.value_def(magic_val) else {
        return None;
    };
    if !is_header_read(func, load_inst) {
        return None;
    }
    let InstructionData::Load {
        arg: m_arg,
        offset: m_off,
        ..
    } = func.dfg.insts[load_inst]
    else {
        return None;
    };
    let m_addr = resolve_copy(func, copies, m_arg);
    let ValueDef::Result(sel_inst, _) = func.dfg.value_def(m_addr) else {
        return None;
    };
    let InstructionData::Ternary {
        opcode: Opcode::Select,
        args: [_, m_true, m_false],
    } = func.dfg.insts[sel_inst]
    else {
        return None;
    };
    sentinel_stand_in_offset(func, copies, m_false)?;
    if resolve_copy(func, copies, m_true) != expected_handle {
        return None;
    }
    Some((i32::from(m_off), expected_magic))
}

fn extract_magic_guard(
    func: &Function,
    copies: &HashMap<Value, Value>,
    cond: Value,
    expected_handle: Value,
) -> Option<(i32, i64)> {
    let cond = resolve_copy(func, copies, cond);
    let ValueDef::Result(inst, _) = func.dfg.value_def(cond) else {
        return None;
    };
    let InstructionData::Binary {
        opcode: Opcode::Band,
        args: [a, b],
    } = func.dfg.insts[inst]
    else {
        return None;
    };
    match_magic_cmp(func, copies, a, expected_handle)
        .or_else(|| match_magic_cmp(func, copies, b, expected_handle))
}

fn classify_header_load(
    func: &Function,
    inst: Inst,
    copies: &HashMap<Value, Value>,
) -> Option<HeaderAccess> {
    let InstructionData::Load {
        opcode: Opcode::Load,
        flags,
        arg,
        offset,
    } = func.dfg.insts[inst]
    else {
        return None;
    };
    if flags != HEADER_FLAGS {
        return None;
    }
    let res = *func.dfg.inst_results(inst).first()?;
    let ty = func.dfg.value_type(res);
    let off = i32::from(offset);
    let addr = resolve_copy(func, copies, arg);
    if let ValueDef::Result(sel_inst, _) = func.dfg.value_def(addr) {
        if let InstructionData::Ternary {
            opcode: Opcode::Select,
            args: [cond, true_val, false_val],
        } = func.dfg.insts[sel_inst]
        {
            if let Some(stand_in_off) = sentinel_stand_in_offset(func, copies, false_val) {
                let handle = resolve_copy(func, copies, true_val);
                if let Some((magic_off, expected_magic)) =
                    extract_magic_guard(func, copies, cond, handle)
                {
                    return Some(HeaderAccess::Field {
                        handle,
                        magic_off,
                        expected_magic,
                        offset: off,
                        ty,
                    });
                }
                return Some(HeaderAccess::Magic {
                    handle,
                    offset: off,
                    stand_in_off,
                    ty,
                });
            }
        }
    }
    Some(HeaderAccess::Direct {
        handle: addr,
        offset: off,
        ty,
    })
}

fn call_user_index(func: &Function, inst: Inst) -> Option<u32> {
    let InstructionData::Call { func_ref, .. } = func.dfg.insts[inst] else {
        return None;
    };
    let ExternalName::User(name) = func.dfg.ext_funcs[func_ref].name else {
        return None;
    };
    let callee = &func.params.user_named_funcs()[name];
    if callee.namespace == 0 {
        Some(callee.index)
    } else {
        None
    }
}

fn call_arg0(func: &Function, inst: Inst) -> Option<Value> {
    let InstructionData::Call { args, .. } = func.dfg.insts[inst] else {
        return None;
    };
    args.as_slice(&func.dfg.value_lists)
        .first()
        .copied()
        .map(|v| func.dfg.resolve_aliases(v))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HandleKind {
    List,
    Bytes,
    CString,
}

// Kind-scoped invalidation relies on distinct magic offsets for each handle kind.
const _: () = assert!(0 != BYTES_MAGIC_OFFSET);
const _: () = assert!(0 != CSTRING_MAGIC_OFFSET);
const _: () = assert!(BYTES_MAGIC_OFFSET != CSTRING_MAGIC_OFFSET);

impl HandleKind {
    fn magic_offset(self) -> i32 {
        match self {
            HandleKind::List => 0,
            HandleKind::Bytes => BYTES_MAGIC_OFFSET,
            HandleKind::CString => CSTRING_MAGIC_OFFSET,
        }
    }

    /// Leaf handle types (`Bytes` and `CString`) hold only raw byte buffers with
    /// no child handles or destructors, so freeing one cannot free or alter any
    /// handle of a different kind.
    fn is_leaf(self) -> bool {
        matches!(self, HandleKind::Bytes | HandleKind::CString)
    }
}

/// Sound lower bound on ownership of a handle value by this function activation.
///
/// The invariant across all live SSA values is: for every live heap object `O`,
/// the number of references currently owned by this function activation is at
/// least `1 + sum_{val(v) == O} delta(v)` whenever any `Owned` / non-zero
/// `ZeroOrOwned` value evaluates to `O`. Credit transfers across block-parameter
/// edges strictly conserve `sum(delta)`, so any `release_K(x)` where `x` is
/// `Zero` or has matching kind `K` and `delta >= 1` is mathematically guaranteed
/// never to drop `O`'s reference count to zero or free any object in memory.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnedState {
    Zero,
    Owned { kind: HandleKind, delta: u8 },
    ZeroOrOwned { kind: HandleKind, delta: u8 },
}

impl OwnedState {
    fn delta(self) -> u8 {
        match self {
            OwnedState::Zero => 0,
            OwnedState::Owned { delta, .. } | OwnedState::ZeroOrOwned { delta, .. } => delta,
        }
    }

    fn with_delta(self, new_delta: u8) -> Self {
        match self {
            OwnedState::Zero => OwnedState::Zero,
            OwnedState::Owned { kind, .. } => OwnedState::Owned {
                kind,
                delta: new_delta,
            },
            OwnedState::ZeroOrOwned { kind, .. } => OwnedState::ZeroOrOwned {
                kind,
                delta: new_delta,
            },
        }
    }
}

fn join_owned(a: OwnedState, b: OwnedState) -> Option<OwnedState> {
    use OwnedState::{Owned, Zero, ZeroOrOwned};
    match (a, b) {
        (Zero, Zero) => Some(Zero),
        (Zero, Owned { kind, delta })
        | (Owned { kind, delta }, Zero)
        | (Zero, ZeroOrOwned { kind, delta })
        | (ZeroOrOwned { kind, delta }, Zero) => Some(ZeroOrOwned { kind, delta }),
        (
            Owned {
                kind: k1,
                delta: d1,
            },
            Owned {
                kind: k2,
                delta: d2,
            },
        ) if k1 == k2 => Some(Owned {
            kind: k1,
            delta: d1.min(d2),
        }),
        (
            Owned {
                kind: k1,
                delta: d1,
            },
            ZeroOrOwned {
                kind: k2,
                delta: d2,
            },
        )
        | (
            ZeroOrOwned {
                kind: k1,
                delta: d1,
            },
            Owned {
                kind: k2,
                delta: d2,
            },
        )
        | (
            ZeroOrOwned {
                kind: k1,
                delta: d1,
            },
            ZeroOrOwned {
                kind: k2,
                delta: d2,
            },
        ) if k1 == k2 => Some(ZeroOrOwned {
            kind: k1,
            delta: d1.min(d2),
        }),
        _ => None,
    }
}

fn alloc_kind(calls: &HoistCallSets<'_>, idx: u32) -> Option<HandleKind> {
    if calls.alloc_list.contains(&idx) {
        Some(HandleKind::List)
    } else if calls.alloc_bytes.contains(&idx) {
        Some(HandleKind::Bytes)
    } else if calls.alloc_cstring.contains(&idx) {
        Some(HandleKind::CString)
    } else {
        None
    }
}

fn retain_kind(calls: &HoistCallSets<'_>, idx: u32) -> Option<HandleKind> {
    if calls.retain_list.contains(&idx) {
        Some(HandleKind::List)
    } else if calls.retain_bytes.contains(&idx) {
        Some(HandleKind::Bytes)
    } else if calls.retain_cstring.contains(&idx) {
        Some(HandleKind::CString)
    } else {
        None
    }
}

fn release_kind(calls: &HoistCallSets<'_>, idx: u32) -> Option<HandleKind> {
    if calls.release_list.contains(&idx) {
        Some(HandleKind::List)
    } else if calls.release_bytes.contains(&idx) {
        Some(HandleKind::Bytes)
    } else if calls.release_cstring.contains(&idx) {
        Some(HandleKind::CString)
    } else {
        None
    }
}

/// Map every trivial block parameter in `func` (a non-entry block param whose
/// incoming edges all pass either itself or the same dominating value) to its
/// canonical dominating value. Cranelift's `FunctionBuilder` inserts trivial
/// block params at every fast-path `done` merge block and null-release guard
/// merge block before Cranelift's own e-graph removes them; canonicalizing
/// through this map lets `compute_proven_live` and `cse_header_loads` see that
/// two uses across a merge block refer to the exact same handle.
pub(super) fn function_trivial_copies(
    func: &Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
    rpo: &[Block],
) -> HashMap<Value, Value> {
    let Some(&entry_block) = rpo.first() else {
        return HashMap::new();
    };
    // Precollect incoming (block, per-edge args) for all non-entry blocks with params.
    let mut blocks_with_params: Vec<(Block, Vec<Vec<Option<Value>>>)> = Vec::new();
    for &b in rpo {
        if b == entry_block || func.dfg.block_params(b).is_empty() {
            continue;
        }
        let mut edges = Vec::new();
        for pred in cfg.pred_iter(b) {
            if !domtree.is_reachable(pred.block) {
                continue;
            }
            let dests = func.dfg.insts[pred.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            for dest in dests {
                if dest.block(&func.dfg.value_lists) == b {
                    let args: Vec<Option<Value>> = dest
                        .args(&func.dfg.value_lists)
                        .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
                        .collect();
                    edges.push(args);
                }
            }
        }
        if !edges.is_empty() {
            blocks_with_params.push((b, edges));
        }
    }

    let mut alias: HashMap<Value, Value> = HashMap::new();
    loop {
        let mut changed = false;
        for (b, edges) in &blocks_with_params {
            let formals = func.dfg.block_params(*b);
            for (idx, &p) in formals.iter().enumerate() {
                if alias.contains_key(&p) {
                    continue;
                }
                let mut unique: Option<Value> = None;
                let mut ok = true;
                for args in edges {
                    let Some(Some(arg_val)) = args.get(idx) else {
                        ok = false;
                        break;
                    };
                    let canon = resolve_copy(func, &alias, *arg_val);
                    if canon == p {
                        continue;
                    }
                    match unique {
                        None => unique = Some(canon),
                        Some(u) if u == canon => {}
                        Some(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    if let Some(u) = unique {
                        let def_b = match func.dfg.value_def(u) {
                            ValueDef::Result(inst, _) => func.layout.inst_block(inst),
                            ValueDef::Param(pb, _) => Some(pb),
                            _ => None,
                        };
                        if def_b.is_some_and(|db| domtree.dominates(db, *b, &func.layout)) {
                            alias.insert(p, u);
                            changed = true;
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Transitively flatten so every aliased param maps straight to its root.
    alias
        .keys()
        .map(|&k| (k, resolve_copy(func, &alias, k)))
        .collect()
}

/// The function's own parameters that its body reads as a list, as entries of
/// the proven-live set.
///
/// A parameter has one static type for the whole call. A `T?` is null or the
/// address of a shell of its own and a `T!` is a box (docs/ir-contract.md), so
/// a body that probes the parameter *itself* for the list magic declared it
/// `List[_]`, and the caller passed a live list. Reading its header is then
/// safe from the first instruction on, before any branch that leads to a use.
/// That says nothing about a word loaded from an enum or a `T!`, which may be
/// a list on one path only; those still have to be proven by a dominating read.
/// The fact is only the starting point: a release that might free the list
/// clears it like any other.
fn params_read_as_lists(
    func: &Function,
    rpo: &[Block],
    copies: &HashMap<Value, Value>,
) -> HashSet<(Value, i32)> {
    let Some(&entry) = rpo.first() else {
        return HashSet::new();
    };
    let params = func.dfg.block_params(entry);
    let mut found = HashSet::new();
    for &b in rpo {
        for inst in func.layout.block_insts(b) {
            if let Some(HeaderAccess::Field {
                handle,
                magic_off: 0,
                expected_magic,
                ..
            }) = classify_header_load(func, inst, copies)
            {
                if expected_magic == LIST_MAGIC as i64 && params.contains(&handle) {
                    found.insert((handle, 0));
                }
            }
        }
    }
    found
}

/// Values this function certainly holds a count on, at the points where that
/// matters: just after each call that may release something.
///
/// A release gives up a count the function holds. So when every path from a
/// point reaches a release of `v` with no retain of `v` on the way, the count
/// that release gives up is already held at that point, and no call made in
/// between can free `v`: what a callee may drop is a count of its own. This
/// needs no knowledge of what the calls do, only that counts balance, which is
/// what the count checker verifies (docs/ir-contract.md, "Count marks").
///
/// A path that ends in a trap reads nothing afterwards and constrains nothing.
/// A path that never leaves a loop proves nothing either, so `v` must also
/// have a release that can be reached.
///
/// A value read with `LASTING_FLAGS` needs no count of the function's own.
struct HeldCounts {
    lasting: HashSet<Value>,
    /// One bit per value that some release in the function names.
    index: HashMap<Value, usize>,
    /// For each call that may release something, the values held after it.
    after: HashMap<Inst, Vec<bool>>,
}

impl HeldCounts {
    fn compute(
        func: &Function,
        rpo: &[Block],
        calls: &HoistCallSets<'_>,
        trivial_copies: &HashMap<Value, Value>,
    ) -> Self {
        let canon = |v: Value| resolve_copy(func, trivial_copies, v);
        // a block's calls in order: what each does to a count, or None for one
        // that may release something of anyone's
        #[derive(Clone, Copy)]
        enum Step {
            Retain(Value),
            Release(Inst, Value),
            Unknown(Inst),
        }
        let mut index: HashMap<Value, usize> = HashMap::new();
        let mut steps: HashMap<Block, Vec<Step>> = HashMap::new();
        for &b in rpo {
            let mut here = Vec::new();
            for inst in func.layout.block_insts(b) {
                if !func.dfg.insts[inst].opcode().is_call() {
                    continue;
                }
                let step = match (call_user_index(func, inst), call_arg0(func, inst)) {
                    (Some(idx), Some(arg)) if retain_kind(calls, idx).is_some() => {
                        Step::Retain(canon(arg))
                    }
                    (Some(idx), Some(arg)) if release_kind(calls, idx).is_some() => {
                        let arg = canon(arg);
                        let next = index.len();
                        index.entry(arg).or_insert(next);
                        Step::Release(inst, arg)
                    }
                    (Some(idx), _)
                        if calls.is_keep_call(idx)
                            || calls.preserve_live.contains(&idx)
                            || alloc_kind(calls, idx).is_some() =>
                    {
                        continue;
                    }
                    _ => Step::Unknown(inst),
                };
                here.push(step);
            }
            steps.insert(b, here);
        }
        let mut after: HashMap<Inst, Vec<bool>> = HashMap::new();
        let lasting: HashSet<Value> = rpo
            .iter()
            .flat_map(|&b| func.layout.block_insts(b))
            .filter_map(|inst| lasting_read(func, inst))
            .collect();
        if index.is_empty() {
            return HeldCounts { lasting, index, after };
        }

        // `certain` starts full and shrinks, `possible` starts empty and grows
        let n = index.len();
        let ends_in_trap = |b: Block| {
            func.layout
                .last_inst(b)
                .is_some_and(|i| func.dfg.insts[i].opcode() == Opcode::Trap)
        };
        // `brif v, ..` guards most releases of `v`: on the other side it is null,
        // and there is no count to hold
        let null_on_else = |b: Block| -> Option<usize> {
            let InstructionData::Brif { arg, .. } = func.dfg.insts[func.layout.last_inst(b)?] else {
                return None;
            };
            index.get(&canon(arg)).copied()
        };
        let mut certain_in: HashMap<Block, Vec<bool>> =
            rpo.iter().map(|&b| (b, vec![true; n])).collect();
        let mut possible_in: HashMap<Block, Vec<bool>> =
            rpo.iter().map(|&b| (b, vec![false; n])).collect();
        let at_exit = |b: Block,
                       certain_in: &HashMap<Block, Vec<bool>>,
                       possible_in: &HashMap<Block, Vec<bool>>| {
            let mut certain = vec![true; n];
            let mut possible = vec![false; n];
            let mut leaves = false;
            let null = null_on_else(b);
            for (arm, succ) in func.block_successors(b).enumerate() {
                leaves = true;
                for i in 0..n {
                    certain[i] &= certain_in[&succ][i] || (arm == 1 && null == Some(i));
                    possible[i] |= possible_in[&succ][i];
                }
            }
            if !leaves && !ends_in_trap(b) {
                certain = vec![false; n];
            }
            (certain, possible)
        };
        let mut record = false;
        loop {
            let mut changed = false;
            for &b in rpo.iter().rev() {
                let (mut certain, mut possible) = at_exit(b, &certain_in, &possible_in);
                for step in steps[&b].iter().rev() {
                    match *step {
                        Step::Unknown(inst) | Step::Release(inst, _) if record => {
                            let both = certain
                                .iter()
                                .zip(&possible)
                                .map(|(&c, &p)| c && p)
                                .collect();
                            after.insert(inst, both);
                        }
                        _ => {}
                    }
                    match *step {
                        Step::Release(_, v) => {
                            let i = index[&v];
                            certain[i] = true;
                            possible[i] = true;
                        }
                        Step::Retain(v) => {
                            if let Some(&i) = index.get(&v) {
                                certain[i] = false;
                                possible[i] = false;
                            }
                        }
                        Step::Unknown(_) => {}
                    }
                }
                if certain_in[&b] != certain || possible_in[&b] != possible {
                    certain_in.insert(b, certain);
                    possible_in.insert(b, possible);
                    changed = true;
                }
            }
            if record {
                return HeldCounts { lasting, index, after };
            }
            // settled: one more pass writes the answers down
            record = !changed;
        }
    }

    fn is_held_after(&self, inst: Inst, v: Value) -> bool {
        if self.lasting.contains(&v) {
            return true;
        }
        match (self.index.get(&v), self.after.get(&inst)) {
            (Some(&i), Some(after)) => after[i],
            _ => false,
        }
    }
}

/// Forward intersectional must-analysis of `(handle, magic_offset)` pairs
/// guaranteed dereferenceable at the exit of each block, together with the set
/// of release calls proven (after fixed-point convergence) to be no-ops or
/// strictly non-freeing (`delta >= 1`). Without `wants_live` the first answer
/// misses handles that only the function's own count keeps alive across a call,
/// which takes the most working out; the second answer never needs them.
fn compute_proven_live(
    func: &Function,
    cfg: &ControlFlowGraph,
    rpo: &[Block],
    calls: &HoistCallSets<'_>,
    trivial_copies: &HashMap<Value, Value>,
    wants_live: bool,
) -> (HashMap<Block, HashSet<(Value, i32)>>, HashSet<Inst>) {
    let Some(&entry_block) = rpo.first() else {
        return (HashMap::new(), HashSet::new());
    };
    let canon = |v: Value| resolve_copy(func, trivial_copies, v);
    let mut out_live: HashMap<Block, HashSet<(Value, i32)>> = HashMap::new();
    let mut out_owned: HashMap<Block, HashMap<Value, OwnedState>> = HashMap::new();

    // Static priority sets for deterministic, monotone credit transfer across
    // block parameters (e.g. loop-carried swap temporaries that are `0` on
    // entry and hold an extra retained handle on back-edges).
    let mut released_vals: HashSet<Value> = HashSet::new();
    for &b in rpo {
        for inst in func.layout.block_insts(b) {
            if let Some(idx) = call_user_index(func, inst) {
                if release_kind(calls, idx).is_some() || calls.release_other.contains(&idx) {
                    if let Some(arg0) = call_arg0(func, inst) {
                        released_vals.insert(canon(arg0));
                    }
                }
            }
        }
    }

    // Precollect incoming (pred_block, args) from reachable predecessors.
    let reachable: HashSet<Block> = rpo.iter().copied().collect();
    let mut pred_edges: HashMap<Block, Vec<(Block, Vec<Option<Value>>)>> = HashMap::new();
    for &b in rpo {
        let mut edges = Vec::new();
        for pred in cfg.pred_iter(b) {
            if !reachable.contains(&pred.block) {
                continue;
            }
            let dests = func.dfg.insts[pred.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            for dest in dests {
                if dest.block(&func.dfg.value_lists) == b {
                    let args: Vec<Option<Value>> = dest
                        .args(&func.dfg.value_lists)
                        .map(|a| a.as_value().map(canon))
                        .collect();
                    edges.push((pred.block, args));
                }
            }
        }
        pred_edges.insert(b, edges);
    }

    // Compute SSA values guaranteed to be constant 0 (literal `iconst 0` plus
    // block params whose incoming edges all supply a proven-zero value). This
    // is a pure constant-value analysis unaffected by calls, so it can identify
    // block-param zeros passed into loop headers (e.g. swap temporaries).
    let mut const_zeros: HashSet<Value> = HashSet::new();
    for &b in rpo {
        for inst in func.layout.block_insts(b) {
            if let InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } = func.dfg.insts[inst]
            {
                if i64::from(imm) == 0 {
                    if let Some(&res) = func.dfg.inst_results(inst).first() {
                        const_zeros.insert(canon(res));
                    }
                }
            }
        }
    }
    // Optimistically mark all non-entry non-trivial block params as candidate
    // zeros and prune any param that has an incoming edge with a non-zero arg.
    let mut candidate_zero_params: HashSet<Value> = HashSet::new();
    for &b in rpo {
        if b == entry_block {
            continue;
        }
        if pred_edges.get(&b).is_some_and(|e| !e.is_empty()) {
            for &p in func.dfg.block_params(b) {
                if !trivial_copies.contains_key(&p) {
                    candidate_zero_params.insert(p);
                }
            }
        }
    }
    loop {
        let mut removed = false;
        for &b in rpo {
            if b == entry_block {
                continue;
            }
            let formals = func.dfg.block_params(b);
            let Some(edges) = pred_edges.get(&b) else {
                continue;
            };
            for (idx, &p) in formals.iter().enumerate() {
                if !candidate_zero_params.contains(&p) {
                    continue;
                }
                let all_zero = edges.iter().all(|(_, args)| {
                    matches!(
                        args.get(idx),
                        Some(Some(arg_val))
                            if const_zeros.contains(arg_val)
                                || candidate_zero_params.contains(arg_val)
                    )
                });
                if !all_zero {
                    candidate_zero_params.remove(&p);
                    removed = true;
                }
            }
        }
        if !removed {
            break;
        }
    }
    const_zeros.extend(candidate_zero_params);

    let mut zero_receiving_formals: HashSet<Value> = HashSet::new();
    for &b in rpo {
        let formals = func.dfg.block_params(b);
        if let Some(edges) = pred_edges.get(&b) {
            for (_, args) in edges {
                for (formal, arg) in formals.iter().zip(args.iter()) {
                    if trivial_copies.contains_key(formal) {
                        continue;
                    }
                    if let Some(arg_val) = arg {
                        if const_zeros.contains(arg_val) {
                            zero_receiving_formals.insert(*formal);
                        }
                    }
                }
            }
        }
    }

    let formal_order = |b: Block| -> Vec<usize> {
        let formals = func.dfg.block_params(b);
        let mut indices: Vec<usize> = (0..formals.len())
            .filter(|&i| !trivial_copies.contains_key(&formals[i]))
            .collect();
        indices.sort_by_key(|&i| {
            let p = formals[i];
            let prio = if released_vals.contains(&p) && zero_receiving_formals.contains(&p) {
                0u8
            } else if released_vals.contains(&p) {
                1u8
            } else {
                2u8
            };
            (prio, i)
        });
        indices
    };

    let list_params = params_read_as_lists(func, rpo, trivial_copies);
    let held = if wants_live {
        HeldCounts::compute(func, rpo, calls, trivial_copies)
    } else {
        HeldCounts {
            lasting: HashSet::new(),
            index: HashMap::new(),
            after: HashMap::new(),
        }
    };
    // what stays live across a call that may release something
    let forget = |live: &mut HashSet<(Value, i32)>, inst: Inst| {
        live.retain(|&(v, _)| held.is_held_after(inst, v));
    };

    let merge_entry = |b: Block,
                       out_live: &HashMap<Block, HashSet<(Value, i32)>>,
                       out_owned: &HashMap<Block, HashMap<Value, OwnedState>>|
     -> (HashSet<(Value, i32)>, HashMap<Value, OwnedState>) {
        if b == entry_block {
            return (list_params.clone(), HashMap::new());
        }
        let formals = func.dfg.block_params(b);
        let order = formal_order(b);
        let formal_set: HashSet<Value> = order.iter().map(|&i| formals[i]).collect();
        let mut acc_live: Option<HashSet<(Value, i32)>> = None;
        let mut acc_owned: Option<HashMap<Value, OwnedState>> = None;

        if let Some(edges) = pred_edges.get(&b) {
            for (pred_b, args) in edges {
                let (Some(pred_live), Some(pred_owned)) =
                    (out_live.get(pred_b), out_owned.get(pred_b))
                else {
                    continue;
                };

                // Translate proven-live set across simultaneous non-trivial formal rebinding.
                let mut translated_live = pred_live.clone();
                if !formal_set.is_empty() {
                    translated_live.retain(|&(v, _)| !formal_set.contains(&v));
                    for &idx in &order {
                        let Some(&formal) = formals.get(idx) else {
                            continue;
                        };
                        let Some(Some(arg_val)) = args.get(idx) else {
                            continue;
                        };
                        for &(v, off) in pred_live {
                            if v == *arg_val {
                                translated_live.insert((formal, off));
                            }
                        }
                    }
                }

                // Translate owned-refcount map while strictly conserving credit
                // sums (`sum(delta_out) <= sum(delta_in)`).
                let mut translated_owned = pred_owned.clone();
                if !formal_set.is_empty() {
                    translated_owned.retain(|v, _| !formal_set.contains(v));
                    let mut avail_credit: HashMap<Value, u8> = pred_owned
                        .iter()
                        .filter_map(|(&v, &st)| {
                            let d = st.delta();
                            if d > 0 { Some((v, d)) } else { None }
                        })
                        .collect();

                    for &idx in &order {
                        let Some(&formal) = formals.get(idx) else {
                            continue;
                        };
                        let Some(Some(arg_val)) = args.get(idx) else {
                            continue;
                        };
                        let src_st = pred_owned.get(arg_val).copied().or_else(|| {
                            if const_zeros.contains(arg_val) {
                                Some(OwnedState::Zero)
                            } else {
                                None
                            }
                        });
                        let Some(src_st) = src_st else {
                            continue;
                        };
                        if src_st == OwnedState::Zero {
                            translated_owned.insert(formal, OwnedState::Zero);
                            continue;
                        }
                        let avail = avail_credit.get(arg_val).copied().unwrap_or(0);
                        let give = if avail > 0 {
                            if released_vals.contains(&formal) {
                                1
                            } else if formal_set.contains(arg_val)
                                || !released_vals.contains(arg_val)
                            {
                                avail
                            } else {
                                0
                            }
                        } else {
                            0
                        };
                        if give > 0 {
                            avail_credit.insert(*arg_val, avail - give);
                            if !formal_set.contains(arg_val) {
                                if let Some(existing) = translated_owned.get_mut(arg_val) {
                                    let rem = existing.delta().saturating_sub(give);
                                    *existing = existing.with_delta(rem);
                                }
                            }
                        }
                        translated_owned.insert(formal, src_st.with_delta(give));
                    }
                }

                acc_live = match acc_live {
                    None => Some(translated_live),
                    Some(mut cur) => {
                        cur.retain(|k| translated_live.contains(k));
                        Some(cur)
                    }
                };
                acc_owned = match acc_owned {
                    None => Some(translated_owned),
                    Some(cur) => {
                        let mut joined = HashMap::new();
                        for (v, st1) in cur {
                            if let Some(&st2) = translated_owned.get(&v) {
                                if let Some(j) = join_owned(st1, st2) {
                                    joined.insert(v, j);
                                }
                            }
                        }
                        Some(joined)
                    }
                };
            }
        }
        (acc_live.unwrap_or_default(), acc_owned.unwrap_or_default())
    };

    let step_block = |b: Block,
                      live: &mut HashSet<(Value, i32)>,
                      owned: &mut HashMap<Value, OwnedState>,
                      mut record_safe: Option<&mut HashSet<Inst>>| {
        for inst in func.layout.block_insts(b) {
            if let InstructionData::UnaryImm {
                opcode: Opcode::Iconst,
                imm,
            } = func.dfg.insts[inst]
            {
                if i64::from(imm) == 0 {
                    if let Some(&res) = func.dfg.inst_results(inst).first() {
                        owned.insert(canon(res), OwnedState::Zero);
                    }
                }
                continue;
            }
            if let Some(value) = lasting_read(func, inst) {
                for kind in [HandleKind::List, HandleKind::Bytes, HandleKind::CString] {
                    live.insert((value, kind.magic_offset()));
                }
                continue;
            }
            if is_header_read(func, inst) {
                if let Some(access) = classify_header_load(func, inst, trivial_copies) {
                    if !matches!(access, HeaderAccess::Direct { .. }) {
                        live.insert(access.proof_key());
                    }
                }
                continue;
            }
            if !func.dfg.insts[inst].opcode().is_call() {
                continue;
            }
            let Some(idx) = call_user_index(func, inst) else {
                forget(live, inst);
                owned.retain(|_, st| *st == OwnedState::Zero);
                continue;
            };
            if let Some(kind) = retain_kind(calls, idx) {
                if let Some(arg0) = call_arg0(func, inst).map(canon) {
                    live.insert((arg0, kind.magic_offset()));
                    let next = match owned.get(&arg0).copied() {
                        None => {
                            if const_zeros.contains(&arg0) {
                                OwnedState::Zero
                            } else {
                                // `retain_K(arg0)` either is a no-op (when `arg0`
                                // is 0/invalid) or increments a live `K`'s refcount
                                // by +1, raising `rc(O) >= 1 + S(O)` by +1 so
                                // granting `delta: 1` preserves the invariant.
                                OwnedState::ZeroOrOwned { kind, delta: 1 }
                            }
                        }
                        Some(OwnedState::Zero) => OwnedState::Zero,
                        Some(OwnedState::Owned { kind: k, delta }) if k == kind => {
                            OwnedState::Owned {
                                kind: k,
                                delta: delta.saturating_add(1).min(3),
                            }
                        }
                        Some(OwnedState::ZeroOrOwned { kind: k, delta }) if k == kind => {
                            OwnedState::ZeroOrOwned {
                                kind: k,
                                delta: delta.saturating_add(1).min(3),
                            }
                        }
                        Some(other) => other,
                    };
                    owned.insert(arg0, next);
                }
                continue;
            }
            if calls.is_keep_call(idx) || calls.preserve_live.contains(&idx) {
                continue;
            }
            if let Some(kind) = alloc_kind(calls, idx) {
                if let Some(&res) = func.dfg.inst_results(inst).first() {
                    let res = canon(res);
                    live.insert((res, kind.magic_offset()));
                    owned.insert(res, OwnedState::Owned { kind, delta: 0 });
                }
                continue;
            }
            if let Some(kind) = release_kind(calls, idx) {
                if let Some(arg0) = call_arg0(func, inst).map(canon) {
                    if const_zeros.contains(&arg0)
                        || matches!(owned.get(&arg0), Some(OwnedState::Zero))
                    {
                        if let Some(safe) = record_safe.as_deref_mut() {
                            safe.insert(inst);
                        }
                        continue;
                    }
                    let consumed = match owned.get_mut(&arg0) {
                        Some(st @ OwnedState::Owned { .. }) => match *st {
                            OwnedState::Owned { kind: k, delta } if k == kind && delta >= 1 => {
                                *st = OwnedState::Owned {
                                    kind: k,
                                    delta: delta - 1,
                                };
                                true
                            }
                            _ => false,
                        },
                        Some(st @ OwnedState::ZeroOrOwned { .. }) => match *st {
                            OwnedState::ZeroOrOwned { kind: k, delta }
                                if k == kind && delta >= 1 =>
                            {
                                *st = OwnedState::ZeroOrOwned {
                                    kind: k,
                                    delta: delta - 1,
                                };
                                true
                            }
                            _ => false,
                        },
                        _ => false,
                    };
                    if consumed {
                        if let Some(safe) = record_safe.as_deref_mut() {
                            safe.insert(inst);
                        }
                        continue;
                    }
                }
                if kind.is_leaf() {
                    // Leaf releases (`Bytes`, `CString`) validate their own magic
                    // and hold no child handles or destructors, so freeing one
                    // cannot free or mutate handles of other kinds.
                    let drop_off = kind.magic_offset();
                    live.retain(|&(v, off)| off != drop_off || held.is_held_after(inst, v));
                    owned.retain(|_, st| match *st {
                        OwnedState::Zero => true,
                        OwnedState::Owned { kind: k, .. }
                        | OwnedState::ZeroOrOwned { kind: k, .. } => k != kind,
                    });
                } else {
                    forget(live, inst);
                    owned.retain(|_, st| *st == OwnedState::Zero);
                }
                continue;
            }
            if calls.release_other.contains(&idx) {
                if let Some(arg0) = call_arg0(func, inst).map(canon) {
                    if const_zeros.contains(&arg0)
                        || matches!(owned.get(&arg0), Some(OwnedState::Zero))
                    {
                        if let Some(safe) = record_safe.as_deref_mut() {
                            safe.insert(inst);
                        }
                        continue;
                    }
                }
                forget(live, inst);
                owned.retain(|_, st| *st == OwnedState::Zero);
                continue;
            }
            forget(live, inst);
            owned.retain(|_, st| *st == OwnedState::Zero);
        }
    };

    // In this order a block without a loop around it is settled in one visit,
    // so only the blocks after a change are visited again.
    let mut stale: HashSet<Block> = rpo.iter().copied().collect();
    while !stale.is_empty() {
        for &b in rpo {
            if !stale.remove(&b) {
                continue;
            }
            let (mut live, mut owned) = merge_entry(b, &out_live, &out_owned);
            step_block(b, &mut live, &mut owned, None);
            if out_live.get(&b) != Some(&live) || out_owned.get(&b) != Some(&owned) {
                out_live.insert(b, live);
                out_owned.insert(b, owned);
                stale.extend(cfg.succ_iter(b).filter(|s| reachable.contains(s)));
            }
        }
    }

    // Record safe releases ONLY after fixed-point convergence so optimistic
    // intermediate loop states can never misclassify a freeing release.
    let mut safe_releases: HashSet<Inst> = HashSet::new();
    for &b in rpo {
        if !releases_something(func, b, calls) {
            continue;
        }
        let (mut live, mut owned) = merge_entry(b, &out_live, &out_owned);
        step_block(b, &mut live, &mut owned, Some(&mut safe_releases));
    }

    (out_live, safe_releases)
}

/// Compute the set of release call instructions in `func` that are statically
/// guaranteed never to drop any object's reference count to zero (either passing
/// `0` or consuming an unmatched retain credit acquired in `func`).
pub(crate) fn compute_safe_releases(func: &Function, calls: &HoistCallSets<'_>) -> HashSet<Inst> {
    let cfg = ControlFlowGraph::with_function(func);
    let domtree = DominatorTree::with_function(func, &cfg);
    let rpo: Vec<Block> = domtree.cfg_rpo().copied().collect();
    if rpo.is_empty() {
        return HashSet::new();
    }
    let trivial_copies = function_trivial_copies(func, &cfg, &domtree, &rpo);
    safe_releases_in(func, &cfg, &rpo, calls, &trivial_copies)
}

/// `compute_safe_releases`, for a pass that has the rest worked out already.
pub(super) fn safe_releases_in(
    func: &Function,
    cfg: &ControlFlowGraph,
    rpo: &[Block],
    calls: &HoistCallSets<'_>,
    trivial_copies: &HashMap<Value, Value>,
) -> HashSet<Inst> {
    if !rpo.iter().any(|&b| releases_something(func, b, calls)) {
        return HashSet::new();
    }
    compute_proven_live(func, cfg, rpo, calls, trivial_copies, false).1
}

/// Whether `block` calls a release, of any kind.
pub(super) fn releases_something(func: &Function, block: Block, calls: &HoistCallSets<'_>) -> bool {
    func.layout
        .block_insts(block)
        .any(|inst| call_user_index(func, inst).is_some_and(|idx| calls.is_release(idx)))
}

/// Path-sound cross-block CSE for identical `HEADER_FLAGS` loads across
/// header-preserving regions (only `keep_calls`, pure constructors, retains,
/// and proven-safe releases along every path from the dominating load).
fn cse_header_loads(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
    rpo: &[Block],
    calls: &HoistCallSets<'_>,
    safe_releases: &HashSet<Inst>,
    trivial_copies: &HashMap<Value, Value>,
) {
    let Some(&entry_block) = rpo.first() else {
        return;
    };
    let preserves_headers = |func: &Function, inst: Inst| -> bool {
        if safe_releases.contains(&inst) {
            return true;
        }
        let Some(idx) = call_user_index(func, inst) else {
            return false;
        };
        calls.is_keep_call(idx)
            || calls.alloc_list.contains(&idx)
            || calls.alloc_bytes.contains(&idx)
            || calls.alloc_cstring.contains(&idx)
            || calls.retain_list.contains(&idx)
            || calls.retain_bytes.contains(&idx)
            || calls.retain_cstring.contains(&idx)
    };

    let invalidate_avail = |func: &Function, inst: Inst, avail: &mut HashMap<HeaderAccess, Value>| {
        if preserves_headers(func, inst) {
            return;
        }
        if let Some(kind) = call_user_index(func, inst)
            .and_then(|idx| release_kind(calls, idx))
            .filter(|k| k.is_leaf())
        {
            let drop_off = kind.magic_offset();
            avail.retain(|access, _| match *access {
                HeaderAccess::Magic { offset, .. } => offset != drop_off,
                HeaderAccess::Field { magic_off, .. } => magic_off != drop_off,
                HeaderAccess::Direct { .. } => false,
            });
        } else {
            avail.clear();
        }
    };

    let mut avail_out: HashMap<Block, HashMap<HeaderAccess, Value>> = HashMap::new();
    let merge_avail = |func: &Function,
                       b: Block,
                       avail_out: &HashMap<Block, HashMap<HeaderAccess, Value>>| {
        if b == entry_block {
            return HashMap::new();
        }
        let mut acc: Option<HashMap<HeaderAccess, Value>> = None;
        for pred in cfg.pred_iter(b) {
            let Some(pred_map) = avail_out.get(&pred.block) else {
                continue;
            };
            acc = match acc {
                None => Some(pred_map.clone()),
                Some(mut cur) => {
                    cur.retain(|k, v| pred_map.get(k) == Some(v));
                    Some(cur)
                }
            };
        }
        let mut out = acc.unwrap_or_default();
        out.retain(|_, &mut val| {
            let ValueDef::Result(def_inst, _) = func.dfg.value_def(val) else {
                return false;
            };
            let Some(def_block) = func.layout.inst_block(def_inst) else {
                return false;
            };
            domtree.dominates(def_block, b, &func.layout)
        });
        out
    };

    loop {
        let mut changed = false;
        for &b in rpo {
            let mut avail = merge_avail(func, b, &avail_out);
            for inst in func.layout.block_insts(b) {
                if is_header_read(func, inst) {
                    if let Some(access) = classify_header_load(func, inst, trivial_copies) {
                        if let Some(&res) = func.dfg.inst_results(inst).first() {
                            avail.entry(access).or_insert(res);
                        }
                    }
                    continue;
                }
                if func.dfg.insts[inst].opcode().is_call() {
                    invalidate_avail(func, inst, &mut avail);
                }
            }
            if avail_out.get(&b) != Some(&avail) {
                avail_out.insert(b, avail);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    for &b in rpo {
        let mut avail = merge_avail(func, b, &avail_out);
        let insts: Vec<Inst> = func.layout.block_insts(b).collect();
        for inst in insts {
            if is_header_read(func, inst) {
                if let Some(access) = classify_header_load(func, inst, trivial_copies) {
                    if let Some(&res) = func.dfg.inst_results(inst).first() {
                        if let Some(&prev) = avail.get(&access) {
                            let prev = func.dfg.resolve_aliases(prev);
                            if prev != res {
                                func.dfg.detach_inst_results(inst);
                                func.dfg.change_to_alias(res, prev);
                                func.layout.remove_inst(inst);
                                continue;
                            }
                        }
                        avail.insert(access, res);
                    }
                }
                continue;
            }
            if func.dfg.insts[inst].opcode().is_call() {
                invalidate_avail(func, inst, &mut avail);
            }
        }
    }

    func.dfg.resolve_all_aliases();
}

/// Blocks inside `lp` that execute unconditionally on every entry to `lp`
/// before any conditional branch or exit.
fn guaranteed_entry_blocks(func: &Function, loops: &LoopAnalysis, lp: Loop) -> Vec<Block> {
    guaranteed_from(func, loops, lp, loops.loop_header(lp))
}

/// Blocks inside `lp` executed unconditionally starting from `start` before
/// any trap, call, conditional branch, or exit.
fn guaranteed_from(
    func: &Function,
    loops: &LoopAnalysis,
    lp: Loop,
    start: Block,
) -> Vec<Block> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut cur = start;
    while loops.is_in_loop(cur, lp) && visited.insert(cur) {
        out.push(cur);
        // Stop if this block can trap/call before its terminator, or if its
        // terminator is not an unconditional `jump` to a single successor.
        let mut can_fallthrough = true;
        let mut next_block = None;
        for inst in func.layout.block_insts(cur) {
            let data = &func.dfg.insts[inst];
            let op = data.opcode();
            if op == Opcode::Jump {
                let dests = data.branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                if dests.len() == 1 {
                    next_block = Some(dests[0].block(&func.dfg.value_lists));
                }
                break;
            }
            if op.is_branch() || op.is_terminator() || op.can_trap() || op.is_call() {
                can_fallthrough = false;
                break;
            }
        }
        if !can_fallthrough {
            break;
        }
        match next_block {
            Some(nb) => cur = nb,
            None => break,
        }
    }
    out
}

/// Whether `inst` can be hoisted into a preheader for `lp` assuming its header
/// load (and any chained header loads it depends on) are permitted to hoist.
fn can_hoist_to_preheader(
    func: &Function,
    loops: &LoopAnalysis,
    lp: Loop,
    copies: &HashMap<Value, Value>,
    inst: Inst,
    depth: usize,
    movable: Movable,
) -> bool {
    if depth > 32 || !movable.allows(func, copies, inst) {
        return false;
    }
    for raw in func.dfg.inst_values(inst) {
        let v = func.dfg.resolve_aliases(raw);
        let v = copies.get(&v).copied().unwrap_or(v);
        let v = func.dfg.resolve_aliases(v);
        let (block, def_inst) = match func.dfg.value_def(v) {
            ValueDef::Result(i, _) => (func.layout.inst_block(i), Some(i)),
            ValueDef::Param(b, _) => (Some(b), None),
            _ => return false,
        };
        let Some(block) = block else {
            return false;
        };
        if !loops.is_in_loop(block, lp) {
            continue;
        }
        match def_inst {
            Some(i) if is_pure(func, i) || is_header_read(func, i) => {
                if !can_hoist_to_preheader(func, loops, lp, copies, i, depth + 1, movable) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// Sound guarded preheader for a top-tested loop whose header contains only
/// pure instructions followed by `brif cond, body, exit` (or swapped) and
/// whose `body` unconditionally executes at least one hoistable `HEADER_FLAGS`
/// load before any trap, call, or branch.
#[allow(clippy::too_many_arguments)]
fn try_guarded_preheader(
    func: &mut Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
    loops: &LoopAnalysis,
    lp: Loop,
    entry: Block,
    blocks: &[Block],
    trivial_copies: &HashMap<Value, Value>,
    proven_at_entry: &HashSet<(Value, i32)>,
    movable: Movable,
) -> bool {
    let header = loops.loop_header(lp);
    let Some(entry_term) = func.layout.last_inst(entry) else {
        return false;
    };
    let InstructionData::Jump {
        opcode: Opcode::Jump,
        destination: entry_dest,
    } = func.dfg.insts[entry_term]
    else {
        return false;
    };
    if entry_dest.block(&func.dfg.value_lists) != header {
        return false;
    }
    let Some(entry_args): Option<Vec<Value>> = entry_dest
        .args(&func.dfg.value_lists)
        .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
        .collect()
    else {
        return false;
    };
    let header_params: Vec<Value> = func.dfg.block_params(header).to_vec();
    if entry_args.len() != header_params.len() {
        return false;
    }

    let header_insts: Vec<Inst> = func.layout.block_insts(header).collect();
    let Some(&header_term) = header_insts.last() else {
        return false;
    };
    let InstructionData::Brif {
        opcode: Opcode::Brif,
        arg: cond,
        blocks: [dest_true, dest_false],
    } = func.dfg.insts[header_term]
    else {
        return false;
    };
    let pure_header_insts = &header_insts[..header_insts.len() - 1];
    for &inst in pure_header_insts {
        if !is_pure(func, inst)
            || matches!(func.dfg.insts[inst], InstructionData::MultiAry { .. })
        {
            return false;
        }
    }

    let t_blk = dest_true.block(&func.dfg.value_lists);
    let f_blk = dest_false.block(&func.dfg.value_lists);
    if t_blk == f_blk {
        return false;
    }
    let t_in = loops.is_in_loop(t_blk, lp);
    let f_in = loops.is_in_loop(f_blk, lp);
    if t_in == f_in {
        return false;
    }
    let (body_on_true, body_block, exit_dest, exit_block) = if t_in {
        (true, t_blk, dest_false, f_blk)
    } else {
        (false, f_blk, dest_true, t_blk)
    };
    if body_block == header {
        return false;
    }
    let Some(exit_args): Option<Vec<Value>> = exit_dest
        .args(&func.dfg.value_lists)
        .map(|a| a.as_value().map(|v| func.dfg.resolve_aliases(v)))
        .collect()
    else {
        return false;
    };

    let mut copies = loop_copies(func, cfg, domtree, blocks);
    for (&k, &v) in trivial_copies {
        copies.entry(k).or_insert(v);
    }
    let copies: HashMap<Value, Value> = copies
        .keys()
        .map(|&k| (k, resolve_copy(func, &copies, k)))
        .collect();

    // Verify there is at least one hoistable HEADER_FLAGS load before the first
    // trap/call/branch in `guaranteed_from(body_block)`.
    let guaranteed_body = guaranteed_from(func, loops, lp, body_block);
    let mut found_candidate = false;
    'scan: for &b in &guaranteed_body {
        for inst in func.layout.block_insts(b) {
            if is_header_read(func, inst) {
                if can_hoist_to_preheader(func, loops, lp, &copies, inst, 0, movable) {
                    found_candidate = true;
                    break 'scan;
                }
                break 'scan;
            }
            let op = func.dfg.insts[inst].opcode();
            if op == Opcode::Jump {
                break;
            }
            if op.can_trap() || op.is_call() || op.is_branch() || op.is_terminator() {
                break 'scan;
            }
        }
    }
    if !found_candidate {
        return false;
    }

    // Check whether any value defined in `header` (params or pure inst results)
    // is referenced directly by blocks outside `lp`. If so, `exit_block` must
    // be reachable only from `lp` and must dominate every outside use so we can
    // cleanly thread those values through new block params on `exit_block`.
    let mut header_def_set: HashSet<Value> = header_params.iter().copied().collect();
    for &inst in pure_header_insts {
        header_def_set.insert(func.dfg.inst_results(inst)[0]);
    }
    let in_loop: HashSet<Block> = blocks.iter().copied().collect();
    let mut escaped_defs: Vec<Value> = Vec::new();
    let mut escaped_seen: HashSet<Value> = HashSet::new();
    let mut outside_use_blocks: Vec<Block> = Vec::new();
    let mut outside_block_seen: HashSet<Block> = HashSet::new();
    for b in func.layout.blocks() {
        if in_loop.contains(&b) {
            continue;
        }
        for inst in func.layout.block_insts(b) {
            for raw in func.dfg.inst_values(inst) {
                let v = func.dfg.resolve_aliases(raw);
                if header_def_set.contains(&v) {
                    if escaped_seen.insert(v) {
                        escaped_defs.push(v);
                    }
                    if outside_block_seen.insert(b) {
                        outside_use_blocks.push(b);
                    }
                }
            }
        }
    }
    if !escaped_defs.is_empty() {
        if !cfg
            .pred_iter(exit_block)
            .all(|pred| in_loop.contains(&pred.block))
        {
            return false;
        }
        if !outside_use_blocks
            .iter()
            .all(|&ub| domtree.dominates(exit_block, ub, &func.layout))
        {
            return false;
        }
    }

    // All checks passed: clone `header`'s pure condition into `entry` and route
    // the taken edge through a new `guarded_preheader` block.
    let mut sub: HashMap<Value, Value> = header_params
        .iter()
        .copied()
        .zip(entry_args.iter().copied())
        .collect();

    let guarded_preheader = func.dfg.make_block();
    func.layout.insert_block_after(guarded_preheader, entry);

    for &orig in pure_header_insts {
        let data = func.dfg.insts[orig].clone();
        let ctrl_ty = func.dfg.ctrl_typevar(orig);
        let orig_res = func.dfg.inst_results(orig)[0];
        let loc = func.srclocs[orig];
        let new_inst = func.dfg.make_inst(data);
        func.dfg.make_inst_results(new_inst, ctrl_ty);
        func.dfg
            .map_inst_values(new_inst, |v| sub.get(&v).copied().unwrap_or(v));
        func.srclocs[new_inst] = loc;
        func.layout.insert_inst(new_inst, entry_term);
        sub.insert(orig_res, func.dfg.inst_results(new_inst)[0]);
    }

    // Thread any escaped `header` defs through new block params on `exit_block`.
    if !escaped_defs.is_empty() {
        let mut pred_seen: HashSet<Inst> = HashSet::new();
        let exit_pred_insts: Vec<Inst> = cfg
            .pred_iter(exit_block)
            .map(|p| p.inst)
            .filter(|i| pred_seen.insert(*i))
            .collect();
        let mut exit_remap: HashMap<Value, Value> = HashMap::new();
        for &v in &escaped_defs {
            let ty = func.dfg.value_type(v);
            let p = func.dfg.append_block_param(exit_block, ty);
            exit_remap.insert(v, p);
        }
        let dfg = &mut func.dfg;
        for pred_inst in exit_pred_insts {
            let dests = dfg.insts[pred_inst]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
            for dest in dests {
                if dest.block(&dfg.value_lists) == exit_block {
                    for &v in &escaped_defs {
                        dest.append_argument(BlockArg::Value(v), &mut dfg.value_lists);
                    }
                }
            }
        }
        for ub in outside_use_blocks {
            let insts: Vec<Inst> = func.layout.block_insts(ub).collect();
            for inst in insts {
                func.dfg
                    .map_inst_values(inst, |val| exit_remap.get(&val).copied().unwrap_or(val));
            }
        }
    }

    let mut exit_args_0: Vec<BlockArg> = exit_args
        .iter()
        .map(|&v| BlockArg::Value(sub.get(&v).copied().unwrap_or(v)))
        .collect();
    for &v in &escaped_defs {
        exit_args_0.push(BlockArg::Value(sub.get(&v).copied().unwrap_or(v)));
    }
    let entry_args_ba: Vec<BlockArg> = entry_args.iter().map(|&v| BlockArg::Value(v)).collect();

    let at_guarded = {
        let mut cur = FuncCursor::new(func).at_bottom(guarded_preheader);
        cur.ins().jump(header, &entry_args_ba)
    };

    let cond_0 = sub.get(&cond).copied().unwrap_or(cond);
    {
        let mut cur = FuncCursor::new(func).at_inst(entry_term);
        if body_on_true {
            cur.ins()
                .brif(cond_0, guarded_preheader, &[], exit_block, &exit_args_0);
        } else {
            cur.ins()
                .brif(cond_0, exit_block, &exit_args_0, guarded_preheader, &[]);
        }
    }
    func.layout.remove_inst(entry_term);

    // Hoist unconditionally-executed header loads from `body_block` into
    // `guarded_preheader`, then run Pass 2 over the whole loop with the newly
    // proven keys.
    let mut proven_at_guarded = proven_at_entry.clone();
    let mut hoist = Hoist {
        func: &mut *func,
        loops,
        lp,
        at: at_guarded,
        copies,
        movable,
    };
    'body_blocks: for block in guaranteed_body {
        let insts: Vec<Inst> = hoist.func.layout.block_insts(block).collect();
        for inst in insts {
            if is_header_read(hoist.func, inst) {
                let proof = classify_header_load(hoist.func, inst, &hoist.copies)
                    .map(|a| a.proof_key());
                if !hoist.try_inst(inst, &proven_at_guarded, true) {
                    break 'body_blocks;
                }
                if let Some(key) = proof {
                    proven_at_guarded.insert(key);
                }
                continue;
            }
            let op = hoist.func.dfg.insts[inst].opcode();
            if op == Opcode::Jump {
                break;
            }
            if op.can_trap() || op.is_call() || op.is_branch() || op.is_terminator() {
                break 'body_blocks;
            }
        }
    }
    if !proven_at_guarded.is_empty() {
        for &block in blocks {
            let insts: Vec<Inst> = hoist.func.layout.block_insts(block).collect();
            for inst in insts {
                if !is_header_read(hoist.func, inst) {
                    continue;
                }
                let Some(access) = classify_header_load(hoist.func, inst, &hoist.copies) else {
                    continue;
                };
                if !matches!(access, HeaderAccess::Direct { .. })
                    && proven_at_guarded.contains(&access.proof_key())
                {
                    let _ = hoist.try_inst(inst, &proven_at_guarded, false);
                }
            }
        }
    }
    true
}

/// Inside a loop, a variable the loop never assigns is still a parameter of
/// the loop's blocks, passed around unchanged. Map each such parameter to
/// the one value it always holds, so the pass sees a list the loop only
/// reads as defined outside it. Cranelift's constant-phi removal does this
/// only for values that never change anywhere in the function, and misses a
/// list an outer loop reassigns. Only the instructions the pass moves are
/// rewritten: rewriting every use stretches live ranges in loops it cannot
/// help, and costs registers there.
pub(super) fn loop_copies(
    func: &Function,
    cfg: &ControlFlowGraph,
    domtree: &DominatorTree,
    blocks: &[Block],
) -> HashMap<Value, Value> {
    #[derive(Clone, Copy, PartialEq)]
    enum Seen {
        One(Value),
        Many,
    }
    let in_loop: HashSet<Block> = blocks.iter().copied().collect();
    let params: HashSet<Value> = blocks
        .iter()
        .flat_map(|&b| func.dfg.block_params(b).iter().copied())
        .collect();

    // every edge into a block of the loop, as (parameter, argument) pairs.
    // Walk only predecessor instructions of loop blocks rather than every
    // block in the function.
    let mut edges: Vec<(Value, Option<Value>)> = Vec::new();
    let mut visited_preds: HashSet<Inst> = HashSet::new();
    for &loop_block in blocks {
        for pred in cfg.pred_iter(loop_block) {
            if !domtree.is_reachable(pred.block) {
                continue;
            }
            if !visited_preds.insert(pred.inst) {
                continue;
            }
            let dests = func.dfg.insts[pred.inst]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
            for dest in dests {
                let target = dest.block(&func.dfg.value_lists);
                if !in_loop.contains(&target) {
                    continue;
                }
                let formals = func.dfg.block_params(target);
                for (formal, arg) in formals.iter().zip(dest.args(&func.dfg.value_lists)) {
                    let arg = arg.as_value().map(|v| func.dfg.resolve_aliases(v));
                    edges.push((*formal, arg));
                }
            }
        }
    }

    let mut seen: HashMap<Value, Seen> = HashMap::new();
    loop {
        let mut changed = false;
        for &(formal, arg) in &edges {
            let incoming = match arg {
                Some(arg) if arg == formal => continue,
                Some(arg) if params.contains(&arg) => match seen.get(&arg) {
                    Some(&s) => s,
                    None => continue,
                },
                Some(arg) => Seen::One(arg),
                None => Seen::Many,
            };
            let joined = match seen.get(&formal) {
                None => incoming,
                Some(&old) if old == incoming => old,
                Some(_) => Seen::Many,
            };
            if seen.insert(formal, joined) != Some(joined) {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    seen.into_iter()
        .filter_map(|(formal, s)| match s {
            Seen::One(value) => Some((formal, value)),
            Seen::Many => None,
        })
        .collect()
}

/// The block outside `lp` that is the only way into it, when that block ends
/// in a plain jump to the header, so code put before the jump runs exactly
/// when the loop is entered.
pub(super) fn single_entry(
    func: &Function,
    cfg: &ControlFlowGraph,
    loops: &LoopAnalysis,
    lp: Loop,
) -> Option<Block> {
    let header = loops.loop_header(lp);
    let mut outside = cfg
        .pred_iter(header)
        .filter(|pred| !loops.is_in_loop(pred.block, lp));
    let pred = outside.next()?;
    if outside.next().is_some() || func.dfg.insts[pred.inst].opcode() != Opcode::Jump {
        return None;
    }
    Some(pred.block)
}

/// Whether `block` calls anything outside `keep_calls` and `safe_releases`.
pub(super) fn calls_out(
    func: &Function,
    block: Block,
    calls: &HoistCallSets<'_>,
    safe_releases: &HashSet<Inst>,
) -> bool {
    func.layout.block_insts(block).any(|inst| {
        let data = &func.dfg.insts[inst];
        if !data.opcode().is_call() {
            return false;
        }
        if safe_releases.contains(&inst) {
            return false;
        }
        let InstructionData::Call { func_ref, .. } = *data else {
            return true;
        };
        let ExternalName::User(name) = func.dfg.ext_funcs[func_ref].name else {
            return true;
        };
        let callee = &func.params.user_named_funcs()[name];
        !(callee.namespace == 0 && calls.is_keep_call(callee.index))
    })
}

/// Whether `inst` is a list or bytes header read the codegen marked for this pass.
pub(super) fn is_header_read(func: &Function, inst: Inst) -> bool {
    matches!(
        func.dfg.insts[inst],
        InstructionData::Load { opcode: Opcode::Load, flags, .. } if flags == HEADER_FLAGS
    )
}

/// The value `inst` reads, when it is a field that lasts until the function returns.
fn lasting_read(func: &Function, inst: Inst) -> Option<Value> {
    match func.dfg.insts[inst] {
        InstructionData::Load { opcode: Opcode::Load, flags, .. } if flags == LASTING_FLAGS => {
            func.dfg.inst_results(inst).first().copied()
        }
        _ => None,
    }
}

/// Whether `inst` computes its result from its arguments alone, so it can
/// run earlier than written.
pub(super) fn is_pure(func: &Function, inst: Inst) -> bool {
    let op = func.dfg.insts[inst].opcode();
    !(op.can_load()
        || op.can_store()
        || op.is_call()
        || op.is_branch()
        || op.is_terminator()
        || op.can_trap()
        || op.other_side_effects())
        && func.dfg.inst_results(inst).len() == 1
}

/// Which header reads of a loop read the same on every pass.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Movable {
    /// The loop calls nothing that could change a header.
    Any,
    /// It might push to a list, so only a string's can be relied on. Every
    /// read the program makes is of a live string, so the first one and the
    /// ones after it agree.
    Strings,
}

impl Movable {
    fn in_blocks(
        func: &Function,
        blocks: &[Block],
        calls: &HoistCallSets<'_>,
        safe_releases: &HashSet<Inst>,
    ) -> Self {
        if blocks.iter().any(|&b| calls_out(func, b, calls, safe_releases)) {
            Movable::Strings
        } else {
            Movable::Any
        }
    }

    /// Whether `inst`, if it reads a header, reads one of these.
    fn allows(self, func: &Function, copies: &HashMap<Value, Value>, inst: Inst) -> bool {
        self == Movable::Any
            || !is_header_read(func, inst)
            || matches!(
                classify_header_load(func, inst, copies),
                Some(HeaderAccess::Magic { offset: CSTRING_MAGIC_OFFSET, .. })
            )
            || matches!(
                classify_header_load(func, inst, copies),
                Some(HeaderAccess::Field { magic_off: CSTRING_MAGIC_OFFSET, expected_magic, .. })
                    if expected_magic == i64::from(CSTRING_STATIC_MAGIC)
            )
    }
}

struct Hoist<'a> {
    func: &'a mut Function,
    loops: &'a LoopAnalysis,
    lp: Loop,
    /// The entry block's jump; hoisted code goes in front of it.
    at: Inst,
    /// The loop's parameters that only ever hold one value, and that value.
    copies: HashMap<Value, Value>,
    movable: Movable,
}

impl Hoist<'_> {
    /// Move `inst` in front of the entry jump if its arguments are, or can
    /// be made, available there, and answer whether it moved.
    fn try_inst(
        &mut self,
        inst: Inst,
        proven: &HashSet<(Value, i32)>,
        allow_unproven_header: bool,
    ) -> bool {
        if !self.movable.allows(self.func, &self.copies, inst) {
            return false;
        }
        let args: Vec<Value> = self
            .func
            .dfg
            .inst_values(inst)
            .map(|v| self.copy_of(v))
            .collect();
        if !args
            .into_iter()
            .all(|arg| self.try_value(arg, proven, allow_unproven_header))
        {
            return false;
        }
        let copies = &self.copies;
        self.func
            .dfg
            .map_inst_values(inst, |v| copies.get(&v).copied().unwrap_or(v));
        self.func.layout.remove_inst(inst);
        let mut cursor = FuncCursor::new(self.func).at_inst(self.at);
        cursor.insert_inst(inst);
        true
    }

    /// The value `value` stands for in the loop: the one value it holds when
    /// it is a loop parameter that never changes, or else itself.
    fn copy_of(&self, value: Value) -> Value {
        self.copies.get(&value).copied().unwrap_or(value)
    }

    /// Whether `value` is available in front of the entry jump, moving the
    /// pure or proven-dereferenceable instruction that defines it there if
    /// that is what it takes.
    fn try_value(
        &mut self,
        value: Value,
        proven: &HashSet<(Value, i32)>,
        allow_unproven_header: bool,
    ) -> bool {
        let value = self.func.dfg.resolve_aliases(value);
        let (block, inst) = match self.func.dfg.value_def(value) {
            ValueDef::Result(inst, _) => (self.func.layout.inst_block(inst), Some(inst)),
            ValueDef::Param(block, _) => (Some(block), None),
            _ => return false,
        };
        let Some(block) = block else {
            return false;
        };
        if !self.loops.is_in_loop(block, self.lp) {
            return true;
        }
        match inst {
            Some(inst) if is_pure(self.func, inst) => {
                self.try_inst(inst, proven, allow_unproven_header)
            }
            Some(inst) if is_header_read(self.func, inst) => {
                let allowed = allow_unproven_header
                    || classify_header_load(self.func, inst, &self.copies).is_some_and(|a| {
                        !matches!(a, HeaderAccess::Direct { .. })
                            && proven.contains(&a.proof_key())
                    });
                if allowed {
                    self.try_inst(inst, proven, allow_unproven_header)
                } else {
                    false
                }
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift::codegen::ir::instructions::BlockArg;
    use cranelift::prelude::*;

    fn build_loop_fn(include_disallowed_call: bool, keep_call_index: Option<u32>) -> (Function, Block, Block) {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));

        let callee_sig = func.import_signature(Signature::new(cranelift::codegen::isa::CallConv::SystemV));
        let ext = keep_call_index.map(|idx| {
            let uref = func.declare_imported_user_function(UserExternalName::new(0, idx));
            func.import_function(cranelift::codegen::ir::ExtFuncData {
                name: ExternalName::User(uref),
                signature: callee_sig,
                colocated: false,
                patchable: false,
            })
        });

        let mut builder_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut func, &mut builder_ctx);

        let entry = builder.create_block();
        let header = builder.create_block();
        let exit = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.append_block_param(header, types::I64); // invariant list handle
        builder.append_block_param(header, types::I64); // loop counter

        builder.switch_to_block(entry);
        let list_in = builder.block_params(entry)[0];
        let n_in = builder.block_params(entry)[1];
        builder
            .ins()
            .jump(header, &[BlockArg::Value(list_in), BlockArg::Value(n_in)]);

        builder.switch_to_block(header);
        let list_phi = builder.block_params(header)[0];
        let count_phi = builder.block_params(header)[1];
        // Header load marked with HEADER_FLAGS reading from the invariant phi
        let _len = builder.ins().load(types::I64, HEADER_FLAGS, list_phi, 16);
        if include_disallowed_call {
            if let Some(fref) = ext {
                builder.ins().call(fref, &[]);
            }
        }
        let next = builder.ins().iadd_imm(count_phi, -1);
        let cond = builder.ins().icmp_imm(IntCC::SignedGreaterThan, next, 0);
        builder.ins().brif(
            cond,
            header,
            &[BlockArg::Value(list_phi), BlockArg::Value(next)],
            exit,
            &[],
        );

        builder.switch_to_block(exit);
        let zero = builder.ins().iconst(types::I64, 0);
        builder.ins().return_(&[zero]);
        builder.seal_all_blocks();
        builder.finalize();

        (func, entry, header)
    }

    fn count_header_loads(func: &Function, block: Block) -> usize {
        func.layout
            .block_insts(block)
            .filter(|&inst| is_header_read(func, inst))
            .count()
    }

    #[test]
    fn hoists_header_load_of_invariant_phi_to_preheader() {
        let (mut func, entry, header) = build_loop_fn(false, None);
        assert_eq!(count_header_loads(&func, entry), 0);
        assert_eq!(count_header_loads(&func, header), 1);

        hoist_list_headers(&mut func, &[]);

        assert_eq!(count_header_loads(&func, entry), 1);
        assert_eq!(count_header_loads(&func, header), 0);
    }

    #[test]
    fn refuses_hoist_when_loop_calls_unlisted_function() {
        let (mut func, entry, header) = build_loop_fn(true, Some(42));
        hoist_list_headers(&mut func, &[7]);
        assert_eq!(count_header_loads(&func, entry), 0);
        assert_eq!(count_header_loads(&func, header), 1);
    }

    #[test]
    fn allows_hoist_when_loop_calls_only_keep_calls() {
        let (mut func, entry, header) = build_loop_fn(true, Some(42));
        hoist_list_headers(&mut func, &[42]);
        assert_eq!(count_header_loads(&func, entry), 1);
        assert_eq!(count_header_loads(&func, header), 0);
    }

    #[test]
    fn refuses_speculative_hoist_from_conditional_loop_branch() {
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));

        let mut builder_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut func, &mut builder_ctx);

        let entry = builder.create_block();
        let header = builder.create_block();
        let guarded = builder.create_block();
        let latch = builder.create_block();
        let exit = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.append_block_param(header, types::I64); // maybe-invalid handle
        builder.append_block_param(header, types::I64); // valid flag
        builder.append_block_param(header, types::I64); // counter

        builder.switch_to_block(entry);
        let h_in = builder.block_params(entry)[0];
        let flag_in = builder.block_params(entry)[1];
        let n_in = builder.block_params(entry)[2];
        builder.ins().jump(
            header,
            &[
                BlockArg::Value(h_in),
                BlockArg::Value(flag_in),
                BlockArg::Value(n_in),
            ],
        );

        builder.switch_to_block(header);
        let h_phi = builder.block_params(header)[0];
        let flag_phi = builder.block_params(header)[1];
        let n_phi = builder.block_params(header)[2];
        builder.ins().brif(flag_phi, guarded, &[], latch, &[]);

        builder.switch_to_block(guarded);
        let _len = builder.ins().load(types::I64, HEADER_FLAGS, h_phi, 16);
        builder.ins().jump(latch, &[]);

        builder.switch_to_block(latch);
        let next = builder.ins().iadd_imm(n_phi, -1);
        let cond = builder.ins().icmp_imm(IntCC::SignedGreaterThan, next, 0);
        builder.ins().brif(
            cond,
            header,
            &[
                BlockArg::Value(h_phi),
                BlockArg::Value(flag_phi),
                BlockArg::Value(next),
            ],
            exit,
            &[],
        );

        builder.switch_to_block(exit);
        let zero = builder.ins().iconst(types::I64, 0);
        builder.ins().return_(&[zero]);
        builder.seal_all_blocks();
        builder.finalize();

        hoist_list_headers(&mut func, &[]);
        assert_eq!(
            count_header_loads(&func, entry),
            0,
            "must never speculatively hoist HEADER_FLAGS load out of conditional loop branch"
        );
        assert_eq!(count_header_loads(&func, guarded), 1);
    }

    #[test]
    fn refuses_hoist_past_trap_or_call_in_header_block() {
        // CG-C5: a HEADER_FLAGS load after a trapping instruction (`trapnz`) or
        // after a `keep_call` inside the loop header block must NEVER be hoisted
        // above it, while a HEADER_FLAGS load before the barrier may still hoist.
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));

        let callee_sig =
            func.import_signature(Signature::new(cranelift::codegen::isa::CallConv::SystemV));
        let uref = func.declare_imported_user_function(UserExternalName::new(0, 42));
        let ext = func.import_function(cranelift::codegen::ir::ExtFuncData {
            name: ExternalName::User(uref),
            signature: callee_sig,
            colocated: false,
            patchable: false,
        });

        let mut builder_ctx = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut func, &mut builder_ctx);

        let entry = builder.create_block();
        let header = builder.create_block();
        let exit = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.append_block_param(header, types::I64);
        builder.append_block_param(header, types::I64);

        builder.switch_to_block(entry);
        let list_in = builder.block_params(entry)[0];
        let n_in = builder.block_params(entry)[1];
        builder
            .ins()
            .jump(header, &[BlockArg::Value(list_in), BlockArg::Value(n_in)]);

        builder.switch_to_block(header);
        let list_phi = builder.block_params(header)[0];
        let count_phi = builder.block_params(header)[1];
        // Load BEFORE the trap/call may hoist.
        let _before = builder.ins().load(types::I64, HEADER_FLAGS, list_phi, 8);
        // Trap check inside the header block.
        let is_zero = builder.ins().icmp_imm(IntCC::Equal, count_phi, 0);
        builder
            .ins()
            .trapnz(is_zero, cranelift::codegen::ir::TrapCode::unwrap_user(1));
        // Load AFTER the trap must NOT hoist.
        let _after_trap = builder.ins().load(types::I64, HEADER_FLAGS, list_phi, 16);
        let next = builder.ins().iadd_imm(count_phi, -1);
        let cond = builder.ins().icmp_imm(IntCC::SignedGreaterThan, next, 0);
        builder.ins().brif(
            cond,
            header,
            &[BlockArg::Value(list_phi), BlockArg::Value(next)],
            exit,
            &[],
        );

        builder.switch_to_block(exit);
        let zero = builder.ins().iconst(types::I64, 0);
        builder.ins().return_(&[zero]);
        builder.seal_all_blocks();
        builder.finalize();

        hoist_list_headers(&mut func, &[42]);
        assert_eq!(count_header_loads(&func, entry), 1);
        assert_eq!(
            count_header_loads(&func, header),
            1,
            "HEADER_FLAGS load after trapnz in header block must not hoist"
        );

        // Now test a HEADER_FLAGS load after a `keep_call` inside the header block.
        let mut func2 = Function::new();
        func2.signature.params.push(AbiParam::new(types::I64));
        func2.signature.params.push(AbiParam::new(types::I64));
        func2.signature.returns.push(AbiParam::new(types::I64));
        let sig2 =
            func2.import_signature(Signature::new(cranelift::codegen::isa::CallConv::SystemV));
        let uref2 = func2.declare_imported_user_function(UserExternalName::new(0, 42));
        let ext2 = func2.import_function(cranelift::codegen::ir::ExtFuncData {
            name: ExternalName::User(uref2),
            signature: sig2,
            colocated: false,
            patchable: false,
        });
        let _ = ext;
        let mut bctx2 = FunctionBuilderContext::new();
        let mut b2 = FunctionBuilder::new(&mut func2, &mut bctx2);
        let entry2 = b2.create_block();
        let header2 = b2.create_block();
        let exit2 = b2.create_block();
        b2.append_block_params_for_function_params(entry2);
        b2.append_block_param(header2, types::I64);
        b2.append_block_param(header2, types::I64);
        b2.switch_to_block(entry2);
        let l2 = b2.block_params(entry2)[0];
        let n2 = b2.block_params(entry2)[1];
        b2.ins()
            .jump(header2, &[BlockArg::Value(l2), BlockArg::Value(n2)]);
        b2.switch_to_block(header2);
        let lp2 = b2.block_params(header2)[0];
        let cp2 = b2.block_params(header2)[1];
        b2.ins().call(ext2, &[]);
        let _after_call = b2.ins().load(types::I64, HEADER_FLAGS, lp2, 16);
        let next2 = b2.ins().iadd_imm(cp2, -1);
        let cond2 = b2.ins().icmp_imm(IntCC::SignedGreaterThan, next2, 0);
        b2.ins().brif(
            cond2,
            header2,
            &[BlockArg::Value(lp2), BlockArg::Value(next2)],
            exit2,
            &[],
        );
        b2.switch_to_block(exit2);
        let z2 = b2.ins().iconst(types::I64, 0);
        b2.ins().return_(&[z2]);
        b2.seal_all_blocks();
        b2.finalize();

        hoist_list_headers(&mut func2, &[42]);
        assert_eq!(
            count_header_loads(&func2, entry2),
            0,
            "HEADER_FLAGS load after call in header block must not hoist"
        );
        assert_eq!(count_header_loads(&func2, header2), 1);
    }

    #[test]
    fn cse_collapses_lowered_cstring_header_loads_across_merge_blocks() {
        use cranelift_module::Module;
        let ir = "\
func cstring_cse_probe 2 int
param s word
param off word
load 2 s
call 3 pith_cstring_len int 1 2
store slen 3
load 14 s
load 15 off
call 16 pith_cstring_byte_at_strict int 2 14 15
load 19 s
load 20 off
call 23 pith_cstring_byte_at_strict int 2 19 20
add 24 16 23
ret 24
endfunc
";
        let mut codegen = crate::create_codegen().expect("codegen");
        let runtime_funcs =
            crate::runtime_imports::declare_runtime_functions(&mut codegen.module).expect("rt");
        let lines: Vec<&str> = ir.lines().collect();
        let funcs = pith_backend_shared::ir::ir_functions(&lines);
        let mut declared = HashMap::new();
        let sig = {
            let mut s = codegen.module.make_signature();
            s.params.push(AbiParam::new(types::I64));
            s.params.push(AbiParam::new(types::I64));
            s.returns.push(AbiParam::new(types::I64));
            s
        };
        let fid = codegen
            .module
            .declare_function(
                "cstring_cse_probe",
                cranelift_module::Linkage::Export,
                &sig,
            )
            .expect("decl");
        declared.insert("cstring_cse_probe".to_string(), fid);
        let sentinel_id = codegen
            .module
            .declare_data(
                "PITH_INVALID_HANDLE_SENTINEL",
                cranelift_module::Linkage::Import,
                false,
                false,
            )
            .expect("sentinel");
        let empty_str_lits = HashMap::new();
        let empty_structs = HashSet::new();
        let empty_globals = HashMap::new();
        let empty_str_globals: Vec<(String, String)> = Vec::new();
        let mctx = crate::ir_consumer::lower::ModuleCtx {
            runtime_funcs: &runtime_funcs,
            declared_funcs: &declared,
            string_lits: &empty_str_lits,
            struct_names: &empty_structs,
            global_data: &empty_globals,
            str_globals: &empty_str_globals,
            preempt_flag: None,
            runtime_switches: None,
            invalid_sentinel: Some(sentinel_id),
            overflow_traps_data: None,
            symtab_desc_data: None,
            sanitize: None,
            quarantine: false,
            fast_paths: true,
        };
        let f = &funcs[0];
        let mut func = crate::ir_consumer::lower::compile_ir_function_with_loc(
            &mut codegen,
            &mctx,
            f.name,
            f.retkind,
            &f.params,
            &f.body,
            0,
            0,
        )
        .expect("lower");
        let total_before: usize = func
            .layout
            .blocks()
            .map(|b| count_header_loads(&func, b))
            .sum();
        assert_eq!(total_before, 6);

        let keep: Vec<u32> = pith_backend_shared::loop_calls::LOOP_KEEP_CALLS
            .iter()
            .filter_map(|n| runtime_funcs.get(*n))
            .map(|id| id.as_u32())
            .collect();
        let calls = HoistCallSets {
            keep_calls: &keep,
            ..HoistCallSets::default()
        };
        hoist_list_headers_with_calls(&mut func, &calls);
        let total_after: usize = func
            .layout
            .blocks()
            .map(|b| count_header_loads(&func, b))
            .sum();
        assert_eq!(
            total_after, 2,
            "expected magic+len loads across merge blocks to collapse to one pair"
        );
    }

    fn lower_and_hoist_with_full_sets(ir: &str) -> Function {
        use pith_backend_shared::loop_calls::*;
        use cranelift_module::Module;

        let mut codegen = crate::create_codegen().expect("codegen");
        let runtime_funcs =
            crate::runtime_imports::declare_runtime_functions(&mut codegen.module).expect("rt");
        let lines: Vec<&str> = ir.lines().collect();
        let funcs = pith_backend_shared::ir::ir_functions(&lines);
        let mut declared = HashMap::new();
        for f in &funcs {
            let mut sig = codegen.module.make_signature();
            for _ in &f.params {
                sig.params.push(AbiParam::new(types::I64));
            }
            if f.retkind != "void" {
                sig.returns.push(AbiParam::new(types::I64));
            }
            let fid = codegen
                .module
                .declare_function(f.name, cranelift_module::Linkage::Export, &sig)
                .expect("decl");
            declared.insert(f.name.to_string(), fid);
        }
        let sentinel_id = codegen
            .module
            .declare_data(
                "PITH_INVALID_HANDLE_SENTINEL",
                cranelift_module::Linkage::Import,
                false,
                false,
            )
            .expect("sentinel");
        let empty_str_lits = HashMap::new();
        let empty_structs = HashSet::new();
        let empty_globals = HashMap::new();
        let empty_str_globals: Vec<(String, String)> = Vec::new();
        let mctx = crate::ir_consumer::lower::ModuleCtx {
            runtime_funcs: &runtime_funcs,
            declared_funcs: &declared,
            string_lits: &empty_str_lits,
            struct_names: &empty_structs,
            global_data: &empty_globals,
            str_globals: &empty_str_globals,
            preempt_flag: None,
            runtime_switches: None,
            invalid_sentinel: Some(sentinel_id),
            overflow_traps_data: None,
            symtab_desc_data: None,
            sanitize: None,
            quarantine: false,
            fast_paths: true,
        };
        let f = &funcs[0];
        let mut func = crate::ir_consumer::lower::compile_ir_function_with_loc(
            &mut codegen,
            &mctx,
            f.name,
            f.retkind,
            &f.params,
            &f.body,
            0,
            0,
        )
        .expect("lower");

        let collect = |names: &[&str]| -> Vec<u32> {
            names
                .iter()
                .filter_map(|n| runtime_funcs.get(*n))
                .map(|id| id.as_u32())
                .collect()
        };
        let keep = collect(LOOP_KEEP_CALLS);
        let alloc_list = collect(LOOP_ALLOC_LIST_CALLS);
        let alloc_bytes = collect(LOOP_ALLOC_BYTES_CALLS);
        let alloc_cstring = collect(LOOP_ALLOC_CSTRING_CALLS);
        let retain_list = collect(LOOP_RETAIN_LIST_CALLS);
        let retain_bytes = collect(LOOP_RETAIN_BYTES_CALLS);
        let retain_cstring = collect(LOOP_RETAIN_CSTRING_CALLS);
        let release_list = collect(LOOP_RELEASE_LIST_CALLS);
        let release_bytes = collect(LOOP_RELEASE_BYTES_CALLS);
        let release_cstring = collect(LOOP_RELEASE_CSTRING_CALLS);
        let release_other = collect(LOOP_RELEASE_OTHER_CALLS);
        let preserve_live = collect(LOOP_PRESERVE_LIVE_CALLS);
        let calls = HoistCallSets {
            keep_calls: &keep,
            extra_keep_calls: None,
            alloc_list: &alloc_list,
            alloc_bytes: &alloc_bytes,
            alloc_cstring: &alloc_cstring,
            retain_list: &retain_list,
            retain_bytes: &retain_bytes,
            retain_cstring: &retain_cstring,
            release_list: &release_list,
            release_bytes: &release_bytes,
            release_cstring: &release_cstring,
            release_other: &release_other,
            preserve_live: &preserve_live,
        };
        hoist_list_headers_with_calls(&mut func, &calls);
        cranelift::codegen::verify_function(&func, codegen.module.isa())
            .expect("hoisted CLIF must pass Cranelift verifier");
        func
    }

    fn count_in_loop_header_loads(func: &Function) -> usize {
        let cfg = ControlFlowGraph::with_function(func);
        let domtree = DominatorTree::with_function(func, &cfg);
        let mut loops = LoopAnalysis::new();
        loops.compute(func, &cfg, &domtree);
        func.layout
            .blocks()
            .filter(|&b| loops.loop_level(b).level() > 0)
            .map(|b| count_header_loads(func, b))
            .sum()
    }

    #[test]
    fn proven_live_hoists_conditional_branch_and_clears_on_unsafe_release() {
        // Freshly allocated list is proven live across a conditional loop branch.
        let safe_ir = "\
func proven_live_ok 2 int
param n word
param flag word
call 1 pith_list_new_default list 0
store xs 1
iconst 2 0
store i 2
store acc 2
label L0
load 3 i
load 4 n
lt 5 3 4
brif 5 L1 L4
label L1
load 6 flag
brif 6 L2 L3
label L2
load 7 xs
load 8 i
call 9 pith_list_get_value_strict int 2 7 8
load 10 acc
add 11 10 9
store acc 11
label L3
load 12 i
iconst 13 1
add 14 12 13
store i 14
jmp L0
label L4
load 15 acc
ret 15
endfunc
";
        let func_ok = lower_and_hoist_with_full_sets(safe_ir);
        assert_eq!(
            count_in_loop_header_loads(&func_ok),
            0,
            "freshly allocated list should hoist even out of conditional branch:\n{}",
            func_ok.display()
        );

        // Same loop, but `xs` is released (without extra retain) before loop entry:
        // must clear `proven_live` and refuse to hoist out of the conditional branch.
        let unsafe_ir = "\
func proven_live_released 2 int
param n word
param flag word
call 1 pith_list_new_default list 0
store xs 1
call 20 pith_list_release_handle void 1 1
iconst 2 0
store i 2
store acc 2
label L0
load 3 i
load 4 n
lt 5 3 4
brif 5 L1 L4
label L1
load 6 flag
brif 6 L2 L3
label L2
load 7 xs
load 8 i
call 9 pith_list_get_value_strict int 2 7 8
load 10 acc
add 11 10 9
store acc 11
label L3
load 12 i
iconst 13 1
add 14 12 13
store i 14
jmp L0
label L4
load 15 acc
ret 15
endfunc
";
        let func_bad = lower_and_hoist_with_full_sets(unsafe_ir);
        assert!(
            count_in_loop_header_loads(&func_bad) > 0,
            "unsafe release before loop must invalidate proven_live and refuse speculative hoist:\n{}",
            func_bad.display()
        );
    }

    #[test]
    fn a_field_that_lasts_the_call_hoists_past_a_release() {
        // `xs := h.xs` read on one path of the loop only, with a release of
        // something else before it: just the word `lasts` says `xs` is still there
        let ir = "\
func field_borrow 3 int
param h word
param n word
param other word
load 1 h
field 2 1 0 list xs lasts
store xs 2
load 3 other
call 4 pith_list_release_handle void 1 3
iconst 5 0
store i 5
store acc 5
label L0
load 6 i
load 7 n
lt 8 6 7
brif 8 L1 L4
label L1
load 9 acc
brif 9 L2 L3
label L2
load 10 xs
load 11 i
call 12 pith_list_get_value_strict int 2 10 11
store acc 12
label L3
load 13 i
iconst 14 1
add 15 13 14
store i 15
jmp L0
label L4
load 16 acc
ret 16
endfunc
";
        let marked = lower_and_hoist_with_full_sets(ir);
        assert_eq!(count_in_loop_header_loads(&marked), 0, "{}", marked.display());
        let plain = lower_and_hoist_with_full_sets(&ir.replace(" lasts", ""));
        assert!(count_in_loop_header_loads(&plain) > 0, "{}", plain.display());
    }

    #[test]
    fn balanced_outer_swap_releases_stay_safe_while_unbalanced_release_blocks() {
        // Mirrors radix_sort's outer swap loop: `a` and `b` are freshly allocated,
        // swapped each outer iteration via balanced retain/release, and read in an
        // inner loop. All releases are proven safe and inner header loads hoist.
        let balanced_ir = "\
func balanced_swap 2 int
param passes word
param n word
call 1 pith_list_new_default list 0
store a 1
call 2 pith_list_new_default list 0
store b 2
iconst 3 0
store p 3
store acc 3
label Louter
load 4 p
load 5 passes
lt 6 4 5
brif 6 Lbody Ldone
label Lbody
iconst 7 0
store i 7
label Linner
load 8 i
load 9 n
lt 10 8 9
brif 10 Linbody Lswap
label Linbody
load 11 a
load 12 i
call 13 pith_list_get_value_strict int 2 11 12
load 14 acc
add 15 14 13
store acc 15
load 16 i
iconst 17 1
add 18 16 17
store i 18
jmp Linner
label Lswap
load 20 a
call 21 pith_list_retain_handle void 1 20
store tmp 20
load 22 b
call 23 pith_list_retain_handle void 1 22
load 24 a
store a 22
call 25 pith_list_release_handle void 1 24
load 26 tmp
call 27 pith_list_retain_handle void 1 26
load 28 b
store b 26
call 29 pith_list_release_handle void 1 28
load 30 tmp
call 31 pith_list_release_handle void 1 30
load 32 p
iconst 33 1
add 34 32 33
store p 34
jmp Louter
label Ldone
load 35 acc
ret 35
endfunc
";
        let func_ok = lower_and_hoist_with_full_sets(balanced_ir);
        let cfg = ControlFlowGraph::with_function(&func_ok);
        let domtree = DominatorTree::with_function(&func_ok, &cfg);
        let mut loops = LoopAnalysis::new();
        loops.compute(&func_ok, &cfg, &domtree);
        let inner_loads: usize = func_ok
            .layout
            .blocks()
            .filter(|&b| loops.loop_level(b).level() >= 2)
            .map(|b| count_header_loads(&func_ok, b))
            .sum();
        assert_eq!(
            inner_loads,
            0,
            "balanced outer swap must prove releases safe and hoist inner loop headers:\n{}",
            func_ok.display()
        );

        // Now perform an UNBALANCED extra release on `a` inside the inner loop:
        // must NOT be marked safe, and inner loop header loads must remain unhoisted.
        let unbalanced_ir = "\
func unbalanced_release 1 int
param n word
call 1 pith_list_new_default list 0
store a 1
iconst 2 0
store i 2
store acc 2
label L0
load 3 i
load 4 n
lt 5 3 4
brif 5 L1 L2
label L1
load 6 a
load 7 i
call 8 pith_list_get_value_strict int 2 6 7
load 9 acc
add 10 9 8
store acc 10
load 11 a
call 12 pith_list_release_handle void 1 11
load 13 i
iconst 14 1
add 15 13 14
store i 15
jmp L0
label L2
load 16 acc
ret 16
endfunc
";
        let func_bad = lower_and_hoist_with_full_sets(unbalanced_ir);
        assert!(
            count_in_loop_header_loads(&func_bad) > 0,
            "unbalanced release inside loop must block hoisting:\n{}",
            func_bad.display()
        );
    }

    #[test]
    fn cse_does_not_reuse_header_loads_across_mutating_diamond_branch() {
        // `xs[0]` before diamond; one arm calls `pith_list_push_value(xs, 1)` which
        // can reallocate `data_ptr` and change `len`; `xs[1]` after merge must
        // reload the header rather than reusing the pre-push loads.
        let ir = "\
func cse_push_invalidates 2 int
param xs word
param cond word
iconst 1 0
load 2 xs
call 3 pith_list_get_value_strict int 2 2 1
load 4 cond
brif 4 Lpush Lmerge
label Lpush
load 5 xs
iconst 6 99
call 7 pith_list_push_value void 2 5 6
jmp Lmerge
label Lmerge
load 8 xs
iconst 9 1
call 10 pith_list_get_value_strict int 2 8 9
add 11 3 10
ret 11
endfunc
";
        let func = lower_and_hoist_with_full_sets(ir);
        let total: usize = func
            .layout
            .blocks()
            .map(|b| count_header_loads(&func, b))
            .sum();
        assert!(
            total >= 6,
            "mutating push on one diamond arm must invalidate header CSE (got {total} loads):\n{}",
            func.display()
        );
    }

    #[test]
    fn guarded_preheader_hoists_top_tested_loop_and_respects_body_traps() {
        // Top-tested `while i < n:` over an unproven `xs`, a word read out of a box that
        // may hold a list on one path only (and not read as one before the loop):
        // Pass 3 creates a guarded preheader reached ONLY when `i < n`, hoisting `xs`'s
        // header loads out of the loop body without speculating into `entry`, and
        // preserves escaped header phi `i` returned at exit.
        let hoistable_ir = "\
func guarded_top_tested 2 int
param box word
param n word
load 20 box
field 21 20 8 int payload
store xs 21
iconst 1 0
store i 1
store acc 1
label L0
load 2 i
load 3 n
lt 4 2 3
brif 4 L1 L2
label L1
load 5 xs
load 6 i
call 7 pith_list_get_value_strict int 2 5 6
load 8 acc
add 9 8 7
store acc 9
load 10 i
iconst 11 1
add 12 10 11
store i 12
jmp L0
label L2
load 13 acc
load 14 i
add 15 13 14
ret 15
endfunc
";
        let func = lower_and_hoist_with_full_sets(hoistable_ir);
        let entry = func.layout.entry_block().expect("entry");
        assert_eq!(
            count_header_loads(&func, entry),
            0,
            "guarded preheader must never place unproven header loads before loop test in entry:\n{}",
            func.display()
        );
        assert_eq!(
            count_in_loop_header_loads(&func),
            0,
            "guarded preheader should hoist all header loads out of top-tested loop body:\n{}",
            func.display()
        );
        let total: usize = func
            .layout
            .blocks()
            .map(|b| count_header_loads(&func, b))
            .sum();
        assert!(
            total > 0,
            "header loads should live in the new guarded preheader block:\n{}",
            func.display()
        );

        // CG-C5: same top-tested loop, but `body` has a checked overflow add (`addc`)
        // BEFORE reading `xs[idx]`. Must NOT hoist `xs` past the trapping `addc`.
        let trap_before_load_ir = "\
func guarded_blocked_by_trap 3 int
param box word
param base word
param n word
load 20 box
field 21 20 8 int payload
store xs 21
iconst 1 0
store i 1
store acc 1
label L0
load 2 i
load 3 n
lt 4 2 3
brif 4 L1 L2
label L1
load 5 base
load 6 i
addc 7 5 6
load 8 xs
call 9 pith_list_get_value_strict int 2 8 7
load 10 acc
add 11 10 9
store acc 11
load 12 i
iconst 13 1
add 14 12 13
store i 14
jmp L0
label L2
load 15 acc
ret 15
endfunc
";
        let func_trapped = lower_and_hoist_with_full_sets(trap_before_load_ir);
        assert!(
            count_in_loop_header_loads(&func_trapped) > 0,
            "guarded preheader must not hoist unproven load past trapping addc in loop body:\n{}",
            func_trapped.display()
        );
    }


    #[test]
    fn a_list_parameter_is_read_once_even_behind_a_trap() {
        // `total = total + xs[base + i]` with a checked add in front of the read.
        // `xs` is a parameter the body reads as a list, so it is one from the
        // first instruction on, and its header can move past the trap.
        let ir = "\
func list_param 3 int
param xs word
param base word
param n word
iconst 1 0
store i 1
store acc 1
label L0
load 2 i
load 3 n
lt 4 2 3
brif 4 L1 L2
label L1
load 5 base
load 6 i
addc 7 5 6
load 8 xs
call 9 pith_list_get_value_strict int 2 8 7
load 10 acc
add 11 10 9
store acc 11
load 12 i
iconst 13 1
add 14 12 13
store i 14
jmp L0
label L2
load 15 acc
ret 15
endfunc
";
        let func = lower_and_hoist_with_full_sets(ir);
        assert_eq!(count_in_loop_header_loads(&func), 0, "{}", func.display());

        // releasing the parameter first may free the list: nothing is known
        // about it after that
        let released = ir.replace(
            "iconst 1 0\n",
            "load 20 xs\ncall 21 pith_list_release_handle void 1 20\niconst 1 0\n",
        );
        let func = lower_and_hoist_with_full_sets(&released);
        assert!(count_in_loop_header_loads(&func) > 0, "{}", func.display());
    }

    #[test]
    fn symbol_value_sentinel_after_inlining_legalization_hoists_and_cses() {
        // Simulate an inlined `bytes_read_word` wrapper whose `GlobalValue` sentinel
        // was legalized to `Opcode::SymbolValue` by Cranelift's inliner.
        use cranelift::codegen::ir::GlobalValueData;
        use cranelift_module::Module;

        let codegen = crate::create_codegen().expect("codegen");
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64));
        func.signature.returns.push(AbiParam::new(types::I64));
        let uref = func.declare_imported_user_function(UserExternalName::new(1, 0));
        let gv = func.create_global_value(GlobalValueData::Symbol {
            name: ExternalName::User(uref),
            offset: 0.into(),
            colocated: false,
            tls: false,
        });

        let mut bctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut bctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let bytes = b.block_params(entry)[0];
        let zero = b.ins().iconst(types::I64, 0);
        let addr_ok = b.ins().icmp(IntCC::NotEqual, bytes, zero);
        // Two identical Bytes magic loads using legalized `symbol_value` sentinels.
        let s1 = b.ins().symbol_value(types::I64, gv);
        let mb1 = b.ins().select(addr_ok, bytes, s1);
        let m1 = b.ins().load(types::I32, HEADER_FLAGS, mb1, BYTES_MAGIC_OFFSET);
        let s2 = b.ins().symbol_value(types::I64, gv);
        let mb2 = b.ins().select(addr_ok, bytes, s2);
        let m2 = b.ins().load(types::I32, HEADER_FLAGS, mb2, BYTES_MAGIC_OFFSET);
        let sum = b.ins().iadd(m1, m2);
        let ret = b.ins().uextend(types::I64, sum);
        b.ins().return_(&[ret]);
        b.seal_all_blocks();
        b.finalize();

        assert_eq!(count_header_loads(&func, entry), 2);
        hoist_list_headers(&mut func, &[]);
        cranelift::codegen::verify_function(&func, codegen.module.isa())
            .expect("CSEd SymbolValue CLIF must verify");
        assert_eq!(
            count_header_loads(&func, entry),
            1,
            "legalized SymbolValue sentinel header loads must CSE to a single load:\n{}",
            func.display()
        );
    }

    #[test]
    fn leaf_releases_preserve_list_proven_live_while_list_release_clears_all() {
        // An unsafe `pith_cstring_release` (leaf type) before a loop must
        // preserve `List` proven-live facts so conditional `List` header reads
        // inside the loop still hoist, while an unsafe `pith_list_release_handle`
        // must clear `List` proven-live facts and block speculative hoisting.
        let cstr_rel_ir = "\
func hoist_list_after_cstring_release 4 int
param xs word
param s word
param n word
param cond word
load 100 xs
call 1 pith_list_retain_handle void 1 100
load 101 s
call 2 pith_cstring_release void 1 101
iconst 3 0
store i 3
store acc 3
label L0
load 4 i
load 5 n
lt 6 4 5
brif 6 L1 L2
label L1
load 7 cond
brif 7 L3 L4
label L3
load 8 xs
load 9 i
call 10 pith_list_get_value_strict int 2 8 9
load 11 acc
add 12 11 10
store acc 12
label L4
load 13 i
iconst 14 1
add 15 13 14
store i 15
jmp L0
label L2
load 16 acc
ret 16
endfunc
";
        let func_ok = lower_and_hoist_with_full_sets(cstr_rel_ir);
        assert_eq!(
            count_in_loop_header_loads(&func_ok),
            0,
            "leaf pith_cstring_release must preserve List proven_live facts:\n{}",
            func_ok.display()
        );

        let list_rel_ir = cstr_rel_ir
            .replace("hoist_list_after_cstring_release", "blocked_after_list_release")
            .replace("call 2 pith_cstring_release void 1 101", "call 2 pith_list_release_handle void 1 101");
        let func_blocked = lower_and_hoist_with_full_sets(&list_rel_ir);
        assert!(
            count_in_loop_header_loads(&func_blocked) > 0,
            "unsafe pith_list_release_handle must clear List proven_live facts:\n{}",
            func_blocked.display()
        );
    }

    #[test]
    fn a_list_the_function_holds_a_count_on_stays_live_across_unknown_calls() {
        // `xs` comes out of a box and is retained, as `xs := self.items` is.
        // The call in between may release anything, but not the count this
        // function gives up at the end, so the reads behind a branch in the
        // loop can still use a header read once before it.
        let held = "\
func holds_a_count 3 int
param box word
param n word
param cond word
load 1 box
field 2 1 8 int items
call 3 pith_list_retain_handle void 1 2
store xs 2
call 4 other void 0
iconst 5 0
store i 5
store acc 5
label L0
load 6 i
load 7 n
lt 8 6 7
brif 8 L1 L2
label L1
load 9 cond
brif 9 L3 L4
label L3
load 10 xs
load 11 i
call 12 pith_list_get_value_strict int 2 10 11
load 13 acc
add 14 13 12
store acc 14
label L4
load 15 i
iconst 16 1
add 17 15 16
store i 17
jmp L0
label L2
load 18 xs
call 19 pith_list_release_handle void 1 18
load 20 acc
ret 20
endfunc
func other 0 void
iconst 1 0
ret 1
endfunc
";
        let func = lower_and_hoist_with_full_sets(held);
        assert_eq!(count_in_loop_header_loads(&func), 0, "{}", func.display());

        // without the release, the retain may have been for something the
        // call then released
        let never_released = held.replace("call 19 pith_list_release_handle void 1 18\n", "");
        // a release on one way out only
        let sometimes_released = held.replace(
            "call 19 pith_list_release_handle void 1 18\n",
            "load 30 cond\nbrif 30 L5 L6\nlabel L5\ncall 19 pith_list_release_handle void 1 18\nlabel L6\n",
        );
        // a retain after the call may be where the released count came from
        let retained_again = held.replace(
            "label L2\nload 18 xs\n",
            "label L2\nload 18 xs\ncall 31 pith_list_retain_handle void 1 18\n",
        );
        // the count is given up before the call
        let released_first = held
            .replace("call 19 pith_list_release_handle void 1 18\n", "")
            .replace(
                "call 4 other void 0\n",
                "call 19 pith_list_release_handle void 1 2\ncall 4 other void 0\n",
            );
        for ir in [never_released, sometimes_released, retained_again, released_first] {
            assert_ne!(ir, held);
            let func = lower_and_hoist_with_full_sets(&ir);
            assert!(count_in_loop_header_loads(&func) > 0, "{ir}\n{}", func.display());
        }
    }

    #[test]
    fn a_string_header_is_read_once_in_a_loop_that_calls_anything() {
        // a tokenizer's loop: it reads a byte of `text` on every pass and calls
        // a function that may push to any list
        let string_ir = "\
func scan 2 int
param text word
param n word
iconst 1 0
store i 1
store acc 1
label L0
load 2 i
load 3 n
lt 4 2 3
brif 4 L1 L2
label L1
load 5 text
load 6 i
call 7 pith_cstring_byte_at_strict int 2 5 6
call 8 other void 0
load 9 acc
add 10 9 7
store acc 10
load 11 i
iconst 12 1
add 13 11 12
store i 13
jmp L0
label L2
load 14 acc
ret 14
endfunc
func other 0 void
iconst 1 0
ret 1
endfunc
";
        let func = lower_and_hoist_with_full_sets(string_ir);
        assert_eq!(count_in_loop_header_loads(&func), 0, "{}", func.display());

        // a list can change under the call, so its header is read every time,
        // and a string read after it stays where it is too
        let list_ir = string_ir.replace("pith_cstring_byte_at_strict", "pith_list_get_value_strict");
        let func = lower_and_hoist_with_full_sets(&list_ir);
        assert!(count_in_loop_header_loads(&func) > 0, "{}", func.display());

        // a string that is another one on each pass has a header of its own
        let rebound = string_ir.replace(
            "call 8 other void 0\n",
            "call 8 other void 0\nload 20 text\ncall 21 pith_concat_cstr string 2 20 20\nstore text 21\n",
        );
        let func = lower_and_hoist_with_full_sets(&rebound);
        assert!(count_in_loop_header_loads(&func) > 0, "{}", func.display());
    }

    #[test]
    fn unreachable_predecessor_does_not_poison_loop_invariant_handle_copies() {
        use cranelift_module::Module;
        // Mirrors fallible (`-> T!`) IR where a `fail` branch returns early and
        // leaves an unreachable post-return block jumping into the merge block
        // with a different/zero value for the loop-invariant list handle.
        let codegen = crate::create_codegen().expect("codegen");
        let mut func = Function::new();
        func.signature.params.push(AbiParam::new(types::I64)); // xs
        func.signature.params.push(AbiParam::new(types::I64)); // n
        func.signature.returns.push(AbiParam::new(types::I64));

        let sentinel_uref = func.declare_imported_user_function(UserExternalName::new(1, 0));
        let sentinel_gv = func.create_global_value(cranelift::codegen::ir::GlobalValueData::Symbol {
            name: ExternalName::User(sentinel_uref),
            offset: 0.into(),
            colocated: false,
            tls: false,
        });
        let retain_sig = {
            let mut s = Signature::new(cranelift::codegen::isa::CallConv::SystemV);
            s.params.push(AbiParam::new(types::I64));
            func.import_signature(s)
        };
        let retain_uref = func.declare_imported_user_function(UserExternalName::new(0, 77));
        let retain_ref = func.import_function(cranelift::codegen::ir::ExtFuncData {
            name: ExternalName::User(retain_uref),
            signature: retain_sig,
            colocated: true,
            patchable: false,
        });

        let mut bctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut bctx);
        let entry = b.create_block();
        let header = b.create_block();
        let body = b.create_block();
        let dead_after_ret = b.create_block();
        let merge = b.create_block();
        let exit = b.create_block();

        b.append_block_params_for_function_params(entry);
        let h_xs = b.append_block_param(header, types::I64);
        let h_i = b.append_block_param(header, types::I64);
        let h_acc = b.append_block_param(header, types::I64);
        let m_xs = b.append_block_param(merge, types::I64);
        let m_acc = b.append_block_param(merge, types::I64);

        b.switch_to_block(entry);
        let xs = b.block_params(entry)[0];
        let n = b.block_params(entry)[1];
        b.ins().call(retain_ref, &[xs]);
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().jump(
            header,
            &[BlockArg::Value(xs), BlockArg::Value(zero), BlockArg::Value(zero)],
        );

        b.switch_to_block(header);
        let keep = b.ins().icmp(IntCC::SignedLessThan, h_i, n);
        b.ins().brif(keep, body, &[], exit, &[]);

        b.switch_to_block(body);
        let addr_ok = b.ins().icmp_imm(IntCC::NotEqual, h_xs, 0);
        let sent = b.ins().global_value(types::I64, sentinel_gv);
        let mb = b.ins().select(addr_ok, h_xs, sent);
        let magic = b.ins().load(types::I32, HEADER_FLAGS, mb, 0);
        let magic_ok = b.ins().icmp_imm(IntCC::Equal, magic, 0x464f5247);
        let live = b.ins().band(addr_ok, magic_ok);
        let safe_base = b.ins().select(live, h_xs, sent);
        let len = b.ins().load(types::I64, HEADER_FLAGS, safe_base, 88);
        let acc2 = b.ins().iadd(h_acc, len);
        b.ins().jump(merge, &[BlockArg::Value(h_xs), BlockArg::Value(acc2)]);

        // Unreachable dead block passing `0` for `m_xs` (simulating dead label after `ret2`).
        b.switch_to_block(dead_after_ret);
        let dead_zero = b.ins().iconst(types::I64, 0);
        b.ins().jump(merge, &[BlockArg::Value(dead_zero), BlockArg::Value(dead_zero)]);

        b.switch_to_block(merge);
        let next_i = b.ins().iadd_imm(h_i, 1);
        b.ins().jump(
            header,
            &[BlockArg::Value(m_xs), BlockArg::Value(next_i), BlockArg::Value(m_acc)],
        );

        b.switch_to_block(exit);
        b.ins().return_(&[h_acc]);
        b.seal_all_blocks();
        b.finalize();

        let calls = HoistCallSets {
            keep_calls: &[77],
            retain_list: &[77],
            ..HoistCallSets::default()
        };
        hoist_list_headers_with_calls(&mut func, &calls);
        cranelift::codegen::verify_function(&func, codegen.module.isa())
            .expect("hoisted CLIF with unreachable pred must verify");
        assert_eq!(
            count_in_loop_header_loads(&func),
            0,
            "unreachable predecessor must not poison loop-invariant handle hoisting:\n{}",
            func.display()
        );
    }
}
