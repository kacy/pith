# Numbers

Pith has whole numbers, floating point, and two exact types for when those aren't
enough. Pick by what you're counting:

| Type | Use it for | Exact? |
|---|---|---|
| `Int` | Counts, indexes, IDs, bytes | Yes, within 64 bits |
| `Float` | Measurements, ratios, charts | No |
| `Decimal`, from `std.decimal` | Money, tax, anything somebody will check against a statement | Yes, any size |
| `BigInt`, from `std.bigint` | Whole numbers past 64 bits | Yes, any size |

There are also sized integers: `Int8`, `Int16`, `Int32`, `Int64`, `UInt8`, `UInt16`,
`UInt32`, `UInt64` and `UInt`, which is 64 bits.

## Write a number

You can write an `Int` in decimal, hex (`0xff`), binary (`0b1010`) or octal (`0o17`), with
underscores to break it up (`1_000_000`).

It has to fit. The range is `-9223372036854775808` to `9223372036854775807`, and anything
past that is a compile error (E319).

A whole number you write takes the type of the place it goes, so `port: UInt16 := 8080`
works, and so does `port + 1`. `port: UInt16 := 70000` is a compile error, because it
doesn't fit. Where nothing asks for another type, it's an `Int`. A float literal has a limit
too: `1e400` is a compile error, because no `Float` can hold it.

Types don't mix on their own. `3 + 4.5` is an error, and so is adding an `Int` variable
to an `Int32`. Convert first:

```pith
fn main():
    print("{7 / 2} {-7 / 2} {-7 % 2}")
    print("{7.0 / 2.0}")
    print("{(3).to_float() + 4.5}")
    print("{(2.9).to_int()} {(-2.9).to_int()}")
    count: Int32 := 5
    total := 40
    print("{count + 3} {count + Int32(total)} {count.to_int() + total}")
```

```
3 -3 -1
3.5
7.5
2 -2
8 45 45
```

Whole-number division drops the remainder, and `%` takes the sign of the number on the
left. `to_int` drops a `Float`'s fraction, and turns any sized integer into an `Int`.

## Overflow stops the program

If a result doesn't fit its type, the program stops where it happened:

```
pith runtime error: integer overflow
```

That goes for every integer type, so `Int8(127) + Int8(1)` and `UInt(3) - UInt(5)` both
stop. These do too:

| Operation | Stops when |
|---|---|
| `Int8(x)`, `UInt16(x)` and the other sized conversions | `x` is outside that type's range |
| `UInt(x)`, `UInt64(x)` | `x` is negative |
| `abs(x)` and `-x` | `x` is the lowest value of its type |
| `x.to_int()` | `x` is too big for an `Int`, or is a `Float` that isn't a number |
| `bit_shl(x, n)`, `bit_shr(x, n)` | `n` isn't between 0 and 63 |
| `x / 0`, `x % 0` | Always, with `division by zero` |

`Int64(x)` never stops, because every `Int` fits. A shift drops the bits it pushes off the
end, and doesn't count that as an overflow.

In a server, only the request stops. See [When a handler crashes](failure_isolation.md).

### Ask for wrapping

A hash or a random number generator wants the number to wrap. Say so by name:

```pith
fn main():
    mut hash := 14695981039346
    hash = hash.wrapping_mul(1099511628211)
    print("{hash}")
    print("{hash.wrapping_uint64()}")
    print("{(300).wrapping_uint8()}")
    print("{Int8(127).wrapping_add(Int8(1))}")
```

```
-4983892503513893578
13462851570195658038
44
-128
```

- `wrapping_add`, `wrapping_sub` and `wrapping_mul` work on any integer type and wrap
  within it.
- `wrapping_int8()`, `wrapping_int16()`, `wrapping_int32()`, `wrapping_uint8()`,
  `wrapping_uint16()`, `wrapping_uint32()`, `wrapping_uint()` and `wrapping_uint64()`
  convert to that type and keep whatever bits fit.

### Saturating and checked arithmetic

When an overflow or out-of-range conversion should clamp or return `none` instead of
stopping the program (for example when computing deadlines, TTLs, offsets, or scores):

```pith
fn main():
    max64 := 9223372036854775807
    min64 := -9223372036854775808
    print("{max64.saturating_add(10)}")
    print("{min64.saturating_neg()}")
    print("{UInt8(3).saturating_sub(UInt8(10))}")

    sum := max64.checked_add(1).unwrap_or(0)
    quot := (10).checked_div(0).unwrap_or(-1)
    n := (42.9).to_int_checked().unwrap_or(0)
    bad := (1.0e30).to_int_checked()
    print("{sum} {quot} {n} {bad == none}")
```

```
9223372036854775807
9223372036854775807
0
0 -1 42 true
```

- `saturating_add`, `saturating_sub`, and `saturating_mul` work on every integer type and
  clamp to that type's bounds on overflow.
- `saturating_neg()` works on signed integer types (`Int`, `Int8`..`Int64`) and maps the
  minimum value to the maximum value.
- `checked_add`, `checked_sub`, `checked_mul`, `checked_div`, and `checked_rem` work on
  every integer type and return `T?` (`none` on overflow or division by zero).
- `checked_neg()` works on signed integer types and returns `none` for the minimum value.
- `Float.to_int_checked()` returns `Int?`, truncating toward zero and returning `none`
  for `NaN`, infinities, values below `-2^63`, or values at or above `2^63`.

`std.bits` has bitwise helpers (`band`, `bor`, `xor`, `invert`, `shl`, `shr`), masks
(`mask8`, `mask16`, `mask32`, `mask64`), 32-bit and 64-bit wrapping adds (`add32`, `add64`),
and rotates (`rotl32`, `rotr32`, `rotl64`, `rotr64`). A rotate takes its amount modulo the
width, so it never stops.

Both `bit_shr(x, n)` and `std.bits.shr(x, n)` perform a logical (zero-filling) 64-bit right
shift, not an arithmetic sign-extending shift. They lower to the same instruction and stop
the program when `n` is outside `0..=63`. For example, `bit_shr(-1, 1)` and `bits.shr(-1, 1)`
both return `9223372036854775807` (`0x7fffffffffffffff`), not `-1`. Use `bit_shr` directly or
`bits.shr` when you already import `std.bits`.

### Count leading and trailing zero bits

Every signed and unsigned integer type (`Int`, `UInt`, `Int8`..`Int64`, `UInt8`..`UInt64`)
has `trailing_zeros()` and `leading_zeros()`. Both return an `Int`, respect the receiver's
bit width (8, 16, 32, or 64), return that full bit width for `0`, and lower directly to
native `ctz` and `clz` instructions:

```pith
import std.bits as bits

fn main():
    print("{(8).trailing_zeros()} {(0).trailing_zeros()}")
    print("{(1).leading_zeros()} {UInt8(1).leading_zeros()} {UInt8(0).leading_zeros()}")
    print("{Int8(-128).trailing_zeros()} {Int8(-128).leading_zeros()}")
    print("{bits.trailing_zeros(16)} {bits.leading_zeros(16)}")
```

```
3 64
63 7 8
7 0
4 59
```

`std.bits.trailing_zeros(value)` and `std.bits.leading_zeros(value)` wrap the same methods
for 64-bit `Int` values (returning `64` when `value == 0`).

## Read a number from text

`parse_int` and `parse_float` return a result, because people type things:

```pith
fn main():
    port := parse_int(" 8080 ") catch 80
    print("{port}")
    ratio := parse_float("1.5x") catch why:
        print("no good: {why}")
        return
    print("{ratio}")
```

```
8080
no good: invalid float
```

Both ignore spaces around the number and accept a `+` or `-`. `parse_int` reads plain
decimal digits only, so `1_000` and `0xff` are refused. `parse_float` also takes `5.`,
`.5` and exponents such as `2.5e3`.

| Function | Error | When |
|---|---|---|
| `parse_int` | `invalid integer` | It isn't a whole number |
| `parse_int` | `integer overflow` | It doesn't fit in 64 bits |
| `parse_float` | `invalid float` | It isn't a number |
| `parse_float` | `float out of range` | It's too big, such as `1e400` |
| `parse_float` | `float is not finite` | Somebody wrote `nan` or `inf` |

If `parse_float` succeeds, you have a finite number. A value too small to hold, such as
`1e-400`, comes back as zero.

## Don't keep money in a Float

A `Float` stores binary fractions, and `0.1` isn't one. It keeps the closest thing it can,
and the difference adds up:

```pith
fn main():
    mut total := 0.0
    for _ in 0..10:
        total += 0.1
    print("{total}")
    print("{total == 1.0}")
    print("{12345678901234567.89}")
```

```
1
false
12345678901234568
```

`total` prints as `1`, because non-whole floats print rounded to up to 6 decimal places
(with trailing zeros trimmed). It isn't `1`, as the second line shows.

Size is a problem too. Past 9,007,199,254,740,992, a `Float` can't hold every whole number,
so the cents are gone and the balance is off by one. Nothing reported an error.

For numbers like these, use a `Decimal`.

## Math functions

These are built in, with no import:

- On `Int`: `abs(x)`, `min(a, b)`, `max(a, b)`, `clamp(x, lo, hi)`
- On `Float`: `sqrt(x)`, `floor(x)`, `ceil(x)`, `round(x)`, `pow(base, exp)`, `fmt_float(x, decimals)`

For constants, trigonometry and logarithms, import `std.math`:

| Group | Functions |
|---|---|
| Constants | `PI()`, `E()`, `TAU()` |
| Powers and roots | `pow_float(base, exp)`, `sqrt(x)`, `hypot(a, b)` |
| Exponentials and logs | `exp(x)`, `log(x)`, `log10(x)`, `log2(x)` |
| Trigonometry | `sin(x)`, `cos(x)`, `tan(x)`, `asin(x)`, `acos(x)`, `atan(x)`, `atan2(y, x)` |
| Helpers | `abs_float(x)`, `sign(x)`, `degrees(rad)`, `radians(deg)` |

## Float bits and binary encoding

`Float` provides four methods for inspecting IEEE 754 classification and raw bit patterns:

- `x.is_nan()` returns `true` for any quiet or signaling NaN.
- `x.is_infinite()` returns `true` for positive or negative infinity.
- `x.is_finite()` returns `true` when `x` is neither NaN nor infinite.
- `x.to_bits()` returns the 64-bit IEEE 754 pattern of `x` as an `Int`.

Two builtins convert between floats and bit patterns with no import:

- `float_to_bits(x)` returns the same 64-bit IEEE 754 pattern as `x.to_bits()`.
- `float_from_bits(bits)` builds a `Float` from a 64-bit `Int` pattern.

Because `Int` is signed, negative floats (including `-0.0`) have bit 63 set and produce
negative `Int` values. Both functions preserve `-0.0`, infinities, and NaN payloads verbatim:

```pith
fn main():
    bits := (1.5).to_bits()
    print("{bits}")
    print("{float_from_bits(bits)} {(1.5).is_finite()}")
    inf := float_from_bits(9218868437227405312)
    nan := float_from_bits(9221120237041090560)
    print("{inf.is_infinite()} {nan.is_nan()}")
    neg_zero := -0.0
    print("{float_to_bits(neg_zero)}")
```

```
4609434218613702656
1.5 true
true true
-9223372036854775808
```

To read and write floats in binary formats, import `std.binary`. It provides IEEE 754
`f32` (4-byte, narrowed on write and widened to `Float` on read) and `f64` (8-byte) codecs
in both little-endian and big-endian byte order:

| Width | Read from `binary.Reader` | Write to `bytes.ByteBuffer` |
|---|---|---|
| 32-bit float | `read_f32_le`, `read_f32_be` | `write_f32_le`, `write_f32_be` |
| 64-bit float | `read_f64_le`, `read_f64_be` | `write_f64_le`, `write_f64_be` |

Offset-based readers (`read_f32_le_at`, `read_f32_be_at`, `read_f64_le_at`, `read_f64_be_at`)
read directly from a `Bytes` slice without creating a `Reader`. All float codecs preserve
the full bit pattern, including negative values, `-0.0`, infinities, and NaN:

```pith
import std.binary as binary
import std.bytes as bytes

fn main() -> Int!binary.BinaryError:
    buf := bytes.buffer()
    binary.write_f32_le(buf, -2.5)!
    binary.write_f64_be(buf, 3.141592653589793)!
    r := binary.reader(buf.take_bytes())
    print("{binary.read_f32_le(r)!} {binary.read_f64_be(r)!}")
    return 0
```

```
-2.5 3.141593
```

## Work with money

A `Decimal` is exact. Parse it from text, and say how to round:

```pith
import std.decimal as decimal

fn main() -> Int!:
    price := decimal.parse("19.99")!
    subtotal := decimal.mul(price, decimal.from_int(3))
    tax := decimal.mul(subtotal, decimal.parse("0.0825")!)
    rounded := decimal.rescale(tax, 2, decimal.half_even())!
    total := decimal.add(subtotal, rounded)

    print("subtotal {decimal.to_string(subtotal)}")
    print("tax      {decimal.to_string(tax)}")
    print("total    {decimal.to_string(total)}")
    return 0
```

```
subtotal 59.97
tax      4.947525
total    64.92
```

**Important:** use `decimal.add`, `decimal.equals` and `decimal.to_string`. `+` doesn't compile
for a `Decimal`, `==` asks whether it's the same object, and `{total}` prints the struct.

A `Decimal` remembers how many places it has. `1.10` prints back as `1.10`, and still equals
`1.1`. Adding keeps the longer of the two. Multiplying adds the places together, which is
why the tax above has six.

### Round

Division has to be told what to do with the rest:

```pith
import std.decimal as decimal

fn main() -> Int!:
    bill := decimal.parse("64.92")!
    share := decimal.div(bill, decimal.from_int(7), 2, decimal.half_even())!
    print(decimal.to_string(share))
    half := decimal.div_exact(bill, decimal.from_int(2))!
    print(decimal.to_string(half))
    third := decimal.div_exact(decimal.from_int(1), decimal.from_int(3)) catch why:
        print(why)
        return 0
    print(decimal.to_string(third))
    return 0
```

```
9.27
32.46
decimal: 1 / 3 does not terminate; use div with an explicit scale and rounding mode
```

`div` takes the number of places and a rounding mode. `div_exact` is for when you expect it
to come out even, and fails if it doesn't.

| Mode | An exact half goes | Everything else goes |
|---|---|---|
| `half_even()` | To the even digit | To the nearest |
| `half_up()` | Away from zero | To the nearest |
| `half_down()` | Toward zero | To the nearest |
| `down()` | Toward zero | Toward zero |
| `up()` | Away from zero | Away from zero |
| `floor()` | Toward negative infinity | Toward negative infinity |
| `ceiling()` | Toward positive infinity | Toward positive infinity |

Use `half_even` for money. `half_up`, the one from school, pushes every half the same way.
Round 0.125, 0.135, 0.145 and 0.155 to cents and add them up: `half_up` gives 0.58, and
`half_even` gives 0.56, which is the right total.

### Split an amount

Split 10.00 three ways and you get 3.33 each, with a cent missing. `allocate` hands it out:

```pith
import std.decimal as decimal

fn main() -> Int!:
    shares := decimal.allocate(decimal.parse("10.00")!, [1, 1, 1])!
    for share in shares:
        print(decimal.to_string(share))
    return 0
```

```
3.34
3.33
3.33
```

The numbers are weights, so `[3, 7]` splits it 30/70. The parts always add up to the total.
Leftover cents go to the largest remainders first, and never to a weight of zero. A
negative weight is an error.

### Every function

| Do this | With |
|---|---|
| Make one | `zero()`, `from_int(n)`, `from_int_scaled(1999, 2)` for 19.99, `from_bigint(n, scale)`, `parse(text)` |
| Arithmetic | `add`, `sub`, `mul`, `mul_checked`, `sum(list)`, `div`, `div_exact`, `negate`, `abs`, `allocate` |
| Compare | `equals`, `compare` (returns -1, 0 or 1), `min_of`, `max_of`, `is_zero`, `sign_of` |
| Change the places | `rescale(value, places, mode)`, `rescale_exact(value, places)`, `strip_trailing_zeros` |
| Look inside | `scale_of`, `unscaled_of` |
| Get it out | `to_string`, `to_int` (drops the fraction, `none` if it doesn't fit), `to_bigint(value, mode)`, `to_float` |

`decimal.parse` is stricter than `parse_float`. Spaces and thousands separators are errors.

There's no way to make one straight from a `Float`, because the `Float` has already lost the
number you wanted. If a `Float` is all you have, choose the places yourself:
`decimal.parse(fmt_float(measurement, 4))!`.

### Limits

A `Decimal` can have up to 16,383 places, the same as Postgres. If a product needs more,
`mul` rounds it with `half_even`, and `mul_checked` fails.

`parse` refuses an exponent that would expand past a million digits, so a short string from
a stranger can't use up your memory.

## Whole numbers past 64 bits

```pith
import std.bigint as bigint

fn main() -> Int!:
    big := bigint.parse("170141183460469231731687303715884105727")!
    print(bigint.to_string(bigint.mul(big, big)))
    parts := bigint.divmod(bigint.from_int(-7), bigint.from_int(2))!
    print("{bigint.to_string(parts.quotient)} remainder {bigint.to_string(parts.remainder)}")
    return 0
```

```
28948022309329048855892746252171976962977213799489202546401021394546514198529
-3 remainder -1
```

`divmod` rounds toward zero, like `/` and `%` on an `Int`, and fails if you divide by zero.

| Do this | With |
|---|---|
| Make one | `zero()`, `one()`, `from_int(n)`, `parse(text)` |
| Arithmetic | `add`, `sub`, `mul`, `divmod`, `divmod_int`, `pow`, `negate`, `abs` |
| Powers of ten | `ten_pow(n)`, `mul_pow10`, `divmod_pow10` |
| Compare | `equals`, `compare`, `is_zero`, `is_even`, `sign_of` |
| Digits | `digit_count`, `trailing_zeros` |
| Get it out | `to_string`, `to_int` (`none` if it doesn't fit), `to_float` |

Numbers of up to 18 digits skip the slow path, so you don't pay much for using a `BigInt`
just in case. `pow` and `ten_pow` refuse a result past 1.8 million digits.

There are no bitwise operations. `std.bits` has those, for an `Int`.

**Important:** don't build cryptography on `BigInt`. Its timing depends on the numbers, which
can leak a key. Use `std.crypto`.

## Numbers from a database

A Postgres `NUMERIC` or MySQL `DECIMAL` column arrives as a `Decimal`:

```pith
import std.db.postgres as db
import std.decimal as decimal

handle := db.open("postgres://me:pw@127.0.0.1:5432/app")!
mut balance := decimal.zero()
for row in handle.query("select amount from ledger", [])!:
    balance = decimal.add(balance, row.decimal("amount"))
print(decimal.to_string(balance))
```

To write one back, bind its text: `[decimal.to_string(amount)]`.

`row.float("amount")` works on these columns too, and rounds. Don't use it for money.

A numeric column can also hold `NaN` or infinity in Postgres. Those arrive as text, and never
as a zero. `float4` and `float8` columns arrive as a `Float`.

## Related reading

- [Values and functions](book/values.md): numbers and strings from the start.
- [Arrays of a fixed length](arrays.md): a row of numbers without a list.
- [Databases](db.md): reading rows, and transactions.
- `examples/money.pith`: the same bill, in `Float` and in `Decimal`.
- `examples/overflow_wrapping.pith`: a hash, a random number generator, and checking a sum
  before it overflows.
