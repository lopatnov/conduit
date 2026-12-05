# Conduit

[![CI](https://github.com/lopatnov/conduit/actions/workflows/ci.yml/badge.svg)](https://github.com/lopatnov/conduit/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/lopatnov-conduit.svg)](https://crates.io/crates/lopatnov-conduit)
[![crates.io downloads](https://img.shields.io/crates/d/lopatnov-conduit.svg)](https://crates.io/crates/lopatnov-conduit)
[![npm version](https://img.shields.io/npm/v/@lopatnov/conduit.svg)](https://www.npmjs.com/package/@lopatnov/conduit)
[![npm downloads](https://img.shields.io/npm/dt/@lopatnov/conduit.svg)](https://www.npmjs.com/package/@lopatnov/conduit)
[![License](https://img.shields.io/badge/license-Apache_2.0-blue.svg)](LICENSE)

**Conduit is a reverse proxy, API gateway and static file server written in Rust, built on
[Cloudflare Pingora](https://github.com/cloudflare/pingora).** You describe your sites, routes,
authentication, limits and caching in one YAML or JSON file and run one executable. Conduit
terminates TLS, balances and protects your upstreams, serves a single-page app next to its API,
proxies raw TCP and UDP datagrams, lets you add your own logic with scripts and plugins, and picks up configuration
changes without dropping connections. It runs from a config file, from a Docker image, or on
Kubernetes, where every `ConduitSite` resource becomes a site and changes apply on their own.

<p align="center">
  <img src="docs/img/hero.svg" alt="Clients reach Conduit over HTTP/1.1, HTTP/2, WebSocket, raw TCP or UDP datagrams. Inside Conduit, listeners feed an ordered chain of guards and a router that picks a handler: reverse proxy, TCP or UDP proxy, static files or upload. Handlers use your services and files on disk. Configuration comes from a YAML or JSON file or from Kubernetes ConduitSite resources. Redis and an identity provider are optional." width="900">
</p>

```bash
npx @lopatnov/conduit init   # write a starter conduit.yaml
npx @lopatnov/conduit        # run it
```

Other ways to run it: `npm install -g @lopatnov/conduit` · [pre-built binaries](#pre-built-binaries) for
Linux, macOS and Windows · the Docker image `ghcr.io/lopatnov/conduit` · `cargo install lopatnov-conduit` ·
[Kubernetes](#kubernetes-one-conduitsite-per-site-needs-kubernetes) with `ConduitSite` resources.
Details: [Installation](#installation).

## Table of Contents

- [Quick start](#quick-start)
- [What Conduit does](#what-conduit-does)
- [How a request flows](#how-a-request-flows)
- [Features by example](#features-by-example), including
  [Kubernetes](#kubernetes-one-conduitsite-per-site-needs-kubernetes)
- [Installation](#installation)
- [Choose your build](#choose-your-build)
- [CLI commands](#cli-commands)
- [Configuration](#configuration)
- [Hot reload and the Admin API](#hot-reload-and-the-admin-api)
- [Benchmarks](#benchmarks)
- [Limits you should know about](#limits-you-should-know-about)
- [Editor integration (JSON Schema)](#editor-integration-json-schema)
- [Contributing](#contributing)
- [License](#license)

## Quick start

```bash
conduit init          # interactive wizard
conduit init --yes    # non-interactive: accept the defaults and write conduit.yaml
conduit validate      # check the config
conduit               # start
```

A minimal hand-written config. YAML and JSON are equivalent:

```yaml
# conduit.yaml
port: 8080
static: ./dist
proxy:
  /api: http://localhost:4000
```

<p align="center">
  <img src="docs/img/one-port.svg" alt="The three-line config serves ./dist for GET / and GET /logo.png and proxies GET /api/users to http://localhost:4000/api/users." width="900">
</p>

```bash
curl http://localhost:8080/__health__
# {"status":"ok"}
```

**→ Ready-to-run configs:** [`examples/`](examples/) · **→ Every field:** [docs/configuration.md](docs/configuration.md)
· **→ Other ways to install:** [Installation](#installation)

## What Conduit does

<p align="center">
  <img src="docs/img/feature-map.svg" alt="Sixteen feature groups: routing; proxy and balancing; resilience; caching; static files; TCP, UDP and uploads; response shaping; TLS; authentication; traffic control; scripting; observability; operations; developer tools; packaging; Kubernetes. Items marked with an asterisk need an optional build feature." width="900">
</p>

Where each group is documented in detail:

| Group | Read |
| --- | --- |
| Routing, redirects, path rewrite | [Routes](docs/configuration.md#routes) · [Redirects](docs/configuration.md#redirects) · [URL rewriting](docs/configuration.md#url-rewriting) |
| Proxy and balancing | [Proxy](docs/configuration.md#proxy) · [Load balancing](docs/configuration.md#load-balancing) · [Sticky sessions](docs/configuration.md#sticky-sessions) · [Mirroring](docs/configuration.md#traffic-mirroring) · [Upstream TLS](docs/configuration.md#upstream-tls-verification) · [Connection pool](docs/configuration.md#connection-pool) |
| Resilience | [Health checks](docs/configuration.md#health-checks) · [Circuit breaker](docs/configuration.md#circuit-breaker) · [Retry](docs/configuration.md#retry) · [Outlier detection](docs/configuration.md#outlier-detection) |
| Caching | [Proxy cache](docs/configuration.md#proxy-cache) |
| Static files | [Static files](docs/configuration.md#static-files) · [Fallback](docs/configuration.md#fallback) |
| TCP, UDP and uploads | [TCP proxy](docs/configuration.md#tcp-proxy) · [UDP proxy](docs/configuration.md#udp-proxy) · [Protocol guide](docs/protocols.md) (SSE, WebSocket, gRPC, HLS, MQTT, PostgreSQL, DNS, HTTP/3 …) · [Upload](docs/configuration.md#upload) |
| Response shaping | [Compression](docs/configuration.md#compression) · [Security headers](docs/configuration.md#security-headers) · [CORS](docs/configuration.md#cors) · [Error masking](docs/configuration.md#error-masking) · [Response transform](docs/configuration.md#request--response-transform) |
| TLS | [TLS / HTTPS](docs/configuration.md#tls--https) · [mTLS](docs/configuration.md#mtls--client-certificate-authentication) · [HTTP/2](docs/configuration.md#http2) |
| Authentication | [Basic](docs/configuration.md#basic-auth) · [API key](docs/configuration.md#api-key) · [JWT](docs/configuration.md#jwt-auth) · [Forward auth](docs/configuration.md#forward-auth) · [Consumers](docs/configuration.md#consumers) |
| Traffic control | [Rate limiting](docs/configuration.md#rate-limiting) · [Limits](docs/configuration.md#limits) · [Priority routing](docs/configuration.md#priority-routing) · [IP filter](docs/configuration.md#ip-filter) |
| Scripting | [Rhai guide](docs/rhai.md) · [WebAssembly guide](docs/wasm.md) · [External processing guide](docs/ext-proc.md) |
| Observability | [Logging](docs/configuration.md#logging) · [Metrics](docs/configuration.md#metrics) · [OpenTelemetry](docs/configuration.md#opentelemetry-tracing) · [Response time](docs/configuration.md#response-time-header) · [Server-Timing](docs/configuration.md#server-timing-header) |
| Operations | [Hot reload](docs/configuration.md#hot-reload) · [Admin API](docs/admin.md) |
| Developer tools | [CLI](docs/cli.md) · [JSON Schema for editors](#editor-integration-json-schema) |
| Packaging and Kubernetes | [Deployment guide](docs/deployment.md) · [Kubernetes guide](docs/kubernetes.md) · [Building](docs/building.md) |

An asterisk on the map means the feature is optional at build time. [Choose your
build](#choose-your-build) shows which build has what.

## How a request flows

<p align="center">
  <img src="docs/img/request-flow.svg" alt="A request passes through seven stages in order: accept, gate, protect, auth, shape, serve and respond. A guard that rejects the request answers it immediately with 403, 400, 429, 503 or 401. After routing, the proxy checks per-route limits and the circuit breaker, picks an upstream, rewrites the request and handles the response." width="900">
</p>

Guards run in a fixed order, so you can reason about what happens first: a client blocked by the IP
filter never reaches rate limiting or auth, and a request that fails auth never reaches your
scripts or your upstream. Routing then picks the first matching route, and a handler serves it.
`/__health__` is answered at the end of the gate stage, before the host check, limits and auth.

## Features by example

Each block is a complete config you can save as `conduit.yaml` and check with `conduit validate`.
Features marked *(needs `x`)* are optional at build time; see [Choose your build](#choose-your-build).

### Reverse proxy and load balancing

<p align="center">
  <img src="docs/img/balancing.svg" alt="A balancer picks an upstream with one of nine strategies. Unhealthy and ejected upstreams are skipped, upstreams at their connection cap are skipped, and a failed attempt is retried on another target within a retry budget." width="900">
</p>

```yaml
port: 8080
proxy:
  /api:
    targets:
      - http://api-1:4000
      - http://api-2:4000
      - http://api-3:4000
    strategy: least-conn               # also round-robin, p2c, least-bandwidth, ip-hash, consistent-hash …
    healthCheck: { path: /health, intervalSecs: 10, maxConnectionsPerUpstream: 200 }   # 503 instead of queueing when every target is full
    retry: { attempts: 2, conditions: [connection_error, 5xx] }
outlierDetection: { consecutive5xx: 5 }   # eject a target that keeps failing real requests
```

**→ Details:** [Load balancing](docs/configuration.md#load-balancing) ·
[Health checks](docs/configuration.md#health-checks) ·
[Circuit breaker](docs/configuration.md#circuit-breaker) · [Retry](docs/configuration.md#retry)

### More proxy options

```yaml
port: 8080
proxy:
  /api:
    targets: [https://api-1.internal:8443, https://api-2.internal:8443]
    backup: https://api-standby.internal:8443    # used while every target is unhealthy
    upstreamTls: { verify: true }                # on by default; checks the certificate against the host in the target URL
    http2: true                                  # HTTP/2 to the upstream
    mirror: http://api-v2:4000                   # shadow copy of each request (headers only); the reply is dropped
    websocket: true                              # allow WebSocket upgrades on this route
```

The mirror receives a copy of the request headers, `Authorization` and cookies included, so mirror
only to a service you trust. While verification is on (the default; `upstreamTls.verify: false` turns it
off, and then nothing is checked), upstream certificates are checked against the host in the target
URL, or set `upstreamTls.serverName`, which is then sent as SNI and used for the check instead
(like nginx `proxy_ssl_name`).
**→ Details:** [Backup targets](docs/configuration.md#proxy-route-field-reference) ·
[Upstream TLS](docs/configuration.md#upstream-tls-verification) ·
[Mirroring](docs/configuration.md#traffic-mirroring) ·
[Connection pool](docs/configuration.md#connection-pool)

### Static files and single-page apps

```yaml
port: 8080
static: ./dist
fallback: { file: ./dist/index.html, status: 200 }   # unknown paths get the app shell
compression: true
proxy:
  /api: http://localhost:4000
```

**→ Details:** [Static files](docs/configuration.md#static-files) ·
[Fallback](docs/configuration.md#fallback) · [Compression](docs/configuration.md#compression)

### Headers, compression and error masking

```yaml
port: 8080
static: ./dist
compression: true                  # br, zstd or gzip: static files, fallback pages and metrics
securityHeaders: true              # nosniff, frame, referrer and XSS headers; HSTS is opt-in
cors: { origins: ["https://app.example.com"] }
maskErrors: true                   # 5xx bodies from upstreams become a generic JSON error
responseTransform:
  setHeaders: { X-Served-By: conduit }
  removeHeaders: [Server]
proxy:
  /api: http://localhost:4000
```

**→ Details:** [Compression](docs/configuration.md#compression) ·
[Security headers](docs/configuration.md#security-headers) · [CORS](docs/configuration.md#cors) ·
[Error masking](docs/configuration.md#error-masking) ·
[Response transform](docs/configuration.md#request--response-transform)

### HTTPS with automatic certificates *(needs `acme`)*

```yaml
host: example.com
port: 443
http2: {}
tls:
  acme: { email: admin@example.com }   # Let's Encrypt; it validates over port 80
  httpRedirectPort: 80                 # plain HTTP is redirected to HTTPS
proxy: http://localhost:4000
```

Bring your own certificate instead with `tls: { cert: ./fullchain.pem, key: ./privkey.pem }`.
Conduit renews ACME certificates in the background and writes them to disk, but a running process
keeps serving the certificate it loaded at start, so restart it within the renewal window, 30 days before expiry for a 90-day certificate (any
deploy does it).
**→ Details:** [TLS / HTTPS](docs/configuration.md#tls--https) ·
[mTLS](docs/configuration.md#mtls--client-certificate-authentication)

### Authentication

<p align="center">
  <img src="docs/img/security-layers.svg" alt="Four layers: network (IP filter, TLS and mTLS, allowed hosts), abuse control (request limits, rate limits, load shedding), identity (consumers, Basic auth, API keys, JWT, forward auth) and hardening (security headers, CORS, header hygiene, error masking)." width="900">
</p>

```yaml
port: 8080
jwtAuth:                               # needs jwt
  jwksUrl: https://auth.example.com/.well-known/jwks.json
  audience: [my-api]
requestTransform:
  setHeaders:
    X-User-ID: "{{ jwt.sub }}"         # pass a claim on to your service
proxy:
  /api: http://localhost:4000
```

Prefer something simpler? `basicAuth: { users: { alice: "$ALICE_PASSWORD" } }` and
`apiKey: { keys: ["$API_KEY"], header: X-API-Key }` work the same way, and `forwardAuth` hands the
decision to your own service. **→ Details:** [Basic](docs/configuration.md#basic-auth) ·
[API key](docs/configuration.md#api-key) · [JWT](docs/configuration.md#jwt-auth) ·
[Forward auth](docs/configuration.md#forward-auth) · [Consumers](docs/configuration.md#consumers)

### Rate limiting

```yaml
port: 8080
rateLimit: { windowSecs: 60, limit: 300 }          # per client IP, for the whole site
proxy:
  /api/payments:
    targets: [http://payments:4000]
    rateLimit: { windowSecs: 60, limit: 10 }       # a stricter limit for this route, also per client IP
```

Limits are counted per client IP unless you set `keyBy: "header:X-Name"`. A header is chosen by the
client and can be forged, so only key on one that a trusted proxy in front of Conduit sets. For
quotas per authenticated client use [consumers](docs/configuration.md#consumers). Add
`store: "redis://host:6379"` to share counters between instances *(needs `redis`)*.
**→ Details:** [Rate limiting](docs/configuration.md#rate-limiting)

### Caching *(needs `cache`)*

<p align="center">
  <img src="docs/img/caching.svg" alt="A request is looked up by host, scheme, path and query. A fresh hit is served from the store, a stale entry is served while one background fetch refreshes it, and a miss goes to the upstream and is stored." width="900">
</p>

```yaml
port: 8080
proxy:
  /api:
    targets: [http://backend:4000]
    cache:
      store: memory                    # or redis://… or disk:/path
      ttlSecs: 60
      staleWhileRevalidateSecs: 300    # serve a stale copy while refreshing in the background
      staleIfErrorSecs: 600            # and when the upstream is down
      skipIfCookie: true               # never cache requests that carry a cookie
```

**→ Details:** [Proxy cache](docs/configuration.md#proxy-cache)

### Your own logic: Rhai scripts and WebAssembly plugins

<p align="center">
  <img src="docs/img/middleware.svg" alt="Scripts and plugins run after the built-in guards and again on the response. Rhai needs no build step; WebAssembly plugins can be written in Rust, C, Go or AssemblyScript and can also read the client IP and change the headers sent upstream. Both fail open." width="900">
</p>

```yaml
port: 8080
middleware:
  - type: script                       # Rhai, needs rhai
    path: ./scripts/auth-check.rhai
  - type: wasm                         # WebAssembly, needs wasm
    path: ./plugins/my-plugin.wasm
proxy:
  /api: http://localhost:4000
```

```rhai
// scripts/auth-check.rhai: deny requests without an Authorization header
let token = request.header("Authorization");
if token == "" {
    response.status = 401;
    response.body   = "Unauthorized";
    return false;
}
true
```

Scripts and plugins fail open, so keep your real access checks in the auth guards.
**→ Guides:** [Rhai](docs/rhai.md) · [WebAssembly](docs/wasm.md) · [External processing](docs/ext-proc.md)

### Observability

```yaml
sites:
  - port: 8080
    logging: json                      # structured access log; every request gets an X-Request-ID
    metrics: { path: /__metrics__, token: "$METRICS_TOKEN" }   # Prometheus
    responseTime: true                 # adds an X-Response-Time header (milliseconds)
    serverTiming: true                 # Server-Timing: total and upstream, for browser DevTools
    proxy: http://localhost:4000
global:
  otlp: { endpoint: "http://tempo:4317", serviceName: my-api, sampleRate: 0.1 }   # needs otlp
```

**→ Details:** [Logging](docs/configuration.md#logging) · [Metrics](docs/configuration.md#metrics) ·
[OpenTelemetry](docs/configuration.md#opentelemetry-tracing) ·
[Response time](docs/configuration.md#response-time-header) ·
[Server-Timing](docs/configuration.md#server-timing-header)

### Several sites in one process

```yaml
sites:
  - host: app.example.com
    port: 443
    tls: { acme: { email: admin@example.com } }
    static: ./dist
    proxy: { /api: http://api:4000 }

  - host: admin.example.com
    port: 443
    tls: { acme: { email: admin@example.com } }
    basicAuth: { users: { admin: "$ADMIN_PASSWORD" } }
    proxy: http://admin-backend:5000
```

### Kubernetes: one `ConduitSite` per site *(needs `kubernetes`)*

<p align="center">
  <img src="docs/img/kubernetes.svg" alt="You apply a ConduitSite resource with kubectl. The Kubernetes API stores it next to the other ConduitSite resources. Conduit watches the namespace, builds one configuration from every resource, checks it and swaps it in without a restart; an invalid update is rejected. Requests go to the services each site names." width="900">
</p>

Instead of a config file, Conduit can read its sites from Kubernetes custom resources. Each
`ConduitSite` is one virtual site, and its `spec` takes the same fields as a site in `conduit.yaml`.

<!-- docs-check: skip (a Kubernetes ConduitSite resource, not a Conduit config file) -->
```yaml
# site.yaml
apiVersion: conduit.lopatnov.github.io/v1
kind: ConduitSite
metadata:
  name: my-app
  namespace: default
spec:
  port: 8080
  host: app.example.com
  proxy:
    /api:
      targets: [http://my-svc:4000]
      healthCheck: { path: /health }
  rateLimit: { windowSecs: 60, limit: 500 }
```

```bash
kubectl apply -f contrib/k8s/conduitsite-crd.yaml    # once per cluster: the ConduitSite definition
kubectl apply -f site.yaml                           # add or change a site
conduit --kubernetes-namespace default               # in the Conduit pod; '*' watches all namespaces
```

Conduit watches the namespace, combines the resources into one config, checks it and swaps it in
without a restart; an update that fails validation is rejected and the running config stays. Use
the `:latest` (full) image (or a build with `--features kubernetes`) and give the pod a service
account that may `get`, `list` and `watch` `conduitsites`. A `ConduitSite` cannot name files on the
Conduit host (`static`, `upload`, `tls.cert` and the other path fields are refused, `$VAR` is not
expanded), so write access to the objects is access to the traffic the pod can send (any address it can reach), not to the pod's files.
**→ CRD, RBAC, Deployment, what reloads and what needs a restart:**
[docs/kubernetes.md](docs/kubernetes.md)

### Raw TCP *(needs `tcp`)* and file upload *(needs `upload`)*

```yaml
sites:
  - port: 3306                          # raw passthrough with no auth layer: restrict who can reach this port
    tcp:
      targets: ["mysql-primary:3306", "mysql-replica:3306"]
      strategy: round-robin             # or random

  - port: 8080
    upload:
      path: /upload                     # multipart POST; files get generated names
      dir: ./uploads
      maxFileSizeBytes: 5242880
      allowedMimeTypes: [image/png, application/pdf]
```

Uploads are open to anyone who can reach the port unless the site also has an auth guard
(`basicAuth`, `apiKey` or `jwtAuth`).
**→ Details:** [TCP proxy](docs/configuration.md#tcp-proxy) · [Protocol guide](docs/protocols.md) · [Upload](docs/configuration.md#upload)

### UDP datagram proxy *(needs `udp`)*

```yaml
sites:
  - port: 53                            # datagrams in, datagrams out: no auth layer, restrict who can reach this port
    udp:
      targets: ["dns-primary:53", "dns-replica:53"]
      maxConnectionsPerIp: 20           # a client IP:port is one session, pinned to one upstream
      rateLimitPerIp: { limit: 100 }    # datagrams per client per second
```

Sessions keep a client's exchange (a DNS query, a QUIC or WireGuard handshake) on one upstream for
its life; delivery is at-most-once. DTLS termination is available with `--features udp-dtls`.
**→ Details:** [UDP proxy](docs/configuration.md#udp-proxy)

**→ More scenarios:** [docs/recipes.md](docs/recipes.md) covers HTTPS, load balancing, failover,
circuit breaker, caching, security hardening, observability and Kubernetes, and
[`examples/`](examples/) has a validated config for each. Every other topic is in [`docs/`](docs/).

## Installation

### npx — nothing to install

```bash
npx @lopatnov/conduit init      # generate config
npx @lopatnov/conduit           # start the server
npx @lopatnov/conduit validate  # validate config
```

### npm global

```bash
npm install -g @lopatnov/conduit
conduit validate
conduit
```

The npm package is small and carries no binary: it downloads the native binary for your platform from
[GitHub Releases](https://github.com/lopatnov/conduit/releases) when it is installed, and again at the first run if it
is missing, printing where it comes from and where it goes (set `CONDUIT_SKIP_DOWNLOAD=1` to never download).
Node.js is only needed for the download and for the `conduit` launcher script; the server itself is the Rust binary. Since 2.0.0 the package installs
the **full** build; platforms: Linux x64, arm64, x86 and 32-bit ARM, ARMv7 or ARMv6 as Node reports it (glibc), macOS Intel and Apple Silicon,
Windows x64 and ARM64. See the [npm package page](npm/Readme.md) for details.

### Pre-built binaries

Download from [GitHub Releases](https://github.com/lopatnov/conduit/releases):

A release has up to four builds of a platform. The **full** build has the plain name; the others carry their
bundle name (see [Choose your build](#choose-your-build)). The names below are for Linux and macOS archives
(`.tar.gz`); for Windows the archive is `.exe.zip` (`conduit-<target>.exe.zip`, `conduit-<target>-standard.exe.zip`, …).
Each archive holds one file, named like the archive without `.tar.gz` or `.zip`.

| Build        | File                                      | What it is                                                           |
| ------------ | ----------------------------------------- | -------------------------------------------------------------------- |
| **full**     | `conduit-<target>.tar.gz`                 | every optional feature (scripting, WebAssembly, TCP, UDP, uploads, …) except `udp-dtls`, which rides on OpenSSL |
| **standard** | `conduit-<target>-standard.tar.gz`        | the default build plus JWT, consumers, forward auth, caching and ACME |
| **gateway**  | `conduit-<target>-gateway.tar.gz`         | an API gateway: the standard stack without static files and live reload |
| **static**   | `conduit-<target>-static.tar.gz`          | a static file server that does not proxy                             |

| Platform             | `<target>`                    | Builds                   |
| -------------------- | ----------------------------- | ------------------------ |
| Linux x86-64         | `x86_64-unknown-linux-gnu`    | full, standard, gateway, static |
| Linux x86-64 musl    | `x86_64-unknown-linux-musl`   | full, standard, gateway, static |
| Linux ARM64          | `aarch64-unknown-linux-gnu`   | full, standard, gateway, static |
| Linux ARM64 musl     | `aarch64-unknown-linux-musl`  | full, standard, gateway, static |
| Linux RISC-V 64      | `riscv64gc-unknown-linux-gnu` | full, standard, gateway, static |
| macOS Intel          | `x86_64-apple-darwin`         | full, standard, gateway, static |
| macOS Apple Silicon  | `aarch64-apple-darwin`        | full, standard, gateway, static |
| Windows x86-64       | `x86_64-pc-windows-msvc`      | full, standard, gateway, static |
| Windows ARM64        | `aarch64-pc-windows-msvc`     | full, standard, gateway, static |
| Linux x86 (32-bit)   | `i686-unknown-linux-gnu`      | full, standard, gateway, static |
| Linux ARMv7 (32-bit, hard-float) | `armv7-unknown-linux-gnueabihf` | full, standard, gateway, static |
| Linux ARMv6 (32-bit, hard-float: Raspberry Pi 1 and Zero) | `arm-unknown-linux-gnueabihf` | full, standard, gateway, static |
| Linux ARM (32-bit, soft-float) | `arm-unknown-linux-gnueabi` | full, standard, gateway, static |

The 32-bit Linux builds compile and link in CI on every pull request, and the 32-bit x86 build also passes the
`standard` test suite there, integration tests included; its finished `full` binary is also run in an `i386/debian:12`
container (start, static file, proxy, upload). The three 32-bit ARM builds are not run in CI: they were
checked once under QEMU with the `standard` test suite: 1,028 tests passed and 61 failed, all of them tests of the
proxy path (caching, forward auth, retries, mirroring, routes to an upstream), because the emulator does not
implement the socket option Pingora sets on upstream connections, so the proxy cannot connect to an upstream in it
(the same tests pass on 32-bit x86). The test setup has no 32-bit ARM hardware. A 32-bit process addresses at most 4 GiB, so size memory-hungry settings (cache
sizes, buffers) accordingly. A 32-bit x86 process in a Docker container cannot create a socket under the default seccomp profile of Docker 29.4.2 (measured: `Function not implemented`; Docker 28.0.4 is fine; Docker's own write-up says 29.4.3 fixes it, moby/moby#52506): use Docker 29.4.3 or later, or run the binary outside a container. If you must stay on 29.4.2, Docker's release notes recommend the `seccomp/v0.2.1` profile of `moby/profiles`; `--security-opt seccomp=unconfined` also works but turns off the container's whole syscall filter, and both allow `socketcall`, which is safe only on a kernel with the fix for CVE-2026-31431 (see `docs/building.md`, issue #708). 32-bit Windows (`i686-pc-windows-msvc`) is not released: `pingora-core` does not
compile for it yet ([cloudflare/pingora#1119](https://github.com/cloudflare/pingora/issues/1119), fix proposed in
[#1120](https://github.com/cloudflare/pingora/pull/1120)). Android is not supported by Pingora.

> **Upgrading from 2.1 and earlier:** the unsuffixed name used to be the standard build and the full build ended in
> `-full`. Since 2.2.0 the plain name is the **full** build and the standard build ends in `-standard`; the `:latest`
> image changed the same way. Releases up to 2.1.x keep their old file names.

Every release also carries `SHA256SUMS.txt` (it lists every file attached to the release) and GitHub
build-provenance attestations for every archive and every other file (`gh attestation verify <file> --repo
lopatnov/conduit`). The **full** build is also attached as a bare binary (`conduit-<target>`, the file the npm
package downloads); the other builds are archives only, which are about 2.5 times smaller. The musl builds are
statically linked; the glibc builds link the system C library dynamically. Verify the download before you run it:

```bash
# Linux x86-64, full build: download, verify, then run
BASE=https://github.com/lopatnov/conduit/releases/latest/download
curl -LO $BASE/conduit-x86_64-unknown-linux-gnu.tar.gz -O $BASE/SHA256SUMS.txt \
  && sha256sum --ignore-missing -c SHA256SUMS.txt \
  && tar xzf conduit-x86_64-unknown-linux-gnu.tar.gz \
  && ./conduit-x86_64-unknown-linux-gnu --version
```

### cargo install

```bash
cargo install lopatnov-conduit                       # default build
cargo install lopatnov-conduit --features standard   # + JWT, consumers, forward auth, cache, ACME
cargo install lopatnov-conduit --features full       # everything

# or pick the features you need
cargo install lopatnov-conduit --features "jwt,cache,rhai"        # default build + JWT auth, caching, Rhai scripts
cargo install lopatnov-conduit --features "tcp,redis,otlp"        # default build + TCP proxy, Redis, OpenTelemetry
cargo install lopatnov-conduit --no-default-features --features proxy          # reverse proxy only
cargo install lopatnov-conduit --no-default-features --features static-server  # static files only, no proxy
cargo install lopatnov-conduit --no-default-features --features gateway        # proxy, auth, cache, ACME; no static files
```

For build instructions, feature bundles, cross-compilation and troubleshooting see
**[docs/building.md](docs/building.md)**.

### Debian and Ubuntu (.deb)

Each release carries `conduit_<version>_amd64.deb` and `_arm64.deb`: the full build as a static binary, with a
systemd unit, a sample `/etc/conduit/conduit.yaml` and a `conduit` service account. The service is installed but
**not started**; edit the config, then `sudo systemctl enable --now conduit`
([the steps](docs/deployment.md#debian-and-ubuntu-the-deb-package)).

```bash
sudo apt install ./conduit_2.4.0_amd64.deb
```

### Docker

```bash
docker pull ghcr.io/lopatnov/conduit:latest           # full build
docker pull ghcr.io/lopatnov/conduit:latest-standard  # standard build
docker pull ghcr.io/lopatnov/conduit:latest-gateway   # gateway build
docker pull ghcr.io/lopatnov/conduit:latest-static    # static file server

docker run -p 8080:8080 \
  -v $(pwd)/conduit.yaml:/etc/conduit/conduit.yaml:ro \
  ghcr.io/lopatnov/conduit:latest -c /etc/conduit/conduit.yaml
```

The images are multi-architecture (`linux/amd64` and `linux/arm64`; Docker picks the one of your machine),
`FROM scratch` (a static musl binary, no shell, no OS userland), and run as UID 65534. On Kubernetes, use the `:latest` (full) image and `ConduitSite` resources:
[see the example above](#kubernetes-one-conduitsite-per-site-needs-kubernetes).
**→ docker-compose, systemd, Kubernetes and a production checklist:**
[docs/deployment.md](docs/deployment.md)

## Choose your build

<p align="center">
  <img src="docs/img/build-profiles.svg" alt="Four build layers, each including the ones below it. Always on: routing, TLS, filters, basic auth, metrics and the Admin API. Default adds reverse proxy, static files, compression and browser live reload. Standard adds JWT, consumers, forward auth, caching and ACME. Full adds scripting, WebAssembly, TCP and UDP proxy, upload, Redis, disk cache, fault injection, OpenTelemetry and Kubernetes." width="900">
</p>

| You install with                    | You get                                            |
| ----------------------------------- | -------------------------------------------------- |
| `npx` / `npm install -g`            | full                                               |
| GitHub Release archives             | full (plain name), or `-standard`, `-gateway`, `-static` |
| Docker                              | `:latest` is full; `:latest-standard`, `:latest-gateway`, `:latest-static` |
| `cargo install lopatnov-conduit`    | the default build; add `--features …` for more     |

If your config uses a feature your binary was built without, `conduit validate` and the start-up
log say so instead of silently ignoring it. To go the other way and find out what a config
needs:

```console
$ conduit features -c conduit.yaml
required: proxy
build:    cargo install lopatnov-conduit --no-default-features --features proxy
bundle:   `--features gateway` also covers this configuration
```

The exit status is 0 when the binary has everything the config needs, 1 when it lacks a feature and 2 when the
config cannot be loaded.

### Optional features

| Feature           | What it enables                                                            |
| ----------------- | -------------------------------------------------------------------------- |
| `jwt`             | JWT Bearer-token auth and JWKS URLs (`jwtAuth`)                            |
| `consumers`       | Named API clients with per-consumer credentials and rate limits            |
| `forward-auth`    | Delegate auth to an external HTTP service (`forwardAuth`)                  |
| `rhai`            | Rhai scripting middleware (`type: "script"`)                               |
| `wasm`            | WebAssembly plugin middleware (`type: "wasm"`) through Wasmtime            |
| `ext-proc`        | External processor over gRPC (`type: "ext_proc"`, Envoy's ext_proc protocol) |
| `tcp`             | Raw TCP proxy mode (`type: "tcp"` site)                                    |
| `udp`             | UDP datagram proxy (`udp:` site)                                           |
| `udp-dtls`        | DTLS termination on a `udp:` site (implies `udp`, OpenSSL)                 |
| `upload`          | Multipart file upload handler (`upload:` site config)                      |
| `redis`           | Redis-backed rate limiting and caching                                     |
| `cache`           | Response caching (`proxy.*.cache`); implies `proxy`                        |
| `disk-cache`      | Disk-backed cache store (`cache.store: "disk:/path"`)                      |
| `acme`            | Automatic certificates from Let's Encrypt (`tls.acme`)                     |
| `fault-injection` | Fault injection for chaos testing                                          |
| `otlp`            | OpenTelemetry OTLP tracing (`global.otlp`)                                 |
| `tokio-metrics`   | `conduit_eventloop_lag_ms` Prometheus gauge (no config key)                |
| `kubernetes`      | Kubernetes CRD config provider (`--kubernetes-namespace`)                  |

Bundles: `standard` is `jwt` + `consumers` + `forward-auth` + `cache` + `acme` on top of the
default set; `full` is every feature above plus `standard`. `static-server` and `gateway` are
shorthands for `--no-default-features` builds: static serving without the proxy, or the proxy, auth,
cache and ACME stack without static files. `proxy`, `compression`, `static` and `hotreload` are on
by default.

## CLI commands

```text
conduit [-c FILE]                       start the server (default config: conduit.json, conduit.yaml or conduit.yml)
conduit --kubernetes-namespace NS       start from ConduitSite resources instead of a file ('*' = all namespaces; needs kubernetes)
conduit validate [-c FILE]              validate the config — exit 0 = ok, exit 1 = errors
conduit features [-c FILE] [--json]     which Cargo features this config needs
conduit fmt [-c FILE] [--write]         pretty-print / normalise the config
conduit init [--yes] [-o FILE]          setup wizard (--yes = non-interactive)
conduit probe [-c FILE]                 ping every configured upstream and show latency

conduit reload   [--admin ADDR]         hot-reload the config
conduit status   [--admin ADDR]         version, uptime, in-flight requests
conduit status   [--admin ADDR] --upstream   upstream health table (latency, ejected, 5xx)
conduit shutdown [--admin ADDR]         graceful shutdown
conduit upstreams [--admin ADDR]        list upstream health and latency
conduit upstreams add    --route PATH --target URL [--weight N]
conduit upstreams remove --route PATH --target URL
conduit upstreams weight --route PATH --target URL --weight N

conduit completions bash|zsh|fish|power-shell|elvish   shell completion script
conduit man                             generate a man page (roff)
```

`reload`, `status`, `shutdown` and `upstreams` talk to the [Admin API](#admin-api). Changes made
with `upstreams add|remove|weight` live in memory only and are dropped by the next reload.
Full flag reference and exit codes: **[docs/cli.md](docs/cli.md)**

## Configuration

Config is a single YAML or JSON file. Without `-c`, Conduit looks for `conduit.json`, then
`conduit.yaml`, then `conduit.yml` in the current directory.

String values can reference environment variables (`"$VAR"`), which are expanded at start-up and
on reload. Keep secrets there rather than in the file.

```yaml
# conduit.yaml — annotated overview of common fields
port: 443
host: example.com          # virtual host (omit for catch-all)

tls:
  acme:                    # automatic certificates (--features acme)
    email: admin@example.com

http2: {}                  # HTTP/2 settings (on TLS ports it is negotiated via ALPN anyway)
compression: true
securityHeaders: true

proxy:
  /api:
    targets:
      - http://api-1:4000
      - http://api-2:4000
    strategy: least-conn
    healthCheck: { path: /health }
    retry: { attempts: 2, conditions: [5xx, connection_error] }
    cache: { store: memory, ttlSecs: 60 }

rateLimit:
  windowSecs: 60
  limit: 300

jwtAuth:                   # --features jwt
  jwksUrl: https://auth.example.com/.well-known/jwks.json
  audience: [my-api]

logging: json
metrics: { path: /__metrics__, token: "$METRICS_TOKEN" }
healthCheck: true
```

**→ All fields with examples:** [docs/configuration.md](docs/configuration.md)  
**→ Ready-to-run configs:** [examples/](examples/)

## Hot reload and the Admin API

<p align="center">
  <img src="docs/img/operations.svg" alt="Edit the config, check it with conduit validate, apply it with conduit reload. Most settings apply live without dropping connections; the port, certificate files, worker count and admin bind need a restart and reload refuses them. While running, the CLI and the Admin API show status and upstream health, change targets in memory and shut the server down gracefully." width="900">
</p>

Changing the config does not mean restarting the server: edit the file, run `conduit validate`, then
`conduit reload`. Most settings apply live, without dropping connections. Settings that need a
restart (a port that appears or disappears, certificate files, `global.workers`, `global.admin.bind`,
`global.shutdownTimeoutSecs`, and adding, removing or changing a `tcp` or `udp` site) are refused by
reload with a 400 that names the field.

### Admin API

An optional management server, off unless you configure `global.admin.bind`. Bind it to loopback
(`127.0.0.1:2019`, which is also where the CLI commands look by default). Binding it to another
interface is possible, but only do that behind a VPN or an SSH tunnel and always with a token.

```yaml
# conduit.yaml — `global` sits next to `sites:`; in a single-site config it is ignored
global:
  admin:
    bind: "127.0.0.1:2019"
    token: "$ADMIN_TOKEN"    # Bearer token, strongly recommended

sites:
  - port: 8080
    proxy: http://localhost:4000
```

```bash
conduit reload                                     # hot-reload the config
conduit status                                     # uptime, version, in-flight count
conduit status --upstream                          # upstream health table
conduit upstreams add --route /api --target http://new-backend:4000

# or call the API directly (with a token configured, add -H "Authorization: Bearer $ADMIN_TOKEN")
curl http://localhost:2019/status
curl -X POST http://localhost:2019/reload
curl -X DELETE "http://localhost:2019/cache/purge?url=https://example.com/api/data"
curl -X POST http://localhost:2019/ip-deny -d '{"cidr":"1.2.3.0/24"}'
```

**→ All endpoints with request and response examples:** [docs/admin.md](docs/admin.md)

## Benchmarks

Every pull request runs a **Performance report** in CI that measures reverse-proxy passthrough
for the PR head and for its base commit, back to back on the same runner, and posts the
difference. It is a trend signal that catches regressions, not a lab measurement, so this README
quotes no throughput figure: GitHub-hosted runners land on different CPUs from one run to the
next, and throughput depends on the hardware and on `global.workers`. If you quote a number,
quote its setup too. This is the setup CI uses:

| | |
| --- | --- |
| Runner | GitHub-hosted `ubuntu-latest`: 4 vCPU, 16 GB RAM. The host CPU model differs between runs and is printed in every report. |
| Conduit | `cargo build --release` with default features (`lto = true`, `codegen-units = 1`, stripped), run with the default of **one worker thread** (`global.workers` unset) |
| Upstream | a small Go `net/http` server on port 4000 returning a fixed 22-byte JSON body ([source](docs/benchmarks.md#ci-performance-report-exact-setup)) |
| Load generator | [oha](https://github.com/hatoo/oha) 1.16.0: `oha -z 10s -c 50 --no-tui --output-format json http://127.0.0.1:8080/` |
| What is compared | PR head against PR base, built and measured in the same job |

The server configuration, as JSON (what CI writes) and as the equivalent YAML:

```json
{ "port": 8080, "proxy": "http://127.0.0.1:4000" }
```

```yaml
port: 8080
proxy: http://127.0.0.1:4000
```

Throughput grows with `global.workers`, up to what the machine can give. For scripts that
measure requests per second and CPU cost per request on your own hardware, see
[`scripts/bench/`](scripts/bench/README.md); [docs/benchmarks.md](docs/benchmarks.md) has the
step-by-step reproduction, the reason CI uses one worker, and how to compare Conduit with another
proxy fairly.

## Limits you should know about

- **HTTP/3 (QUIC) is not terminated.** The HTTP side speaks HTTP/1.1 and HTTP/2; terminating HTTP/3
  depends on support in Pingora. A `udp` site still relays QUIC datagrams, so an HTTP/3 backend is
  reachable end to end: put a `udp` site on the QUIC port next to the HTTP site and let the backend's
  `Alt-Svc: h3=":443"` header point browsers at it (see [HTTP/3 (QUIC)](docs/protocols.md#http3-quic)).
- **TLS versions and cipher suites are not configurable.** `tls.versions` and `tls.ciphers` are
  rejected by `conduit validate` because the TLS layer offers no way to apply them.
- **Some settings need a restart:** `port`, `tls.cert` / `tls.key`, `proxyProtocol` policies,
  `workers`, `global.shutdownTimeoutSecs`, `global.admin.bind`, and adding, removing or changing a
  `tcp` or `udp` site. Other settings reload in place.
- **Certificates are loaded at start.** ACME renewals and files written through the Admin API
  reach the disk but are only served after a restart, so restart before the loaded certificate
  expires.
- **One worker thread by default.** Set `global.workers` to use more cores.
- **Scripts and plugins fail open.** If a Rhai script or a WASM plugin cannot be loaded or errors
  at run time, the problem is logged and the request continues. Do not rely on a script or plugin
  as your only access check.
- **The PROXY protocol** is read on plain HTTP, TLS, `tcp` and `udp` sites — on `udp` it is v2 only, one header in front
  of each datagram — and written to `tcp` upstreams only; writing it to an HTTP upstream is not supported (see
  [PROXY protocol](docs/configuration.md#proxy-protocol)).

## Editor integration (JSON Schema)

Conduit ships a [JSON Schema](schema/conduit.schema.json) for completion, hover docs and inline
validation in JSON and YAML configs.

**VS Code — JSON: add one line to your config:**

```json
{
  "$schema": "https://raw.githubusercontent.com/lopatnov/conduit/main/schema/conduit.schema.json",
  "port": 3000
}
```

**VS Code — JSON: workspace-wide (all `conduit*.json` files):**

<!-- docs-check: skip (an editor settings file) -->
```json
// .vscode/settings.json
{
  "json.schemas": [{
    "fileMatch": ["conduit.json", "conduit.*.json"],
    "url": "https://raw.githubusercontent.com/lopatnov/conduit/main/schema/conduit.schema.json"
  }]
}
```

**VS Code — YAML: add to `.vscode/settings.json`** (requires the
[YAML extension](https://marketplace.visualstudio.com/items?itemName=redhat.vscode-yaml)):

<!-- docs-check: skip (an editor settings file) -->
```json
// .vscode/settings.json
{
  "yaml.schemas": {
    "https://raw.githubusercontent.com/lopatnov/conduit/main/schema/conduit.schema.json":
      ["conduit.yaml", "conduit.yml", "conduit.*.yaml"]
  }
}
```

**IntelliJ / WebStorm:** Settings → Languages & Frameworks → Schemas and DTDs → JSON Schema
Mappings → add the URL `https://raw.githubusercontent.com/lopatnov/conduit/main/schema/conduit.schema.json`
with the file pattern `conduit*.json, conduit*.yaml`.

## Contributing

Contributions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a PR.

- **Bug reports** → [GitHub Issues](https://github.com/lopatnov/conduit/issues)
- **Security vulnerabilities** → [GitHub Security Advisories](https://github.com/lopatnov/conduit/security/advisories) (not public issues)
- **Questions and ideas** → [GitHub Discussions](https://github.com/lopatnov/conduit/discussions)
- **Found it useful?** A star on GitHub helps others discover the project

## Technologies stack

Conduit is written in Rust. The main building blocks, all under permissive open-source licences (the complete list, including the one weak-copyleft crate, `smartstring` under MPL-2.0, is in [docs/technologies.md](docs/technologies.md)):

| Technology | Role | Licence |
|---|---|---|
| [Cloudflare Pingora](https://github.com/cloudflare/pingora) | Proxy engine: connections, upstream pools, load balancing, caching | Apache-2.0 |
| [Tokio](https://tokio.rs) | Asynchronous runtime | MIT |
| [Axum](https://github.com/tokio-rs/axum) and [hyper](https://hyper.rs) | Admin API and upload listener | MIT |
| [rustls](https://github.com/rustls/rustls) with [aws-lc-rs](https://github.com/aws/aws-lc-rs) | TLS 1.2 and 1.3 | Apache-2.0 OR ISC OR MIT |
| [instant-acme](https://github.com/instant-labs/instant-acme) | Automatic certificates (ACME) | Apache-2.0 |
| [Rhai](https://rhai.rs) and [Wasmtime](https://wasmtime.dev) | Script and WebAssembly middleware | MIT OR Apache-2.0; Apache-2.0 WITH LLVM-exception |
| [Serde](https://serde.rs) | JSON and YAML configuration | MIT OR Apache-2.0 |
| [Prometheus](https://github.com/tikv/rust-prometheus) and [OpenTelemetry](https://opentelemetry.io) | Metrics and traces | Apache-2.0 |

The [full list with licences](docs/technologies.md) is in the documentation. Every crate that can end up in a binary,
with its licence text, is in [THIRD-PARTY-LICENSES.txt](THIRD-PARTY-LICENSES.txt): it is inside every release archive,
the Debian package, the npm package (gzipped) and the Docker image (`/licenses/`), and is attached to every release.

## License

[Apache 2.0](LICENSE) © 2024–2026 [Oleksandr Lopatnov](https://github.com/lopatnov)
