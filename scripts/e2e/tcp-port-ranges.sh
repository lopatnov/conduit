#!/usr/bin/env bash
# Scenario: port ranges on `tcp` sites (`port: "A-B"`; issue #757), with real clients.
#
#   scripts/e2e/tcp-port-ranges.sh BINARY      (or through run.sh)
#
# An echo server on every port of the range (answers every line with its own listening port in front of it) behind
# one Conduit TCP site on the range 9300-9302 with a bare-host target, so every port of the range is reached on the
# port the client connected to. Needs `--features tcp` in the binary.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
. "$here/lib.sh"

[ "$#" -eq 1 ] || { echo "usage: $0 BINARY" >&2; exit 2; }
e2e_init "$1"
e2e_build_client
e2e_network

# The backend answers with the local port of the accepted connection, so a client can tell which of the
# backend's ports it reached; it listens on every port of the range, which a bare-host target needs.
docker run -d --name "conduit-e2e-tcprange-echo-$E2E_ID" --network "$NET" --ip 192.0.2.32 --network-alias range.test \
  conduit-e2e-client python3 -c '
import socketserver
import threading
class H(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.sendall(f"port {self.request.getsockname()[1]}\n".encode())
        while True:
            d = self.request.recv(65536)
            if not d:
                break
            self.request.sendall(d)
class S(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True
for port in (9300, 9301, 9302):
    threading.Thread(target=S(("0.0.0.0", port), H).serve_forever, daemon=True).start()
threading.Event().wait()
' >/dev/null
E2E_WHO="${E2E_WHO:-} conduit-e2e-tcprange-echo-$E2E_ID"

cat > "$WORK/conduit.yaml" <<'YAML'
sites:
  - port: "9300-9302"        # the range: three listeners, one site, one proxy
    tcp:
      targets: ["range.test"]  # a bare host: reached on the port the client connected to
YAML

docker rm -f "$APP" >/dev/null 2>&1 || true
docker run -d --name "$APP" --network "$NET" --ip 192.0.2.20 --network-alias app.test \
  -v "$BIN:/usr/local/bin/conduit:ro" -v "$WORK:/conf:ro" "$CONDUIT_IMAGE" conduit -c /conf/conduit.yaml >/dev/null
for p in 9300 9301 9302; do
  up=
  for _ in $(seq 1 50); do
    if client sh -c "nc -z -w 1 app.test $p"; then up=1; break; fi
    sleep 0.5
  done
  [ -n "$up" ] || fail "the TCP proxy does not accept connections on $p"
done
e2e_prove_isolation

# Every port of the range relays to the backend's same port.
for p in 9300 9301 9302; do
  got=$(client python3 -c "
import socket
s = socket.create_connection(('app.test', $p), timeout=5)
print(s.recv(16).decode().strip())
" | tr -d '\r')
  [ "$got" = "port $p" ] || fail "a client on $p reached '$got', expected the backend's port $p"
  ok "a client on $p reaches the backend's port $p ($got)"
done

echo "tcp-port-ranges scenario passed"
