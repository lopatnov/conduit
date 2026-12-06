//! Port ranges on `tcp` sites (`port: "A-B"`, issue #757): every port of the range is one endpoint of the same
//! service — so it serves connections, and the site's caps count the whole range — and a configuration that would
//! not work (a range on an HTTP site, one that holds 0 or more than [`MAX` ports], overlapping listeners) is refused
//! at validation.
//!
//! The bare-host target (reached on the port the client connected to) needs an upstream that listens on the same
//! port number as the Conduit listener, which one machine cannot hold twice: it is proven by unit tests of
//! `Target::address` (`crates/conduit-tcp`) and by the e2e scenario `scripts/e2e/tcp-port-ranges.sh`, whose backend
//! is another container.

mod common;

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use serial_test::serial;

/// Whether a wildcard and a loopback bind of `port` both succeed, the same probe `free_port` uses.
fn bindable(port: u16) -> bool {
    TcpListener::bind(("0.0.0.0", port)).is_ok() && TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// The first port of `n` consecutive free ones. `free_port` walks a counter below the ephemeral range, so each
/// call advances past the last answer; the loop keeps going until a whole run of `n` is free at once.
fn free_consecutive_ports(n: u16) -> u16 {
    loop {
        let first = common::free_port();
        if (0..n).all(|k| bindable(first + k)) {
            return first;
        }
    }
}

/// An Admin API port outside `[first, last]`: the two counters share the 10000–19999 band, so the admin port
/// can land inside the range the site is about to claim, which validation rightly refuses.
fn free_admin_port_outside(first: u16, last: u16) -> u16 {
    loop {
        let p = common::free_port();
        if !(first..=last).contains(&p) {
            return p;
        }
    }
}

/// An echo backend that answers every line with `echo: ` in front of it; returns its port.
fn spawn_echo() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind echo backend");
    let port = listener.local_addr().expect("local_addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = [0u8; 256];
            let mut got = Vec::new();
            while !got.ends_with(b"hi\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                }
            }
            let _ = stream.write_all(b"echo: ");
            let _ = stream.write_all(&got);
        }
    });
    port
}

/// Send `hi\n` to `port` and read what comes back until the line ends.
fn exchange(port: u16) -> std::io::Result<String> {
    let stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    exchange_on(&stream)
}

/// Send `hi\n` through an open connection and read what comes back until the line ends. A closed or refused
/// connection is not an error here — an empty line comes back — so a caller can tell a refusal from a reply.
fn exchange_on(stream: &TcpStream) -> std::io::Result<String> {
    let mut stream = stream;
    stream.write_all(b"hi\n")?;
    let mut out = Vec::new();
    let mut byte = [0u8; 1];
    while byte[0] != b'\n' {
        if stream.read(&mut byte)? == 0 {
            break;
        }
        out.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// A held connection proven admitted: one line through to the echo backend, `echo: hi` back. The readiness probe
/// of [`common::TestServer`] opens a connection of its own, which may still hold a cap slot when the test starts
/// (its EOF is processed after the accept loop has taken the next connections from the backlog), so an early
/// attempt can be refused for a moment; the caller retries until the slot is free and the connection is in.
fn admitted(port: u16) -> TcpStream {
    for _ in 0..25 {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect under the cap");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("read timeout");
        if exchange_on(&stream).ok().as_deref() == Some("echo: hi\n") {
            return stream;
        }
        drop(stream);
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("no connection on {port} was admitted within the retries");
}

/// A refusal is the server closing the connection before any reply: an empty read (EOF), a reset or a broken
/// pipe. Our own read timing out on a connection it left open proves nothing, so it fails the test.
fn assert_refused(result: &std::io::Result<String>, what: &str) {
    match result {
        Ok(reply) => assert!(
            !reply.contains("echo:"),
            "{what}: the connection was served: {reply:?}"
        ),
        Err(e) => assert!(
            matches!(
                e.kind(),
                ErrorKind::UnexpectedEof
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::BrokenPipe
            ),
            "{what}: expected the server to close the connection, got {e:?}"
        ),
    }
}

/// Every port of a range is a working listener of the same site.
#[test]
#[serial]
fn every_port_of_a_range_serves_connections() {
    let first = free_consecutive_ports(2);
    let echo = spawn_echo();
    let admin = free_admin_port_outside(first, first + 1);
    let _server = common::TestServer::start_with_config(
        first,
        admin,
        serde_json::json!({
            "global": { "admin": { "bind": format!("127.0.0.1:{admin}") } },
            "sites": [{
                "port": format!("{first}-{}", first + 1),
                "tcp": { "targets": [format!("127.0.0.1:{echo}")] },
            }]
        }),
    );

    assert_eq!(
        exchange(first).expect("the first port answers"),
        "echo: hi\n"
    );
    assert_eq!(
        exchange(first + 1).expect("the second port answers"),
        "echo: hi\n"
    );
}

/// The caps are per **site**: a connection over `maxConnections` is refused on either port of the range, and the
/// two held connections may sit on different ports of it.
#[test]
#[serial]
fn the_site_cap_counts_the_whole_range() {
    let first = free_consecutive_ports(2);
    let echo = spawn_echo();
    let admin = free_admin_port_outside(first, first + 1);
    let _server = common::TestServer::start_with_config(
        first,
        admin,
        serde_json::json!({
            "global": { "admin": { "bind": format!("127.0.0.1:{admin}") } },
            "sites": [{
                "port": format!("{first}-{}", first + 1),
                "tcp": { "targets": [format!("127.0.0.1:{echo}")], "maxConnections": 2 },
            }]
        }),
    );

    // two held connections, one per port, fill the site. `admitted` retries past the readiness probe's slot, so
    // when both are in, the cap of 2 is provably held by connections of this test — and nothing else can get in.
    let held: Vec<TcpStream> = [first, first + 1].iter().map(|p| admitted(*p)).collect();

    // the third and the fourth — on either port — are closed at once
    let refused = exchange(first);
    assert_refused(&refused, "maxConnections 2: the third connection");
    let refused = exchange(first + 1);
    assert_refused(&refused, "maxConnections 2: the fourth connection");
    drop(held);
}

/// The port itself: a range is only for a `tcp` or `udp` site, holds at most 1024 ports, never 0, and never runs backwards;
/// overlapping listeners (two `tcp` sites, an HTTP site, the Admin API port) are refused. A plain number stays
/// valid, and a well-formed range validates clean.
#[test]
fn the_range_form_is_refused_where_it_would_not_work() {
    use conduit::config::{from_str, validate::validate};

    let errors_of = |json: &str| {
        let config = from_str(json).expect("parses");
        validate(&config)
    };

    // a plain number is untouched
    assert!(
        errors_of(r#"{ "port": 5432, "tcp": { "targets": ["db:5432"] } }"#).is_empty(),
        "a single-port tcp site stays valid"
    );
    assert!(
        errors_of(r#"{ "port": "5000-5010", "tcp": { "targets": ["db"] } }"#).is_empty(),
        "a range site with a bare-host target is valid"
    );

    // a range on an HTTP site
    let errors = errors_of(r#"{ "port": "5000-5010", "proxy": "http://app.internal:8080" }"#);
    assert!(
        errors
            .iter()
            .any(|e| e.path == "sites[0].port" && e.message.contains("only for a tcp")),
        "a range on an HTTP site was not refused: {errors:?}"
    );

    // 0 inside a range, an inverted range, and one over the cap
    for (range, why) in [
        ("\"0-1023\"", "0 in the range"),
        ("\"5010-5000\"", "an inverted range"),
        ("\"1000-2025\"", "more than 1024 ports"),
    ] {
        let errors = errors_of(&format!(
            r#"{{ "port": {range}, "tcp": {{ "targets": ["db:5432"] }} }}"#
        ));
        assert!(
            errors.iter().any(|e| e.path == "sites[0].port"),
            "{why} was not refused: {errors:?}"
        );
    }

    // two tcp sites whose ports overlap
    let errors = errors_of(
        r#"[
            { "port": "5000-5010", "tcp": { "targets": ["a:1"] } },
            { "port": 5005, "tcp": { "targets": ["b:1"] } }
        ]"#,
    );
    assert!(
        errors
            .iter()
            .any(|e| e.path == "sites[1].port"
                && e.message.contains("already used by a TCP proxy site")),
        "an overlapping tcp range was not refused: {errors:?}"
    );

    // an HTTP site on a port inside the range
    let errors = errors_of(
        r#"[
            { "port": "5000-5010", "tcp": { "targets": ["a:1"] } },
            { "port": 5005, "proxy": "http://app.internal:8080" }
        ]"#,
    );
    assert!(
        errors
            .iter()
            .any(|e| e.path == "sites[1].port"
                && e.message.contains("already used by a TCP proxy site")),
        "an HTTP site inside a tcp range was not refused: {errors:?}"
    );

    // the Admin API port inside the range: refused when global.admin.bind listens on it, allowed when
    // global.admin.bind is absent (the Admin HTTP server does not bind without bind) or uses ephemeral port 0
    let errors = errors_of(
        r#"{
            "global": { "admin": { "bind": "127.0.0.1:2019" } },
            "sites": [{ "port": "2000-2020", "tcp": { "targets": ["a:1"] } }]
        }"#,
    );
    assert!(
        errors
            .iter()
            .any(|e| e.message.contains("Admin API port 2019")),
        "the Admin API port inside a range was not refused: {errors:?}"
    );
    let errors = errors_of(
        r#"{
            "global": { "admin": { "bind": "127.0.0.1:2019" } },
            "sites": [{ "port": 2019, "tcp": { "targets": ["a:1"] } }]
        }"#,
    );
    assert!(
        errors
            .iter()
            .any(|e| e.message.contains("Admin API port 2019") && !e.message.contains("range")),
        "single-port conflict message should not mention a range: {errors:?}"
    );
    for allowed in [
        r#"[{ "port": "2000-2020", "tcp": { "targets": ["a:1"] } }]"#,
        r#"{
            "global": { "admin": { "token": "only-background-tasks" } },
            "sites": [{ "port": 2019, "tcp": { "targets": ["a:1"] } }]
        }"#,
        r#"{
            "global": { "admin": { "bind": "127.0.0.1:0" } },
            "sites": [{ "port": 0, "tcp": { "targets": ["a:1"] } }]
        }"#,
    ] {
        let errors = errors_of(allowed);
        assert!(
            !errors.iter().any(|e| e.message.contains("Admin API port")),
            "false Admin API port conflict for {allowed}: {errors:?}"
        );
    }
}
