# TLS

`std.net.tls` encrypts a connection and checks who's on the other end. It speaks
TLS 1.3, and falls back to 1.2 for peers that need it.

You may not need this page. The [HTTP client](http_apps.md#make-a-request)
handles `https` URLs by itself, and [`std.web`](web.md#http2-and-tls) serves
HTTPS if you give it a certificate. Read on for private certificate authorities,
client certificates, or a protocol of your own.

## Connect to a server

```pith
import std.net.tls as tls

fn main() -> Int!:
    conn := tls.dial("example.com", 443)!
    defer conn.close()
    conn.write_all("GET / HTTP/1.0\r\nHost: example.com\r\n\r\n")!
    reply := conn.read_all()!
    print(reply.substring(0, 15))
    return 0
```

```
HTTP/1.1 200 OK
```

`dial` checks the certificate against your system's trusted roots, and checks
that it's for the name you gave.

| Call | What it does |
| --- | --- |
| `read(n)`, `read_bytes(n)` | Up to `n` bytes, as soon as some arrive |
| `read_all()`, `read_all_bytes()` | Everything until the other side closes |
| `write_all(text)`, `write_all_bytes(data)` | Sends all of it |
| `close()` | Says goodbye, then closes |

**Important:** once you're connected, reads and writes have no time limit. Set
one with `tcp.set_read_deadline(conn.socket(), ms)`.

### Trust your own certificate authority

If the server's certificate comes from a private authority, make a config that
trusts it:

```pith
cfg := tls.client_config_with_ca_file("certs/root-ca.pem")!
defer cfg.close()
conn := tls.dial_with_config("10.0.0.5", 443, "db.internal", cfg)!
```

The third argument is the name the certificate has to be for. It doesn't have to
match the address. This config trusts only that file, and not the system's
roots.

When the check fails, you get `tls server certificate verification failed`. The
usual reasons are a name that doesn't match, an authority you didn't name, or a
certificate that expired.

**Important:** `dangerously_skip_verification()` turns the check off. The
connection is still encrypted, but anyone in between can pretend to be the
server. It's for test tools, and it must never be in production. Use
`client_config_with_ca_file` with the real root.

`tls.client_config()` reads the system's roots once for the whole program. If
they change, restart, or load the new file with `client_config_with_ca_file`.

## Serve TLS

You need a certificate chain and its private key, both as PEM files:

```pith
import std.net.tls as tls

fn echo(listener: tls.Listener, fd: Int):
    conn := tls.handshake(listener, fd) catch:
        return
    defer conn.close()
    line := conn.read(1024) catch ""
    conn.write_all("you said {line}") catch 0

fn main() -> Int!:
    cfg := tls.server_config("cert.pem", "key.pem")!
    listener := tls.listen("0.0.0.0", 8443, cfg)!
    while true:
        fd := tls.accept_socket(listener)!
        serving := spawn echo(listener, fd)
        serving.detach()
    return 0
```

Put your certificate first in the file, and the ones that signed it after. The
key can't be encrypted. Any of these formats works: `PRIVATE KEY`,
`RSA PRIVATE KEY` or `EC PRIVATE KEY`. RSA keys need at least 2048 bits, and EC
keys use P-256.

For a certificate to try this with:

```sh
openssl req -x509 -newkey rsa:2048 -nodes -keyout key.pem -out cert.pem -days 30 \
  -subj /CN=localhost -addext "subjectAltName=DNS:localhost,IP:127.0.0.1"
```

It signs itself, so a client can trust it with
`client_config_with_ca_file("cert.pem")`.

**Important:** do the handshake in the task, as `echo` does.
`tls.accept(listener)` does both steps in one. It's handy for a test, but one
slow client then holds up everyone behind it.

A failed handshake is normal on a public port. Scanners and health checks open
connections and leave. `handshake` closes the socket for you when it fails.

There's no log line for one. `tls.server_handshake_failures()` counts them since
the program started. A steady trickle is noise, and a jump is worth a look.

## Change the settings

These go on a client or server config:

| Method | What it does |
| --- | --- |
| `with_alpn(names)` | The [protocols](#agree-on-a-protocol) you speak, best first |
| `with_client_certificate(cert, key)` | The [certificate to show](#client-certificates) if a server asks. Can fail |
| `require_client_ca_file(path)` | Clients must show a certificate from this authority. Can fail |
| `request_client_ca_file(path)` | Clients may show one. Can fail |
| `with_verify_connection(check)` | A [check of your own](#add-a-check-of-your-own) after the usual ones |
| `with_handshake_timeout(ms)` | How long a handshake may take |
| `enable_session_resumption()` | Reconnects faster, by remembering earlier connections. Off by default |
| `require_tls13()` | Refuses TLS 1.2 |
| `require_tls12()` | Refuses TLS 1.3 |

**Important:** these change the config and give you the same one back. They
don't make a copy. If you turn something off for one connection, it's off for
every other connection that uses that config.

A handshake has 10 seconds on a server and 30 seconds from `tls.dial`. That's
for the whole exchange, so a slow client can't stretch it.

**Note:** don't set both `require_tls13()` and `require_tls12()`. Every
connection fails.

### Agree on a protocol

ALPN lets both sides pick a protocol during the handshake. HTTP/2 uses it, with
the name `h2`:

```pith
cfg := tls.client_config()!.with_alpn(["h2", "http/1.1"])
conn := tls.dial_with_config("example.com", 443, "example.com", cfg)!
print(conn.negotiated_protocol())
```

If both sides have a list and nothing matches, the handshake fails with
`no_application_protocol`. If one side has no list, it goes ahead and the name
is `""`. Check it when it matters.

## Client certificates

A server can ask clients for a certificate too. This is called mutual TLS, and
it tells you which client you're talking to:

```pith
# the server
server_cfg := tls.server_config("server.crt", "server.key")!.require_client_ca_file("clients-ca.pem")!

# the client
client_cfg := tls.client_config_with_ca_file("root-ca.pem")!.with_client_certificate("client.crt", "client.key")!
```

After the handshake, decide what this client may do:

```pith
state := conn.state()
if not state.client_auth_verified:
    return unauthorized()
if not allowed(state.peer_common_name):
    return forbidden()
```

**Important:** a valid certificate says who the client is. It doesn't say what
they may do, so check the name as well.

With `request_client_ca_file`, a client without a certificate gets in
unauthenticated. One that shows a bad certificate is still refused.

**Important:** use an authority that only signs client certificates. If you name
the one that signs your servers, every server certificate works as a client.

On TLS 1.3, a client that's refused finds out at its first read, because its
side of the handshake is already done. On 1.2, the dial fails.

`examples/mutual_tls.pith` runs the required, optional and refused cases.

## Choose a certificate by host name

One listener can serve several sites. Give it a function that picks the config:

```pith
api_cfg := tls.server_config("api.crt", "api.key")!
web_cfg := tls.server_config("web.crt", "web.key")!

listener_cfg := tls.with_config_selector(
    tls.server_config("default.crt", "default.key")!,
    fn(hello: tls.ClientHelloInfo) =>
        if hello.server_name == "api.example.com":
            api_cfg
        else:
            web_cfg
)
```

The function gets the `server_name` and `alpn_protocols` the client sent. The
config it returns decides everything: the certificate, the protocols, the
versions and whether to ask for a client certificate.

## Add a check of your own

`with_verify_connection` runs after the certificate has passed. Return `""` to
accept, or a reason to refuse:

```pith
fn verify_internal(state: tls.ConnectionState) -> String:
    if state.negotiated_protocol != "pith.rpc":
        return "unexpected protocol"
    return ""

cfg := (tls.client_config_with_ca_file("root-ca.pem")!
    .with_alpn(["pith.rpc"])
    .with_verify_connection(verify_internal))
```

Your reason is the error the connection fails with. It works on servers too. If
your function crashes on a server, that one handshake fails.

## See who you're connected to

`conn.state()` has everything about the connection:

| Field | What it is |
| --- | --- |
| `version`, `cipher_suite` | The numbers from the protocol |
| `negotiated_protocol` | The ALPN protocol, or `""` |
| `did_resume` | Whether it reused an earlier session |
| `peer_common_name`, `peer_issuer_common_name` | Who the certificate is for, and who signed it |
| `peer_dns_names`, `peer_ip_addresses` | The other names it's for |
| `peer_serial_hex` | Its serial number |
| `peer_not_before`, `peer_not_after` | When it's valid |
| `peer_chain_present`, `peer_certificate_count` | Whether the peer sent certificates, and how many |
| `peer_certificates` | A summary of each: names, issuer, serial, dates and `is_ca` |
| `client_auth_requested`, `client_auth_verified` | On a server, whether you asked for a client certificate and got a good one |

Each is also a method on the connection, such as `conn.peer_common_name()`.
`conn.version_name()` gives you `tls1.3` or `tls1.2`, and
`conn.cipher_suite_name()` a name such as `TLS_AES_128_GCM_SHA256`.

## Closing things

### Connections

Call `close()`. It tells the other side that you meant to stop, so they can tell
a finished message from a cut wire.

A connection you forget is closed when the last reference goes away, but without
that message. Closing twice is fine.

If a struct has a connection only some of the time, use `tls.no_conn()` for the
rest. Reading from it fails, and closing it does nothing.

### Who closes a config

Whoever makes a config closes it. If you forget, it closes when the last
reference goes away, so nothing leaks.

A client can close one as soon as it's connected. The connection doesn't look at
it again:

```pith
cfg := tls.client_config()!
defer cfg.close()
conn := tls.dial_with_config(host, 443, host, cfg)!
```

**Important:** a server has to wait. A client you accepted a moment ago may
still need the certificate for its handshake. Close the config after the last
connection has finished:

```pith
cfg := tls.server_config("cert.pem", "key.pem")!
listener := tls.listen(host, 443, cfg)!
shutdown.register_listener(listener.handle)
# ... accept, spawning a task per connection, until a shutdown is requested ...
shutdown.close_listener(listener.handle)   # free the port, and only the port
drained := shutdown.drain_default()
tls.release_listener_config(listener)      # give the listener's count back
cfg.close()
```

A closed config stays closed. A handshake that needs it fails, and changing it
does nothing.

`std.web`, `std.net.grpc` and `std.net.http2.server` do all of this for you when
they build the config. So do `tls.dial` and the HTTP client. Anything that takes
a config from you leaves the closing to you.

`tls.open_server_configs()` counts the open server configs. In a healthy
program, the number doesn't grow.

Making a config is cheap enough to do for each connection.

## Versions and ciphers

The highest version both sides have wins, and nothing below 1.2 is ever used.

| Version | Ciphers |
| --- | --- |
| 1.3 | AES-128-GCM, AES-256-GCM, ChaCha20-Poly1305 |
| 1.2 | The same three, with ECDHE and an RSA or ECDSA certificate |

Keys are agreed with X25519, P-256 or P-384. There's no RSA key exchange, no
CBC, no RC4 and no 3DES. You can't turn them on.

An attacker can't push two 1.3 peers down to 1.2, because the handshake notices.
On 1.2, both sides must support the extended master secret, or the handshake is
refused.

## When a handshake fails

The side that refuses says why, and the error has the name:

| Alert | Usual reason |
| --- | --- |
| `protocol_version` | No version in common, or `require_tls13()` on one side |
| `handshake_failure` | No cipher in common, or on 1.2, a missing client certificate |
| `no_application_protocol` | No ALPN protocol in common |
| `unknown_ca` | A client certificate from an authority you don't trust |
| `certificate_expired` | A client certificate outside its dates |
| `certificate_required` | On 1.3, no client certificate where one is needed |
| `bad_certificate` | A client certificate that's wrong in some other way |
| `decrypt_error` | A client that doesn't hold the key to its certificate |
| `illegal_parameter`, `decode_error`, `unexpected_message`, `record_overflow` | The other side broke the protocol |

## What isn't here yet

- Reconnecting faster (session resumption) on TLS 1.2. It works on 1.3.
- Telling a client which authorities you accept. A client with several
  certificates can't choose between them, and sends the one in its config.
- The full certificate chain of a peer. You get summaries.

## Related reading

- [HTTP servers and clients](http_apps.md#client-settings): using a config with
  the HTTP client.
- [Web apps](web.md#http2-and-tls): serving HTTPS and HTTP/2.
- [Signals and graceful shutdown](signals.md): the drain in the example above.
- [How the TLS stack works](internals/tls.md): the protocol details and the
  outside test suites, for people working on Pith.
