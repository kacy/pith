# JSON

`std.json` encodes and decodes JSON in two ways: typed codecs that map directly onto
Pith structs and enums, and a task-local DOM pool for untyped or dynamic documents.

The parser passes all 340 cases of the JSONTestSuite conformance suite (RFC 8259).

## Decode and encode structs

Use `json.decode_text[T]` for a `String`, `json.decode[T]` for UTF-8 `Bytes`, or
`json.decode_file[T]` for a path on disk. Use `json.encode_value` to serialize a value
back to JSON text.

```pith
import std.json as json

struct Server:
    pub host: String
    pub port: Int = 8080
    pub tls: Bool = false

struct Config:
    pub name: String
    pub region: String?
    pub server: Server

fn main() -> Int!:
    raw := "\{\"name\":\"shop\",\"server\":\{\"host\":\"0.0.0.0\",\"tls\":true\}\}"
    cfg := json.decode_text[Config](raw) catch why:
        print(why.message)
        return 1
    print("{cfg.name} on {cfg.server.host}:{cfg.server.port}")
    print(json.encode_value(cfg)!)
    return 0
```

```
shop on 0.0.0.0:8080
{"name":"shop","region":null,"server":{"host":"0.0.0.0","port":8080,"tls":true}}
```

Decode functions:

| Call | Reads from |
| --- | --- |
| `json.decode[T](bytes)` | UTF-8 `Bytes` |
| `json.decode_text[T](text)` | A `String` |
| `json.decode_file[T](path)` | A file on disk |
| `json.decode_object[T](handle)` | A DOM handle from `json.parse` / `json.parse_bytes` |
| `json.decode_path[T](handle, "a.b")`, `decode_text_path`, `decode_file_path` | A nested object along a dotted path |

In HTTP handlers, `web.parse[T](req)` decodes the request body with the same codec rules
([Web servers](web.md#read-a-json-body)).

## Supported types

| Pith type | JSON representation |
| --- | --- |
| `Int`, sized ints (`Int8`..`UInt64`, `UInt`) | Integer in range (`1.5` or overflow fails decode) |
| `Float` | Any JSON number (`3`, `-2.5e-3`); `NaN` and `Infinity` fail decode and encode as `null` |
| `String`, `Bool` | JSON string or boolean |
| `T?` | `T` or `null` (missing key decodes as `none`) |
| Field with default (`= val`) | Value, or default when missing or `null` |
| `struct` | JSON object |
| Unit or payload-carrying `enum` | Tagged string or object (see below) |
| `List[T]` / `List[T?]` | JSON array (top-level or nested) |
| `Map[String, T]` / `Map[String, T?]` | JSON object with string keys (top-level or nested; keys are sorted on encode) |

Unannotated private fields, `weak` fields, guarded fields, `Map` with non-`String` keys,
`Set`, tuples, `Array[T, N]`, `SecretBytes`, and nested optionals (`T??`) are refused at
compile time unless skipped with `@json(skip)`.

Decode errors include the path where decoding failed, such as
`items[1]: missing string field: sku` or `expected int element: scores.bob`.

## Struct and field attributes

Attach `@json(...)` to structs and fields to control wire names, empty values, skipped
fields, and strict key checking:

| Attribute | Target | Effect |
| --- | --- | --- |
| `@json(deny_unknown)` | `struct` | Reject unexpected keys during decode instead of ignoring them |
| `@json(rename = "wire_name")` | field | Read and write the field under `"wire_name"` |
| `@json(omit_empty)` | field | Omit `none`, empty `String`, empty `List`, or empty `Map` on encode |
| `@json(skip)` | field | Exclude the field from both encode and decode |

```pith
import std.bytes as bytes
import std.crypto.secret as secret
import std.json as json

@json(deny_unknown)
struct User:
    @json(rename = "user_id")
    pub id: Int
    @json(rename = "display-name")
    pub name: String
    @json(omit_empty)
    pub bio: String = ""
    @json(omit_empty)
    pub tags: List[String] = []
    @json(skip)
    token: secret.SecretBytes? = none
    @json(skip)
    pub cached_score: Int = 0

fn main() -> Int!:
    tok := secret.from_bytes(bytes.from_string_utf8("never-serialized"))!
    user := User(id: 7, name: "ada", token: tok, cached_score: 99)
    wire := json.encode_value(user)!
    print(wire)
    decoded := json.decode_text[User](wire) catch why:
        fail why.message
    assert(decoded.id == 7 and decoded.cached_score == 0)
    return 0
```

```
{"user_id":7,"display-name":"ada"}
```

Rules enforced by the compiler:

- Wire names must be non-empty and free of ASCII control characters, and two fields on
  the same struct cannot resolve to the same wire name.
- When decoding a struct that has `@json(skip)` fields, each skipped field must have a
  default value or an optional type. Encode-only structs may skip required fields.
- Private fields, `SecretBytes` fields, and guarded fields are allowed when marked
  `@json(skip)`.
- Under `@json(deny_unknown)`, both unknown keys and renamed fields sent under their
  original Pith name fail decode, as do skipped fields passed on the wire.

## Payload-carrying enums

Enums encode and decode in three tagging styles. Any variant can also carry
`@json(rename = "wire_name")` to override its tag string.

### External tagging (default)

Unit variants encode as a string. Single-payload variants encode as a one-key object.
Multi-payload variants encode as a one-key object holding an array:

```pith
import std.json as json

@derive(Eq)
enum Event:
    Ping
    @json(rename = "msg")
    Message(String)
    Move(Int, Int)

fn main() -> Int!:
    print(json.encode_value(Event.Ping)!)
    print(json.encode_value(Event.Message("hi"))!)
    print(json.encode_value(Event.Move(3, 4))!)
    decoded := json.decode_text[Event]("\{\"msg\":\"hi\"\}") catch why:
        fail why.message
    assert(decoded == Event.Message("hi"))
    return 0
```

```
"Ping"
{"msg":"hi"}
{"Move":[3,4]}
```

### Adjacent tagging (`@json(tag = "...", content = "...")`)

Every variant encodes as an object with a tag field, plus a content field for payload
variants:

```pith
import std.json as json

@derive(Eq)
@json(tag = "type", content = "data")
enum Packet:
    @json(rename = "quit")
    Quit
    Text(String)
    Pair(Int, String)

fn main() -> Int!:
    print(json.encode_value(Packet.Quit)!)
    print(json.encode_value(Packet.Text("ok"))!)
    print(json.encode_value(Packet.Pair(1, "a"))!)
    return 0
```

```
{"type":"quit"}
{"type":"Text","data":"ok"}
{"type":"Pair","data":[1,"a"]}
```

### Internal tagging (`@json(tag = "...")`)

The tag field sits inside the same object as the variant's payload fields. Payload
variants must carry a single struct (unit variants are also allowed), and the payload
struct cannot define a wire field with the same name as `tag`:

```pith
import std.json as json

@json(deny_unknown)
struct Click:
    @json(rename = "pos_x")
    pub x: Int
    pub y: Int

@json(tag = "kind")
enum Action:
    @json(rename = "idle")
    Idle
    Click(Click)

fn main() -> Int!:
    wire := json.encode_value(Action.Click(Click(10, 20)))!
    print(wire)
    return 0
```

```
{"kind":"Click","pos_x":10,"y":20}
```

When a payload struct carries `@json(deny_unknown)`, internal tagging accepts the enum's
tag key on that outer object while still rejecting unexpected keys on both the outer
object and nested structs.

## Dynamic JSON and scopes

When the JSON shape is not known at compile time, parse into the task-local node pool and
read or build values by handle:

```pith
import std.json as json

fn main():
    scope := json.open_scope()
    defer json.close_scope(scope)

    root := json.parse("\{\"name\":\"pith\",\"ports\":[80,443]\}")
    print(json.object_get_string(root, "name"))

    ports := json.object_get(root, "ports")
    for i in 0..json.array_len(ports):
        print("{json.get_int(json.array_get(ports, i))}")
```

```
pith
80
443
```

Always pair `json.open_scope()` with `defer json.close_scope(scope)` in long-running
tasks (`pith lint` checks for unclosed scopes with `E307`). Copy strings and numbers out
before the scope closes; handles become `invalid` once their scope closes. HTTP handlers
reset the pool after each request automatically.

To build JSON dynamically, call `json.make_object()`, `json.object_set(...)`,
`json.make_array()`, `json.array_push(...)`, and `json.encode(handle)`.

For flat JSON objects with only scalar values (`String`, `Int`, `Float`, `Bool`),
`json.scan_object_scalars_bytes(data)` and `json.decode_scalars_bytes(data)` scan fields
without populating the DOM pool.

## Limits and safety

- Decode nesting is capped at 128 levels (including recursive enums and containers).
- Encode nesting is capped at 256 levels, failing cleanly on cyclic struct graphs.
- `json.decode` and `json.parse_bytes` reject invalid UTF-8, trailing garbage, duplicate
  keys inside externally tagged enums, and non-finite floats.
- `SecretBytes` fields cannot be encoded unless explicitly skipped with `@json(skip)`.

## Related reading

- [Structural equality, derives, and attributes](derives.md): `@derive(...)` and `@debug(redact)`.
- [Web servers](web.md): `web.parse[T](req)` and JSON responses.
- [YAML](yaml.md) and [XML](xml.md): sibling format modules.
