# Numbers

Pith has four numeric types. Three of them are exact and one is not, and most
of this page is about knowing which is which.

| Type | Holds | Exact | Cost |
| --- | --- | --- | --- |
| `Int` | Whole numbers, 64 bits, two's complement | Yes; overflow stops the program | A machine register |
| `Float` | IEEE 754 binary double | No | A machine register |
| `std.bigint.BigInt` | Whole numbers, any size | Yes | A heap value; one machine word of magnitude under 10^18 |
| `std.decimal.Decimal` | Decimal fractions, any size | Yes | A heap value wrapping a BigInt |

In short: use `Int` for counts, indices, IDs, and bytes; `Float` for
measurements, ratios, and anything headed for a chart; `Decimal` for money,
tax, invoice lines, and anything a person will later reconcile against a
statement; and `BigInt` when a whole number outgrows 64 bits.

## Literals

An integer literal is an `Int`, written in decimal, hex (`0xff`), binary
(`0b1010`) or octal (`0o17`), with `_` allowed between digits (`1_000_000`).
It has to fit: `9223372036854775807` is the largest and
`-9223372036854775808` the smallest, and a literal past either is a compile
error (E319). A literal in a `match` arm takes the type of the value it is
compared against, so a `UInt` arm can name `18446744073709551615`.

## Overflow

`+`, `-` and `*` on an `Int` stop the program when the result does not fit in
64 bits, and so does `-x` on the most negative `Int`:

```
pith runtime error: integer overflow
```

`UInt` and `UInt64` stop the same way when a result leaves 0 to 2^64 - 1, so
`UInt(3) - UInt(5)` and `-UInt(1)` are errors instead of wrapping to large
numbers (`-UInt(0)` is `0`). The narrow
types (`Int8`, `Int16`, `Int32`, `UInt8`, `UInt16` and `UInt32`) stop when a
result of `+`, `-`, `*`, `/` or `-x` leaves the type's range, so
`Int8(127) + Int8(1)` and `Int8(-128) / Int8(-1)` are errors too.

The rest of the integer operations follow the same rule:

| Operation | Stops the program when |
| --- | --- |
| `Int8(x)`, `Int16(x)`, `Int32(x)`, `UInt8(x)`, `UInt16(x)`, `UInt32(x)` | `x` is outside the target type's range |
| `UInt(x)`, `UInt64(x)` | `x` is negative |
| `Int64(x)` | Never; every `Int` fits |
| `abs(x)` | `x` is the most negative `Int` |
| `f.to_int()` | `f` is NaN, or outside the `Int` range once truncated toward zero |
| `bit_shl(x, n)`, `bit_shr(x, n)` | `n` is outside 0 to 63 |

The error is `integer overflow` in every case except NaN, which reports
`NaN converted to an integer`. A shift drops any bits it moves past either
end without an error, so `bit_shl(x, 1)` on a large `x` loses its top bit.
The rotates in `std.bits` take their amount modulo the width.

Hashing, checksums and random number generators want the wrapping result. They
ask for it by name:

```pith
h = h.wrapping_mul(1099511628211)
seed = seed.wrapping_add(1)
```

`wrapping_add`, `wrapping_sub` and `wrapping_mul` take a value of the
receiver's type and return one, wrapping at 64 bits for `Int`, `UInt` and
`UInt64`, and into the type's range for the narrow ones. When the number is
meant to grow without bound, use `std.bigint`.

A conversion that should keep the low bits asks for it by name too.
`wrapping_int8()`, `wrapping_int16()`, `wrapping_int32()`, `wrapping_uint8()`,
`wrapping_uint16()`, `wrapping_uint32()`, `wrapping_uint()` and
`wrapping_uint64()` work on any integer and keep the bits of its two's
complement value that fit the target type:

```pith
print("{h.wrapping_uint64()}")      # a 64-bit hash, printed unsigned
low := (300).wrapping_uint8()       # 44
```

Masking first works as well when the target is unsigned:
`UInt8(bit_and(x, 255))`.

`examples/overflow_wrapping.pith` uses them for a hash, a random number
generator and a sequence number, and checks a sum before it can overflow.

## Text to a number

`parse_int(text)` returns `Int!String` and `parse_float(text)` returns
`Float!String`. Both trim surrounding whitespace first.

`parse_float` accepts an optional sign, digits with an optional fraction
(`5`, `5.`, `.5`, `5.25`) and an optional exponent (`2.5e3`, `1E-9`). Every
finite value is a success, zeros included: `0`, `0.0` and `-0.0` parse, a
negative zero keeps its sign, and a value too small for a `Float` (`1e-400`)
rounds to a zero of the text's sign. The errors are:

| Text | Error |
| --- | --- |
| Not a number (`abc`, `1.5x`, the empty string) | `invalid float` |
| An exponent past a Float's range (`1e400`, `-1e400`) | `float out of range` |
| A NaN or an infinity spelled out (`nan`, `inf`, `Infinity`) | `float is not finite` |

So a successful `parse_float` is always a finite number. `std.env.float_or` and
`std.config.get_float_or` read through it and return their fallback exactly
when it fails (`std.config.from_toml` and `std.config.from_json` flatten parsed
ASTs directly, eliminating separate-scanner differentials and O(N^2) JSON
flattening). `parse_int`'s errors are `invalid integer` and `integer
overflow`.

## Why money is never a Float

A `Float` stores a binary fraction. `0.1` is not a binary fraction, so a Float
cannot hold it; it holds the nearest one it can, which is slightly off. The
error is invisible in one value and accumulates across many:

```pith
mut total := 0.0
mut count := 0
while count < 10:
    total = total + 0.1
    count = count + 1
print("{total}")          # 1, printed to 15 significant digits
print("{total == 1.0}")   # false
```

The same loop over `Decimal` gives `1.00`, because a decimal fraction is what it
stores.

The second failure is size. A `Float` has 53 bits of mantissa, so past 2^53 it
can no longer name consecutive integers. A ledger balance of
`12345678901234567.89`, comfortably inside a `NUMERIC(20,2)` column, comes back
from a Float as `12345678901234568`. The cents are gone, the integer part is
off by one, and nothing anywhere reports an error.

Neither failure announces itself, which is why money gets a type instead of a
warning in a comment.

`examples/money.pith` runs both versions side by side.

## std.decimal

A `Decimal` is an arbitrary-precision integer and a scale: the value is
`unscaled / 10^scale`. This is Java's `BigDecimal`, and it is also exactly what
SQL `NUMERIC(p, s)` means, which is why a database column round-trips through
it without losing a digit.

```pith
import std.decimal as decimal

price := decimal.parse("19.99")!
quantity := decimal.from_int(3)
subtotal := decimal.mul(price, quantity)          # 59.97
tax := decimal.mul(subtotal, decimal.parse("0.0825")!)
total := decimal.add(subtotal, decimal.rescale(tax, 2, decimal.half_even())!)
print(decimal.to_string(total))                   # 64.92
```

### The scale is part of the value

`1.10` parses to an unscaled 110 at scale 2 and prints back as `1.10`, not `1.1`.
That is deliberate: a `NUMERIC(10,2)` column stores the trailing zero and prints
it, so keeping it is what makes the round-trip byte-identical.

Comparison ignores the scale (`1.0` and `1.00` are equal), so the scale never
changes an answer, only how the value reads. `strip_trailing_zeros` drops it when
the shorter form is what you want.

Addition and subtraction take the wider of the two scales, so no digit of either
operand is dropped. Multiplication takes the sum of the two scales when it fits
within `DECIMAL_MAX_SCALE` (16383): `1.05 * 1.05` is `1.1025` at scale 4. If
two valid high-scale decimals would exceed `DECIMAL_MAX_SCALE`, `decimal.mul`
trims trailing fractional zeros when needed and rounds with `half_even` at
scale 16383; `decimal.mul_checked` fails explicitly when the exact product
scale cannot fit within `DECIMAL_MAX_SCALE`. Rescale a product when you want it
back at a lower scale such as 2, and say how it should round.

### There is no conversion from Float

This is on purpose. Java's `new BigDecimal(0.1)` gives
`0.1000000000000000055511151231257827021181583404541015625`, which is the exact
answer and almost never the wanted one. The alternative, taking the decimal a
Float was *printed* as and treating it as exact, hides the error instead of
removing it. Neither belongs behind a function that looks safe.

If you do hold a `Float` and want a `Decimal`, format it and parse the text, so
the lossy step is the one you wrote:

```pith
approximate := decimal.parse(fmt_float(measurement, 4))!
```

`to_float` goes the other way and is documented as lossy, because printing and
plotting are real needs.

### Division says how it rounds

Division is the only operation here that can be inexact (`1/3` has no decimal
form), so `div` takes the scale and the rounding mode at the call site. There is
no default, because a default is how a fraction of a cent goes missing:

```pith
share := decimal.div(total, decimal.from_int(3), 2, decimal.half_even())!
```

The seven modes are `down` (truncate toward zero), `up` (away from zero), `floor`
(toward negative infinity), `ceiling` (toward positive infinity), `half_up`,
`half_down`, and `half_even`.

**`half_even` is the one to reach for with money.** It sends an exact midpoint to
whichever neighbour ends in an even digit, so midpoints go up and down about
equally often and a long run of transactions does not drift. `half_up`, the
rounding taught in school, pushes every midpoint away from zero. Rounding
`0.125`, `0.135`, `0.145` and `0.155` to cents sums to `0.58` under `half_up` and
to `0.56` under `half_even`; the exact total is `0.56`.

When you expect a division to come out even, say so:

```pith
half := decimal.div_exact(amount, decimal.from_int(2))!
```

`div_exact` computes the quotient exactly and fails when it does not terminate,
so an assumption that stops holding surfaces as an error instead of as a silent
rounding. It keeps at least as many places as the dividend had beyond the
divisor, so `10.00 / 2` is `5.00`, not `5`, and no more than it needs, so
`1.00 / 8` is `0.125`.

### Splitting an amount without losing a cent

Dividing `10.00` three ways and rounding each share gives `3.33` three times,
which is `9.99`. `allocate` hands the leftover minor units out one at a time so
the parts sum back to exactly the total:

```pith
shares := decimal.allocate(decimal.parse("10.00")!, [1, 1, 1])!
# 3.34, 3.33, 3.33
```

The weights are integer proportions, so `[3, 7]` splits 30/70. Weight sums use
`BigInt` (avoiding `i64` overflow), and leftover minor units are distributed in
O(n log n) by largest absolute remainder (ties broken by earliest index) among
nonzero-weight recipients only.

## std.bigint

`BigInt` is the arbitrary-precision integer `Decimal` is built on, and it also
stands alone for whole numbers that outgrow 64 bits.

```pith
import std.bigint as bigint

value := bigint.parse("170141183460469231731687303715884105727")!
print(bigint.to_string(bigint.mul(value, value)))
```

`add`, `sub` and `mul` are exact. `divmod` truncates toward zero and gives the
remainder the sign of the dividend, matching Pith's own `/` and `%` on `Int`,
and fails on a zero divisor instead of returning a fabricated value.

A magnitude of at most 18 decimal digits lives in a machine `Int` inside the
value, with no list and no loop, so ordinary-sized arithmetic does not pay for
the general path.

Two things it deliberately does not do:

- **No bitwise or shift operations.** The limb base is 10^9 instead of a power
  of two, which makes decimal conversion and scaling by a power of ten linear
  (the workload this type exists for) at the cost of making bit twiddling
  expensive. `std.bits` operates on `Int` and is the right tool for that.
- **Not for cryptography.** Nothing here is constant-time and there is no
  modular exponentiation. Key material and signatures belong in `std.crypto`,
  which is backed by a reviewed implementation.

## Numbers out of a database

A `NUMERIC` (Postgres) or `DECIMAL` (MySQL) column decodes to
`std.sql.Value.Numeric`, carrying a `Decimal`. Read it with `row.decimal(name)`:

```pith
import std.db.postgres as db
import std.decimal as decimal

handle := db.open("postgres://me:pw@127.0.0.1:5432/app")!
mut balance := decimal.zero()
for row in handle.query("select amount from ledger", [])!:
    balance = decimal.add(balance, row.decimal("amount"))
print(decimal.to_string(balance))
```

`float4` and `float8` still decode to `Value.Real`, because those really are
floats. Reading a numeric column with `row.float(name)` still works and still
rounds. That coercion is not a good idea. It exists only so code written
before `Numeric` existed keeps compiling.

Bind a decimal back by its text, which is exact:

```pith
handle.exec("insert into ledger (amount) values ($1)", [decimal.to_string(amount)])!
```

A value the driver cannot parse as a number (Postgres sends `NaN`, `Infinity`
and `-Infinity` for a numeric) decodes to `Value.Text` holding the original
string. It is never turned into a zero. A `float4` or `float8` column holds
those three as values, so there they decode to `Value.Real` with the NaN or
the infinity itself.

See [docs/db.md](db.md) for the rest of the database surface.

## Limits

`Decimal` caps its scale at `DECIMAL_MAX_SCALE` (16383), which is Postgres's
own ceiling on a numeric's display scale (`decimal.mul` trims trailing
fractional zeros when needed and rounds with `half_even` at 16383 if a product
exceeds it, while `decimal.mul_checked` fails explicitly). `parse` refuses an
exponent that would expand past a million digits instead of letting untrusted
input turn into an allocation.
`bigint.ten_pow` and `bigint.pow` refuse a result past 1.8 million digits for
the same reason. These types are meant for money and measurements; computing a
constant to a million places is outside what they are for.
