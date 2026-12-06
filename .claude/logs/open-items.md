# Ledger of noticed items (issues filed so that they are not forgotten)

Rule: `.claude/rules/workflow.md`, "The ledger". One line per issue: what, where it was found, status. At the end of a task each
open line is fixed or put to the owner as "do we do #N?"; the line is deleted (or marked done) when the issue is closed. The
list is also regenerable from GitHub: `gh issue list --label fast-follow`. **Before a merge and at the end of a task run
`python3 scripts/ledger-check.py --pr <N> --since <day the task began>`** (#685): it prints the open lines as the to-do list and
exits 1 when the ledger, the PR's "Found while here" table and the open `fast-follow` issues disagree.

| Issue | What | Found in | Status (2026-11-09) |
|---|---|---|---|
| #723 | securityHeaders: Strict-Transport-Security is sent over plain HTTP (RFC 6797 section 7.2) | filed by the owner, 2026-11-14 | open (not mine; listed so the ledger and the fast-follow issues agree) |
| #724 | limits.maxBodyBytes: a chunked body over the limit is truncated and forwarded instead of refused with 413 | filed by the owner, 2026-11-14 | open (not mine; listed so the ledger and the fast-follow issues agree) |
| #737 | feature warnings and `conduit features` miss a `cache` block on `routes[].proxy` and a `redis://` cache store | the `disk-cache` gate (#645) | done in the disk-cache PR (2026-11-14, pulled in at the end): one walk over every proxy route of a site (`proxy` map and `routes[]`), a `redis://` cache store needs `redis` |
| #725 | tcp proxy: a connect failure drops the client's connection instead of trying the next target | filed by the owner, 2026-11-14 | open (not mine; listed so the ledger and the fast-follow issues agree) |
| #645 | disk-cache is a marker feature | balancer work (#631) | done in the disk-cache PR (2026-11-14): the disk store is behind `disk-cache`, which is in `standard`, `gateway` and `full` |
| #714 | kube 5.0.0 (#694): needs `k8s-openapi` 0.29, a Kubernetes minimum-version decision (`v1_32` is gone) and a fix of `conduit-k8s` | the Dependabot triage of 2026-11-13 | done in the deps PR (2026-11-14, owner away: decided by me): `v1_33` (the oldest set 0.29 offers), kube 5.1, `conduit-k8s` needed no code change; kube 5.1 needs Rust 1.95, so the crate carries its own `rust-version` and the `msrv` job no longer checks `kubernetes` |
| #712 | npm: the package of 2.3.0 was refused by the registry (413, 208.7 MB): the binaries leave the package, the launcher downloads them | the release of 2.3.0 (owner) | done in this PR (2.3.1): the package is ~12 kB, the binary is fetched at install and at the first run, with source and destination shown |
| #711 | CI: the tests of the npm package (`npm/test`) are not run by any job | the same investigation | done in this PR: the job `npm-package` (Node 18 and 24) runs them |
| #710 | CI: SonarCloud analysis fails on every fork and Dependabot PR (no `SONAR_TOKEN`) | the merge of #703 (Gitar) | done in PR #703 (owner: "хорошая идея"): the job checks for the token and skips the scan with a notice |
| #709 | tests: the integration-test harness honours `HTTP_PROXY`/`HTTPS_PROXY`, so every test fails behind a proxy | CodeRabbit on #703 | done in the fast-follow PR (2026-11-14): `common::get`/`local_client`/`local_client_builder` replace the ~270 proxy-reading calls in `tests/*.rs`; a note in the testing skill |
| #704 | h2 integration tests are absent, but should be | owner, 2026-11-12 | done in PR #703: `tests/h2_authority.rs` and the Docker end-to-end harness `scripts/e2e/` |
| #700 | upload: the 5 GiB request ceiling is hard-coded, undocumented and silently caps a larger per-site limit | owner's question during #696 | done in PR #699 |
| #696 | 32-bit targets (i686 Linux/Windows, ARMv6/ARMv7) and the Android targets: probe builds, then ship what builds | owner's question on rustc and targets, 2026-11-11 | done in PR #699: the four 32-bit Linux targets and Windows ARM64 ship; i686 Windows waits for Pingora (#701, cloudflare/pingora#1119 and cloudflare/pingora#1120); Android is not supported by Pingora |
| #702 | upload: removing the files of a refused request unlinks large files on an async worker (`SavedFiles::drop`) | security review of #699 (LOW) | done in PR #699 (owner: "Конечно"): the error path awaits `discard()` on the blocking pool, the `Drop` of a cancelled request hands the paths to it |
| #706 | proxy: a top-level `targets` key is a route named "targets"; three examples were written that way and validate said nothing | the smoke test of #699 (2026-11-13) | done in PR #699: `validate` warns, the examples and the recipe fixed, `check_doc_configs.py` fails on the warning |
| #708 | CI and docs: Docker 29.4.2's default seccomp profile refuses `socket()` to 32-bit x86 processes (ubuntu-latest is now 26.04; fixed in Docker 29.4.3) | the CI of #699 (2026-11-13) | partly done: pinned to `ubuntu-24.04` in #699; `timeout-minutes` on every job of ci.yml in the fast-follow PR; open: unpin when the runner has Docker 29.4.3 or later (GitHub's to update) |
| #707 | upload: `SavedFiles::drop` can abort the process if the OS cannot start a blocking thread during a panic | security review of #699 (LOW) | done in the fast-follow PR (2026-11-14): the refused `spawn_blocking` is caught and the files are removed inline |
| #701 | release: add i686-pc-windows-msvc once a Pingora release compiles on 32-bit Windows | #696 | open, waits for Pingora |
| #697 | ledger-check hardening: Windows cwd lookup of `gh`, no subprocess timeout, `RecursionError`, glued `PR#N` | security review of #686 | done in PR #699 |
| #677 | flaky server start in the integration tests | full test run for #678 | harness improved in PR #683 (stderr kept, one retry); open until the cause is named |
| #676 | serde_yaml is unmaintained (RUSTSEC-2024-0449) | OSV | PR #678 closed by the owner, waits for Pingora (cloudflare/pingora#1117); reopen then |
| #673 | RISC-V release build is not run under QEMU in CI | 2.2.1 | open |
| #671 | Windows ARM64 release | 2.2.0 | open, waits for a green windows-11-arm job |
| #670 | systemd unit: more hardening directives | .deb | open |
| #663 | Rhai guide test reads fences by the CommonMark rule | #662 | done in the second fast-follow PR (2026-11-14): both guide tests read fences by the CommonMark rule through one shared file (`crates/conduit-script-rhai/tests/common/fences.rs`, included by path in the WASM test, which stays out of its package) |
| #661 | wasm/rhai: one file reader, compile once per reload | #566 | Rhai half done in the fast-follow PR (bounded reader); open: compile a WASM module once per reload (needs a measurement) and the FIFO swap between check and open |
| #659 | build the C, Go and Zig samples of the WASM guide in CI | #565 | open |
| #658 | flaky dns::resolve_socket_addr_hostname_respects_timeout | a docs PR | done in the fast-follow PR (2026-11-14): the test uses a resolver that never answers |
| #684 | libyaml folds leading/trailing blanks on the first line of a block scalar or a continuation line of a multi-line quoted scalar: `interpolate_yaml` does not guard it | security review of #683 | open |
| #633 | split the production files over 400 code lines: `wasm.rs` (614), `filter.rs` (520), and since #683 `conduit-config-core/src/env.rs` (415, to go with #684) | code-length reports | open |
| #619 | Windows #600 follow-ups: placeholders, ReFS, symlink-converted dirs (needs those environments) | #600 | open, waits for the environments |
| #643 | groups: a dead group is not failed over; backup, retry and mirror not applied to a grouped route | balancer work (#631) | open (predates the ledger) |
| #644 | sticky: ignored on routes with groups without a warning; cookie has no Secure/Max-Age | balancer work (#631) | sticky warnings done in the fast-follow PR (groups, strict without secret); open: `Secure`/`Max-Age` of the cookie, a distinct reason for the strict refusal (wire-visible change) |
| #647 | perf: four upstreams give 10-20% less throughput than one, for every strategy | balancer work (#631) | open (predates the ledger) |
| #651 | half-open: the probe offer should be claimed by the pick that selects the upstream | balancer work (#631) | open (predates the ledger) |
| #653 | health checking fully configurable (`timeoutMs` done in #683; method, pass criteria, request-driven probing, per-upstream off, half-open timings remain) | balancer work (#631) | open (partly done) |
| #655 | SIGTERM: exit as soon as in-flight requests are done instead of sleeping the whole grace period | #489 | open (predates the ledger) |
| #757 | TCP, пункты 4-5: диапазоны портов и UDP (отдельные PR с prior-art комментариями); #42: приём PROXY protocol на обычном HTTP остаётся после #770 | PR #769, #770, #778 | open (обновлено 2026-11-21: п. 1 #769 и п. 3 #778 готовы; п. 2 частично готов — TCP/HTTPS и TCP-апстрим в #770, HTTP-приём ведётся в #42; п. 4-5 открыты) |
| #800 | e2e (Kubernetes, k3s): the first request by Service name runs before the cluster DNS serves; the job fails with `curl: (6) Could not resolve host: conduit` (2 of the 64 runs that reached the scenario in the last 80 CI runs) | PR #799 | done in PR #799 (2026-12-05, pulled in at the end): the scenario waits until the client pod reaches the Service by name |
