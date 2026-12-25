# Databases

`std.db` runs SQL against Postgres or MySQL. You open a database from a URL and
write the queries, and it takes care of connections, parameters and reading
values.

It isn't an ORM, and nothing generates SQL for you.

## Run a query

```pith
import std.db.postgres as db
import std.sql as sql

fn main() -> Int!:
    handle := db.open("postgres://me:pw@127.0.0.1:5432/app")!
    for row in handle.query("select id, name from users where id = $1", ["7"])!:
        id := row.int("id")
        name := row.text("name")
        print("{id} {name}")
    handle.close()
    return 0
```

For MySQL, import `std.db.mysql` as `db`. Everything else on this page is the
same, apart from how you write parameters. A program can use one of the two.

Open the database once, when your program starts, and share the handle. Any
number of tasks can use it.

**Note:** `open` checks the URL and doesn't connect. A wrong password or a
server that's down shows up at the first query.

## Write the URL

```
postgres://user:password@host:port/dbname?pool=8
mysql://user:password@host:port/dbname
```

| Part | Default |
| --- | --- |
| `user`, `password` | Empty |
| `port` | 5432 for Postgres, 3306 for MySQL |
| `pool` | 8, the most connections open at once |

`postgresql://` works too. Put an IPv6 address in brackets, such as
`[::1]:5432`.

**Note:** the password is used exactly as you write it. Don't percent-encode it,
and don't use one with a `/` in it.

Keep the URL out of your source. When you log it, use `redact_url` from
`std.db`, which replaces everything up to the last `@` with `***@` so passwords
containing `/`, `?`, `#` or `@` do not leak. `parse_url` gives you the parts.

### Use an encrypted connection

**Important:** `std.db` doesn't encrypt. Your queries, and what comes back,
cross the network as plain text, so use it on the same machine or a network you
trust.

A URL that asks for TLS, with `sslmode=require` for example, is refused:

```
db: url requests TLS via sslmode=require, which std.db.open does not support; use connect_tls instead
```

For TLS, use the driver directly. `std.postgres.connect_tls` and
`std.mysql.connect_tls` take a [TLS config](tls.md) and a server name.

## Pass values as parameters

Never build SQL by joining strings with a value in them. Put a placeholder in
the SQL, and pass the value in the list:

```pith
# postgres
handle.query("select name from users where id = $1", ["7"])!

# mysql
handle.query("select name from users where id = ?", ["7"])!
```

Every parameter is a `String`, whatever the column's type. There's no way to
pass a null. Write `null` in the SQL when you need one.

## Read the rows

`query` gives you a list of rows, all in memory. For one row or none, `first` in
`std.db` saves you the check:

```pith
import std.db as dbc

rows := handle.query("select name from users where id = $1", ["7"])!
if let user = dbc.first(rows):
    print(user.text("name"))
else:
    print("no such user")
```

Read a column by name, as the type you want:

| Call | What you get | For a null, or a name that isn't there |
| --- | --- | --- |
| `row.int(name)` | `Int` | `0` |
| `row.text(name)` | `String` | `""` |
| `row.bool(name)` | `Bool` | `false` |
| `row.float(name)` | `Float` | `0.0` |
| `row.decimal(name)` | `Decimal`, exact | Zero |
| `row.blob(name)` | `Bytes` | Empty |

**Important:** there's no error for a column you misspelled or a type that
doesn't fit. You get the zero value. When something reads as empty, check the
name first.

Where a null matters, use the `opt_` version, which gives you `none`:

```pith
if let score = row.opt_float("score"):
    print("{score}")
else:
    print("no score")
```

There's `opt_int`, `opt_float`, `opt_decimal`, `opt_text` and `opt_bool`. Each
of these calls also has an `_at` version that takes the column's position, such
as `row.int_at(0)`.

To turn rows into structs, pass a function to `sql.scan(rows, f)`, or
`sql.scan_one(rows, f)` for the first.

### Money and other exact numbers

Read a `NUMERIC` or `DECIMAL` column with `row.decimal`:

```pith
import std.decimal as decimal

mut balance := decimal.zero()
for row in handle.query("select amount from ledger", [])!:
    balance = decimal.add(balance, row.decimal("amount"))
print(decimal.to_string(balance))
```

**Important:** never read one with `row.float`. A balance of
`12345678901234567.89` comes back as `12345678901234568`, and nothing tells you.

To write one, pass its text, which is exact:

```pith
handle.exec("insert into ledger (amount) values ($1)", [decimal.to_string(amount)])!
```

Postgres can hold `NaN` and `Infinity` in a numeric column. Those arrive as
text.

[Numbers](numbers.md) covers rounding, and when to use each type.

## Change data

`exec` runs an insert, update, delete or anything else that doesn't return rows:

```pith
result := handle.exec("insert into users (name) values (?)", ["ada"])!
print("{result.rows_affected} rows, id {result.last_insert_id}")
```

**Note:** `last_insert_id` works on MySQL. On Postgres it's always 0. Add
`returning id` to the insert, run it with `query`, and read the row.

## Change several things together

A transaction makes a group of statements all happen, or none of them. Start one
with `begin`, and run the statements on what it gives you:

```pith
fn transfer(handle: db.Db, src: String, dst: String, cents: String) -> Bool!:
    t := handle.begin()!
    errdefer t.rollback()

    t.exec("update accounts set balance = balance - $1 where id = $2", [cents, src])!
    t.exec("update accounts set balance = balance + $1 where id = $2", [cents, dst])!
    t.commit()!
    return true
```

`errdefer` runs only if the function fails, so any `!` that fails undoes the
lot. Put it right after `begin`.

**Important:** don't use a plain `defer` for the rollback, and don't run a
statement on `handle` in the middle. The first runs even when all went well. The
second uses another connection, outside the transaction.

`t.query` works too. After a statement fails, the transaction is finished: every
later call on it fails, `commit` included, with
`the pinned connection is broken`.

If you forget to end a transaction, dropping it closes its connection and the
server rolls it back. You lose a connection that could've been reused, so end it
yourself.

[defer](defer.md) covers `errdefer`.

## Run one query many times

`prepare` has the server parse a query once. Then you run it with different
values:

```pith
stmt := handle.prepare("select name from users where id = $1")!
defer stmt.close()
for id in ["1", "2", "3"]:
    for row in stmt.query([id])!:
        print(row.text("name"))
```

It keeps a connection to itself until you close it, so don't hold on to one you
aren't using. For everything else, plain `query` and `exec` are as safe and
simpler.

Use a transaction or a prepared statement from one task at a time.

## Connections

Each `query` and `exec` borrows a connection and gives it back. They're opened
when they're needed and kept for next time.

When all of them are busy, the next query waits for one, and fails if none comes
free in 30 seconds. If your tasks spend their time waiting, raise `pool` in the
URL.

**Important:** the queries themselves have no timeout. A server that stops answering holds
your query, and a connection, for as long as it likes. Set a limit on the
server, such as `statement_timeout` in Postgres.

`handle.close()` closes the idle connections, and queries after that fail. A
handle you never close lets go of its connections when the last copy goes away.

## See what it's doing

Every `query` and `exec` is counted, with nothing to set up. `db_queries_total`
has the driver, the operation and whether it worked, and `db_query_duration_ms`
has the time. In a `std.web` app, both are at [`/metrics`](web.md#metrics). Each
call also opens a trace span.

## Go under the hood

`std.postgres` and `std.mysql` are the drivers underneath. Use one when you need
TLS, or want to manage connections yourself.

For Redis there's `std.redis`, with its own client and pool.
`examples/redis_client.pith` shows it.

## Related reading

- [Numbers](numbers.md): exact decimals, and why money isn't a `Float`.
- [defer](defer.md): `errdefer`, and cleanup that runs on every path.
- [TLS](tls.md): building the config that `connect_tls` takes.
- [How the database drivers work](internals/db.md): pools, pinned connections
  and wire checks, for people working on Pith.
