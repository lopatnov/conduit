# Proxying protocols: SSE, WebSocket, gRPC, HLS, MQTT, PostgreSQL and more

Conduit has two ways to carry a protocol, and the first question for any protocol is which one it needs.

| Mode | What Conduit does | Pick it when | Configured as |
| ---- | ----------------- | ------------ | ------------- |
| **HTTP** | Parses the request, runs the [filter chain](../README.md) (IP filter, rate limit, auth, scripts…), routes by host and path, load-balances, retries, caches. | The protocol is carried by HTTP: SSE, WebSocket, gRPC, GraphQL, HLS, WebRTC signalling. | `proxy:` or `static:` on a site |
| **TCP** | Relays bytes in both directions. Never looks inside; none of the HTTP features apply. Needs `--features tcp`. | Anything else on a TCP port: databases, brokers, mail, FTP, SSH, RTMP. | `tcp:` on a site, one port or a range per site |
| **UDP** | Relays datagrams: a client `IP:port` is pinned to one upstream for its session's life, at-most-once both ways. Caps and per-IP rate limit; optional DTLS termination. Needs `--features udp`. | Datagram protocols: DNS, QUIC (HTTP/3), NTP, syslog, VPN tunnels, game servers. | `udp:` on a site, one port or a range per site |

A `udp` site binds a **UDP** socket, a different OS port space from the TCP sockets of HTTP and `tcp` sites: a `udp`
site may share a port *number* with them (that is the HTTP/3 shape below). Two `udp` sites that claim the same port
are refused at validation, as two TCP sites are.

| Protocol | Mode | What you set | Tested by |
| -------- | ---- | ------------ | --------- |
| [SSE](#server-sent-events-sse) | HTTP | `timeout.readMs` for silent streams | `scripts/e2e/streaming.sh` |
| [WebSocket](#websocket) | HTTP | `websocket: true`, `timeout.readMs` | `scripts/e2e/streaming.sh` |
| [gRPC](#grpc) | HTTP | HTTP/2 on both sides, `http2: "h2c"` for a plaintext upstream | `scripts/e2e/grpc.sh` |
| [GraphQL](#graphql) | HTTP | nothing special; subscriptions use WebSocket or SSE | covered by the WebSocket and SSE checks |
| [WebDAV](#webdav) | HTTP | `limits.maxBodyBytes` for uploads; keep the upstream at the same path | `scripts/e2e/webdav.sh` |
| [HLS / DASH](#hls-and-dash) | HTTP (`static:` or `proxy:`) | `staticOptions.maxAge` | by hand (see below) |
| [WebRTC](#webrtc) | HTTP/WS for signalling; SFU media through a [`udp` site](#udp-datagram-protocols) | one `udp` site over the SFU's ICE port range; never `udp.dtls` | the relay by `tests/udp.rs`; an SFU by hand |
| [DNS](#dns) | UDP (`udp:`), plus a `tcp` site on the same port for TC fallback | one `udp` site on 53 | the relay by `tests/udp.rs`; resolvers by hand |
| [HTTP/3 (QUIC)](#http3-quic) | UDP (`udp:`) for QUIC; HTTP on the TCP port of the same number | one `udp` site on the QUIC port, no crypto settings | the relay by `tests/udp.rs`; browsers by hand |
| [OpenVPN / WireGuard](#openvpn-and-wireguard) | UDP (`udp:`) | one `udp` site on 1194 / 51820, `idleTimeoutSecs` to fit the tunnel | the relay by `tests/udp.rs`; tunnels by hand |
| [RTMP](#rtmp) | TCP | one site on port 1935 | `scripts/e2e/protocols.sh` |
| [MQTT](#mqtt) | TCP (or WebSocket) | one site on 1883 / 8883 | `scripts/e2e/protocols.sh` |
| [PostgreSQL](#postgresql) | TCP | one site on 5432 | `scripts/e2e/protocols.sh` |
| [Redis](#redis) | TCP | one site on 6379 | `scripts/e2e/protocols.sh` |
| [SMTP](#smtp) | TCP | one site on 25 / 587 | `scripts/e2e/protocols.sh` |
| [FTP](#ftp) | TCP | the control port **and every passive data port** | `scripts/e2e/protocols.sh` |
| [SFTP / SSH](#sftp-and-ssh) | TCP | one site on 22 | `scripts/e2e/protocols.sh` |

The e2e scenarios run Conduit in a Docker network against small servers (for the wire protocols, servers that answer the
opening exchange of the real protocol, not a full database). `scripts/e2e/run.sh` runs them. There is no Docker e2e
scenario for the UDP protocols yet: the datagram relay they ride — session pinning, caps, the per-IP rate limit, port
ranges and DTLS with a real client — is exercised by `tests/udp.rs` against a live server, and the protocols below are
described by hand.

## What a TCP site does and does not do

```yaml
sites:
  - port: 5432
    tcp:
      targets: ["db-primary.internal:5432"]
      connectTimeoutMs: 5000
```

Several targets (`strategy: round-robin` or `random`) are for interchangeable backends, such as a pool of read replicas on
a site of their own. Do not list a primary and a replica together: Conduit does not know their roles.

- It relays bytes both ways and passes a half-close on, so a client that finishes sending and waits for the answer works.
- By default it does **not** terminate TLS. A TLS client talks to the upstream through Conduit and verifies the
  **upstream's** certificate (checked in `protocols.sh` with `openssl s_server`). That is also how `STARTTLS`-style upgrades
  and PostgreSQL's `SSLRequest` pass through. With a `tls` block on the site (`cert` and `key`, optionally `clientAuth`)
  Conduit **terminates** TLS instead: the client verifies Conduit's certificate and the upstream gets the decrypted bytes
  (see [TLS on a TCP site](#tls-on-a-tcp-site)).
- It adds nothing to the stream: the upstream sees Conduit's address as the client, unless `tcp.sendProxyProtocol` writes a
  [PROXY protocol](configuration.md#proxy-protocol) header first. Anything that decides by client address on the backend
  (`pg_hba.conf`, mail relay rules, fail2ban) sees Conduit otherwise, and the upstream must be set up to expect the header
  when it is sent. In the other direction, `proxyProtocol` on the site reads the header of a load balancer in front of Conduit.
- None of the HTTP features apply: no IP filter, rate limit, authentication or metrics per route. Conduit refuses a
  configuration that puts `ipFilter`, `rateLimit`, `basicAuth`, `apiKey`, `jwtAuth`, `forwardAuth`, `consumers`, `limits` or `middleware` on a `tcp`
  site (it would be silently ignored and look like protection). Put access control in front of the port (a firewall or
  network policy) or on the backend.
- Limits: `maxConnections` caps the connections open on the site and `maxConnectionsPerIp` the connections from one client
  address (IPv6 clients are counted per /64, an IPv4-mapped address as the IPv4 address); a connection over a cap is closed
  at once, before any upstream is tried. Neither is set by default (the operating system's limit on open files still applies).
  A connection that has been quiet in **both** directions for `idleTimeoutSecs` is closed: 3600 (one hour) by default, `0` for
  never. A long-lived idle connection (an SSH session left open, a database pool) needs a larger value or `0`.
- No UDP **on a TCP site**. One `sites` entry is one port, or on a TCP site a range of them (see [Port ranges](#port-ranges-on-a-tcp-site)). UDP datagram forwarding is a separate site kind, the [`udp` site](configuration.md#udp-proxy) — see [UDP datagram protocols](#udp-datagram-protocols) for what fits it.
- Several upstreams are load-balanced per **connection**, not per message, and a target that fails to connect is passed
  over for a few seconds (see [TCP Proxy](configuration.md#tcp-proxy)). A connection that is already relayed is never
  moved. For a database that means Conduit balances connections, not queries; it knows nothing of primary or replica roles.

### TLS on a TCP site

```yaml
sites:
  - port: 993
    tls:
      cert: /etc/conduit/mail.crt
      key: /etc/conduit/mail.key
      clientAuth: { ca: /etc/conduit/clients-ca.pem }   # optional: only clients with a certificate of this CA
    tcp:
      targets: ["dovecot.internal:143"]                 # the upstream speaks plaintext
```

- The handshake happens in Conduit, so a client that does not speak TLS is closed and the upstream never sees its bytes.
  The upstream receives the decrypted stream, which suits mail, MQTT, Redis and the like on a port that is TLS-only for
  clients. Caps, `idleTimeoutSecs` and `sendProxyProtocol` work as on a plain site.
- `clientAuth` (mutual TLS) is checked in the handshake: a client without a certificate of that CA never reaches the
  upstream. `optional: true` asks for a certificate but does not require one; Conduit does not pass the certificate on.
- `proxyProtocol` on such a site reads the load balancer's header **before** the handshake (the header is outside the TLS
  stream); the client address it carries is the one `maxConnectionsPerIp` counts and `sendProxyProtocol` passes on.
- **Not supported on a TCP site:** `tls.acme` (its HTTP-01 challenge needs a plain HTTP port; use `cert` and `key`),
  `tls.httpRedirectPort`, `tls.versions` and `tls.ciphers` (refused everywhere, [#189](https://github.com/lopatnov/conduit/issues/189)),
  one certificate per SNI name, and TLS **to** the upstream (the upstream connection is plain). The site needs an explicit
  `port`. A changed `tls` block needs a restart.
- `maxConnections` and `maxConnectionsPerIp` count a connection **after** its handshake completes: a client that connects and
  never finishes the handshake is not counted, as on an HTTPS port. Keep the port behind a firewall or the load balancer.
- Terminating TLS drops the TLS end-of-stream protection towards the upstream: a client that closes without `close_notify`
  looks to a plaintext upstream like a normal close (Conduit logs it at debug level only). Do not put a protocol on such
  a port that treats a closed connection as a complete message.

Shown by `tests/tcp_tls.rs` (real TLS client: decrypted relay, plaintext refused, client certificates, header then handshake)
and `scripts/e2e/tcp-tls.sh` (Python TLS client and a plaintext echo upstream in the Docker network).

### Port ranges on a TCP site

```yaml
sites:
  - port: "30000-30010"          # a range is written as a string; a plain number stays a number
    tcp: {targets: ["ftp.internal"]}   # no port: the upstream is reached on the port the client connected to
```

A `udp` site takes the same range string and the same bare-host rule; its own notes (site-wide caps,
the bind-failure behavior, which differs from TCP's) are in [UDP proxy](configuration.md#udp-proxy).

- `port: "A-B"` opens **every port of the range**, each as its own listening socket (one file descriptor per port). The
  range holds at most 1024 ports and must not include 0; a range on a site without `tcp` is refused. The cap is there
  because every port is a listening socket (a file descriptor) of its own, and a range such as `1-65535` is far more
  likely a typo than a plan; 0 is refused because it binds an OS-assigned port that no policy or log could find again.
  A range near the cap needs the open-files limit raised (on Linux the soft default is often 1024; see `LimitNOFILE`
  in [Deployment](deployment.md)). Every port of the
  range is one site with one proxy, so `maxConnections` and `maxConnectionsPerIp` count the whole range, not each port.
  A port that cannot be bound does not stop Conduit: one that is in use is warned about every second (naming it) and
  retried for about half a minute, during which the site relays nothing (the ports already bound accept connections
  that then hang, until every bind has succeeded); if it never frees, or the bind
  fails some other way, Pingora panics that site's service (a `Failed to build listeners` line naming the port), the
  site stops listening on every port of the range, and the process keeps running, as it does for any other listener,
  so watch for that line or health-check the ports. A change of `port` needs a restart.
- A target written **with** a port (`db:3306`) is always reached on that port. A target written as a bare host
  (`db`, `10.0.0.5`, `[::1]`) is reached on **the port the client connected to** — that is what lets one site stand in
  front of a backend that uses the same numbers (an FTP server's passive range, game-server ports) without writing the
  host once per port. A bare host is only valid on a range site: on a single-port site it is refused as a forgotten port.
- Overlapping ports are refused at validation: a range against another range or single port of a `tcp` site, an HTTP site
  on a port inside a range, and the Admin API port or a `httpRedirectPort` inside a range.

Shown by `tests/tcp_port_ranges.rs` (real server: every port of a range answers, validation refusals) and
`scripts/e2e/tcp-port-ranges.sh` (a backend container listening on the same numbers as the
Conduit container's range, so a bare-host target is reached on the port the client connected to).

## UDP datagram protocols

A [`udp` site](configuration.md#udp-proxy) relays datagrams, and it is a datagram relay — not a stream and not HTTP:

- A **session** is one client `IP:port`. Its first datagram picks an upstream (by the strategy) and the whole session
  stays pinned to it, so a multi-datagram exchange (a QUIC or VPN handshake, a DNS query and its answer) reaches one
  upstream. Delivery is **at-most-once**: a datagram that cannot be sent is retried on the remaining targets once each
  and then dropped — there is no retransmission, which is safe because every protocol below retransmits its own.
- A session that is quiet in **both** directions for `idleTimeoutSecs` — **20 s by default, not the TCP hour** — is
  retired and its upstream socket closed. Each session holds one file descriptor.
- `maxConnections`, `maxConnectionsPerIp` and `rateLimitPerIp` are caps of the **site**, shared by every port of a
  [range](configuration.md#udp-proxy); `maxConnectionsPerIp` counts IPv6 clients per /64 and a mapped address as the
  IPv4 it carries.
- None of the HTTP features apply, as on a TCP site — and there is no PROXY protocol written to the upstream, so
  address-based rules at the backend see Conduit. `proxyProtocol` may be **read** from a load balancer in front
  ([v2 header on every datagram](configuration.md#udp-proxy)).
- A site-level `tls` block is refused: TLS over UDP is DTLS, and the certificate goes on [`udp.dtls`](configuration.md#udp-proxy)
  (`--features udp-dtls`) — clients then handshake DTLS with Conduit and the decrypted datagrams are proxied in the
  clear, as TLS termination does on HTTP sites. Never set `udp.dtls` for a protocol whose DTLS is end to end (WebRTC).

What fits a `udp` site: every client talking to **one upstream address** for a while — resolvers, NTP, syslog, QUIC
servers, VPN concentrators, game servers behind a port range, CoAP gateways (with `udp.dtls`). What does not:
peer-to-peer media (every peer is another upstream), and protocols whose server hands the client an address to
reconnect to that is not Conduit's.

### DNS

```yaml
sites:
  - port: 53
    udp:
      targets: ["dns-primary.internal:53", "dns-replica.internal:53"]
      maxConnectionsPerIp: 20
      rateLimitPerIp: { limit: 100, windowSecs: 1, burst: 20 }
  - port: 53
    tcp: { targets: ["dns-primary.internal:53", "dns-replica.internal:53"] }
```

- A client's query and its answer cross one pinned session; with several resolvers the strategy picks per session, not
  per query. DNS clients retransmit, so at-most-once relay costs nothing.
- `responsesPerPacket: 1` retires the session (and its upstream socket) as soon as one answer came back — a strict
  request/response shape. The default (`0`, never end early) is equally correct and also passes a resolver that speaks
  first.
- **Keep a `tcp` site on 53 next to it.** A response that does not fit the client's EDNS0 payload is truncated: the
  server sets the TC bit and a correct client retries over TCP, which a `udp` site cannot carry. The two sites share
  the port number; one binds TCP, the other UDP.
- The per-IP datagram rate limit is the anti-amplification knob: a spoofed source address can only spend the bucket of
  the address it claims, and `maxConnectionsPerIp` bounds the sessions one address can pin.
- The upstream sees Conduit's address as the client. `proxyProtocol` (v2) from a UDP load balancer works, see
  [PROXY protocol](configuration.md#proxy-protocol).

### HTTP/3 (QUIC)

QUIC is UDP with TLS 1.3 inside its datagrams, so a `udp` site relays it with **no crypto settings at all** — do not
set `udp.dtls`: the handshake is QUIC's own, there is no DTLS on the wire.

```yaml
sites:
  - port: 443
    host: app.example.com
    tls: { cert: ./cert.pem, key: ./key.pem }
    proxy: { "/": { targets: ["http://app.internal:8000"] } }
  - port: 443
    udp:
      targets: ["quic.internal:443"]
      idleTimeoutSecs: 60
```

Two sites may share the port **number**: the first binds TCP 443, the second UDP 443 — the same shape as every HTTP/3
server. Conduit refuses two `udp` sites on one port, but never a `udp` site next to a TCP or HTTP one.

- The browser discovers HTTP/3 through the backend's `Alt-Svc: h3=":443"` header, which the HTTP site passes through
  unchanged; from then on it sends QUIC datagrams to Conduit's UDP port 443.
- One QUIC connection is one client `IP:port` — one pinned session, one upstream socket. Conduit never inspects,
  decrypts or re-assembles QUIC packets; the upstream terminates QUIC and its TLS.
- A client that changes networks gets a new source address and opens a new session to a new upstream socket; the QUIC
  connection survives on the upstream through its connection IDs — that is QUIC's own migration mechanism, and it is
  what makes the at-most-once relay invisible here. It only holds when the new session lands on the **same** upstream:
  with one target that is always true; with several, the strategy re-picks and the new datagrams may reach a different
  server that does not know the connection — keep one target (or upstreams that share QUIC connection state) behind a
  site that must survive client migration.
- `idleTimeoutSecs` must be longer than the QUIC idle timeout the server advertises, or Conduit retires the pinned
  upstream socket under a live connection (the next datagram opens a new one, QUIC retransmits, but the path resets).
  60 s covers most servers' 30 s default; `0` never retires.
- The upstream sees Conduit's address as every client's; Conduit never writes a PROXY protocol header to a `udp`
  upstream (reading one from a load balancer in front is supported). Client-IP rules at the backend need the [PROXY
  protocol](configuration.md#proxy-protocol) behind a UDP load balancer, or Conduit to be the only address that can
  reach the upstream.

### OpenVPN and WireGuard

```yaml
sites:
  - port: 51820
    udp:
      targets: ["wg.internal:51820"]
      idleTimeoutSecs: 0        # a tunnel sits quiet between exchanges
```

- Both protocols bring their own encryption, so no site crypto is configured: Conduit relays the tunnel's datagrams as
  they are, and the tunnel's TLS (OpenVPN) or noise handshake (WireGuard) stays end to end.
- One tunnel is one client address: one pinned session, one upstream socket. A client whose NAT rebinds its port opens
  a second session to a second upstream socket; the VPN server takes it as a roaming peer (WireGuard pins the latest
  endpoint) or a reconnect (OpenVPN `float`), so tunnels survive it.
- **WireGuard handshakes must always reach the same server.** Do not list several WireGuard peers as targets of one
  site: a handshake answered by the other peer is discarded by the client. One target, or one site per server.
  (OpenVPN has the same constraint in practice: a control channel answered by another concentrator fails the
  handshake.)
- Keepalives: WireGuard sends `PersistentKeepalive` only when configured (default off, 25 s), so a quiet tunnel dies
  from the 20 s default `idleTimeoutSecs` between exchanges — set `0` or a value above the keepalive. OpenVPN's
  `keepalive` (10 s by default) keeps the default busy.
- The VPN server sees Conduit's address as every client's endpoint; its ACLs work on identities — certificates,
  WireGuard public keys — not on addresses.

## Server-Sent Events (SSE)

An event stream is a long HTTP response. No special setting is needed; the route is an ordinary proxy route:

```yaml
sites:
  - port: 443
    host: app.example.com
    tls: {cert: ./cert.pem, key: ./key.pem}
    proxy:
      "/events":
        targets: ["http://events.internal:9000"]
        timeout: {readMs: 120000}     # see the note on silence below
```

What the e2e test shows, over plain HTTP, TLS and HTTP/2:

- Events reach the client as the upstream sends them (three events 0.5 s apart arrive 0.5 s apart; the first within
  0.4 s), and the `text/event-stream` type is kept. Conduit does not compress proxied responses, so nothing holds events back.
- `Last-Event-ID` and `Accept: text/event-stream` reach the upstream, so a reconnecting `EventSource` resumes.
- **`timeout.readMs` is an idle timeout** (30 s by default): the stream is closed when the upstream sends nothing for that
  long. A stream that can stay silent longer than `readMs` must either send a comment line (`: keep-alive`) more often, or
  the route needs a larger `readMs`. A silence shorter than `readMs` is fine, a longer one ends the stream (2 s against a 4 s
  gap, and 10 s against the same gap, are both in the test).

## WebSocket

Upgrades are refused with 502 unless the route says `websocket: true`:

```yaml
    proxy:
      "/socket":
        targets: ["ws://ws.internal:9001"]
        websocket: true
        timeout: {readMs: 300000}
```

**`ws://` or `http://` in `targets`: both work, and they mean the same upstream.** A WebSocket connection starts as an
ordinary HTTP/1.1 request with `Upgrade: websocket` ([RFC 6455 §4.1](https://www.rfc-editor.org/rfc/rfc6455#section-4.1)),
and Conduit is the one that forwards that request, so the target is an address, not a protocol. `ws://` is accepted as
`http://` (port 80 by default) and `wss://` as `https://` (port 443, TLS to the upstream). Use `wss://` or `https://` when
the upstream itself speaks TLS. The route's `websocket: true` is what allows the upgrade, not the scheme of the target.
The e2e scenario uses `ws://` for its main route and `http://` for the others.

Through a plain port and a TLS port (`ws://` and `wss://`) the test passes the handshake, text messages, ping/pong,
fragmented messages, a 1 MiB binary message (hash compared) and the close handshake including the upstream's close code. The
upstream sees the request path (after `stripPrefix`), the `Origin` and `X-Forwarded-For`.

- `timeout.readMs` is an idle timeout here too: a socket in which nothing travels either way for that long is closed. A
  ping from either side counts as traffic and keeps it open, so a client that pings every 20–30 s works with the default.
- `Sec-WebSocket-*` headers pass to the upstream as sent; check the sub-protocol you need with your own client (not covered by the test).
- The upgrade is the HTTP/1.1 one (`Upgrade: websocket`). WebSocket over HTTP/2 (RFC 8441) is not covered by the test; use HTTP/1.1 for the socket.

## gRPC

gRPC is HTTP/2 with trailers. Both sides of Conduit must speak HTTP/2:

| Hop | Setting |
| --- | ------- |
| Client → Conduit over TLS | `tls:` and `http2: {}` on the site (HTTP/2 is negotiated through ALPN) |
| Client → Conduit without TLS | `http2: {h2c: true}` on the site (prior knowledge, no upgrade) |
| Conduit → upstream over TLS | `http2: true` on the route (ALPN `h2`); `upstreamTls: {verify: false}` for a self-signed upstream (this switches certificate verification off, so the connection can be intercepted: only on a network you trust, otherwise give the upstream a certificate the system trusts); the host still needs a CA bundle, see [Upstream TLS verification](configuration.md#upstream-tls-verification) |
| Conduit → upstream **without TLS** | **`http2: h2c`** on the route |

`http2: true` is not enough for a plaintext upstream: HTTP/2 is negotiated through ALPN, which does not exist without TLS,
so Conduit would speak HTTP/1.1 to it (the control case in the test shows gRPC failing that way). `http2: h2c` makes it use
HTTP/2 with prior knowledge ([RFC 9113 §3.3](https://www.rfc-editor.org/rfc/rfc9113#section-3.3)), as nginx
`grpc_pass grpc://`, Envoy and Traefik (`h2c://`) do. Over TLS `h2c` behaves like `true`. One consequence of Pingora's connection pool: an `h2c` route and an `http2: true` route that
point at the same plaintext `host:port` can share one HTTP/2 connection (requests stay separate streams), so give two routes
that need different behaviour different upstream addresses.

```yaml
sites:
  - port: 443
    host: grpc.example.com
    http2: {}
    tls: {cert: ./cert.pem, key: ./key.pem}
    proxy:
      "/": {targets: ["http://orders.internal:50051"], http2: h2c}
```

`grpc.sh` runs a unary call with trailing metadata, server streaming (messages arrive one by one), client streaming of 1 MB,
an error status with its message and trailers (`INVALID_ARGUMENT`), and a deadline (`DEADLINE_EXCEEDED`), through each
combination in the table.

- Route by service with a path prefix: gRPC paths are `/package.Service/Method`, so `"/orders.Orders/"` is a prefix.
- The idle `timeout.readMs` applies to streaming calls as well (tested for SSE and WebSocket, the same code path): raise it for calls that can be silent.
- **Active health probes of a plaintext upstream (`http://`, `ws://`) speak HTTP/1.1**, which a plaintext gRPC server does not answer; with a `healthCheck` on such a route the
  upstream is marked unhealthy (observed with the Python gRPC server). Use `outlierDetection` (judges real calls) instead.
  A TLS upstream (`https://`) is probed by connecting only, so this does not apply to it.
- gRPC-Web (HTTP/1.1 from a browser) is plain HTTP and needs no `h2c`, but is not part of the test.

## GraphQL

Queries and mutations are `POST` requests with a JSON body: an ordinary proxy route, all HTTP features apply (rate limit
per client, JWT, cache for `GET` persisted queries). Subscriptions travel over a WebSocket (`graphql-transport-ws`) or SSE,
so the route that serves them needs `websocket: true` or the SSE note about `readMs`.

```yaml
    proxy:
      "/graphql": {targets: ["http://api.internal:4000"], websocket: true, timeout: {readMs: 120000}}
```

## WebDAV

WebDAV (RFC 4918) is HTTP with more methods, so it is an ordinary proxy route. Nothing needs enabling: Conduit has no
list of allowed methods, and `PROPFIND`, `PROPPATCH`, `MKCOL`, `COPY`, `MOVE`, `LOCK`, `UNLOCK`, `DELETE`, `PUT` and `OPTIONS`
reach the upstream as sent.

```yaml
    limits: {maxBodyBytes: 1073741824}     # a site setting: the largest upload (1 GiB here)
    proxy:
      "/files": {targets: ["http://dav.internal:8080"], timeout: {readMs: 600000}}
```

What `webdav.sh` shows, against an upstream that echoes every request:

- The methods, the request bodies (PROPFIND and LOCK XML, a 1 MiB `PUT` compared by length and SHA-256) and the headers
  `Depth`, `Overwrite`, `Timeout`, `Lock-Token`, `If`, `Destination` and `Content-Type` arrive unchanged. The statuses
  (207, 201, 204) and the response headers `DAV`, `Allow` and `Lock-Token` come back unchanged. The client's `Host` is
  forwarded, so an upstream that compares it with the host in `Destination` (Apache `mod_dav` does) sees the same one.
- **Conduit does not rewrite URLs that the client wrote.** `Destination`, the resource tags of `If`, the `Location` of a
  `201` and the `<href>` elements of a multistatus body are in the client's namespace, and are passed on and returned as
  they are. With the default (no `stripPrefix`) the upstream is mounted at the same path as the route and all of this is
  consistent; that is the setup to start with. With `stripPrefix: true` the upstream sees paths without the prefix but
  `Destination` still has it, and the `href`s it returns do not: either the upstream is told its public prefix (Radicale, for
  one, takes it from an `X-Script-Name` header, which `requestTransform.setHeaders` can add; check your server's documentation,
  this is not covered by the test), or the route sets `rewriteDestination: true` (next point). The upstream's own absolute
  URLs (a `Location`, an `<href>` that names its internal host) are also passed on as it wrote them, so configure its public
  origin as well as its path, or a client may be sent to a host it cannot reach.
- **`rewriteDestination: true`** (opt-in, default off) applies the route's `stripPrefix` and `rewrite` rules to the paths in
  `Destination` and in the resource tags of `If` (`<URL>` outside the parentheses, RFC 4918 section 10.4), so that a
  `COPY` or `MOVE` through a stripping route names a resource the upstream knows. Only the path of a URL changes: the scheme,
  the authority, the query, the state tokens and entity tags inside the parentheses of `If` stay as they were, a URL of another
  authority than the request's `Host`, a path outside the route's prefix (the prefix must end at a segment boundary: `/mvx` is
  not under `/mv`) and a result that would not be a plain absolute path (`/mv//evil.com/x` would become the network-path
  reference `//evil.com/x`) are left as the client wrote them, and a request without the headers
  is untouched. Do not turn it on for an upstream that expects the public path (Radicale with `X-Script-Name`). The response
  side is not rewritten: a `Location` or `<href>` that the upstream writes in its own namespace stays as written.
  `webdav.sh` checks it on a `stripPrefix` route and on a `rewrite` route, next to the default routes that leave both
  headers alone.
- The site's `limits.maxBodyBytes` applies to uploads, so raise it for large `PUT`s. `timeout.readMs` is an idle timeout: a transfer
  that stalls for that long is closed.
- The cache stores only `GET` and `HEAD` by default, so `PROPFIND` is never served from it.

A **static site is read-only**: a file that exists is served for `GET` and `HEAD`, and every other method (`PUT`, `DELETE`,
`PROPFIND`, `MKCOL` ...) is answered **405 Method Not Allowed** with `Allow: GET, HEAD, OPTIONS`, so a WebDAV client that
tries to mount a `static:` directory is told plainly that it cannot write instead of being sent the file. Conduit does not
serve WebDAV itself; put a WebDAV server behind a `proxy:` route.

## HLS and DASH

HLS is plain HTTP: a playlist (`.m3u8`) and media segments. Two ways to serve it:

```yaml
sites:
  - port: 8080
    static: ./video
    staticOptions:
      maxAge: 1h        # the default is `no-cache`; fine for a live playlist, too cautious for old segments
```

or proxy an origin or packager with `proxy:` (add `cache:` on the route to absorb many viewers; see
[Caching](configuration.md#caching)). Checked by hand against a static folder: ranged requests answer `206` with a
`Content-Range`, `ETag` with `If-None-Match` answers `304`.

Conduit serves `.m3u8` as `application/vnd.apple.mpegurl`, `.m3u` as `audio/mpegurl`, `.ts` as `video/mp2t`, `.m4s` as
`video/iso.segment` and `.mpd` as `application/dash+xml`. (Before this guide, `.m3u8` went out as `audio/x-mpegurl` and `.ts` as
`video/vnd.dlna.mpeg-tts`, which some players and CDNs reject.)

A live playlist changes every few seconds. Do not give it a long `maxAge` or cache TTL; keep the segments and the playlist on
separate prefixes if you want to cache one and not the other.

## WebRTC

Two different carries, and Conduit fronts each its own way:

- **Signalling** is HTTP or WebSocket (see above): SDP offers and answers, ICE candidates.
- **Media** is UDP (ICE, DTLS-SRTP). With an SFU (mediasoup, Janus, LiveKit) every client sends its datagrams to one
  SFU address — which is exactly the [`udp` site](#udp-datagram-protocols) shape, one pinned upstream per client:

```yaml
sites:
  - port: "50000-50100"      # the SFU's ICE-UDP port range
    udp: { targets: ["sfu.internal"] }   # bare host: reached on the port the client sent to
```

Never set `udp.dtls` here: the DTLS handshake inside WebRTC is **end to end** between client and SFU and derives the
SRTP keys — terminating it in Conduit would leave the SFU speaking SRTP to a proxy that cannot. The datagrams must
pass through sealed.

- The SFU must announce **Conduit's** address as its ICE candidate (it travels in the signalling, so it is the SFU's
  configured public/advertised address), and its UDP port range must stay inside the site's range; each advertised
  port is one listening socket of the range site, so `maxConnections` and `rateLimitPerIp` count the whole range.
- Browser-to-browser mesh (every peer another endpoint) does not pass through a proxy at all; that traffic goes direct
  or through a TURN server.
- A TURN server that listens on TCP can be reached through a [TCP site](#what-a-tcp-site-does-and-does-not-do), which
  Conduit relays like any TCP port (not tested).
- The relay underneath is exercised by `tests/udp.rs` (a live server: port ranges, bare-host targets, caps); an SFU
  behind it has not been part of an e2e scenario — check your SFU's advertised-address setting by hand.

## RTMP

RTMP (publish from OBS or ffmpeg, play from a media server) is a TCP stream on port 1935:

```yaml
sites:
  - port: 1935
    tcp: {targets: ["media.internal:1935"]}
```

The test completes the RTMP handshake through the site. A published stream can last for hours; the TCP idle timeout (`idleTimeoutSecs`, one hour by default) only closes a connection
in which nothing moves in either direction, so a live stream is not cut, and a long pause between publishes needs a larger value. RTMPS is RTMP inside TLS, which passes through untouched. HTTP-FLV and HLS output of the same media server are HTTP.

## MQTT

```yaml
sites:
  - port: 1883
    tcp: {targets: ["broker.internal:1883"]}
  - port: 8883                       # MQTT over TLS: passes through, the broker holds the certificate
    tcp: {targets: ["broker.internal:8883"]}
```

The test sends `CONNECT`, a QoS 1 `PUBLISH` and `PINGREQ` and checks the acknowledgements. MQTT over WebSocket is a WebSocket
route (`websocket: true`), not a TCP site. The broker sees every client as Conduit's address, so use unique client IDs, not
IP-based ACLs.

## PostgreSQL

```yaml
sites:
  - port: 5432
    tcp: {targets: ["pg.internal:5432"]}
```

The test opens a connection through the site with the `SSLRequest` first, as `psql` does; the answer comes from the server and
the startup, authentication and a query go through. TLS to PostgreSQL is end to end between client and server; Conduit
does not see it. Without `sendProxyProtocol` the server sees Conduit's address in `pg_hba.conf` and `pg_stat_activity`.
Balancing is per connection; do not point it at a primary and a replica together.

## Redis

```yaml
sites:
  - port: 6379
    tcp: {targets: ["redis.internal:6379"]}
```

`PING`, `SET` and a 100 000-byte `GET` pass through in the test. Redis Cluster and Sentinel tell clients the addresses of the
nodes (`MOVED`, `ASK`), so those clients bypass a single proxy address: use Conduit in front of one standalone Redis (or
a managed endpoint), not in front of a cluster's nodes.

## SMTP

```yaml
sites:
  - port: 25
    tcp: {targets: ["mail.internal:25"]}
  - port: 587
    tcp: {targets: ["mail.internal:587"]}
```

`EHLO` and a full message transaction pass in the test (Python `smtplib`). `STARTTLS` and implicit TLS (465) are between
client and server and pass through; the `STARTTLS` exchange itself is not part of the test. The mail server sees Conduit's
address as the client, which matters for relay rules, rate limits, SPF checks and spam scoring on that server.

## FTP

FTP uses a **control** connection (port 21) and a separate **data** connection for every listing and transfer. In passive
mode the server tells the client where to connect for the data: in the reply to `PASV` (`227`) or `EPSV` (`229`). Conduit
does not rewrite that reply, so the server has to announce an address and port that reach **Conduit**, and Conduit needs a
TCP site for every passive port:

```yaml
sites:
  - port: 21
    tcp: {targets: ["ftp.internal:21"]}
  - port: 30000          # the server's passive range, one site per port
    tcp: {targets: ["ftp.internal:30000"]}
  - port: 30001
    tcp: {targets: ["ftp.internal:30001"]}
```

On the FTP server set the passive address to the Conduit host and a small passive range (for vsftpd: `pasv_address`,
`pasv_min_port`, `pasv_max_port`). The test does exactly that (server announces `app.test:2122`, Conduit has a site on
2122) and lists a directory with `ftplib`. **Active mode** (the server connects back to the client) does not work through
a proxy. SFTP is not FTP: see below. A [port range](#port-ranges-on-a-tcp-site) with a bare-host target stands in for the
one-site-per-port list when the backend uses the same passive numbers.

## SFTP and SSH

SFTP, `scp`, `rsync -e ssh` and git over SSH are all SSH, a TCP stream:

```yaml
sites:
  - port: 22
    tcp: {targets: ["ssh.internal:22"]}
```

The test checks that the identification strings of client and server cross the proxy untouched. The client sees the upstream's
host key, so `known_hosts` entries made through Conduit carry the backend's key: keep one backend or give all backends the same host key.
If Conduit's own host needs SSH on port 22, put Conduit on another port (`ssh -p 2222`).

## What is not supported

These are gaps rather than choices; each is a candidate feature:

- An access filter (IP allow/deny) on `tcp` and `udp` sites. A `udp` site has `maxConnectionsPerIp` and
  `rateLimitPerIp` against floods, but no allow/deny list; restrict who can reach the port with a firewall or network
  policy.
- TLS **to** the upstream of a `tcp` site, and DTLS **to** the upstream of a `udp` site (DTLS/TLS termination on the
  client side works, see [TLS on a TCP site](#tls-on-a-tcp-site) and [`udp.dtls`](configuration.md#udp-proxy)).
- Writing the PROXY protocol to an HTTP upstream, and writing it to a `udp` site's upstream (receiving it works on
  plain HTTP, TLS, `tcp` and `udp` sites; a `tcp` site writes it with `tcp.sendProxyProtocol`, see
  [PROXY protocol](configuration.md#proxy-protocol)).
- Active health probes that speak h2c or TLS (a TLS upstream is probed by connecting only), a TCP-level probe for TCP
  sites, and any health probe for a `udp` site (targets are trusted to answer; a target that refuses a datagram is
  passed over for that datagram and the ones after it, see the [UDP proxy](configuration.md#udp-proxy)).
- A per-route custom CA for `upstreamTls` (only `verify: false` or the process-wide roots: the system store, or the file in `SSL_CERT_FILE`). The host needs a non-empty root store even with `verify: false`; see [Upstream TLS verification](configuration.md#upstream-tls-verification).
