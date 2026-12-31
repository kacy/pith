# The Pith IR contract

The Pith compiler is split in two. The self-hosted front end
(`compiler/*.pith`) type-checks a program and lowers it to a small text IR.
A back end, the consumer in this document, turns that text into native code.
There are two: the default one uses Cranelift
(`backend/cranelift/src/ir_consumer/`), and the optional one uses LLVM
(`backend/llvm/`). This document is the contract between the front end and
either of them: the instruction set, the type vocabulary, the ABI conventions,
and the rules about what the consumer accepts and what it rejects.

It is meant to be authoritative. When the emitter and the consumer disagree,
one of them has a bug; this file says what the agreement is supposed to be.

## The shape of the IR

The IR is line-oriented text: one instruction per line, tokens separated by
single spaces, no punctuation. The consumer splits each line on whitespace and
dispatches on the first token. Blank lines are ignored.

There are two kinds of line: **declarations** that set up the module (strings,
functions, structs, globals) and **instructions** that make up a function body.
The consumer reads the whole file in two passes. The first declares every
function and piece of data so calls can resolve regardless of order, and the
second compiles each function body.

`ir_driver` finishes the IR before the consumer reads it
(`backend/ir/finish.pith`). With `--live`, it writes only the functions that `main`
and the startup functions can reach, with the globals, the string literals and the
cycle-collector registrations that those functions use. The declarations come
first. A program without a `main` keeps every function. With `--optimize`, it also
runs the [closure passes](#closure-passes). Without either option,
`ir_driver --combined` writes everything that the emitter makes.

Values inside a body live in **registers**, written as bare integers (`1`, `2`,
`8`). A register is assigned once by the instruction that produces it and read
by later instructions. Registers are function-local. Named **variables**
(`store` / `load`) are the mutable slots that carry values across basic blocks.
A register can be read in a later block only when the block that defines it
runs on every path there: the inlined `contains` search, for one, keeps its
list and length in registers across its loop. A register defined on just one
branch is gone after the branches meet.

Nothing runs the lines between a jump or a return and the next `label`, and the
backends skip them. A register that such a line defines is missing after that label.
So the compiler emits none of the statements that follow a jump or a return in the
same block (`ir_block` in `compiler/ir_lower.pith`).

## Declarations

These appear at module scope. The consumer reads them in the first pass.

```
runtime_abi HASH            optional top-level ABI hash stamped by PITH_DUMP_IR
                            (and tracked in compiler/bootstrap/ir_driver.ir);
                            lines starting with `;`, `#`, or `//` are comments.
string N "content"          a string literal. N is its index; strref refers back to it.
func NAME NPARAM RETTYPE     opens a function. NPARAM is the parameter count.
param NAME [KIND]            names one parameter, in order (inside the func body).
                             KIND (optional third token: `float`, `string`, or
                             `word`) is documentary metadata; all float and
                             string operations use explicit typed opcodes or
                             runtime calls rather than backend kind inference.
                             `array:BYTES` and `result:BYTES` do count: the
                             parameter is the address of an array (see Arrays).
endfunc                      closes the current function.
struct NAME FIELD...         declares a struct's field layout.
struct_alias ALIAS TARGET    makes ALIAS resolve to TARGET's layout.
global NAME INIT_KIND [lasts]  a module-level global and how to initialize it.
                             `lasts` says that only its initializer stores to
                             it, so its first value stays alive. a global of
                             kind `array:BYTES` is storage of that size, which
                             starts as zeros (see Arrays). one of kind
                             `array:BYTES:KIND:N,N,...` starts with these
                             elements, and nothing writes to it if it `lasts`.
file ID "path"               registers a 1-based normalized source file path
                             for stack trace metadata. a module's files come
                             after its functions, as its strings do.
extern NAME RESULT TYPE...   declares a C function that the program calls, with
                             the machine types of its result and parameters:
                             `i8`, `u8`, `i16`, `u16`, `i32`, `u32`, `i64`,
                             `f32`, `f64`, `bool`, and `void` for no result.
                             the IR calls it `c.NAME`. a function that takes
                             `...` has a line for each list of types that calls
                             give it: `...` stands ahead of those types, and
                             NAME goes on with them after a dot, as in
                             `extern printf.i32.f64 i32 i64 ... i32 f64`. if two
                             modules declare a function with different types, it
                             has a line for each, and NAME in the second one goes
                             on with all of its types: `extern labs.i32.i32 i32 i32`.
                             a struct is split into parts by the front end
                             (`compiler/c_layout.pith`). a RESULT such as
                             `i64+f64` is a struct that comes back in parts: the
                             call has one more argument ahead of the others, the
                             address that each part is written to as a word. a
                             first parameter `sret:N` is the address of N bytes
                             that C writes the struct to.
callback NAME RESULT TYPE... declares a function of the program that C or the
                             runtime calls, with the machine types C sees. NAME
                             takes and returns 64-bit words like any other
                             function, and the backend converts them at its entry
                             and its `ret`. a `funcref` of NAME, or of a C
                             function as `c.NAME`, is the address that C can call.
                             a `blocking` C function gets one that takes the
                             address of its arguments, for `pith_call_blocking`.
link LIBRARY                 a library to link, as the linker's `-l` takes it.
export NAME                  makes function NAME of the Pith library visible to the
                             programs that link it, with the symbol `l.NAME`.
import NAME NPARAM RETTYPE   declares a function of the Pith library that this
                             program calls (see [The Pith library](#the-pith-library)).
func_meta SYM FILE LINE "display"
                             attaches a 1-based file ID, definition line, and
                             human-readable display name to function SYM.
```

**A function is lowered as `nparam` i64 parameters returning one i64, except
under the register-result ABI**, where it returns two values (see ABI
conventions below). Apart from that case `RETTYPE` is descriptive, and the call's
retkind drives the real return handling for each call.

## Instructions

These make up a function body, between `func` and `endfunc`.

**Constants and string references**

```
iconst REG VALUE            integer constant.
fconst REG VALUE            float constant (stored bitcast into an i64 register).
strref REG STRIDX           load a pointer to string literal STRIDX.
```

**Integer arithmetic**

```
add|sub|mul|div|mod REG A B   REG = A op B. div and mod are checked (a zero
                              divisor traps through the runtime, not silently).
                              add, sub and mul wrap at 64 bits.
addc|subc|mulc REG A B        REG = A op B for source arithmetic on an Int: a
                              result outside the signed 64-bit range stops the
                              program with the integer-overflow runtime error.
uaddc|usubc|umulc REG A B     the same for UInt and UInt64, against the unsigned
                              range.
addnsw REG A B                REG = A + B on an Int, where the front end proved
                              the sum fits: a loop counter's step, or a counter
                              plus one before the step. it has no check, and
                              unlike `add` its result has not wrapped.
```

The consumer narrows or elides overflow checks using the signed `[lo, hi]`
interval analysis in `backend/cranelift/src/ir_consumer/passes/nonneg.rs`
(`var_ranges`), tracking constants, lengths, bitwise operations, shifts,
divisions, narrow-type conversions, and `addc`/`subc`/`mulc`/`addnsw` results.
When both operands are non-negative, `a - b` needs no check, `x * c` compares
`x` with the top of its range only, `a + b` compares the sum with an operand
instead of testing the overflow flag, and `div`/`mod` lower to unsigned
division. `wrapping_add` lowers to a plain `add`, so an `add` says nothing
about the sign of its result, and a sum the front end proved is written `addnsw`.

**Float arithmetic and comparisons**

```
fadd|fsub|fmul|fdiv REG A B           IEEE 754 f64 arithmetic on bitcast i64 registers.
feq|fneq|flt|fgt|flte|fgte REG A B    IEEE 754 f64 comparison; result is 0 or 1.
```

Float operations are always written explicitly with the `f*` opcodes. The
consumer does not infer register types from function bodies: `add|sub|mul|div`
and `eq|neq|lt|gt|lte|gte` are strictly integer operations, and string
concatenation and comparisons are written explicitly (`concat`/`concatn`/
`appendn`, `pith_cstring_eq`, `pith_cstring_lt`, `pith_cstring_lte`).

**Bitwise and logical**

```
band|bor|bxor|shl|shr REG A B         bitwise ops. a shl or shr count outside 0
                                      to 63 stops the program with the
                                      integer-overflow runtime error.
rotl32|rotr32|rotl64|rotr64 REG A B   bitwise rotation (32-bit zero-extended to
                                      i64, or full 64-bit). emitted directly by
                                      the front end for `std.bits.rotl*` /
                                      `rotr*` and `bit_rotl*` / `bit_rotr*`.
bnot REG A                            bitwise complement.
and|or REG A B                        lowered as bitwise band/bor (operands are 0/1).
```

**Comparison**

```
eq|neq|lt|gt|lte|gte REG A B     signed integer comparison; result is 0 or 1.
```

```
udiv|urem REG A B                unsigned division and remainder, for UInt and
                                 UInt64; a zero divisor traps like `div`.
ult|ugt|ulte|ugte REG A B        unsigned ordering, for the same two types.
```

UInt and UInt64 hold their values as the bits of an i64, so the emitter uses
these for `/`, `%` and ordering on them; a value at or past 2^63 would read as
negative under the signed forms.

**Strings**

```
concat REG A B                   REG = A followed by B, as a fresh heap string.
concatn REG COUNT PART...        REG = the parts joined, as one fresh string.
appendn REG COUNT BASE PART...   REG = BASE with the parts appended; the result
                                 takes over BASE's count.
```

The self-hosted emitter emits `concat`, `concatn` (chunked to at most 8 parts),
and `appendn` (chunked to at most 7 parts for local self-appends such as
`s = s + ...` and `s = "{s}..."`) directly from flattened string `+` and
interpolation trees. Inline signed `Int` parts (from interpolations,
`n.to_string()`, or unshadowed `int_to_string(n)`) are passed directly as integer
registers and flagged in the high byte of `COUNT` (`count + (int_mask << 8)`).
No backend string-fusion rewrite passes run over the IR text.

**Optionals**

```
optflag REG OPT             1 when the optional OPT holds a value, 0 when it
                            is none.
optval REG OPT KIND NAME    the payload of OPT, typed by KIND, or 0 when OPT
                            is none.
```

The emitter reads optionals through these two forms only, never with `field`,
because a none has no shell to load from (see the optional encoding below).

**Calls and struct allocation**

```
call REG FNAME RETKIND NARGS ARG...
callc REG CLOSURE_REG RETKIND NARGS ARG...
rcall FLAG_REG VAL_REG FNAME PAYLOAD_KIND NARGS ARG...
salloc REG STRUCT_NAME NFIELDS FIELD...
```

`call` covers direct calls that return a single value: runtime functions, user
functions, and void calls. `FNAME` is the symbol of a function, here and in `rcall`. A
parameter, a local variable, a global or a struct can have the same name, and the call
still reaches the function. A name that no function has is an error. `RETKIND` names how
to treat the result (see the type vocabulary). A void call is a `call` with a `void`
retkind whose result register is never read. There is no separate `callv`.

`callc` is the explicit closure-call form. `CLOSURE_REG` holds a closure handle
(loaded from a local, parameter, loop variable, threadlocal, global, field, or
expression); the consumer extracts its code pointer and hidden environment
pointer and invokes it with `NARGS` user arguments, typing the return value
according to `RETKIND`. It is the only way to call a closure.

`rcall` is the register-pair form. It calls a function that returns an
`(is_ok_or_some, payload)` pair and lands the two values in two registers:
`FLAG_REG` takes the flag, `VAL_REG` the payload, interpreted as `PAYLOAD_KIND`.
The callee is either a declared function whose retkind is `result_reg` or
`result_reg_f`, or a runtime builtin whose row in `runtime_functions.txt`
returns `I64,I64` (including both fallible Result builtins and consumed
zero-allocation optional getters such as `pith_list_{get,first,last}_opt_pair`).
`channel_recv_pair` and `channel_try_recv_pair` are functions of the first kind,
in the Pith library. A `float` payload from a runtime builtin arrives as the
f64's bits in the second integer word, where a `result_reg_f` function returns an actual f64; the consumer handles
both. A plain `call` to a pair-returning callee is a consumer error, as is an
`rcall` to anything else, and `ir_driver --validate` rejects both before the
consumer sees them.

`salloc` is an explicit struct-construction opcode that allocates `NFIELDS`
slots via `pith_struct_alloc` and stores each `FIELD` argument into slot
`0..NFIELDS-1` (leaving `REG`'s tracked kind cleared, the same as an explicit
allocation). The self-hosted emitter currently lowers struct literals via
explicit `pith_struct_alloc` + `sstore` (and `pith_struct_set_dtor` when needed),
while the consumer, IR validator, and count checker accept `salloc` as well.

**Memory and fields**

```
store VARNAME REG           write REG into the named variable slot.
load REG VARNAME            read the named variable into REG.
field REG OBJ OFFSET KIND NAME    read the field at byte OFFSET of OBJ. KIND is
                                  the field's type (drives result tracking);
                                  NAME is for readability only. The word
                                  `lasts` after NAME says that the value stays
                                  alive until the function returns.
sstore STRUCT_REG FIELD_IDX VALUE_REG   store VALUE into field FIELD_IDX of a struct.
```

`VARNAME` is one flat namespace: `lower_store` and `lower_load` resolve
`named_vars` (parameters and local variables) before `global_data`. Parameters
always enter `named_vars` and shadow a module-level global of the same
spelling, while `store`-only locals enter `named_vars` only when the name is
not already in `global_data`. The emitter also keeps globals and locals apart
by spelling: non-colliding locals, parameters, and pattern bindings reach the
IR under their written name, colliding nested/sibling/rebound local bindings
are alpha-renamed to `<name>$<number>` by
`compiler/ir_alpha_rename.pith`, and globals are declared and reached under
`__g_<name>` (or `<mod>$__g_<name>` for imported modules). Nothing written in
a source file produces those spellings, so globals and locals never collide,
and `ir_current_global_symbol` / `ir_global_storage_symbol` are the single
places the global mapping is applied.

Every imported module emits its own module-prefixed function, global,
destructor, tracer, lambda, and initializer symbols directly during lowering
(`ir_local_sym` in `compiler/ir_state.pith`). As modules emit, startup global
initializers (`<mod>$__init_globals_<N>`) are recorded into
`ir_startup_init_funcs` and tracer registrars
(`<mod>$__cc_register_tracers_m<N>`) are split into
`ir_startup_tracer_funcs`. At the head of the entry module's `main` (and
`pith test` main), `ir_emit_startup_calls` invokes every module's
`__cc_register_tracers_m*` strictly before any `__init_globals*` so
`pith_share` calls during global initialization always see registered
tracers. The initializers run in the order that `startup_order` in
`compiler/driver.pith` gives: the modules of `std.runtime` and their imports,
the other imported modules with each after its own imports, and the entry
module last. `ir_driver` concatenates the module line streams and validates the
combined IR. It doesn't rewrite any text.

A function of the entry module has the prefix `main.`, as in `main.parse`. A program
can then declare a function with the name of a builtin or a runtime function, and the
runtime and `std` still call theirs. `main` keeps its name, and so does a generic
function, whose instances have their types in the symbol. A module's prefix has
no dot in it, so the two can't meet.

`main` is the entry of the process, and no function calls it. A module that uses
its own `main` as a function gets a second copy of the body, without the startup
calls and with the result of an ordinary function: `main.main` in the entry
module, `<mod>$main` in an imported one.

Each instance of a generic function or method is a function of its own. Its symbol has
the type arguments in brackets, after the name that they belong to: `lib$find[Int]`,
`lib$Box[Point].get`, `lib$Box[Int].with[String]`. No name has a bracket or a comma in it,
and no two types of a program have the same name: `compiler/type_names.pith` renames a
type that shares its name with another type, with a function of another module, or with a
word that the IR uses for a kind of value. So two instances never have the same symbol. A
program has one function for each symbol, and the emitter stops when it is about to write a
second one.

The module part of a symbol is the path of the file in its package, or below the entry
file, however an import spells it. Two files that import `config` can mean two modules.

**Function values**

```
funcref REG NAME            REG = a pointer to function NAME.
calli REG PTR RETKIND N ARG...
                            call the function PTR points at with N
                            arguments under the plain abi (i64 arguments,
                            one i64 return); RETKIND types the result the
                            way a call's does. a method call on an
                            interface value lowers to one, through the
                            method's slot (docs/interface_values.md). the
                            count checker treats it as a user call.
closure_ref REG NAME        REG = a closure value wrapping NAME.
closure_stack REG NAME      the same closure, built in a stack slot of the
                            current frame. never retained, released or
                            stored; the emitter uses it for a closure that
                            is only called directly and captures nothing
                            with a count, and for a lambda passed to a
                            parameter the callee only calls, which holds
                            its counted captures without a count. the
                            closure passes also turn a `closure_ref` into
                            one of these when its closure does not escape
                            and holds no counts.
tuple_stack REG N           REG = a struct of N fields in a stack slot of the
                            current frame, with the header pith_struct_alloc
                            writes. never released: the emitter uses it for
                            a result local only read in its own function,
                            whose cleanup drops the payload and leaves the
                            shell.
```

**Arrays**

An array of the language has its length in its type, and its elements are in the
frame, in a global or in a parameter. A register with the address of such storage is
not a word. Only these instructions, and a call of a function of the program that has
an array as that parameter, may use it.

```
array NAME BYTES            storage for the array NAME in the frame. each NAME
                            is declared once, and its bytes are not set. an
                            array can have 65,536 bytes, and all arrays of a
                            function together 262,144.
array_addr REG NAME         REG = the address of the array NAME, which is one of
                            the frame, a parameter or a global.
array_field REG OBJ OFFSET BYTES
                            REG = the address of an array of BYTES bytes that is
                            OFFSET bytes into the struct OBJ. it is good for as
                            long as something has a count of the struct.
                            the front end keeps a word for each field, which is
                            0 for an array, and puts the arrays after those.
array_at REG SIZE A I COUNT MISS
                            REG = the address of the array that is element I of
                            array A. the elements have SIZE bytes, and COUNT is
                            how many A has.
array_load REG KIND A I COUNT MISS
                            REG = element I of array A as a word. KIND is `i8`,
                            `u8`, `i16`, `u16`, `i32`, `u32`, `i64`, `f64` or
                            `bool`.
array_store VAL KIND A I COUNT MISS
                            set element I of array A to the word VAL. a narrow
                            KIND keeps the low bits.
array_copy TO FROM BYTES    copy a whole array. the two are the same array or
                            share no bytes.
```

MISS says what happens when I is not one of `0..COUNT`: `trap` stops the program with
a runtime error, and a label is where the function goes on. `-` means that the front
end knows that I is in range, so nothing is tested.

A parameter of kind `array:BYTES` is only read: a function that changes its parameter
copies it first. A function that returns an array takes the address to write it to as
its last parameter, of kind `result:BYTES`, and returns 0. That address never belongs
to one of the arguments. A global can be an argument only when it is marked `lasts`,
and an array in a struct can't be one: the callee could write to either while it reads
the parameter, or release the struct.

`finished` (`backend/ir/finish.pith`) refuses a program that breaks any of this, in
every build and for both backends. As a second check, each backend keeps these
addresses apart from the registers, so an instruction that takes a word fails.

**Control flow**

```
ret REG                     return REG from the current function.
ret2 FLAG_REG VAL_REG       return both registers, under the register-result abi.
brif COND THEN ELSE         branch to label THEN if COND is nonzero, else ELSE.
jmp LABEL                   unconditional branch.
label NAME                  a branch target.
label NAME cold             a branch target on a rare path, such as an error
                            exit. the back end lays the block out after the
                            function's other blocks, together with the moves
                            on the branches into it.
loc LINE                    sets the current 1-based source line for subsequent
                            instructions in the function body. Emitted sparsely
                            when the line changes; ignored by optimization and
                            count-check passes. a back end writes them to the
                            static `.rodata` line table that stack traces read.
```

## Closure passes

A backend can't see through a call to a closure, so `ir_driver --optimize` rewrites
the IR of functions that make or call closures (`backend/ir/closures.pith` and
`backend/ir/copies.pith`):

- It copies small functions with no jumps into their callers: those that make a
  closure or take one, lambdas, and arithmetic of a few lines.
- A `closure_ref` becomes a `closure_stack` when the closure does not outlive the
  function and holds no counts.
- A `callc` becomes a `call` when only one lambda can be in the register.
- A closure whose every use is in sight goes away. Its captures become variables.

`pith` asks for `--optimize`, or for `--live` when `PITH_INLINE=0`, `PITH_SANITIZE`
or `PITH_QUARANTINE` is set, so that those builds keep every access to a closure.

## Count marks

With `PITH_CHECK_COUNTS=1` set, the emitter adds `mark` lines for the count
checker. They state facts the instructions leave out: a load or a `param`
doesn't say whether the value is an int or a string, and a local's exit
cleanup doesn't say which locals the emitter believes own a count.

```
mark global NAME KIND       a global's kind, after its `global` line.
mark kind NAME KIND         a local's or parameter's kind. seeded globals are
                            left out unless the function rebinds the name. NAME
                            can also be a register with a value that a closure
                            captures, or one from a call whose line gives the
                            kind as `unknown`. the type checker gives that kind.
mark owns NAME KIND         the exit cleanup releases NAME, so the emitter
                            counts it as holding one count of KIND.
mark sets FIELD KIND        the `sstore` that follows writes FIELD of a struct
                            that already exists, and the field's type has this
                            KIND. a store without this mark fills a struct the
                            function has just made.
mark holds REG KIND...      the list, map, tuple, optional or result in register
                            REG has values of these kinds inside it, at any
                            depth. in a destructor, REG can also hold a value of
                            another type, and KIND is its own. without this
                            mark, a release of REG could run any destructor.
mark payload REG KIND...    the kind of the value in the optional in register
                            REG, or of the value and the error of the result. REG
                            can also be the second register of an `rcall`.
                            the instruction that reads one can give its kind as
                            `unknown`.
mark element REG KIND       the kind of an element of the list or the channel in
                            register REG, when that has a count or is `unknown`.
mark result REG             the new block in register REG is a result box. it has
                            no destructor: whoever gets it releases the value or
                            the error in it.
mark untracked NAME         NAME is never released by the cleanup.
```

A function's `kind`, `owns` and `untracked` marks come just before its
`endfunc`. A loop's marks come where the loop sets up its slots. A `sets`, `holds`,
`payload`, `element` or `result` mark, or the `kind` of a register, comes next to the instruction it
describes.
A slot with no mark is one the emitter made for a scalar, such as the flag a
short-circuit `and` keeps.
An enum with no payload variant is marked `int`, since it lowers to an integer
tag.

The checker skips a function without marks, so each function that comes from the source
has one, and so do closures, spawned calls and the adapters for functions used as values.
One with no local of its own gets `mark kind _ int`, which names no slot. The functions
that decode a text into a value have marks too, and so do those that give globals and
threadlocals their first values. The helpers that release, trace or compare the parts of a
value carry no marks. `tooling/ir_corpus_check.sh` reports any other function without marks.

A user function borrows every parameter: the caller keeps its count. A
parameter with an `owns` mark is one the function's prologue retains, and
its exit cleanup gives that count back. Runtime functions differ case by
case, and `runtime/abi/runtime_ownership.txt` says how; `build.rs`
refuses a runtime function without a row there. A C function takes over no count,
and a counted value that it returns is the caller's.

`PITH_CHECK_COUNTS=1 pith build file.pith` also runs the count checker
(`backend/shared/pith/`) on the marked IR, before `ir_driver` finishes it and a
backend reads it. It prints, on stderr, how many functions balance, how many don't,
and how many it couldn't settle, with each unbalanced function and the instruction
that made the count in question. It checks three rules:

- Balance: on every path, each count a function takes is given up exactly
  once, by a release, a store into a holder, or the return. A tuple or an optional that
  goes to a holder or to the caller has a count of each value in it, and a destructor
  that releases them. A result needs no destructor, since its receiver releases the
  values. The rule for a tuple also covers a struct until it gets its destructor. A global
  is empty at the start of the function that stores its first value.
- Borrow: a function doesn't use a value that it holds no count of after something
  could have dropped the value. A value read from a field, an element or a global has
  only its owner's count. For each register and slot, the checker tracks the places
  that hold the value (a list, a map, or a field or global) and the names whose counts
  keep it there. An instruction can drop the value if it takes something out of one of
  those places. Examples are an evicting method such as `clear` or `pop`, a store over
  a field that doesn't hold a number, and a call to a function that does one of these.
  A release counts as what the destructors that it can run do, and a call the checker
  knows nothing about can take a value out of any place. The release of a count that
  keeps the value drops it too. For example, the count that a function takes of a map
  while it runs the key's call can be the last one when that call replaces the map. A
  retain protects the value until that count is given up. A call to a function of the program must also not drop its own arguments, or the
  closure that it runs, unless the caller holds a count of them.
  Nothing drops the value of a global that no function sets after its initializer, or
  of a threadlocal that no function sets. A threadlocal keeps its value until its task
  ends.
- Untagged stores: a counted value isn't stored in a holder that takes no count of it. The
  emitter has stores without a count, for numbers. It uses one when it finds no counted kind
  for the value, also when its own table of types is wrong. So the checker reports such a
  store when the value is counted, and when the kind of the value is unknown. It checks the
  captures of a closure on the heap (`pith_closure_set_env`), the plain stores in a map
  (`map_insert`), the stores in a list that was built without a tag, and a threadlocal with
  tag 0. It also reports a list or a channel that was built without a tag and has an
  `element` mark, and a struct built over an `<error>` placeholder type. A closure on the
  stack borrows its captures, so those aren't checked.

`PITH_CHECK_COUNTS=2` adds each undecided function with the reason and the
instruction. When two paths disagree where they join, it also prints the
difference. `PITH_CHECK_COUNTS=only` reports and stops before code
generation, for tools that want only the report.

The checker is a Pith program, `count_checker`, in `backend/shared/pith/`. A release has
it in `lib/`. In a checkout, `pith` builds it the first time that it is needed, and again
when its sources change. `PITH_COUNT_CHECKER` names another build of it. It reads the
runtime's ownership table from a file that `pith` writes, and has the names of the
emitter's helpers in `facts.pith`.

The build itself never fails on a finding. It does fail when the checker can't be
started, stops with an error, or prints no report. `make count-marks-check-only`
checks the test programs, the examples, the benchmarks, the compiler, the
Pith programs in `backend/` and the tools. It fails on any unbalanced function or borrow
finding, and on any function that the checker can't settle.
`make count-marks-check-result-box-only` does the same with `PITH_RESULT_REG=0`, where
every function that can fail returns a result box. CI runs both. On 2026-12-30 it covered
1,614 programs, and all 460,459 functions with marks balance. `make pithgen-check` does
the same for random programs ([tools/pithgen](../tools/pithgen/README.md)).

Where two paths join, the counts of each slot have to agree. If one path holds one
count of a value and the other holds two, the checker reports both numbers. A function
is undecided when it can't tell, such as when a slot has a value of unknown kind on one
path only.

Nothing writes to a tuple, to the payload of an enum or to what a closure captured, so
only a release of the whole drops what is inside. The same holds for the copy of a map
or list that a loop walks, when the function uses that copy for nothing else. A field
read marked `lasts` keeps its value for the whole call, and the checker reports a mark
that isn't true.

The borrow rule relies on some facts that it can't check in the IR:

- The marks are correct. The checker doesn't follow a slot marked `int`, and a `holds`
  mark decides which destructors a release can run.
- `runtime_ownership.txt` says which runtime results are borrowed, and from which
  argument. A getter such as `map_get_opt` gives an optional that the caller owns with a
  borrowed value in it. Its row says `shell:0`.
- A runtime function is done with its arguments before it runs a destructor. For
  example, `clear` empties the list before it releases the elements, and a map insert
  releases the old value as its last step. New runtime functions must do the same.
- `MAP_FUNCTIONS` in `backend/shared/pith/facts.pith` says the same about the functions
  of `std/runtime/maps.pith`. A test fails if a function of that module is missing there.
- No other task changes the value. The IR doesn't say which values two tasks share.

`tests/count_marks/borrows.txt` has a small case for each part of the rule, with its
findings. `balance.txt` next to it does the same for the balance rule. Programs in
`tests/cases/` test the emitter's side when they run, such as
`test_operand_pinned_across_sibling.pith`, `test_getter_outlives_container.pith`,
`test_match_view_pinned.pith` and `test_higher_order_walk_copy.pith`.

The checker models the register-pair ABI (`rcall`, `ret2`): the payload holds
one count, the ok value's or the error's, and a plain ok payload holds it
only when the flag is clear. It reads a result box's `ok` or `err` slot as a
payload the box hands over when it is freed, an optional's `optval` as a
field read, and the flag of a channel receive or a getter as a null test that
follows the value into locals. A box passed to the emitted unshare keeps its payload,
which must have a count by then, and so does one released through an emitted release helper; a destructor
set to null leaves the box a shell. An `await` of a task returning `T!` is
typed `tuple`, so the box it hands back is counted like a call's.

The instructions themselves supply a few facts. A register the function
retains or releases by name holds a counted value, even where its kind is a
generic body's `T`, and so does one stored into an unmarked temp a counted
register is later loaded from. A call through a slot the function stores to,
such as the temp an open-coded `map` keeps its function in, is a closure call
under the user-function convention. A function the program defines wins over a
runtime function of the same name, as it does in the consumer. A weak upgrade
(`pith_struct_weak_upgrade`, `pith_struct_weak_load_field`) hands back a strong
count or a null, and a value a weak count was taken on
(`pith_struct_weak_retain`) is stored into a weak field or a weak capture
without a strong one; weak counts themselves are left out. An optional given a
destructor after its payload was read and retained (`m.get(k)` kept as an
optional) takes that count. Where two paths meet, an unmarked temp that holds a
count of its own is one more owner of the value it shares with a local. A count
given up that a path never held is reported even when a later join leaves the
function otherwise unsettled.

The balance rule was tested by mutation: delete one release, or duplicate one, in
a function it balances, and see whether it flags that function. A mutant
that releases a null (a local not yet assigned on that path) changes nothing
and is left out of the score; a retain put before the release tells which
those are, since the checker reports the extra count only on a value that
holds one. On `examples/api_gateway.pith`, where 3522 functions balance, it caught
233 of 233 such mutants and 413 of 413 over two seeds; on
`tests/cases/test_process_command.pith` it caught 298 of 298. Before the doubled
release that unsettles a later join was reported, the gateway scores were
248 of 249 and 426 of 427, and 296 of 298.

The borrow rule was tested with two compilers that were broken on purpose. One left out
the counts for loop variables and borrowed names, and the other left out the counts that
protect operands and `match` names. Each built 940 programs, which ran with
`PITH_QUARANTINE=1`. Of these runs, 68 crashed or gave a different result, and the
checker flagged every one of those programs. This leaves out one test that prints its
own peak memory use, because that number changes from run to run.

Marks generate no code. `ir_driver` drops every `mark` line when it finishes the IR,
before the closure passes, so a mark can't split a pattern that a pass matches, and a
build with marks produces the same object code as one without. Without the variable, no
marks are written, and the dumped IR and the bootstrap seed are unchanged.

## The type vocabulary

The IR carries types as flat **kind strings**. The same vocabulary shows up as
a call's `RETKIND`, a `field` kind, and a global's init kind:

| Kind | Meaning |
|------|---------|
| `int`, `bool` | A plain integer register |
| `float` | A float, bitcast through an i64 register |
| `string` | A heap or literal C-string pointer |
| `bytes` | A byte buffer pointer |
| `closure` | A heap- or stack-allocated closure handle (`[code_ptr, env...]`) |
| `list`, `list_string`, `map`, `map_int` | A collection handle (with specialized element/key flavors) |
| `set`, `set_int`, `set_bytes` | A set, which is a struct of the type `Table` in `std/runtime/table.pith` |
| `channel`, `task` | A concurrency channel or task handle |
| `opaque:NAME` | A runtime opaque handle (such as `opaque:Mutex`, `opaque:WaitGroup`, `opaque:Semaphore`) |
| `struct` | A struct pointer of unspecified type |
| `struct:NAME` | A struct pointer known to be of type NAME |
| `tuple` | A tuple (a struct-shaped allocation) |
| `result` | A fallible result (see encoding below) |
| `result_reg`, `result_reg_f` | A fallible result returned in registers: `(is_ok, payload)`, the payload i64 or f64 |
| `optional` | An optional value |
| `void` | No meaningful result |
| `unknown` | The emitter did not commit to a kind |

`unknown` is an explicit admission and does not act as a wildcard: the
consumer will not track the register's kind, and later kind-specific handling
(string release, float math, struct field access) will not fire for it. An
`unknown` where a concrete kind was knowable is a missed optimization or a
latent bug.

## ABI conventions

**i64 parameters, one or two returns.** Parameters are always i64: pointers are
i64, and floats are bitcast to i64 across call boundaries and cast back where
float math is needed. Returns are i64 too, except for the register-result ABI.
A function whose retkind is `result_reg` returns two values, `(is_ok: i64,
payload: i64)`; `result_reg_f` returns `(is_ok: i64, payload: f64)`. Everything
else returns a single i64. `push_return_types` in the consumer is the authority,
and `RETTYPE` does drive the machine signature for those two kinds. The runtime
builtins that return the same pair take their signature from their table row
instead (see the result encoding below).

**Who owns a returned pair.** The payload a `ret2` hands out is owned by the
caller: it carries one count of its own, the same count the box's slot would
have held for a caller that received the box. A function that returns a
whole result box as the pair (`return x` for `x: T!`) has to produce that
count from the box it holds, and how depends on who owns the box
(`ir_emit_return_box_as_pair`):

- A box the function built (the value of a call) is its own. The payload
  takes over the count the box held on it, and the destructor-less shell is
  freed.
- A borrowed box (a parameter, a field, an element, a match binding over
  one: whatever `ir_expr_is_borrowed` says the box return would retain)
  belongs to the caller or to the container. The box keeps its count on the
  payload, the payload is retained by its kind (the ok kind on the ok arm,
  the error kind on the error arm), and the shell is not touched.
- A tracked local holds one count on its box, but that box may be shared
  (`y := x` over a parameter). The return reads `pith_struct_strong_count`:
  when the local's count is the only one, it is the first case; otherwise
  the payload is retained by its kind and the local's count on the shell is
  released, the same decision the release of a result argument makes before
  it drops a payload.

Taking the payload out of a box that someone else still holds, without a
count of its own, left the caller's box and the returned payload sharing one
count, and whichever was released first freed what the other still read
(#1164).

**A returned box belongs to the caller alone.** Every caller that opens a
call's box takes over the payload's count, which is correct only when
nothing else holds the box. So a function that returns the box itself (the
box ABI, which generic functions and most interface impl methods use) and
returns a box it does not fully own (a parameter, a field, an element, or a
local whose count is shared) passes it through `__result_unshare_<ok><err>`.
That helper returns the same box when the caller's count is the only one,
with its destructor cleared. Otherwise it returns a fresh box holding its own
count on the live payload, gives the shared box the payload destructor, and
drops the count on it. The register return clears the destructor the same
way when a local's box is its own and the payload leaves with its count.

**main's result.** `fn main() -> Int` returns its `Int` value as the process
exit status; any non-`Int` `main` (void, `String`, etc.) pins its normal exit
status to `0` so heap pointers are never truncated into exit codes. A
`fn main() -> T!` settles its result before the `ret`: a returned result that
holds an error is reported through `pith_main_error_exit` (exit status 1), an
ok `Int` in `fn main() -> Int!` is returned as the process exit status, and any
other ok payload is released before exiting `0`. A `fail` or a `!` in main
reports the same way, before any box is built.

**Optional encoding.** A `T?` is the null pointer when it is none. A Some is
a two-slot struct allocation holding 1 at offset 0 and the payload at offset
8, and it may carry a destructor that releases the payload. A none costs no
allocation, and releasing one is a no-op. A runtime function that returns an
optional builds it with `optional_tuple`, which returns 0 for none.

**Result encoding.** Two builtins, `bytes_to_string_utf8` and
`bytes_substring_utf8`, return a string, or null for an error, which can then
say no more than `<name> failed`. Every other fallible builtin
returns the `(is_ok, payload)` pair in two registers, reached by
`rcall`, so the error carries the runtime's own message. That covers the
parsers (#1140), the byte-count writes, where an empty write is a success of 0
(#1153), and the calls that fail for reasons outside the program: connecting,
listening and resolving a host name. The `PAIR_*_FUNCS` tables in
`ir_metadata.pith` list them by the kind of their ok value. An error about
something the caller named
reads `<name> failed: <path or address>: <reason>`
(`ffi_util::named_result`). The self-hosted emitter turns
`ByteBuffer.write_string_utf8(n.to_string())` into a call of `write_number` in
`std/bytes.pith`, which makes no string. The payload is the ok value
(a float as its bits) when `is_ok` is 1, and an owned error string when it is
0; the caller releases that string on its error arm. `ir_builtin_result_retkind`
names them `tuple` because that is the kind of the box a call site folds the
pair into wherever it keeps the result whole (a bound local, an argument, a
field read). A call site that consumes
the pair on the spot (`!`, `catch`, a `catch:` block, `unwrap_or`, a pair
return) builds no box at all (#1162).

The runtime side is a `#[repr(C)]` struct of two `i64`s
(`ffi_util::ResultPair`). Every supported target returns such a struct in two
integer registers, and they are the registers a Cranelift signature with two
`I64` returns reads: `rax:rdx` under the x86-64 System V ABI, and `x0:x1`
under AAPCS64 on Linux and Apple's aarch64 variant on macOS. That is also why
a float payload travels as bits: AAPCS64 returns a mixed `{i64, f64}` struct
in `x0:x1`, where a Cranelift `(I64, F64)` signature would read `x0` and `v0`.
Windows x64 returns a 16-byte struct through a hidden pointer, so
`runtime_imports.rs` refuses to declare a pair-returning runtime function under
any calling convention other than System V or Apple aarch64.

**Runtime tag spaces (do not confuse them).** Two integer tag spaces cross the
IR/runtime boundary for different purposes:

| Code | `ListTypeTag` (`collections/list/mod.rs`, documented in `abi.rs` / `ir_element_tag_code`): container, TLS & `pith_share` tags | `child_kind` (`child_kind.rs`): `pith_cc_visit` & closure environments |
|------|-------------------------------------------------------------------------------------------------------------------------------|-------------------------------------------------------------------------------------------|
| `0` | `Primitive` (scalar / uncounted) | unused / plain |
| `1` | `String` | `STRING` (closure environments; leaf to CC) |
| `2` | `List` | `LIST` |
| `3` | `Map` | `MAP` |
| `4` | `Struct` | `SET` |
| `5` | `Bytes` | `BYTES` (closure environments; leaf to CC) |
| `6` | `Closure` | `STRUCT` (struct, boxed enum, tuple) |
| `7` | `Set` | `CLOSURE` |
| `8` | `Channel` | `WEAK` (reported by tracers for `pith_share`; skipped by CC) |
| `9` | `Sync` | `CHANNEL` (cycle collector `CYCLE_KIND_CHANNEL` and closure environments) |
| `10` | - | `SYNC` (closure environments) |

**Synthesized `__*` symbol conventions.** The functions and globals that the
compiler makes up have names that start with `__`. These files know some of
the names:

- `backend/ir/reach.pith` and, for Cranelift, `backend/cranelift/src/ir/symbols.rs`:
  `__init_globals`, `__init_globals_` and `__cc_register_tracers`
- `backend/cranelift/src/ir/symbols.rs` and `backend/ir/copies.pith`: `__g_`
- `backend/shared/pith/facts.pith`: `__tuple_cascade_`, `__tuple_stack_cascade_`,
  `__result_arg_release_` and `__result_unshare_`

A function that a program declares never has such a symbol. If its name starts
with two underscores, it gets the prefix `fn.` (`<mod>$fn.__lambda_0`), and in
the entry module every function has the prefix `main.`. Code that
looks for a synthesized symbol compares the part after the last `$`.

**Struct construction.** Struct literals are lowered by the self-hosted emitter
to `pith_struct_alloc(NFIELDS)` + `sstore` (and `pith_struct_set_dtor` when the
type needs a destructor). An omitted field gets its default. A literal without
names is written at the construction. Any other default has a function without
parameters in the module that declares the struct,
`<mod>$__default_<Struct>.<field>`, and the construction calls it and takes over
the count of the value. For an array, that function takes the address to write
it to (see Arrays). The consumer, validator, and count checker also
support explicit `salloc REG StructName NFIELDS f0 ...`.

**Runtime functions.** The set of runtime functions and their machine signatures
lives in `runtime/abi/runtime_functions.txt`, one
`key | symbol | params | returns` row each. `returns` is empty (void), one
type, or `I64,I64` for a builtin that returns the result pair above; `build.rs`
rejects any other multi-value return and emits a sorted table in
`backend/shared/src/runtime_table.rs` (checked 1:1 against `pith-runtime`
exports by `runtime/src/abi.rs` tests). `runtime/abi/runtime_ownership.txt`
documents RC ownership for every runtime function and is checked 1:1 by
`build.rs` and `abi.rs`.

A builtin can also be a function in Pith, such as `parse_int` in
`std/runtime/numbers.pith`. `compiler/pith_builtins.pith` lists these. The driver adds
the module of each one that a source of the program names, and the function's symbol is
the builtin's name, without the module's prefix. A method of a builtin type can be one
too: `text.trim()` is a call of `string_trim`, in `std/runtime/text.pith`. A call to the
builtin has the same form in the IR either way: a
function in the combined file takes the place of a runtime function with its name. Such
a builtin has no row in the two tables, because the IR has its body, and the passes read
that instead.

A std module can call a function of the runtime that has no row either. It declares the
function in a block for the library `"pith"`, which other modules can't have (E330):

```pith no-check
extern "pith":
    fn pith_file_info(file: Int, path: Pointer, what: Int) -> Int
```

The call is an ordinary C call (`c.pith_file_info`), so it takes and returns C types and
the runtime knows nothing about the counts of its arguments. Unlike a C function, it can
return a new `String`, `Bytes` or `List`, whose count the caller gets, and take a `List`
or an `AtomicInt`. It can also take a
Pith function, which it gets as the handle of the closure. The one that takes a function is
`pith_run_errand`, which calls the closure before it returns, and the passes know it by its
name (`RUNS_CLOSURE` in `backend/shared/pith/facts.pith`). Only names that start with
`pith_` can be in such a block, and they can't be in any other. A test in
`runtime/src/abi.rs` compares the declarations in `std/` with the functions.

Both backends write a call of one of the atomic operations (`runtime/src/atomics.rs`) as an
instruction. A build with a sanitizer or a quarantine on Cranelift keeps the calls, because
the thread sanitizer only knows the operations of code that it has instrumented.

### The Pith library

Many builtins are functions of modules in `std/runtime/`. A build would spend more time on
some of these modules than on a small program. The ones for sets, maps, channels, new texts,
files, standard input and the environment are therefore compiled once, into the object
`pith_library.cranelift.o` or `pith_library.llvm.o`. `LIBRARY_MODULES` in
`compiler/pith_builtins.pith` names them. The short methods of a text, such as `starts_with`,
are not among them: a call of the library takes longer than their work, and a backend can put
their code in place of a call only when it compiles them with the program.

The object is beside `libpith_runtime.a` in a release. In a checkout it is in
`target/release/`. `pith` makes it there when a program first needs it, and again when the
compiler or one of the modules changes or part of the file is missing. If `pith` can't write
to that directory, each build that needs a new object makes one in its own work directory. A
release without a whole object for a backend compiles the modules with each program that needs
them.

`ir_driver --library std/runtime/library.pith` writes the IR of the library, which has an
`export` line for each builtin. Its `main` has the name `library.start`. That function sets
the library's globals and registers its tracers.

Each function of the library has a section of its own, so the linker leaves out the functions
that a program doesn't use. A symbol table or a table of overflow traps would refer to every
function and keep them all in the program, so the library has neither. A stack trace
therefore has no frames of the library. Arithmetic that traps would stop a program without a
message. Where a sum or a product can be too large for an Int, the modules use
`wrapping_add` and similar functions, or check for an overflow and call
`pith_runtime_error`.

`ir_driver --with-library` leaves these modules out of a program. Dead code removal then
writes an `import` line for each function of the library that live code calls. `main` calls
`library.start` ahead of the program's own globals. If the program needs nothing else from
the library, the call is removed and the object is not linked.

Another std module can import one of these modules: `std.os` changes the environment with
`std.runtime.environment`. A program that imports `std.os` compiles both modules, and gets the
builtins from them and not from the library, so `env` sees the change. The library has its own
copy of the module's functions, whose symbols start with another letter, and of its globals. A
module in the library must therefore not call functions of another module that read or change
globals which std changes too.

The library is compiled with the usual settings. These builds compile the modules from
source, because they need other code or the whole IR: `PITH_QUARANTINE`, `PITH_SANITIZE`,
`PITH_CPU`, `PITH_INLINE=0`, `PITH_GREEN_PREEMPT=0`, `PITH_CHECK_COUNTS` and
`PITH_DUMP_IR`. Separately, `PITH_INLINE_MAPS=0` disables inline struct storage in maps
for user programs (keeping every struct value boxed) and `PITH_INLINE_MAPS=trace` prints
which structs the classifier approved; the prebuilt library ships both paths.

## Consumer fast paths

Some code-generation choices belong in the back end. The LLVM back end makes its own
(see [its README](../backend/llvm/README.md)). On x86-64 Linux it also takes a struct's
block from the thread's freelist in place (`pith.struct_new` in `prelude.ll`) and calls
`pith_struct_alloc_unset` only when the list is empty, routes `pith_cstring_{retain,release}`
and `pith_struct_{retain,release}` extern calls through inline prelude fast paths when
`PITH_QUARANTINE` is off, and marks read-only map lookup builtins with header-preserving
TBAA metadata. The Cranelift one inlines `bytes_get`, `bytes_get_strict`, `bytes_len`,
`bytes_read_word`, Cranelift `v128` 16-byte SIMD masks (`bytes_mask_eq16`,
`bytes_mask_any4_16`, `bytes_mask_lt16`), `pith_bytes_data_ptr`, raw load/store
helpers (`pith_load_u*`, `pith_store_u*`),
`pith_mask_eq16` (which of 16 bytes at an address have a given value),
`pith_json_mask16` (which of the 16 bytes in two words JSON escapes),
`pith_known_length` (always -1),
`pith_cstring_byte_at`, `pith_cstring_len`, `pith_list_len`, `pith_list_get_value`,
`pith_list_get_value_strict`, `pith_list_set_{value,scalar}_{strict,checked}`,
`rcall ... pith_list_get_opt_pair`, struct/weak/closure handle helpers
(`pith_struct_{retain,release,set_dtor}`, weak field ops, `pith_share_into`,
`pith_closure_{get,set}_env`), and numeric/bit-scan helpers (`pith_float_to_int`,
`pith_int_to_float`, `pith_int_leading_zeros` via `clz`,
`pith_int_trailing_zeros` via `ctz`, `float_from_bits` and `float_to_bits` as plain
moves, `pith_float_from_bits32`, `pith_float_to_bits32`, `sqrt`, `pith_abs`, `min`,
`max`, `clamp`) as fast paths, falling back to the runtime helper when needed. Inlining,
parallel Cranelift function compilation, and post-lowering CLIF passes (including
`loop_bce`, `loop_overflow`, and `loop_poll`) are the back end's job; language-level
type dispatch, stdlib fusion, and optional-pair selection live in the self-hosted
front end. The closure passes run between the two.

`pith_known_length` returns how long a text is when the back end knows it, or -1. The LLVM
back end knows a literal of up to 23 bytes once the functions that pass it on are inlined.
`write_json_text` in `std/bytes.pith` then becomes a few stores of constants. The back end
always inlines the short appends of `ByteBuffer` for this (`APPENDS` in
`backend/llvm/pith/program.pith`), and gives them addresses that LLVM can read a literal
from. The emitter marks the way to their long cases as cold (`LONG_WAYS` in
`compiler/ir_lower.pith`), and Cranelift copies them as well.

The two strict getters, what `bytes[i]` and `xs[i]` lower to, keep their abort
semantics through the fallback. The inline path performs the runtime's own
handle test (non-null, aligned, magic word intact), the element-size check for
lists, and one unsigned bounds compare, and anything that fails any of them
calls the runtime function, which re-runs its checks and prints the diagnostic
it always printed. `tests/aborts` pins those diagnostics and exit codes. An
earlier attempt at inlining `xs[i]` (August 2026) removed 30% of the
instructions of a self-hosted type-check and still measured 1-3% slower on wall
clock, so the shape here was accepted only after an interleaved A/B of
`pith_main check compiler/pith_main.pith` came out neutral (21 pairs, medians
within 0.6%). A change to this fast path needs that measurement again; an
instruction count is not enough.

## The robustness contract

The consumer rejects malformed function bodies loudly, with a `CompileError`
that names the function and the offending line. Tests in `ir_consumer/tests.rs`
cover these cases:

- An unknown instruction opcode
- A call to a function that was never declared
- A `brif` or `jmp` to a label that does not exist
- A `label` line with anything after its name other than `cold`
- A malformed `store`, `call`, or `field`
- A register reference that was never assigned, or a non-numeric register token
- A `func` whose name collides with a runtime declaration
- A `func` whose declared `NPARAM` disagrees with its `param` directive count (`module.rs`)
- A `call` whose retkind promises a value when the callee returns nothing. Every
  IR-declared function returns a value (one i64, or a two-value register pair),
  so this can only mean the emitter's idea
  of a runtime call disagrees with `runtime_functions.txt`. Before the check,
  the destination register got a zero nobody wrote

`check_text` (`backend/ir/check.pith`) checks the form of a program's text. It names
the line of an instruction with too few operands, or with an argument count that
differs from the arguments it has, and refuses a `func` without its `endfunc`.
`pith build-ir` runs it on every file, since that text can come from anywhere. The
emitter's own output is checked by `ir_driver --combined --validate <file>`.

That option checks the emitter's side of the same agreement as well: it refuses
a call whose return kind names a struct without the `struct:` prefix, a
function defined more than once, and the other declaration rules the driver
knows. `make validate-ir-contract-only` runs it over every corpus program with
a `main`, and CI runs that target. It exists because a call to a function in
another module that returns a struct defined in a third module used to spell
the kind bare: the contract was violated in 22 corpus programs and, since the
classifier saw nothing to release, every such returned struct leaked (#1057).

It also refuses a `strref` that names no `string` line anywhere in the
combined file, as the backends do. They read all `string` lines before any body, so a
module writes its table after its bodies, and a string is in the table when a
body refers to it.

These are the known soft spots, where the consumer is quieter than it should
be. They are the targets for tightening, not settled behavior:

- If `pith_struct_alloc` is somehow absent, a struct construction falls back to a
  zero register instead of failing.

## Sources of truth

| Concern | File |
|---------|------|
| Producing the IR | `compiler/ir_module_emit.pith`, `compiler/ir_lower.pith`, and the `compiler/ir_*.pith` DAG |
| Combining & validating IR | `compiler/ir_driver.pith` |
| Parsing the IR | `backend/ir/ir.pith` and, for Cranelift, `backend/cranelift/src/ir/` |
| Lowering the IR to Cranelift | `backend/cranelift/src/ir_consumer/` |
| Lowering the IR to LLVM | `backend/llvm/pith/` |
| Static RC count verification | `backend/shared/pith/` |
| `__*` names that the backends and the count checker know | `backend/ir/reach.pith`, `backend/shared/pith/facts.pith` and `backend/cranelift/src/ir/symbols.rs` |
| Runtime struct/tag ABI layouts | `runtime/src/abi.rs` & `runtime/src/child_kind.rs` |
| Runtime function signatures | `runtime/abi/runtime_functions.txt` → `build.rs` |
| What runtime functions do with counts | `runtime/abi/runtime_ownership.txt` → `build.rs` |
| This contract | This file |
