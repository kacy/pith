# How generic bodies are checked and compiled

This page is for people working on Pith itself. To use the feature, read
[Generics](../generics.md).

A generic function, a generic method on a concrete type, a method of a
generic struct, and a generic method of a generic struct all have bodies with
no concrete types of their own. `T` is a name until something instantiates the
declaration. This page describes when those bodies are type-checked, what the
check knows, and how to read what it reports.

## The two passes

Pass 2 of the checker (`c_check_all` in `compiler/checker.pith`) walks every
concrete body with every top-level name in scope. It skips a generic body: with
`T` unresolved there is nothing to check a `T`-typed expression against, and
an error reported there would name a type the program may never use.

The generic-body pass runs after it, once per module, over a work queue:

- Every generic call the concrete code makes records the type arguments the
  checker inferred for it (or resolved from an explicit `f[Int](x)` or
  `x.describe[Int](v)` spelling) and queues the pair (declaration, type
  arguments);
- Every method call whose receiver is a generic struct instance
  (`holder.size()` on a `Holder[String]`, or the `next` a `for` loop calls on
  an iterator instance) queues that method against that instance. A method
  the program never calls at some instance is not walked there: `size()`
  reading `self.item.len()` is fine on a `Holder[List[Int]]` and would be a
  fault on a `Holder[Int?]` the program only ever builds;
- A method with type parameters of its own on a generic struct
  (`fn map[U](f: fn(T) -> U) -> Box[U]` in `impl Box:` or `impl Box[T]:` for a
  `Box[T]`; interface impls likewise accept both `impl Shape for Box:` and
  `impl Shape for Box[T]:`) queues the triple
  (declaration, receiver instance, method type arguments): `Box[Int].map` at
  `String` and `Box[String].map` at `String` are two entries, and each is
  walked with the owner's parameters resolving to the instance's arguments
  and the method's to the call's;
- A queued body is walked with its type parameters resolving to the concrete
  types, `self` bound to the instance where there is one, and the associated
  types of the instance's impl in force. A generic call met inside the body
  queues in turn, so the pass reaches every specialization the program can
  run.

Each (declaration, types) pair is walked once per build. A body a program
never instantiates is still never checked.

## What a report looks like

A fault inside a generic body is reported at the line it sits on, with the
specialization it was found at appended to the message:

```
error[E209]: Int has no method 'nonexistent' in first[Int]
```

The same fault at the same node reports once, named after the first type set
that reached it. A body that is wrong at one type and right at another (`t + 1`
called with `String` and with `Int`) reports for the type that fails, which is
what the suffix is for. A generic method of a generic struct names both lists,
`in Box[Int].map[String]`.

The check does not verify that a body uses only what its bounds promise. A body
that compiles at every type the program instantiates it at is accepted, even if
another type satisfying the same bound would not compile. This is a known
limitation.

## The mode switch

`PITH_CHECK_GENERIC_BODIES` selects what the pass does. It is read once per
check run.

| Value | Effect |
|---|---|
| `off` | The pass does not run; generic bodies are left as pass 2 leaves them |
| `silent` | The pass runs and records nothing; the emitter's type reads still benefit |
| `count` | Faults are recorded as warnings, so `pith check --json` prints them and exits 0 (plain `pith check` prints `ok`) |
| `on` | Faults are recorded as errors |

The default is `on`: a fault inside a generic body is an error. The pass ran
silently for a while so the corpus could be surveyed for faults inside bodies
that nothing had ever checked; the survey's findings were settled and it reads
zero, so the reports are on. `tooling/generic_body_dryrun.sh` still runs the
checker in `count` mode over `tests/cases`, `examples`, `std` and `compiler`
and tallies what it finds by code and by file, which is how a large body of
new code is surveyed before its faults become errors. `silent` keeps the walk
(the emitter still needs it) and drops the reports for one run.

## What the emitter reads

The expression types the pass computes are one specialization's answers for
the body's nodes. The pass keeps them out of the cache pass 2 filled, so a
`c_get_expr_type` on a node inside a generic body still answers the error type
after the pass. When the emitter is about to emit a specialization it asks the
checker for the same walk again, silently (`c_check_specialization` for a
generic function or a generic method on a concrete owner,
`c_check_method_specialization` for a method of a generic struct instance),
and reads the types for that body straight after. The type arguments the
checker recorded at the call that first asked for the specialization
(`c_generic_call_subst`) name the walk; the emitter copies them into its
specialization record when it queues the body, since the call's own entry is
overwritten by later checks of the same node.

The walk also records the declared return type, with every type parameter
replaced, on the `returns` node of the declaration (`c_declared_return_type`).
The emitter reads it once, when it enters a body (`ir_enter_return_type`), and
compares the type of each returned value with it. In a function `-> T!`, an
`x: T` is therefore wrapped even when T is a result, and the result of a call
that has the type `T!` already is handed on.

The checker marks each value that has to be wrapped in an optional or a
result, or made an interface value. A mark belongs to one specialization:
where an `Int?` is wanted, an `x: T` is wrapped if T is `Int`, and is used
unchanged if T is `Int?`. The checker removes the marks of a body
(`forget_conversions`) before it walks the body for another specialization.
Where a type is declared for an `if`, a `match`, a `select` or a `catch`, the
marks are on the branches, and each branch is converted on its own
(`settle_branches`).

A specialization is keyed by those recorded type arguments, and its symbol has
their names in brackets: `first[Int]`, `nothing[CounterMsg]`, `walk[List[Int]]`,
`first[optional[String]]`. Optional and tuple types are not interned, so
one type can have several ids, and all of them have the same spelling. The record
exists for every generic call the checker resolves, including a bare call to a
generic imported by name and the builtin spelling of `assert_eq`; the emitter has
no type inference of its own. A call without a record stops the build with an internal
error, because a body for guessed types would read memory as the wrong type.

A specialization is emitted in the module whose code instantiates it, which
is often not the module that declares it. Its body still resolves names as
its declaring module does: the emitter swaps in that module's imports while
it emits the body, so a call to a third module's generic (`gather(xs)` or
`b.gather(xs)`) lowers to that module's symbol. For this to work, the driver
gives each module's emission the imports of every generic module it depends
on. The checker also types the signature in the declaring module, so
`iter.map_iter` returns std.iter's `MapIter` even when the caller declares its
own `MapIter`.

For a generic method of a generic struct the record is the whole key: the
receiver instance's type arguments first, then the method's own. The symbol
has each list after the name that it belongs to, `Box[Int].map[String]`. The emitter
splits the record at the owner's parameter count, finds the instance the leading
arguments name, and emits the body in that instance's context with both lists
substituting.

The symbols of all method instances are settled before the first body of the program is
emitted (`ir_register_method_instances`), since a body can call a method that a later
module declares. Only a method that the program calls on an instance gets a body there.

## Writing the type arguments

A generic function's type arguments can be written at the call, `f[Int](x)`,
and so can a generic method's (`x.describe[Int](v)` or `x.blank[Int]()`) and
a generic enum constructor's (`Opt[Int].Nothing`, `Chain[Int].Link(1, Chain[Int].Empty)`,
or module-qualified `mod.Opt[Int].Nothing`). The written list is resolved
against the declaration's bracket list in order, must match its length (E221),
and is checked against the bounds the way an inferred list is; it is the only
way to fix a parameter that appears in no argument (which a bare generic call
refuses with E222, and an unannotated payload-free generic enum variant refuses
with E262).

The parser decides what the bracket after `.name` means with one rule, from
tokens alone: it is a type-argument list when the token after its closing `]`
is `(`, everything inside it is a token a type can be spelled from, its first
word is a type name (an identifier beginning with an uppercase letter, or `fn`,
with `(` allowed ahead of one for a grouped or tuple type), and the receiver
is not one of the file's import aliases. Everything else keeps its meaning: an
index into a field of closures followed by a call, `t.items[0](y)` or
`t.items[i](y)`, holds a literal or a lowercase binding and stays an index; a
module function called with type arguments, `json.decode[Row](s)`, has an
import alias as its receiver and stays the shape the module paths read. The
rule misreads an index that is itself type-shaped: a SCREAMING_CASE constant
or an enum variant indexing a field of closures, `t.items[MAX](y)` or
`t.handlers[Kind.Click](ev)`. The checker names the repair (E209), which is to
group the index, `(t.items[MAX])(y)`, or bind the element first.

## A generic that never stops

A generic that calls itself at a larger type (`grow(x)` calling `grow([x])`)
asks for `T`, then `List[T]`, then `List[List[T]]`. A struct or an enum can do
the same through a field. Neither the size of a type nor the number of types
tells such a program from one that ends, which can have a list nested 40 deep or
a type name of 13,000 characters.

The checker records each request for an instance together with the
instance whose check made it (`compiler/checker_instances.pith`). The chain of
requests that leads to an instance shows the growth. Each time a generic comes
back in the chain at a longer type name than before, it is one level deeper. At
100 levels it is reported with E267 and gets no more instances. The other
generics in that part of the chain get none either, because they ask for each
other and a ring that branches would go on. The queue hands out the newest body
first, so an endless generic reaches the limit before the queue grows large.

A generic that ends can grow too, for example while it goes down a list of types
that the program wrote out. The 100 levels leave room for that. No valid program
in the repository has a generic that grows even once.

The limits on the total (50,000 instances and 8,000,000 characters of type names)
stop generics that branch into millions of instances, and types that double. The
largest program in the repository has 99 instances and 1,222 characters. The error
comes within about a second and 250 MB.
