//! Functions whose value comes out of an `if`, a `match` or a `select`.
//!
//! Each branch gives `none`, a new value, or one that lives in something else: a field
//! of a parameter, of a local or of the match's own subject. The compiler has to give
//! every branch the same ownership, and to keep the owner until the value has been
//! used. Every helper makes garbage before it reads its argument, so a value that was
//! freed too early shows up as other text, and the prints say what is expected.

use crate::rng::Rng;
use std::rc::Rc;

/// The declarations that every program with these functions starts with.
pub const DECLS: &str = r#"
struct BInner:
    text: String

enum BSlot:
    Empty
    Text(String)
    Maybe(String?)

struct BPack:
    maybe: String?
    empty: String?
    inner: BInner?
    names: List[String]?
    text: String
    pair: (String?, Int)
    count: Int?
    slot: BSlot

fn bmake(tag: String, n: Int) -> BPack:
    slot := match n:
        1 => BSlot.Empty
        2 => BSlot.Text("slot-{tag}-{n}-on-the-heap")
        _ => BSlot.Maybe("deep-{tag}-{n}-on-the-heap")
    return BPack("maybe-{tag}-{n}-on-the-heap", none, BInner("inner-{tag}-{n}-on-the-heap"), ["name-{tag}-{n}-on-the-heap"], "text-{tag}-{n}-on-the-heap", ("pair-{tag}-{n}-on-the-heap", n), n, slot)

fn bload(tag: String, n: Int) -> BPack!:
    if n < 0:
        fail "no pack {tag} {n}"
    return bmake(tag, n)

fn bjunk() -> Int:
    mut packs: List[BPack] := []
    for i in 0..12:
        packs.push(bmake("junk", 100 + i))
    return packs.len()

fn bpass_s(v: String?) -> String?:
    return v

fn bpass_i(v: BInner?) -> BInner?:
    return v

fn bpass_l(v: List[String]?) -> List[String]?:
    return v

fn bpass_n(v: Int?) -> Int?:
    return v

fn bpass_t(v: String) -> String:
    return v

fn bpass_p(v: (String?, Int)) -> (String?, Int):
    return v

fn bpass_k(v: BPack) -> BPack:
    return v

fn bshow_s(v: String?) -> String:
    bjunk()
    return v.unwrap_or("none")

fn bshow_i(v: BInner?) -> String:
    bjunk()
    return v.unwrap_or(BInner("none")).text

fn bshow_l(v: List[String]?) -> String:
    bjunk()
    return v.unwrap_or(["none"]).join("|")

fn bshow_n(v: Int?) -> String:
    bjunk()
    return "{v.unwrap_or(-7)}"

fn bshow_t(v: String) -> String:
    bjunk()
    return v

fn bshow_p(v: (String?, Int)) -> String:
    bjunk()
    return "{v.0.unwrap_or("none")}/{v.1}"

fn bshow_k(v: BPack) -> String:
    bjunk()
    return "{v.text} {v.maybe.unwrap_or("none")}"
"#;

/// The types a value can have. The letter picks the helpers for it.
#[derive(Clone, Copy, PartialEq)]
enum Ty {
    OptString,
    OptInner,
    OptList,
    OptInt,
    Text,
    Pair,
    Pack,
}

impl Ty {
    const ALL: [Ty; 7] = [
        Ty::OptString,
        Ty::OptInner,
        Ty::OptList,
        Ty::OptInt,
        Ty::Text,
        Ty::Pair,
        Ty::Pack,
    ];

    fn letter(self) -> char {
        match self {
            Ty::OptString => 's',
            Ty::OptInner => 'i',
            Ty::OptList => 'l',
            Ty::OptInt => 'n',
            Ty::Text => 't',
            Ty::Pair => 'p',
            Ty::Pack => 'k',
        }
    }

    fn name(self) -> &'static str {
        match self {
            Ty::OptString => "String?",
            Ty::OptInner => "BInner?",
            Ty::OptList => "List[String]?",
            Ty::OptInt => "Int?",
            Ty::Text => "String",
            Ty::Pair => "(String?, Int)",
            Ty::Pack => "BPack",
        }
    }
}

/// A value of the program that is generated.
#[derive(Clone)]
enum Val {
    None,
    Int(i64),
    /// A string, the text of a `BInner`, or the only element of a list.
    Text(String),
    Pair(Option<String>, i64),
    /// What `bmake` gives for this tag and number.
    Pack(String, i64),
}

impl Val {
    fn text(&self) -> Option<String> {
        match self {
            Val::Text(text) => Some(text.clone()),
            _ => None,
        }
    }

    fn field(&self, name: &str) -> Val {
        let Val::Pack(tag, n) = self else {
            unreachable!("a field of something else")
        };
        let text = |what: &str| format!("{what}-{tag}-{n}-on-the-heap");
        match name {
            "maybe" | "inner" | "text" => Val::Text(text(name)),
            "names" => Val::Text(text("name")),
            "pair" => Val::Pair(Some(text("pair")), *n),
            "pair.0" => Val::Text(text("pair")),
            "count" => Val::Int(*n),
            _ => Val::None,
        }
    }

    /// What the `bshow` function of the type prints.
    fn shown(&self, ty: Ty) -> String {
        match self {
            Val::None if ty == Ty::OptInt => "-7".into(),
            Val::None => "none".into(),
            Val::Int(n) => n.to_string(),
            Val::Text(text) => text.clone(),
            Val::Pair(text, n) => format!("{}/{n}", text.as_deref().unwrap_or("none")),
            Val::Pack(..) => {
                format!(
                    "{} {}",
                    self.field("text").shown(Ty::Text),
                    self.field("maybe").shown(Ty::OptString)
                )
            }
        }
    }
}

/// The names in reach while a function runs, with their values.
type Env = Vec<(String, Val)>;
type Eval<T> = Rc<dyn Fn(&Env) -> T>;

fn lookup(env: &Env, name: &str) -> Val {
    env.iter()
        .rev()
        .find(|(known, _)| known == name)
        .expect("a name in scope")
        .1
        .clone()
}

fn number(env: &Env, name: &str) -> i64 {
    let Val::Int(n) = lookup(env, name) else {
        unreachable!("a number")
    };
    n
}

/// How much the text of an expression says about its type.
#[derive(Clone, Copy, PartialEq)]
enum Says {
    /// `none`, or a tuple with one: the other branches have to say it.
    Nothing,
    /// The type inside the optional.
    Inside,
    All,
}

#[derive(Clone)]
struct Expr {
    code: String,
    eval: Eval<Val>,
    says: Says,
}

impl Expr {
    fn new(code: impl Into<String>, says: Says, eval: impl Fn(&Env) -> Val + 'static) -> Expr {
        Expr {
            code: code.into(),
            eval: Rc::new(eval),
            says,
        }
    }
}

fn joined(arms: &[&Expr]) -> Says {
    let any = |says| arms.iter().any(|arm| arm.says == says);
    match (any(Says::All), any(Says::Inside), any(Says::Nothing)) {
        (true, _, _) | (_, true, true) => Says::All,
        (false, true, false) => Says::Inside,
        _ => Says::Nothing,
    }
}

/// The names an expression may use.
#[derive(Clone)]
struct Scope {
    names: Vec<(String, Ty)>,
    /// The `Int` that the conditions look at.
    number: String,
}

impl Scope {
    fn with(&self, name: &str, ty: Ty) -> Scope {
        let mut scope = self.clone();
        scope.names.push((name.into(), ty));
        scope
    }
}

/// A `match`, a `select` or an `if` over several lines: what comes before it, the
/// line that opens it, and its arms.
struct Form {
    before: Vec<String>,
    head: String,
    arms: Vec<String>,
    eval: Eval<Val>,
    says: Says,
    /// Whether it can be the last statement of a function without a `return`.
    can_be_tail: bool,
}

pub struct Branches {
    rng: Rng,
    names: usize,
}

impl Branches {
    pub fn new(seed: u64) -> Branches {
        Branches {
            rng: Rng::new(seed ^ 0x6272_616e_6368_6573),
            names: 0,
        }
    }

    /// Some functions, the lines of `main` that call them, and what those print.
    pub fn program(&mut self) -> (String, String, Vec<String>) {
        let mut functions = String::from(DECLS);
        let mut main = String::from("    bkeep := bmake(\"keep\", 9)\n");
        let mut expected = Vec::new();
        for index in 0..3 + self.rng.below(4) {
            let ty = *self.rng.pick(&Ty::ALL);
            let (text, eval) = self.function(&format!("bvalue{index}"), ty);
            functions.push_str(&text);
            let show = format!("bshow_{}", ty.letter());
            for n in [-1, 1, 2, 3] {
                let env = vec![
                    ("p".to_string(), Val::Pack("keep".into(), 9)),
                    ("n".to_string(), Val::Int(n)),
                ];
                let shown = eval(&env).shown(ty);
                let call = format!("bvalue{index}(bkeep, {n})");
                if self.rng.chance(50) {
                    main.push_str(&format!(
                        "    print(\"branch {index}: {{{show}({call})}}\")\n"
                    ));
                    expected.push(format!("branch {index}: {shown}"));
                } else {
                    let name = self.name("got");
                    main.push_str(&format!("    {name} := {call}\n"));
                    main.push_str(&format!(
                        "    print(\"branch {index}: {{{show}({name})}} {{{show}({name})}}\")\n"
                    ));
                    expected.push(format!("branch {index}: {shown} {shown}"));
                }
            }
        }
        main.push_str("    print(\"branch kept: {bshow_k(bkeep)} {bshow_l(bkeep.names)}\")\n");
        let kept = Val::Pack("keep".into(), 9);
        expected.push(format!(
            "branch kept: {} {}",
            kept.shown(Ty::Pack),
            kept.field("names").shown(Ty::OptList)
        ));
        (functions, main, expected)
    }

    fn name(&mut self, stem: &str) -> String {
        self.names += 1;
        format!("b{stem}{}", self.names)
    }

    fn function(&mut self, name: &str, ty: Ty) -> (String, Eval<Val>) {
        let mut scope = Scope {
            names: vec![("p".into(), Ty::Pack)],
            number: "n".into(),
        };
        let mut lines = Vec::new();
        // the steps that give names a value before the last one
        let mut steps: Vec<(String, Eval<Val>)> = Vec::new();
        if self.rng.chance(50) {
            let (local, tag) = (self.name("own"), self.name("tag"));
            lines.push(format!("mut {local} := bmake(\"{tag}\", n)"));
            steps.push((
                local.clone(),
                Rc::new(move |env| Val::Pack(tag.clone(), number(env, "n"))),
            ));
            scope = scope.with(&local, Ty::Pack);
        }
        let last: Eval<Val> = match self.rng.below(8) {
            0 => {
                let form = self.form(ty, &scope);
                lines.extend(form.before);
                lines.push(format!("return {}", form.head));
                lines.extend(form.arms);
                form.eval
            }
            1 => {
                let form = self.form(ty, &scope);
                lines.extend(form.before);
                let keyword = if form.can_be_tail { "" } else { "return " };
                lines.push(format!("{keyword}{}", form.head));
                lines.extend(form.arms);
                form.eval
            }
            2 => {
                let value = self.inline(ty, 2, &scope);
                lines.push(format!("return bpass_{}({})", ty.letter(), value.code));
                value.eval
            }
            3 => {
                // two values, the second of which can use the first
                let (first_ty, first) = (*self.rng.pick(&Ty::ALL), self.name("first"));
                let eval = self.bind(&mut lines, &first, first_ty, &scope);
                steps.push((first.clone(), eval));
                scope = scope.with(&first, first_ty);
                let second = self.name("second");
                let eval = self.bind(&mut lines, &second, ty, &scope);
                lines.push("bjunk()".into());
                lines.push(format!("return {second}"));
                eval
            }
            4 => {
                // the value goes into a list too, and either of them comes back
                let (value, all) = (self.name("value"), self.name("all"));
                let eval = self.bind(&mut lines, &value, ty, &scope);
                lines.push(format!("mut {all}: List[{}] := []", ty.name()));
                lines.push(format!("{all}.push({value})"));
                lines.push(format!(
                    "return if n == {}: {all}[0] else: {value}",
                    self.rng.range(1, 3)
                ));
                eval
            }
            5 => {
                // the last value of a loop
                let (last, turn, value) =
                    (self.name("last"), self.name("turn"), self.name("value"));
                let start = self.exact(ty, &scope);
                lines.push(format!("mut {last}: {} := {}", ty.name(), start.code));
                lines.push("for i in 0..3:".into());
                let mut inside = vec![format!("{turn} := n + i")];
                let looped = Scope {
                    number: turn.clone(),
                    ..scope.clone()
                };
                let eval = self.bind(&mut inside, &value, ty, &looped);
                inside.push("bjunk()".into());
                inside.push(format!("{last} = {value}"));
                lines.extend(inside.iter().map(|line| format!("    {line}")));
                lines.push(format!("return {last}"));
                Rc::new(move |env| {
                    let mut env = env.clone();
                    env.push((turn.clone(), Val::Int(number(&env, "n") + 2)));
                    eval(&env)
                })
            }
            6 => {
                // a value that replaces another
                let value = self.name("value");
                let start = self.exact(ty, &scope);
                lines.push(format!("mut {value}: {} := {}", ty.name(), start.code));
                let form = self.form(ty, &scope);
                lines.extend(form.before);
                lines.push(format!("{value} = {}", form.head));
                lines.extend(form.arms);
                lines.push("bjunk()".into());
                lines.push(format!("return {value}"));
                form.eval
            }
            _ => {
                // the owner goes away before the value is used
                let (owner, value) = (self.name("owner"), self.name("value"));
                lines.push(format!("mut {owner} := bmake(\"{owner}\", n)"));
                let tag = owner.clone();
                steps.push((
                    owner.clone(),
                    Rc::new(move |env| Val::Pack(tag.clone(), number(env, "n"))),
                ));
                scope = scope.with(&owner, Ty::Pack);
                let eval = self.bind(&mut lines, &value, ty, &scope);
                lines.push(format!("{owner} = bmake(\"next\", n)"));
                lines.push("bjunk()".into());
                lines.push(format!("return {value}"));
                eval
            }
        };
        let body: String = lines.iter().map(|line| format!("    {line}\n")).collect();
        let text = format!("\nfn {name}(p: BPack, n: Int) -> {}:\n{body}", ty.name());
        let eval = Rc::new(move |env: &Env| {
            let mut env = env.clone();
            for (name, step) in &steps {
                let value = step(&env);
                env.push((name.clone(), value));
            }
            last(&env)
        });
        (text, eval)
    }

    /// Bind `name` to a form of type `ty`.
    fn bind(&mut self, lines: &mut Vec<String>, name: &str, ty: Ty, scope: &Scope) -> Eval<Val> {
        let form = self.form(ty, scope);
        lines.extend(form.before);
        let typed = form.says != Says::All || self.rng.chance(50);
        let note = if typed {
            format!(": {}", ty.name())
        } else {
            String::new()
        };
        lines.push(format!("{name}{note} := {}", form.head));
        lines.extend(form.arms);
        form.eval
    }

    /// A value that says its whole type.
    fn exact(&mut self, ty: Ty, scope: &Scope) -> Expr {
        let field = match ty {
            Ty::OptString => "maybe",
            Ty::OptInner => "inner",
            Ty::OptList => "names",
            Ty::OptInt => "count",
            Ty::Text => "text",
            Ty::Pair => "pair",
            Ty::Pack => return self.pack(scope),
        };
        self.field(field, scope)
    }

    fn field(&mut self, field: &'static str, scope: &Scope) -> Expr {
        let pack = self.pack(scope);
        let eval = pack.eval;
        Expr::new(format!("{}.{field}", pack.code), Says::All, move |env| {
            eval(env).field(field)
        })
    }

    /// A pack: mostly one that has a name.
    fn pack(&mut self, scope: &Scope) -> Expr {
        if self.rng.chance(70) {
            return self
                .named(Ty::Pack, scope)
                .expect("the parameter is a pack");
        }
        let (tag, n) = (self.name("tag"), scope.number.clone());
        let code = format!("bmake(\"{tag}\", {n})");
        Expr::new(code, Says::All, move |env| {
            Val::Pack(tag.clone(), number(env, &n))
        })
    }

    fn named(&mut self, ty: Ty, scope: &Scope) -> Option<Expr> {
        let known: Vec<&(String, Ty)> = scope
            .names
            .iter()
            .filter(|(_, known)| *known == ty)
            .collect();
        if known.is_empty() {
            return None;
        }
        let name = self.rng.pick(&known).0.clone();
        Some(Expr::new(name.clone(), Says::All, move |env| {
            lookup(env, &name)
        }))
    }

    /// A value of type `ty` without a branch.
    fn plain(&mut self, ty: Ty, scope: &Scope) -> Expr {
        let is_optional = matches!(ty, Ty::OptString | Ty::OptInner | Ty::OptList | Ty::OptInt);
        if is_optional && self.rng.chance(35) {
            return Expr::new("none", Says::Nothing, |_| Val::None);
        }
        if self.rng.chance(25) {
            if let Some(named) = self.named(ty, scope) {
                return named;
            }
        }
        let (tag, n) = (self.name("new"), scope.number.clone());
        let new = format!("\"{tag}-{{{n}}}-on-the-heap\"");
        let new_text = move |env: &Env| format!("{tag}-{}-on-the-heap", number(env, &n));
        match (ty, self.rng.below(10)) {
            (Ty::OptString, 0) => self.field("empty", scope),
            (Ty::OptString, 1) => self.field("pair.0", scope),
            (Ty::OptString, 2) => {
                let text = self.named(Ty::Text, scope);
                text.map_or_else(
                    || self.field("maybe", scope),
                    |text| Expr {
                        says: Says::Inside,
                        ..text
                    },
                )
            }
            (Ty::OptString, 3 | 4) => {
                Expr::new(new, Says::Inside, move |env| Val::Text(new_text(env)))
            }
            (Ty::OptInner, 0..=2) => {
                Expr::new(format!("BInner({new})"), Says::Inside, move |env| {
                    Val::Text(new_text(env))
                })
            }
            (Ty::OptList, 0..=2) => Expr::new(format!("[{new}]"), Says::Inside, move |env| {
                Val::Text(new_text(env))
            }),
            (Ty::OptInt, 0..=2) => {
                let n = scope.number.clone();
                Expr::new(format!("{n} * 10"), Says::Inside, move |env| {
                    Val::Int(number(env, &n) * 10)
                })
            }
            (Ty::Text, 0..=2) => Expr::new(new, Says::All, move |env| Val::Text(new_text(env))),
            (Ty::Text, 3 | 4) => {
                let value = self.inline(Ty::OptString, 1, scope);
                let code = format!("bpass_s({}).unwrap_or({new})", value.code);
                Expr::new(code, Says::All, move |env| {
                    Val::Text((value.eval)(env).text().unwrap_or_else(|| new_text(env)))
                })
            }
            (Ty::Pair, 0 | 1) => {
                let k = self.rng.range(1, 9);
                Expr::new(format!("(none, {k})"), Says::Nothing, move |_| {
                    Val::Pair(None, k)
                })
            }
            (Ty::Pair, 2..=4) => {
                let part = self.exact(Ty::OptString, scope);
                let n = scope.number.clone();
                Expr::new(format!("({}, {n})", part.code), Says::All, move |env| {
                    Val::Pair((part.eval)(env).text(), number(env, &n))
                })
            }
            _ if self.rng.chance(15) => {
                let value = self.exact(ty, scope);
                Expr {
                    code: format!("bpass_{}({})", ty.letter(), value.code),
                    ..value
                }
            }
            _ => self.exact(ty, scope),
        }
    }

    /// A value on one line, with an `if` or an `if let` in it while `depth` lasts.
    fn inline(&mut self, ty: Ty, depth: u32, scope: &Scope) -> Expr {
        if depth == 0 || self.rng.chance(40) {
            return self.plain(ty, scope);
        }
        let (code, says, eval): (String, Says, Eval<Val>) = if self.rng.chance(25) {
            let (subject, name) = (self.exact(Ty::OptString, scope), self.name("some"));
            let yes = self.inline(ty, depth - 1, &scope.with(&name, Ty::Text));
            let no = self.other(ty, depth, scope, &yes);
            let code = format!(
                "if let {name} = {}: {} else: {}",
                subject.code, yes.code, no.code
            );
            let says = joined(&[&yes, &no]);
            let eval = move |env: &Env| match (subject.eval)(env) {
                Val::None => (no.eval)(env),
                value => (yes.eval)(&with(env, &name, value)),
            };
            (code, says, Rc::new(eval))
        } else {
            let (test, holds) = self.condition(scope);
            let yes = self.inline(ty, depth - 1, scope);
            let no = self.other(ty, depth, scope, &yes);
            let code = format!("if {test}: {} else: {}", yes.code, no.code);
            let says = joined(&[&yes, &no]);
            (
                code,
                says,
                Rc::new(move |env: &Env| {
                    if holds(env) {
                        (yes.eval)(env)
                    } else {
                        (no.eval)(env)
                    }
                }),
            )
        };
        Expr {
            code: format!("({code})"),
            eval,
            says,
        }
    }

    /// The other branch of an `if`, which says the type when the first one doesn't.
    fn other(&mut self, ty: Ty, depth: u32, scope: &Scope, first: &Expr) -> Expr {
        let value = self.inline(ty, depth - 1, scope);
        if joined(&[first, &value]) == Says::Nothing {
            self.exact(ty, scope)
        } else {
            value
        }
    }

    fn condition(&mut self, scope: &Scope) -> (String, Eval<bool>) {
        let (n, k) = (scope.number.clone(), self.rng.range(0, 3));
        if self.rng.chance(50) {
            (
                format!("{n} == {k}"),
                Rc::new(move |env| number(env, &n) == k),
            )
        } else {
            (
                format!("{n} < {k}"),
                Rc::new(move |env| number(env, &n) < k),
            )
        }
    }

    /// A value of type `ty` from an expression that can take several lines.
    fn form(&mut self, ty: Ty, scope: &Scope) -> Form {
        let n = scope.number.clone();
        let (tag, bound) = (self.name("tag"), self.name("part"));
        match self.rng.below(9) {
            0 => {
                let (first, second) = (self.rng.range(1, 2), 3);
                let values = self.arms(ty, &[scope.clone(), scope.clone(), scope.clone()]);
                let [a, b, c] = &values[..] else {
                    unreachable!()
                };
                let arms = vec![
                    format!("    {first} => {}", a.code),
                    format!("    {second} => {}", b.code),
                    format!("    _ => {}", c.code),
                ];
                let says = joined(&[a, b, c]);
                let head = format!("match {n}:");
                self.matching(head, arms, says, move |env| match number(env, &n) {
                    value if value == first => (values[0].eval)(env),
                    value if value == second => (values[1].eval)(env),
                    _ => (values[2].eval)(env),
                })
            }
            1 => {
                // the subject has no other name
                let subject = self.pack(scope);
                let head = format!("match {}:", subject.code);
                self.guarded(ty, scope, head, &bound, subject.eval)
            }
            2 => {
                // the subject is a new result
                let inside = scope.with(&format!("{bound}.ok"), Ty::Pack);
                let values = self.arms(ty, &[scope.clone(), inside]);
                let arms = vec![
                    format!("    {bound} if {bound}.is_err => {}", values[0].code),
                    format!("    {bound} => {}", values[1].code),
                ];
                let says = joined(&[&values[0], &values[1]]);
                let head = format!("match bload(\"{tag}\", {n}):");
                self.matching(head, arms, says, move |env| match number(env, &n) {
                    n if n < 0 => (values[0].eval)(env),
                    n => (values[1].eval)(&with(
                        env,
                        &format!("{bound}.ok"),
                        Val::Pack(tag.clone(), n),
                    )),
                })
            }
            3 => {
                // the subject is a tuple that the match makes
                let (left, right, text) = (self.pack(scope), self.pack(scope), self.name("text"));
                let head = format!(
                    "match ({}, {}, \"{text}-{{{n}}}-on-the-heap\"):",
                    left.code, right.code
                );
                let inside = [
                    scope.with(&bound, Ty::Pack),
                    scope.with(&bound, Ty::Pack).with(&text, Ty::Text),
                ];
                let values = self.arms(ty, &inside);
                let (test, holds) = self.condition(scope);
                let arms = vec![
                    format!("    (_, {bound}, _) if {test} => {}", values[0].code),
                    format!("    ({bound}, _, {text}) => {}", values[1].code),
                ];
                let says = joined(&[&values[0], &values[1]]);
                self.matching(head, arms, says, move |env| {
                    if holds(env) {
                        return (values[0].eval)(&with(env, &bound, (right.eval)(env)));
                    }
                    let env = with(env, &bound, (left.eval)(env));
                    let made = Val::Text(format!("{text}-{}-on-the-heap", number(&env, &n)));
                    (values[1].eval)(&with(&env, &text, made))
                })
            }
            4 => {
                // the payload of a variant in a field
                let subject = self.pack(scope);
                let head = format!("match {}.slot:", subject.code);
                let inside = [
                    scope.clone(),
                    scope.with(&bound, Ty::Text),
                    scope.with(&bound, Ty::OptString),
                ];
                let values = self.arms(ty, &inside);
                let arms = vec![
                    format!("    BSlot.Empty => {}", values[0].code),
                    format!("    BSlot.Text({bound}) => {}", values[1].code),
                    format!("    BSlot.Maybe({bound}) => {}", values[2].code),
                ];
                let says = joined(&[&values[0], &values[1], &values[2]]);
                self.matching(head, arms, says, move |env| {
                    let Val::Pack(tag, n) = (subject.eval)(env) else {
                        unreachable!("a pack")
                    };
                    let text = |what: &str| Val::Text(format!("{what}-{tag}-{n}-on-the-heap"));
                    match n {
                        1 => (values[0].eval)(env),
                        2 => (values[1].eval)(&with(env, &bound, text("slot"))),
                        _ => (values[2].eval)(&with(env, &bound, text("deep"))),
                    }
                })
            }
            5 => {
                // a new string against a literal
                let values = self.arms(ty, &[scope.clone(), scope.with(&bound, Ty::Text)]);
                let arms = vec![
                    format!("    \"{tag}-2-on-the-heap\" => {}", values[0].code),
                    format!("    {bound} => {}", values[1].code),
                ];
                let says = joined(&[&values[0], &values[1]]);
                let head = format!("match \"{tag}-{{{n}}}-on-the-heap\":");
                self.matching(head, arms, says, move |env| match number(env, &n) {
                    2 => (values[0].eval)(env),
                    n => (values[1].eval)(&with(
                        env,
                        &bound,
                        Val::Text(format!("{tag}-{n}-on-the-heap")),
                    )),
                })
            }
            6 => {
                // a value that came over a channel, or not
                let (channel, sent) = (self.name("channel"), self.rng.range(1, 3));
                let other = self.plain(ty, scope);
                let (code, value): (&str, fn(&str, i64) -> Val) = match ty {
                    Ty::OptInner => ("BInner", |tag, n| {
                        Val::Text(format!("{tag}-{n}-on-the-heap"))
                    }),
                    _ => ("BPack", |tag, n| Val::Pack(tag.into(), n)),
                };
                let made = match ty {
                    Ty::OptInner => format!("BInner(\"{tag}-{{{n}}}-on-the-heap\")"),
                    _ => format!("bmake(\"{tag}\", {n})"),
                };
                let before = vec![
                    format!("{channel} := Channel[{code}](1)"),
                    format!("if {n} >= {sent}:"),
                    format!("    {channel}.send({made})"),
                ];
                if ty == Ty::OptInner {
                    let arms = vec![
                        format!("    {bound} := {channel}.recv() => {bound}"),
                        format!("    default => {}", other.code),
                    ];
                    let eval = move |env: &Env| match number(env, &n) {
                        n if n >= sent => value(&tag, n),
                        _ => (other.eval)(env),
                    };
                    let head = "select:".into();
                    return Form {
                        before,
                        head,
                        arms,
                        eval: Rc::new(eval),
                        says: Says::All,
                        can_be_tail: false,
                    };
                }
                // the received pack is an optional, taken apart on the spot
                let yes = self.exact(ty, &scope.with(&bound, Ty::Pack));
                let head = format!(
                    "if let {bound} = {channel}.try_recv(): {} else: {}",
                    yes.code, other.code
                );
                let says = joined(&[&yes, &other]);
                let eval = move |env: &Env| match number(env, &n) {
                    n if n >= sent => (yes.eval)(&with(env, &bound, value(&tag, n))),
                    _ => (other.eval)(env),
                };
                Form {
                    before,
                    head,
                    arms: Vec::new(),
                    eval: Rc::new(eval),
                    says,
                    can_be_tail: false,
                }
            }
            _ => {
                let mut value = self.inline(ty, 3, scope);
                if value.says == Says::Nothing {
                    value = self.exact(ty, scope);
                }
                Form {
                    before: Vec::new(),
                    head: value.code,
                    arms: Vec::new(),
                    eval: value.eval,
                    says: value.says,
                    can_be_tail: false,
                }
            }
        }
    }

    /// The values of the arms, one per scope. One of them says the type.
    fn arms(&mut self, ty: Ty, scopes: &[Scope]) -> Vec<Expr> {
        let mut values: Vec<Expr> = scopes
            .iter()
            .map(|scope| self.inline(ty, 1, scope))
            .collect();
        if joined(&values.iter().collect::<Vec<_>>()) == Says::Nothing {
            let last = scopes.len() - 1;
            values[last] = self.exact(ty, &scopes[last]);
        }
        values
    }

    /// A match that binds its whole subject twice, once under a guard.
    fn guarded(
        &mut self,
        ty: Ty,
        scope: &Scope,
        head: String,
        bound: &str,
        subject: Eval<Val>,
    ) -> Form {
        let scope_of_arm = scope.with(bound, Ty::Pack);
        let values = self.arms(ty, &[scope_of_arm.clone(), scope_of_arm]);
        let (test, holds) = self.condition(scope);
        let arms = vec![
            format!("    {bound} if {test} => {}", values[0].code),
            format!("    {bound} => {}", values[1].code),
        ];
        let says = joined(&[&values[0], &values[1]]);
        let name = bound.to_string();
        self.matching(head, arms, says, move |env| {
            let arm = if holds(env) { &values[0] } else { &values[1] };
            (arm.eval)(&with(env, &name, subject(env)))
        })
    }

    fn matching(
        &mut self,
        head: String,
        arms: Vec<String>,
        says: Says,
        eval: impl Fn(&Env) -> Val + 'static,
    ) -> Form {
        Form {
            before: Vec::new(),
            head,
            arms,
            eval: Rc::new(eval),
            says,
            can_be_tail: true,
        }
    }
}

fn with(env: &Env, name: &str, value: Val) -> Env {
    let mut env = env.clone();
    env.push((name.into(), value));
    env
}
