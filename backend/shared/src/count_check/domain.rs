//! Abstract ownership domain and canonical boundary state.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Val {
    /// not a counted value
    Plain,
    /// a null handle: releasing it does nothing
    Null,
    /// a value of a kind the checker can't settle
    Unknown,
    Obj(String),
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum SlotClass {
    /// the cleanup releases it, or it's a global: holds one count or null
    Holder,
    /// a counted slot that holds no count of its own
    View,
    Scalar,
    /// an emitter temp with no mark: carries whatever was stored
    Carrier,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum TagTest {
    ResultOk,
    ResultNotOk,
    OptSome,
    OptNone,
}

impl TagTest {
    pub(super) fn invert(self) -> Self {
        match self {
            TagTest::ResultOk => TagTest::ResultNotOk,
            TagTest::ResultNotOk => TagTest::ResultOk,
            TagTest::OptSome => TagTest::OptNone,
            TagTest::OptNone => TagTest::OptSome,
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct State {
    pub(super) counts: BTreeMap<String, i64>,
    pub(super) slots: BTreeMap<String, Val>,
    pub(super) regs: HashMap<String, Val>,
    /// objects a null may stand in for: paths joined where one side held the
    /// object and the other a null, and releasing a null does nothing
    pub(super) maybe_null: HashSet<String>,
    /// for a field read: the field it read, as "base:index", and when
    pub(super) field_of: HashMap<String, (String, usize)>,
    /// fields whose value was released through a read and not yet replaced
    pub(super) emptied: BTreeSet<String>,
    /// optionals a channel receive handed back: no shell at all when nothing
    /// came, so a clear flag means a null (runtime_ownership.txt)
    pub(super) none_is_null: BTreeSet<String>,
    /// tuple shells built without a destructor: freeing one frees the shell
    /// alone, and the counts its fields held pass to whoever read them out
    pub(super) shells: BTreeSet<String>,
    /// 3-slot result-box shells (`is_ok`, `ok`, `err`)
    pub(super) result_shells: BTreeSet<String>,
    /// stack-allocated tuple shells (`tuple_stack`): hold count 0 themselves, so
    /// any remaining `owned_fields` on one at `ret` or when dropped in `canon` is a leak
    pub(super) stack_shells: BTreeSet<String>,
    /// stack-allocated closures (`closure_stack`): never released, so storing
    /// a counted capture via `pith_closure_set_env_rc` leaks it
    pub(super) stack_closures: BTreeSet<String>,
    /// the shell fields, as "shell:index", that hold an owned payload
    pub(super) owned_fields: BTreeSet<String>,
    /// shell fields ("shell:index") populated with an unowned/borrowed counted
    /// value; attaching a destructor to `shell` without transferring ownership
    /// would over-release that field.
    pub(super) borrowed_shell_fields: BTreeSet<String>,
    /// a register that tests an object against null: test register ->
    /// (object, whether a set test means the object is there)
    pub(super) null_tests: BTreeMap<String, (String, bool)>,
    /// a send's result register -> the object it took a count of. the
    /// channel keeps that count only when the send reports success, so a
    /// branch on the result gives it back on the failing side
    pub(super) cond_takes: BTreeMap<String, String>,
    /// field reads that took a count of their own: giving that back leaves
    /// the read holding nothing, and a further release is one too many,
    /// not the release of the field's value a replace starts with
    pub(super) counted_reads: HashSet<String>,
    /// pending weak retains per register (`pith_struct_weak_retain`): each
    /// credit covers exactly one subsequent weak `sstore` (or weak capture)
    pub(super) weak_credits: BTreeMap<String, usize>,
    /// register holding an `is_ok`/`is_some`/`optflag` tag test on a shell
    pub(super) tag_tests: BTreeMap<String, (String, TagTest)>,
    /// register holding `pith_struct_strong_count(obj)` -> `obj`
    pub(super) strong_count_of: BTreeMap<String, String>,
    /// register holding `pith_struct_strong_count(obj) == 1` -> `obj`
    pub(super) unique_tests: BTreeMap<String, String>,
    /// shells known to have `strong_count > 1` on this branch (releasing one
    /// does not destroy its payloads; readers must retain explicitly)
    pub(super) shared_shells: BTreeSet<String>,
}

/// the state at a block boundary. an object a slot holds is named by its
/// slots, so two paths that put different values in the same slots agree. an
/// object only registers hold keeps the name of the register that made it:
/// each register is defined once in a function, so the name is the same on
/// every path, and a register used past a block boundary is one whose
/// definition dominates the use.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub(super) struct Canon {
    /// slot-held objects: count held, and whether a null may stand in
    pub(super) objs: BTreeMap<Vec<String>, (i64, bool)>,
    /// register-only objects: the count each holds, which is 0 for a
    /// borrowed value a later retain or release can still reach
    pub(super) regobjs: BTreeMap<String, i64>,
    /// register-only field reads: object key -> (field, read order)
    pub(super) reads: BTreeMap<String, (String, usize)>,
    /// field reads that took a count of their own, by object key
    pub(super) counted_reads: BTreeSet<String>,
    /// what each live register refers to: an object's key, or "null"
    pub(super) regs: BTreeMap<String, String>,
    pub(super) nulls: BTreeSet<String>,
    pub(super) unknowns: BTreeSet<String>,
    pub(super) emptied: BTreeSet<String>,
    pub(super) shells: BTreeSet<String>,
    pub(super) result_shells: BTreeSet<String>,
    pub(super) stack_shells: BTreeSet<String>,
    pub(super) stack_closures: BTreeSet<String>,
    pub(super) none_is_null: BTreeSet<String>,
    pub(super) owned_fields: BTreeSet<String>,
    pub(super) borrowed_shell_fields: BTreeSet<String>,
    /// view slots that share an owned slot's value: view -> owned slot
    pub(super) aliases: BTreeMap<String, String>,
    /// pending weak-retain credits per register that hold on both incoming paths
    pub(super) weak_credits: BTreeMap<String, usize>,
    /// register holding `strong_count(obj) == 1` -> canonical obj key
    pub(super) unique_tests: BTreeMap<String, String>,
    /// shells proven `strong_count > 1` on both incoming paths
    pub(super) shared_shells: BTreeSet<String>,
}
