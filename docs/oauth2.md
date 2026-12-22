# OAuth 2.0 and OpenID Connect

`std.crypto.oauth2` is the client side of OAuth 2.0 and OpenID Connect. Use it
to let people sign in through another service, or to get tokens for calling an
API.

It doesn't run an identity provider.

## Sign someone in

You send the browser to the provider, and the provider sends it back with a code
that you trade for tokens. This is a whole app that does it:

```pith
import std.bytes as bytes
import std.crypto.jwks as jwks
import std.crypto.oauth2 as oauth2
import std.net.http as http
import std.web as web
import std.web.auth as auth
import std.web.session as session

struct Site:
    store: session.Store
    door: auth.Guard
    provider: oauth2.Discovery
    keys: jwks.Cache

fn client_config(site: Site) -> oauth2.Config:
    return site.provider.config("my-client", env("CLIENT_SECRET"), "https://app.example.com/callback", ["openid", "email"])

# send the browser to the provider
fn login_url(site: Site, req: web.Request) -> String!:
    pkce := oauth2.generate_pkce()!
    state := oauth2.generate_state()!
    nonce := oauth2.generate_nonce()!
    site.store.set_provisional(req, "oauth.verifier", pkce.verifier)
    site.store.set_provisional(req, "oauth.state", state)
    site.store.set_provisional(req, "oauth.nonce", nonce)
    return oauth2.authorization_url_with(client_config(site), state, pkce, nonce, {"prompt": "consent"})!

fn login(site: Site, req: web.Request) -> http.HttpResponse:
    url := login_url(site, req) catch:
        return http.server_error_response()
    return http.response(303).header("Location", url)

# trade the code for tokens, and find out who it is
fn finish_login(site: Site, req: web.Request) -> String!:
    if not oauth2.verify_state(site.store.get(req, "oauth.state"), req.query("state")):
        fail "the state does not match"
    tokens := oauth2.exchange_code(client_config(site), req.query("code"), site.store.get(req, "oauth.verifier"))!
    expected := oauth2.id_token_options(site.provider.issuer, "my-client", site.store.get(req, "oauth.nonce"))
    person := oauth2.verify_id_token_cached(site.keys, tokens.id_token, expected)!
    return person.subject()

fn callback(site: Site, req: web.Request) -> http.HttpResponse:
    subject := finish_login(site, req) catch:
        return http.unauthorized_response()
    if not site.door.sign_in(req, subject):
        return http.text(503, "try again shortly")
    return http.response(303).header("Location", "/app/me")

fn main() -> Int!:
    provider := oauth2.discover("https://idp.example.com")!
    store := session.store(bytes.from_string_utf8(env("SESSION_SECRET")))!
    site := Site(store, auth.guard(store), provider, provider.jwks_cache())
    mut app := web.new().use_mw(session.middleware(store))
    app = app.get("/login", fn(req: web.Request) => login(site, req))
    app = app.get("/callback", fn(req: web.Request) => callback(site, req))
    app = app.group("/app", auth.require(site.door))
    app = app.get("/app/me", fn(req: web.Request) => http.text(200, "hello " + req.value("user")))
    app.listen("127.0.0.1", 8080)!
    return 0
```

`discover` fetches the provider's addresses. Do that once, at startup. The keys
are cached, so share that one cache too.

**Note:** `client_config` builds a new config for each call. A config holds a
list, so two handlers can't capture the same one.

### Send them to the provider

`login_url` makes three random values and keeps them in the visitor's
[session](web.md#remember-a-visitor-with-a-session):

| Value | What it proves later |
| --- | --- |
| The verifier | The program trading the code is the one that asked for it |
| The state | This browser started the login |
| The nonce | The ID token was made for this login |

The last argument to `authorization_url_with` adds the provider's own
parameters. It can't replace one that the protocol uses. If you don't need a
nonce or extra parameters, call `authorization_url(cfg, state, pkce)`.

### Handle the callback

**Important:** check the state before anything else. Without it, someone can
sign your visitor in to an account they control.

**Note:** use `verify_state` for this, never `==`. It takes the same time
whatever the values are, and it returns `false` when either one is empty, so a
visitor with no session is refused.

`exchange_code` trades the code for tokens. The one that says who it is comes as
`id_token`, and you can't trust it until it's verified. `verify_id_token_cached`
checks:

- The signature, with the provider's published keys. An unsigned token is
  refused.
- That this provider issued it, for your client. If it names several audiences,
  `azp` has to be your client too.
- That it has a subject and says when it was issued.
- That it hasn't expired, with 60 seconds of leeway.
- The nonce, so an old token can't be used again.

**Important:** if you pass an empty nonce, it isn't checked.

Add `.with_max_age(seconds)` to the options to require a recent sign-in. 0 means
they have to sign in again now. Read other claims with `person.claim("email")`.

### Without discovery

Fill in the addresses yourself:

```pith
cfg := (oauth2.config("my-client", "https://idp.example.com/token")
    .with_secret(env("CLIENT_SECRET"))
    .with_auth_url("https://idp.example.com/authorize")
    .with_redirect_url("https://app.example.com/callback")
    .with_scopes(["openid", "email"]))
```

### Servers without PKCE

The verifier is part of PKCE, which `exchange_code` always uses, with the S256
method. Some old servers don't support it.
`oauth2.exchange_code_without_pkce(cfg, code)` leaves it out, and needs a client
secret.

## Get a token for your own service

For calls between services, make a `TokenSource`. It gets a token, keeps it, and
replaces it before it runs out:

```pith
cfg := (oauth2.config("svc-client", "https://idp.example.com/token")
    .with_secret(env("CLIENT_SECRET"))
    .with_scopes(["read:metrics"]))
source := oauth2.client_credentials_source(cfg)

resp := http.client().with_timeout(5000).send(http.new_request("GET", "https://api.example.com/metrics")!
    .header("Authorization", source.authorization_header()!))!
```

Make it once and share it between your tasks. If ten of them need a new token at
the same moment, only one asks for it.

| Call | What it does |
| --- | --- |
| `source.token()` | The token, fetched if there's none that's still good |
| `source.authorization_header()` | The same, ready to send as `Bearer ...` |
| `source.invalidate()` | Drops the token, so the next call fetches one. Do this after a 401 |
| `source.close()` | Forgets the tokens and keys for good |
| `source.with_leeway(seconds)` | How early to replace a token. The default is 60 |

`with_timeout_ms`, `with_max_response_bytes` and `with_assertion_ttl` change
those settings.

**Note:** the `with_` calls give you another view of the same source. Closing
one closes them all.

There's a source for each way to get a token:

| Source | For |
| --- | --- |
| `client_credentials_source(cfg)` | A client ID and secret |
| `refresh_token_source(cfg, token)` | A person's token that comes with a refresh token |
| `jwt_bearer_rs256_source(...)`, and `es256`, `eddsa` | A service account with a private key |
| `static_token_source(token)` | A token you already have, such as in a test |

### Google Cloud and other service accounts

These sign a short document with a private key and trade it for a token:

```pith
gcp := oauth2.jwt_bearer_rs256_source(
    "https://oauth2.googleapis.com/token",
    "worker@my-proj.iam.gserviceaccount.com",
    "worker@my-proj.iam.gserviceaccount.com",
    "https://oauth2.googleapis.com/token",
    ["https://www.googleapis.com/auth/cloud-platform"],
    pkcs8_key
)
```

The arguments are the token URL, the issuer, the subject, the audience, the
scopes and the key. The scopes go inside the signed document, which is what
Google wants. If your provider wants them in the form, sign one with
`jwt_assertion_rs256` and send it with `exchange_jwt_bearer`.

## Refresh and revoke

`oauth2.refresh_token(cfg, refresh)` gets a new token. Some providers replace
the refresh token each time and some don't, so always save the one on the
result.

Leave the scopes in `cfg` empty when you refresh, and you keep what was granted.

`oauth2.revoke_token(url, cfg, token, "refresh_token")` tells the provider to
cancel a token. With discovery, the URL is `meta.revocation_endpoint`.

## What it refuses

These rules are always on:

- Every URL has to be `https`, with no user name, fragment or backslash in it.
  `http` works only for this machine: `localhost`, `127.0.0.1` and `::1`.
- A provider's discovery document has to name the issuer you asked for. It can't
  point you at `http`, or at a loopback, link-local or oddly written address.
- Redirects are never followed, so a secret or a code can't leak to another
  host.
- Tokens have to be plain visible characters, so one can't add a header to your
  requests.

**Important:** checking a URL can't stop a domain name from being pointed at
your internal network. If you let your users choose the provider, keep a list of
the ones you allow, or limit where the server can connect.

| Setting | Default | Limit |
| --- | --- | --- |
| Timeout, `with_timeout_ms(ms)` | 10000 | |
| Response size, `with_max_response_bytes(n)` | 256 KiB | 4 MiB |
| Life of a signed assertion, `with_assertion_ttl(seconds)` | 3600 | 3600 |

The client ID and secret go in an `Authorization` header. If your provider wants
them in the form, add `.with_auth_style(oauth2.AUTH_STYLE_PARAMS)`.

## Examples to run

`examples/oauth2_pkce_oidc.pith` runs a whole provider in the same process and
signs in to it. `examples/oauth2_service_account.pith` shows both kinds of
service token.

## Related reading

- [Web apps](web.md#sign-people-in): the session and guard used in the callback.
- [Passwords and tokens](auth.md): JWTs, and how a provider's keys are cached.
- [HTTP servers and clients](http_apps.md#make-a-request): calling the API once
  you have a token.
