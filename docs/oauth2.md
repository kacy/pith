# OAuth 2.0 and OpenID Connect

`std.crypto.oauth2` implements client-side OAuth 2.0 (RFC 6749, RFC 7636 PKCE,
RFC 7523 JWT Bearer assertions, RFC 7009 token revocation) and OpenID Connect
1.0 (Discovery and ID Token verification) on top of `std.crypto.jwt`,
`std.crypto.jwks` (see [docs/auth.md](auth.md)), `std.crypto.random`,
`std.crypto.subtle`, and `std.net.http`.

- `examples/oauth2_pkce_oidc.pith` runs a full local OIDC provider and client
  through Discovery, Authorization Code + PKCE (S256), ID Token verification,
  refresh-token rotation, and revocation.
- `examples/oauth2_service_account.pith` demonstrates RFC 7523 RS256 JWT Bearer
  service accounts, Client Credentials, and a caching `TokenSource`.

## Authorization Code + PKCE (S256)

Every browser or native login flow uses PKCE S256 and a random `state` token by
default. Plain PKCE downgrade is never offered, and `authorization_url_with`
validates `pkce.challenge` as canonical 43-character base64url (and matches it
against `pkce.verifier` when provided) while refusing reserved parameter
overrides in both `extra` and any pre-existing query on `cfg.auth_url`.

```pith
import std.crypto.oauth2 as oauth2

cfg := oauth2.config("my-client", "https://idp.example.com/token").with_auth_url("https://idp.example.com/authorize").with_redirect_url("https://app.example.com/callback").with_scopes(["openid", "profile", "email"])

pkce := oauth2.generate_pkce()!
state := oauth2.generate_state()!
nonce := oauth2.generate_nonce()!

extra: Map[String, String] := {"prompt": "consent"}
login_url := oauth2.authorization_url_with(cfg, state, pkce, nonce, extra)!
```

When the identity provider redirects back to your callback with `code` and
`returned_state`, verify `state` in constant time before exchanging the code
with the original `pkce.verifier`:

```pith
import std.crypto.oauth2 as oauth2

fn handle_callback(cfg: oauth2.Config, expected_state: String, returned_state: String, code: String, pkce: oauth2.Pkce) -> oauth2.Token!:
    if not oauth2.verify_state(expected_state, returned_state):
        fail "oauth2 state mismatch"
    return oauth2.exchange_code(cfg, code, pkce.verifier)!
```

For legacy confidential servers that do not support PKCE,
`oauth2.exchange_code_without_pkce(cfg, code)` is an explicit opt-out and
requires a non-empty `client_secret`.

## OIDC Discovery and ID Token verification

`discover` fetches `<issuer>/.well-known/openid-configuration`, checks that the
document's `issuer` matches the requested issuer verbatim (OIDC Discovery 1.0
section 4.3), and validates every advertised endpoint URL. Run `discover` and
build `meta.jwks_cache()` once at startup and share the cache across logins so
key sets stay cached instead of creating a new cache per request:

```pith
import std.crypto.jwks as jwks
import std.crypto.jwt as jwt
import std.crypto.oauth2 as oauth2

fn verify_login(issuer: String, keys: jwks.Cache, client_id: String, id_token: String, expected_nonce: String) -> jwt.Verified!:
    opts := oauth2.id_token_options(issuer, client_id, expected_nonce)
    return oauth2.verify_id_token_cached(keys, id_token, opts)!
```

`verify_id_token` and `verify_id_token_cached` verify:

- The asymmetric signature and algorithm pinning via `std.crypto.jwks` and
  `std.crypto.jwt` (`alg: none` and symmetric JWK keys are refused).
- `iss`, `aud` (requiring all array elements to be non-empty strings), required
  `exp`, required non-negative `iat`, and non-empty control-free `sub`.
- Multi-audience `azp`: if `aud` contains more than one audience, `azp` must be
  present and equal `client_id`; whenever `azp` is present, it must equal
  `client_id`.
- `nonce` in constant time via `std.crypto.subtle.equal` when expected.
- `auth_time` against `max_age` whenever `.with_max_age(seconds)` is called,
  including `max_age = 0` for mandatory immediate re-authentication.

## Service accounts and caching `TokenSource`

For machine-to-machine APIs and cloud SDKs (such as Google Cloud service
accounts using RFC 7523 RS256 assertions), wrap credentials in a `TokenSource`.
`TokenSource` holds only immutable value fields so it can be shared directly
across `spawn` tasks:

- Hot cache hits are served lock-free from a generation-checked threadlocal
  entry with a pre-formatted `Authorization` header.
- Concurrent refreshes on the same handle are coalesced (singleflight) outside
  the mutex, preventing stampedes and ensuring single-use rotating refresh
  tokens are never replayed concurrently.
- `jwt_bearer_*_source` embeds `scopes` inside the signed JWT `scope` claim
  (Google Cloud service-account convention); use `exchange_jwt_bearer` directly
  when a provider requires a form-body `scope` parameter.
- `with_*` builders on `TokenSource` return views referencing the same
  underlying handle. Call `source.invalidate()` to force a fresh fetch (e.g.
  after a `401`), and `source.close()` to release cached tokens and signing
  keys permanently across all views sharing that handle.

```pith
import std.crypto.oauth2 as oauth2

fn make_sources(pkcs8_key: Bytes) -> List[oauth2.TokenSource]:
    cc_cfg := oauth2.config("svc-client", "https://idp.example.com/token").with_secret("svc-secret").with_scopes(["read:metrics"])
    cc := oauth2.client_credentials_source(cc_cfg)

    gcp := oauth2.jwt_bearer_rs256_source(
        "https://oauth2.googleapis.com/token",
        "worker@my-proj.iam.gserviceaccount.com",
        "worker@my-proj.iam.gserviceaccount.com",
        "https://oauth2.googleapis.com/token",
        ["https://www.googleapis.com/auth/cloud-platform"],
        pkcs8_key
    )
    return [cc, gcp]
```

## Refresh tokens and revocation

- `oauth2.refresh_token(cfg, rt)` exchanges a refresh token and preserves `rt`
  on the returned `Token` when the server omits a rotated replacement (RFC 6749
  section 6). Leave `cfg.scopes` empty on refresh to retain the originally
  granted scopes.
- `oauth2.revoke_token(revocation_url, cfg, token, "refresh_token")` revokes a
  token per RFC 7009 (accepting HTTP 200 and 204).

## Security defaults

- **Transport & SSRF defense**: All endpoints (`auth_url`, `token_url`,
  `redirect_url`, `issuer`, `revocation_url`, and discovered OIDC metadata URLs)
  require printable ASCII URLs with `https://`, no userinfo, no fragments, no
  backslashes, and valid ports. Plain `http://` is permitted only for strict
  canonical loopback hosts (`localhost`, `127.0.0.0/8` without leading zeros,
  `::1`). A remote `https://` OIDC issuer may never advertise `http://`,
  loopback, `*.localhost`, unspecified (`0.0.0.0`, `::`), link-local / IMDS
  (`169.254.0.0/16`, `fe80::/10`), IPv4-mapped IPv6 local addresses, or
  ambiguous octal/hex/shorthand numeric IP literals. Note that URL validation
  cannot stop DNS rebinding on attacker-controlled public domains; pin trusted
  issuer URLs or enforce egress IP controls in multi-tenant environments.
- **No redirects**: Every HTTP request to a token, discovery, or revocation
  endpoint disables redirects and fails on `3xx` responses so client secrets,
  authorization codes, and assertions never leak across hosts.
- **Bounded responses and visible-ASCII tokens**: Timeouts (10s default),
  response size caps (256 KiB default, 4 MiB ceiling), visible-ASCII token
  checks (blocking spaces, commas, control chars, and non-ASCII bytes in
  `Authorization` headers), and sanitized ASCII RFC 6749 error messages are
  enforced on every call.
- **Client authentication**: `AUTH_STYLE_BASIC` (default) URL-encodes
  `client_id` and `client_secret` before Base64 encoding per RFC 6749 section
  2.3.1. Use `.with_auth_style(oauth2.AUTH_STYLE_PARAMS)` for providers that
  require form-body client credentials.
