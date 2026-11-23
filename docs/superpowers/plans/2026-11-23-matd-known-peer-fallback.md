# matd known-peer fallback Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** matd remembers, per node, the last address CASE succeeded on and tries it when the mDNS answer is stale or missing.

**Architecture:** A small file-backed store (`mat-native::known_peers`) records `(ipv6, port, idle_ms, active_ms)` per node after every successful CASE. When an entry exists, `CaseEstablisher::establish_raw` races the mDNS path (known address appended as the last candidate) against a known-address path started after `KNOWN_PEER_GRACE`, via `race::race_staggered`, never sending two CASE attempts to the same address. Only matd passes a store; `mat` passes `None`.

**Tech Stack:** Rust 2021 (MSRV 1.87), tokio, `mat-controller::{case, race, kvs::fs_util}`, `tempfile` (dev).

**Spec:** `docs/superpowers/specs/2026-11-23-matd-known-peer-fallback-design.md`

## Global Constraints

- Public repo: no real IPs, prefixes, node ids or hostnames in code, tests or docs. Tests use `[::1]`, `2001:db8::/32`, `fe80::/10`.
- MSRV 1.87, edition 2021 (no let-chains).
- Multi-address CASE goes only through `case::establish_any` (AGENTS.md).
- Output schema, `ErrorKind`s, matd socket protocol, `CACHE_MISS_TIMEOUT` unchanged.
- File: `<store>/native_known_peers`, line form `<node_id> <ipv6> <port> <idle_ms> <active_ms>`, `#` comment lines; written whole via `atomic_replace` (0600) inside `spawn_blocking`; write failure = warn only.
- `KNOWN_PEER_GRACE` = 2 s. Version 1.41.0 (minor).
- `task check` green before every commit.

## Review Focus

1. op and subscription establishing the same node at once, both remembering: the file must end with the latest value (persist re-reads the map under the write lock).
2. Read-only or missing store directory: persist fails → warn, op still succeeds.
3. Hand-edited file with absurd MRP values: clamped to 1..=3_600_000 ms on load.
4. Link-local peer after a restart that changed the iface index: recalled with the current scope id.
5. Op deadline dropping the race mid-flight: both paths are plain futures in one task; nothing outlives the drop except an already-spawned persist.

---

### Task 1: `KnownPeers` store

**Files:**
- Modify: `crates/mat-controller/src/kvs.rs:565` (`pub mod fs_util;`), `crates/mat-controller/src/kvs/fs_util.rs` (`pub fn atomic_replace`)
- Create: `crates/mat-native/src/known_peers.rs` (store + its `#[cfg(test)] mod tests`)
- Modify: `crates/mat-native/src/lib.rs` (`pub mod known_peers;` and re-exports)

**Interfaces:**
- Produces:
  - `pub const KNOWN_PEERS_FILE: &str = "native_known_peers";`
  - `pub const KNOWN_PEER_GRACE: Duration = Duration::from_secs(2);`
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub struct KnownPeer { pub addr: Ipv6Addr, pub port: u16, pub idle_ms: u32, pub active_ms: u32 }`
  - `KnownPeer::from_established(peer: SocketAddr, mrp: &MrpConfig) -> Option<KnownPeer>` (None for IPv4)
  - `KnownPeer::socket_addr(&self, scope_id: u32) -> SocketAddr` (link-local gets `scope_id`, others 0)
  - `KnownPeer::mrp_config(&self) -> MrpConfig` (`initial_interval`/`active_interval` from the ms values, rest default)
  - `KnownPeers::load(path: PathBuf) -> KnownPeers`, `recall(&self, node_id: u64) -> Option<KnownPeer>`, `remember(&self, node_id: u64, peer: KnownPeer) -> bool` (true = changed), `persist(&self) -> io::Result<()>` (blocking), `len`/`is_empty`

- [ ] **Step 1: Write the failing tests** in `known_peers.rs`:
  - `missing_file_loads_empty`: `load(dir/"native_known_peers")` on an empty tempdir → `len() == 0`, `recall(7) == None`.
  - `remember_then_reload_roundtrips`: remember node 7 = `2001:db8::7` port 5540 idle 5000 active 300, `persist()`, `load` again → same `KnownPeer`.
  - `remembering_the_same_peer_is_not_a_change`: first `remember` → true, same value again → false, different port → true.
  - `bad_lines_are_skipped_and_good_lines_kept`: file with a comment, a valid line, `x y z`, a line with 4 fields, and a line with `idle_ms` 99999999 → only the valid line plus the clamped one load (`idle_ms == 3_600_000`).
  - `link_local_gets_the_current_scope_others_none`: `fe80::1` with scope 9 → `SocketAddrV6.scope_id() == 9`; `2001:db8::1` → 0.
  - `from_established_keeps_mrp_and_rejects_ipv4`: V6 peer + `MrpConfig { initial_interval: 5000ms, active_interval: 300ms, .. }` → those ms; a V4 peer → None.
- [ ] **Step 2: Run** `cargo test -p mat-native known_peers` — Expected: FAIL to compile (module missing).
- [ ] **Step 3: Implement** `known_peers.rs` and the two visibility changes. Map in `std::sync::Mutex<HashMap<u64, KnownPeer>>`; `persist` holds a separate write `Mutex<()>`, snapshots the map sorted by node id, writes header + lines through `atomic_replace`. `load` warns (tracing) per skipped line and on read errors other than NotFound.
- [ ] **Step 4: Run** `cargo test -p mat-native known_peers` — Expected: 6 passed.
- [ ] **Step 5: Commit** `feat(mat-native): KnownPeers — 最後に CASE が通ったアドレスの置き場`

### Task 2: establish races the mDNS path against the known address

**Files:**
- Modify: `crates/mat-native/src/lib.rs` (`CaseEstablisher` fields `known: Option<Arc<KnownPeers>>`, `known_grace: Duration`; `establish_raw`; helpers; `case_establisher` fills `known: None, known_grace: KNOWN_PEER_GRACE` until Task 3)
- Modify: `crates/mat-native/src/tests/dedicated_op_socket.rs` (the two `CaseEstablisher` literals get the new fields)
- Create: `crates/mat-native/src/tests/known_peer_fallback.rs`; Modify: `crates/mat-native/src/tests/mod.rs` (`mod known_peer_fallback;`)

**Interfaces:**
- Consumes: Task 1's `KnownPeers`, `KnownPeer`, `KNOWN_PEER_GRACE`.
- Produces (crate-private, used by tests):
  - `pub(crate) fn mdns_candidates(resolved: Vec<SocketAddr>, known: SocketAddr, known_started: bool) -> Vec<SocketAddr>` — not started: append `known` last unless present; started: remove `known`.
  - `pub(crate) enum PathErr { Failed(MatError), Yielded }`
  - `pub(crate) fn known_race_error(mdns: PathErr, known: PathErr, known_addr: SocketAddr) -> MatError` — both Failed: mdns kind, detail `"{mdns}; last-known address {addr}: {known}"`; mdns Yielded: the known error; known Yielded: the mdns error.

- [ ] **Step 1: Write the failing tests** in `known_peer_fallback.rs` (responders via `mat_controller::test_support::responder_task` on `[::1]:0`; a dead port = bind `[::1]:0`, read the port, drop the socket; fake resolvers return a fixed `ResolvedNode`/error after an optional delay; known peers use idle/active 50 ms):
  - `mdns_candidates_appends_known_last_once`, `mdns_candidates_drops_known_once_its_path_started`
  - `known_race_error_prefers_mdns_kind_and_mentions_known`, `known_race_error_uses_known_error_when_mdns_yielded`
  - `stale_mdns_answer_falls_back_to_known_peer`: resolver → dead port at once; known → live → establish Ok, `read_json` returns `false`.
  - `missing_mdns_answer_uses_known_peer_after_grace`: resolver sleeps 60 s; grace 100 ms; known live → Ok within 3 s.
  - `mdns_answer_wins_and_replaces_a_dead_known_peer`: resolver → live; known → dead → Ok; `recall` = live; the file contains the live port within 2 s.
  - `both_paths_failing_keeps_the_mdns_error_kind`: resolver → `DnssdError::Timeout` at once; known dead → `kind == Timeout`, detail contains `"last-known address"`.
  - `first_success_is_remembered`: no entry; resolver → live → after Ok, `recall` = live.
- [ ] **Step 2: Run** `cargo test -p mat-native known_peer_fallback` — Expected: FAIL to compile (helpers/fields missing).
- [ ] **Step 3: Implement.** `establish_raw`: recall → `None` keeps today's path; `Some(k)` runs `race_staggered(vec![Mdns, Known], self.known_grace, ..)` with two `AtomicBool`s (`known_started`, `mdns_covers_known`) plus `mdns_listed_known`. Mdns path: resolve → candidates via `mdns_candidates` (set `mdns_covers_known` when not started; empty → `Yielded`) → `establish_any(.., resolved.mrp_config())`. Known path: `mdns_covers_known` → `Yielded`; else set `known_started` → `establish_any(&[k_addr], .., &k.mrp_config())`. All failed → `known_race_error`. On success: warn `"{role} connected via last-known address; mDNS answer was missing or did not list it"` when `est.peer == k_addr && !mdns_listed_known`; then `remember` and, if changed, `spawn_blocking(persist)` with warn on error.
- [ ] **Step 4: Run** `cargo test -p mat-native` — Expected: all pass.
- [ ] **Step 5: Commit** `feat(mat-native): mDNS が古い・無いときは最後につながったアドレスでも CASE を張る`

### Task 3: matd wiring, docs, version

**Files:**
- Modify: `crates/mat-native/src/lib.rs` (`case_establisher(cfg, creds, resolver, known: Option<Arc<KnownPeers>>, scope_id)`, `Engine::build_with_resolver(cfg, resolver, known)`, `Engine::build` → `None`)
- Modify: `crates/mat-native/src/rotate_ipk.rs:196` (`None`), `crates/matd/src/native.rs:97-103,693-706` (pass-through / `None`), `crates/matd/src/main.rs:~198` (load from `store_path.join(KNOWN_PEERS_FILE)`, info-log the count, pass `Some`)
- Modify: `ARCHITECTURE.md` (bullet after "Silence-probe extension removed"), `AGENTS.md` (Backend: matd-only `native_known_peers`, machine-written, absent = empty), `Cargo.toml` + `Cargo.lock` (1.41.0)
- Test: `crates/mat-native/src/tests/known_peer_fallback.rs`

**Interfaces:**
- Consumes: Task 2's `CaseEstablisher.known`.
- Produces: the signatures above.

- [ ] **Step 1: Write the failing test** `case_establisher_passes_the_memory_through`: `case_establisher(&cfg, creds, resolver→live, Some(known.clone()), 0).establish(node)` → Ok and `known.recall(node)` = live.
- [ ] **Step 2: Run** `cargo test -p mat-native case_establisher_passes` — Expected: FAIL to compile (arity).
- [ ] **Step 3: Implement** the signature changes and matd wiring; update docs and bump to 1.41.0 (`workspace.package.version` and the four `path + version` deps).
- [ ] **Step 4: Run** `task check` — Expected: fmt, clippy, doc, device-core, tests all green.
- [ ] **Step 5: Commit** `feat(matd): 起動時に native_known_peers を読み、確立器に渡す（v1.41.0）`
