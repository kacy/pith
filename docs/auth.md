# Passwords and tokens

This page covers storing passwords and checking JSON Web Tokens (JWTs).

Which one you need depends on who's signing in:

| You have | Use |
| --- | --- |
| People signing in through a browser | A password here, and a [session](web.md#sign-people-in) to remember them |
| An API of your own, with its own clients | A password or key, then a [token you sign](#issue-a-token) |
| Tokens from an identity provider | [`std.crypto.jwks`](#check-tokens-from-an-identity-provider) |
| "Sign in with..." | [OAuth 2.0 and OpenID Connect](oauth2.md) |

**Note:** for browsers, prefer a session. You can end one whenever you like. A
token stays good until it expires.

## Store a password

`password.hash` gives you a string to put in your database, and
`password.verify` checks an attempt against it:

```pith
import std.crypto.password as password

fn main() -> Int!:
    stored := password.hash("correct horse battery staple")!
    print("{stored.len()} characters")
    print("{password.verify("correct horse battery staple", stored)}")
    print("{password.verify("something else", stored)}")
    return 0
```

```
97 characters
true
false
```

The string holds everything `verify` needs, so one column is enough:

```
$argon2id$v=19$m=19456,t=2,p=1$VisbROaV41xJYXaRI8j5sA$eBP7uW83uVhbq2cWeJELgqWBsZKFJ3uS8BbTME2PyeM
```

Every call makes its own random salt. Hash the same password twice and you get
two different strings.

`verify` returns `false` for a stored value it can't read. There's no error for
you to mistake for a match.

**Important:** hashing is slow on purpose. Put a [rate
limiter](web.md#slow-down-password-guessing) in front of your login, so nobody
can guess at full speed or keep your CPU busy.

### Change the cost

The defaults are OWASP's for Argon2id: 19 MiB of memory, 2 passes, 1 lane, a 16
byte salt and a 32 byte tag. One hash takes around 30 ms on a modest core.

To make it harder, build your own parameters:

```pith
strict := password.params(65536, 3, 1)   # memory in kib, passes, lanes
stored := password.hash_with(secret, strict)!
```

| Setting | Allowed |
| --- | --- |
| Memory | 8 KiB per lane, up to 1 GiB |
| Passes | 1 to 1024 |
| Lanes | 1 to 64 |
| Salt, with `params_with_lengths` | 8 to 1024 bytes |
| Tag, with `params_with_lengths` | 16 to 1024 bytes |
| Password | Up to 4096 bytes |

More lanes make it slower and nothing else, because one thread does all the
work.

**Important:** `verify` won't check a hash that costs more than 152 MiB, 16
passes or 4 lanes. That stops a planted hash from tying up your server. Stay
under those, or nobody can sign in.

### Raise the cost later

A stored hash remembers its own parameters, so the old ones keep working.
Replace each one when its owner signs in, because that's the only time you have
the password:

```pith
wanted := password.params(65536, 3, 1)

if password.verify(attempt, stored):
    if password.needs_rehash(stored, wanted):
        stored = password.hash_with(attempt, wanted)!
        save(user, stored)
```

## Issue a token

A JWT is a small signed document. Say what's in it, then sign it:

```pith
import std.bytes as bytes
import std.crypto.jwt as jwt

fn main() -> Int!:
    secret := bytes.from_string_utf8(env("TOKEN_SECRET"))
    token := (jwt.claims()
        .issuer("chat")
        .audience("web")
        .subject("u-1024")
        .claim("role", "admin")
        .expires_in(3600)
        .sign_hs256(secret)!)

    expected := jwt.with_audience(jwt.with_issuer(jwt.default_options(), "chat"), "web")
    session := jwt.verify_hs256(token, secret, expected)!
    print("{session.subject()} is {session.claim("role")}")
    return 0
```

```
u-1024 is admin
```

`expires_in` counts in seconds from now. It also stamps the time the token was
issued.

Three things to get right:

- **Always set `expires_in`.** Without it, or with 0 or less, the token has no
  expiry and is good forever.
- **Use a long random secret**, at least 32 bytes, from the environment. Nothing
  checks its length, and anyone who guesses it can sign tokens as you.
- **Start each token from a fresh `jwt.claims()`.** `claim` and `claim_int` add
  to the value you call them on, so a claim added to a shared one shows up in
  every token made from it.

A token is signed, and it isn't encrypted. Whoever holds it can read it.

Your own claims go in with `claim(name, value)` and `claim_int(name, value)`.
The names JWT reserves, such as `iss` and `exp`, are refused there. Read them
back with the same two names on what `verify` returns: a missing one is `""` or
`0`. For the whole set, `json.decode_text[T](session.claims)` fills in a struct.

If the claims come from somewhere else as JSON, sign the text with
`jwt.sign_hs256(text, secret)`.

### Pick an algorithm

| Algorithm | Use it when | Key to sign | Key to verify |
| --- | --- | --- | --- |
| HS256, HS384, HS512 | One service issues and checks | The shared secret | The same secret |
| EdDSA | Others check, and can't forge | PKCS#8 private key | The raw 32 byte public key |
| PS256 | The same, with RSA | PKCS#8 private key | PKCS#1 `RSAPublicKey` DER |
| RS256 | The other side asks for it | PKCS#8 private key | PKCS#1 `RSAPublicKey` DER |
| ES256 | The other side uses P-256 | PKCS#8 private key | The uncompressed point: `0x04`, x, y |

Each has a `sign_` and a `verify_` function, such as `sign_eddsa` and
`verify_eddsa`.

Read a private key from a `BEGIN PRIVATE KEY` file with
`encoding.pem_decode(text)!.body`. If yours says `BEGIN RSA PRIVATE KEY`,
convert it first with `openssl pkcs8 -topk8`. For an RSA public key from a
certificate, use the `subject_public_key` that `std.crypto.x509` gives you.

## Check a token

Say what you expect, and verify against it:

```pith
expected := jwt.with_audience(jwt.with_issuer(jwt.default_options(), "chat"), "web")
session := jwt.verify_hs256(token, secret, expected) catch:
    return http.unauthorized_response()
```

By default, it checks the expiry and the other times, with a minute of leeway
for clocks that disagree.

**Important:** the defaults don't check who issued the token or who it's for,
and they accept one with no expiry. Name what you expect:

| Option | What it does |
| --- | --- |
| `with_issuer(options, name)` | Requires this `iss` |
| `with_audience(options, name)` | Requires this in `aud` |
| `with_subject(options, name)` | Requires this `sub` |
| `requiring_exp(options)` | Refuses a token with no expiry |
| `with_leeway(options, seconds)` | Changes the 60 seconds of leeway |
| `at_time(options, seconds)` | Checks against a fixed time, for tests |
| `without_time_checks(options)` | Skips the times. For test vectors only |

A failure says what was wrong, such as `token expired` or
`token audience does not match`. Log that, and tell the caller only that it's a
401.

### Attacks it stops for you

**A token that picks its own algorithm.** `verify_rs256` checks RS256 and
nothing else. A forger who re-signs a token as HS256, with your public key as
the secret, is refused before the signature is looked at:

```
token is signed with HS256, expected RS256
```

**A token that isn't signed.** `alg: none` is refused however it's spelled, and
there's no option to allow it.

A token with a `crit` header is refused too. Tokens can be up to 8192 bytes,
with up to 64 claims.

## Check tokens from an identity provider

A provider publishes its public keys at a URL and changes them when it likes.
`std.crypto.jwks` fetches them and picks the right one:

```pith
import std.crypto.jwks as jwks

keys := jwks.cache("https://issuer.example.com/.well-known/jwks.json")
expected := jwt.with_issuer(jwt.default_options(), "https://issuer.example.com")
session := keys.verify(token, expected)!
```

Make one cache at startup and share it. It fetches the keys when they're first
needed, and again when they're an hour old.

**Important:** name the issuer, and your own audience with `with_audience`.
Without that, a token the provider made for another app works on yours.

| Setting | Default | What it sets |
| --- | --- | --- |
| `.ttl(seconds)` | 3600 | How long fetched keys are used |
| `.refresh_cooldown(seconds)` | 60 | The shortest gap between early fetches |
| `.timeout_ms(ms)` | 5000 | How long a fetch may take |
| `.max_bytes(n)` | 262144 (256 KiB) | The biggest key set |

When a token names a key you don't have, the provider has probably changed its
keys, so the cache fetches again. The cooldown keeps made-up key names from
turning into a flood of requests. To fetch right now, call `keys.refresh()`.

The URL has to be `https`. Whoever controls those keys can sign tokens you'll
accept. `http` works only for this machine, such as a sidecar on `127.0.0.1`.

If you already have the document, skip the cache:

```pith
set := jwks.parse(document)!
session := set.verify(token, expected)!
```

`set.keys` has each key's `kid`, algorithm and material, in the form
`jwt.verify_*` takes.

### Which keys are used

The key decides the algorithm, and the token doesn't. An RSA key checks RS256,
or PS256 if it says so. A P-256 key checks ES256, and an Ed25519 key checks
EdDSA.

A key set can hold up to 32 keys. Ones for encryption, and kinds Pith doesn't
support, are skipped. If nothing's left, the parse fails.

The whole set is refused if it has a shared secret in it (`kty: oct`), a key
with no `kty`, or a key that claims an algorithm its type can't do.

A token with no `kid` is tried against every key.

## Examples to run

| File | What it shows |
| --- | --- |
| `examples/auth.pith` | A password, a token, and what gets turned away |
| `examples/web_auth.pith` | A login that issues tokens, and a guard that checks them |
| `examples/web_login.pith` | A browser login with a session |
| `examples/jwks_verify.pith` | Tokens from an issuer, and the forgeries |

## Related reading

- [Web apps](web.md#sign-people-in): sessions, sign-in and CSRF protection.
- [OAuth 2.0 and OpenID Connect](oauth2.md): signing in through another service.
- [How the auth modules work](internals/auth.md): the reasons for the defaults
  and the interoperability tests, for people working on Pith.
