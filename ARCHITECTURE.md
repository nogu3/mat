# Architecture and Design

This document explains why `mat` is built the way it is. For how to use it, see
[README.md](./README.md). For the rules an AI agent must follow when working in
this repo, see [CLAUDE.md](./CLAUDE.md).

`mat` is a CLI for controlling Matter devices. It drives a native,
from-scratch Rust Matter controller (crate `mat-controller`, in this
workspace) in-process and returns pure structured JSON, normalized to `mat`'s
own schema — one clean JSON object per command. (`chip-tool` was the backend
through Phase 5 M8c-2; it was fully retired in 0.22.0 / M8c-3 — see
["Backend: native"](#backend-native-chip-tool-retired-in-0220) below.)

`mat` is AI-native and UNIX-friendly:
- stdout is pure structured JSON (one command = one JSON object).
- diagnostics and machine-readable errors go to stderr.
- the exit code lets the caller branch on the result.

`mat` makes no assumptions about its caller. It is a standalone Matter controller
CLI: a shell, a script, or a higher-level program can drive it. Whatever sits
above it is not `mat`'s concern.

---

## What `mat` does and does not do

### `mat` is responsible for
- A consistent UX over a native Matter controller (`mat-controller`, driven
  in-process — no external controller subprocess).
- Emitting the result in `mat`'s own JSON schema.
- Managing fabric credentials (Root CA, our own NOC, commissioned nodes) in a
  local key-value store (KVS).
- Commissioning: joining a fabric and sharing devices with other admins.

### `mat` is NOT responsible for
- **Resolving human names to (node_id, endpoint, cluster).** `mat` takes a
  numeric `node_id`. Mapping human-facing names is out of scope — with one
  narrow exception: if an optional `<store>/aliases.toml` exists, the CLI
  layer resolves node / group / endpoint aliases to numbers right after arg
  parsing, before dispatch. The wire and the backend (native / `matd`)
  always see numbers; a missing file is exactly the traditional behavior.
  Cluster / command / attribute names are unaffected (chip-tool notation
  only, no aliasing).
- **Scheduling, daemons, or holding state** (except the credential KVS, below).
- **Session cache, subscriptions, freshness.** `mat` is one-shot and caches
  nothing. Keeping sessions warm is the job of the resident binary `matd` (a
  separate binary in this repo, see below), not `mat`.
- **Logical groups** ("the 7 lights in the living room"). That naming concern is
  out of scope. See "Two kinds of groups" below.
- **Being a Matter device (a bridge).** `mat` only controls Matter devices. Re-
  publishing non-Matter devices as Matter devices for Alexa / Apple / Google is a
  separate kind of program that *becomes* a Matter device. That does not mix
  into the `mat` / `matd` binaries; the device role lives alongside them as the
  sibling crate `mat-device` plus a separate binary `matv` (see the 2026-08-15
  spec). Mixing controller and device *inside `mat`/`matd`* would turn the tool
  into a home automation hub, which is not the goal.
- **Scenes, automation, and voice/UI entry points.** "Set many devices to this
  state" logic, and the triggers for it, are out of scope. `mat` fires one shot
  at one device.

---

## Why `mat` is stateful

A pure one-shot, connectionless model (a single fire-and-forget UDP datagram per
command, no auth, each command independent) is not possible for Matter.

To read / write / invoke, you need: (1) to be a fabric member (Root CA + your own
NOC), (2) a CASE session with the device (a Sigma handshake), and (3) to have
commissioned the device once and kept its credentials. So **some persistent
state must exist somewhere.** A pure stateless design is impossible.

### The answer: one-shot interface + persistent credentials
- **The process is one-shot.** `mat read` / `mat write` finish in one call and
  exit.
- **Only credentials live on disk.** This is the same UNIX model as `git`
  (depends on `.git`) or `ssh` (depends on `~/.ssh`) while each command is
  one-shot.
- **A single call is allowed to be slow.** Each one-shot pays mDNS resolution
  plus a CASE handshake (hundreds of ms to seconds). `mat` does not cache this
  away (design rule 4). Use cases that need speed run the resident binary `matd`,
  which keeps warm sessions. `mat` itself stays one-shot. Do not break this line.

---

## Matter and Thread

"Operate Matter/Thread" mixes two layers. Thread is an IPv6 mesh (802.15.4) at
the **network layer**. Matter is the **application layer** on top. You always
talk to a device with Matter.

- A Thread device and a Wi-Fi/Ethernet Matter device look the **same** to the
  controller once the Thread device is on IPv6 through a Thread Border Router.
- So there is only one tool: `mat`, a Matter controller CLI. **Thread is
  transparent** and does not appear in `mat`'s command set.
- Managing the Thread network itself (Border Router dataset, etc.) is **out of
  scope**. Leave it to the OS / Border Router.

### Thread diagnostics (`mat diag thread`)

The one place Thread shows up in the command set is read-only diagnostics:
`mat diag thread <node_id>` reads the Thread Network Diagnostics cluster
(0x0035) from one node several times and returns a single snapshot (role,
routing, neighbor/route tables, counters). This stays inside the rules above —
it is plain Matter attribute reads against one device, not Thread network
management, and there is no Border Router access. It is one-shot like every
other `mat` command and runs only on the native direct path (not via
`--matd`).

---

## Fabric ownership (multi-admin)

`mat` **owns its own fabric**. It acts as one more admin, next to other admins
like Home Assistant or Apple Home. A Matter device can belong to many fabrics at
once (multi-admin), so `mat` can run alongside them.

### Two ways to commission (native, `mat commission`)
A Matter setup code (QR or 11-digit) is passed the same way to
`mat commission --setup-code <code>` (native PASE;
`mat-native::commission` auto-selects on-network mDNS vs. BLE+Thread — see
["Backend: native"](#backend-native-chip-tool-retired-in-0220)). Only the
source of the code differs.

1. **First commission** (a factory-reset device): use the printed setup code.
2. **Multi-admin join** (a device already commissioned by another admin): the
   printed code does not work (the device left commissioning mode). The existing
   admin opens a commissioning window, which gives a one-time code, and `mat`
   joins with it.

In practice (2) is the common path: a device often already belongs to another
admin's fabric, so the daily flow is "open share on the other admin -> join with
the issued code."

### Sharing your own devices (`mat open-window`)
To share a device that `mat` owns with another controller (Alexa / Apple /
Google), `mat` can open a commissioning window (native `OpenCommissioningWindow`
over the existing operational session).

- The JSON output includes **both** `manual_code` (11-digit) and `qr_payload`
  (the `MT:...` string): `{ "node_id", "manual_code", "qr_payload", "expires_at" }`.
- **Rendering the QR image is not `mat`'s job.** stdout stays pure JSON with the
  `qr_payload` string only. Drawing the QR is out of scope. Do not mix human
  decoration into stdout.
- **"Share many devices in one QR" is not possible in Matter** (multi-admin is
  one commission per device). One QR showing many devices always means a
  **bridge** (one Matter node that fronts many), which is a separate project, not
  `mat`. `mat open-window` shares native Matter devices one at a time.

### Notes
- **Fabric count limit.** A device advertises how many fabrics it supports in the
  Operational Credentials cluster. A cheap node may support only ~5, so several
  admins plus `mat` can use up the slots.
- **Bridge vs native.** If a hub exposes Zigbee sensors as a Matter bridge, `mat`
  does multi-admin with **the one hub**, and the sensors appear as bridged
  endpoints. For native Matter-over-Thread, each device is commissioned
  individually.

---

## Backend: native (chip-tool retired in 0.22.0)

`mat`'s backend is a **native, from-scratch Rust Matter controller** (crate
`mat-controller`, driven through the shared `mat-native` engine) — TLV, CASE,
IM, groupcast, mDNS, and commissioning (on-network + BLE+Thread) all run
in-process. There is no `chip-tool` (or any other external controller)
subprocess.

- **Route selection is per-op:** matd auto-discovery (if a `matd` answers the
  probed socket) -> `mat`'s own native direct path. See
  [Routing through `matd`](./docs/commands.md#routing-through-matd) and
  [Native backend internals](./docs/commands.md#native-backend-internals) for
  interface autodetect (`MAT_IFACE` / `MAT_MATD_IFACE`), fabric index, warm
  vs. one-shot sessions, the shared groupcast counter, epoch adoption, and the
  generic write/invoke value-encoding rule (scalars as literals,
  lists/structs as JSON from the generated type table).
- **First-fabric bootstrap** is `mat fabric init` (random-epoch IPK). A fabric
  first created by `chip-tool` is handled by verifying its fixed epoch
  against the KVS materials and adopting it (persisted to
  `mat/f/<idx>/ipk-epoch`), so pre-M8c-3 fabrics keep working. IPK rotation
  (`mat fabric rotate-ipk`) keeps its state in the same namespace
  (`ipk-epoch-next` while pending, `ipk-epoch-prev` after commit) and
  distributes `{current, new}` to every node before switching the controller
  in one transaction.
- `mat` is the sole owner/writer of the persistent Matter KVS (chip-tool INI
  compatible form: keysets, operational credentials, group tables, the
  group-send counter) — see [Credential store](#credential-store-kvs) below.

### History: why `chip-tool` first, and why it was retired
Through Phase 5 M8c-2, `mat` drove CSA's reference `chip-tool` binary as a
subprocess and turned its log-style text output into JSON. That was the
pragmatic starting point: `chip-tool` had the fullest spec coverage (including
groupcast, which had no other easy path), was easy to debug against (Matter
forums and docs are all written in `chip-tool` commands), and fit a simple
subprocess-and-exit model. The recurring cost was a fragile text parser (the
`Data = ...` convention, coarse exit codes needing stdout/stderr
reclassification) that had to be re-pinned against every `chip-tool` version.
Phase 5 (decided 2026-07-10) replaced this piece by piece with a from-scratch
Rust controller library, crate `mat-controller`, until milestone M8c-3
(0.22.0) retired `chip-tool` entirely and deleted its text parsers — see the
Phase 5 record below for the milestone-by-milestone history.

### The backend is replaceable (adapter boundary)
`mat` couples to the backend through **only `mat`'s own JSON schema**.
Subcommands and output schema do not change; a future replacement is still one
adapter behind that schema (see "Phase 5" below for the current native
backend's decision record and milestones).

---

## Design rules (must follow)

1. **Protocol code lives only in the backend crates.** TLV, CASE, session
   crypto, multicast routing — all of it belongs to `mat-controller` /
   `mat-native` (Phase 5) and nowhere else. The `mat` CLI and `matd` command
   layers never speak the protocol. As of M8c-3 the native backend is the
   only path (`chip-tool` is retired).
2. **stdout is pure structured JSON only.** Emit the result in `mat`'s schema.
   No human decoration (color, progress, interactive prompts).
3. **Diagnostics go to stderr as structured logs** (`tracing`).
4. **Hold no state except the credential KVS.** No session-cache DB, no daemon, no
   internal scheduler.

---

## Credential store (KVS)

### Location and ownership
- Default path: `$XDG_CONFIG_HOME/mat/` (default `~/.config/mat/`). It holds the
  Root CA, the controller's keys/cert, commissioned nodes' ledger, and the
  Matter KVS (keysets, operational credentials, group tables, the group-send
  counter) in `chip-tool`-compatible INI form — `mat` is the sole owner/writer
  since M8c-3.
- Override with `--store <path>` or the `MAT_STORE` env var.
- **Credentials are never committed** (the repo is public). `.gitignore` excludes
  them.

### Samples and tests in the repo
- Samples use **dummy values only** (e.g. RFC 5737 `192.0.2.0/24`). Never commit
  real IPs, real node_ids, or real certificates.

---

## `mat` and `matd`

This repo ships two binaries from one install:

```
        a shell, a script, or any higher-level caller
                          |
          +---------------+----------------+
          v                                v
   mat  (one-shot; credential KVS only)   matd (resident; Phase 4)
       \   mat-native::Engine (in-process)  \  warm mat-native::Engine(s) / unix socket
        \                                     \
         +------------------+------------------+
                            v
              mat-controller (TLV / CASE / IM / mDNS / commissioning,
                              in-process — no subprocess)
                            v
        real Matter devices (Thread / Wi-Fi / Ethernet)
```

- **`mat`** is the one-shot CLI. It builds a native `mat-native::Engine`
  in-process, runs one command, and exits. Design rule 4 (no daemon / cache
  inside `mat`) always holds.
- **`matd`** is the resident binary (Phase 4). It holds a warm native `Engine`
  per node (CASE/Sigma sessions) so repeated Matter calls skip the handshake —
  the same model as ssh `ControlMaster`/`ControlPersist`. `matd` is allowed to
  be resident precisely because it is a **separate binary and layer**, not
  `mat`. `mat` **auto-detects** a running `matd` by default (a connect probe on
  the default socket, falling back to its own native direct path when nothing
  answers); `--matd`/`MAT_MATD=1` force the matd path, `MAT_MATD=0` disables
  probing entirely. The default socket lives under `$XDG_RUNTIME_DIR` only
  (no `/tmp` fallback — a shared `/tmp` lets another user plant a fake
  socket); the socket file is `0600` (its mode is the only access control) and
  a request line is capped at 1 MiB.
- **Op budget (deadline), Issue #16.** A single-node op carries a relative-ms
  budget end to end: `mat`'s `--op-timeout-ms` becomes `deadline_ms` on the
  matd socket protocol (unset from an old client = `matd`'s own 60s default).
  Exceeding it discards the warm session slot and returns a structured
  `timeout` rather than leaving a half-finished session for the next op; the
  Timeout arm's re-establish-and-resend only fires with ≥10s of budget left,
  otherwise it returns immediately instead of starting a retry it cannot
  finish in time. A client disconnecting mid-op drops the in-flight future,
  releasing the per-node session mutex immediately instead of waiting for the
  abandoned op to run to completion. Design:
  `docs/superpowers/specs/2026-07-29-op-deadline-budget-design.md`.
- **Silence-probe extension removed (Issue #15 follow-through, 1.11.0).** The
  1.6.0 silence probe doubled as a measurement: over 3 days of production
  journal, ~90% of probes passed (the CASE session was alive at the silence
  deadline) but device messages resumed after an extension in only 4/108
  (later window: 0/18) — once a node is silent past max_interval + 30s it
  stays silent (device-side silent discard, or keep-alive-less firmware),
  while re-subscribing after teardown costs a median 9s (p90 34s, n=104). The
  probe extension therefore only delayed dead-subscription detection 330s →
  up to 990s and rescued nothing: `SubscribeConn::probe()` and the extension
  cap are removed, silence deadline tears down immediately again, and raising
  `SILENCE_SLACK` (the issue's original hypothesis) is rejected by the same
  data. Design: `docs/superpowers/specs/2026-07-30-silence-probe-extension-removal-design.md`.
- **Last-known peer address (1.41.0).** `matd` remembers, per node, the last
  address CASE succeeded on (plus the MRP intervals used) in
  `<store>/native_known_peers`, and tries it when the mDNS answer is stale or
  missing — e.g. one Thread border router keeps advertising a node's old
  address while the router holding the fresh SRP registration publishes none.
  The node is alive at the remembered address, yet every new session (a
  `matd` restart, a re-established session) failed until the registrations
  were cleaned up. With an entry, the mDNS path appends the remembered address
  as its last candidate, and a second path dials it after `KNOWN_PEER_GRACE`
  (2 s) while a cache miss is still waiting — never two CASE attempts to the
  same address; the first success wins. CASE authenticates the peer, so a
  stale entry costs one wasted attempt, never a wrong device. Connecting
  through an address the mDNS answer did not list logs a warning, so the
  network fault stays visible. `mat` one-shot never reads or writes the file
  (design rule 4). Design:
  `docs/superpowers/specs/2026-11-23-matd-known-peer-fallback-design.md`.
- **`matd status` (stability audit Tier 2 ⑥, 1.12.0).** A new socket admin op,
  `status`, exposes what the resident daemon is doing without shelling out to
  `ss -uanp` and inferring from socket counts. It is backed by `SubHealth`, a
  per-node subscription-lifecycle registry (`Establishing` / `Established` /
  `Down`, with attempts/backoff/last-error while down) that the subscription
  loop updates at exactly the points it already logs a transition — the
  registry is a 1:1 mirror of the log narrative, not a second source of truth.
  Design: `docs/superpowers/specs/2026-07-30-matd-status-design.md`, plan:
  `docs/superpowers/plans/2026-07-30-matd-status.md`.
- **CloseSession on teardown (Issue #20, 1.14.0).** `mat` never sent a
  CloseSession and never resumed a session (by design, per the header
  comment in `mat-controller/src/case.rs`) — every teardown just dropped
  the CASE session in place. The Aqara FP300 (node16) re-anchors
  subscription reports and keep-alives onto the **newest** same-fabric
  CASE session, so the moment an abandoned session becomes newest it turns
  into a black hole: after MRP exhausts its 5 retransmissions the device
  silently discards the resident subscription, and matd stays blind until
  its 330s silence deadline fires — wire-proven 2026-07-30, reproduced
  within ±1s by firing a single `mat diag thread` against a live
  subscription (pcap evidence in Issue #20). chip-sdk controllers (HA)
  don't hit this because they reuse one CASE session for both ops and the
  subscription. Fix: `SecureSession::send_close_session` sends a
  best-effort Secure Channel StatusReport (`SUCCESS`, `secure-channel`,
  code 2) — one encrypted datagram, no ack wait, no MRP retransmission —
  immediately before a session is handed back, wired into all three
  teardown families: `mat`'s one-shot direct-path ops (`diag` included,
  since it is always direct-path), matd's warm-op session release, and
  matd's subscription-pump exit paths (including the subscribe-failure
  path). `send_reliable` was rejected because teardown must not block on
  the ~4.7s MRP retransmission budget — the same precedent as `pase.rs`'s
  abort StatusReport and the 2026-07-30 removal of the pre-teardown
  silence probe. Design:
  `docs/superpowers/specs/2026-07-30-close-session-design.md`.
  **Real-device E2E caveat (2026-07-31):** the FP300 itself is NOT cured —
  bidirectional pcap shows the CloseSession datagram on the wire, yet the
  device still re-anchors its next keep-alive onto the closed session and
  the subscription dies exactly as before (twice, reproducibly; either the
  FW ignores CloseSession or SED indirect delivery hands it over only at
  the next wake — too late either way). CloseSession therefore ships as
  session hygiene for well-behaved devices, not as the Issue #20 fix; the
  FP300 fix is a follow-up (direct-op hint to matd → immediate
  resubscribe). The same E2E also surfaced a second, CASE-independent
  death mode (subscription dies right after back-to-back reports ~1.7s
  apart) tracked separately.
- **`node_touched` hint — immediate resubscribe (Issue #20, 1.15.0).** The
  1.14.0 E2E caveat above proved CloseSession alone doesn't fix the FP300:
  the datagram lands on the wire, yet the device still re-anchors its next
  keep-alive onto the closed session and the resident subscription dies
  exactly as before. Waiting on device-side good behavior is a dead end, so
  1.15.0 stops trying to prevent the re-anchor and instead reacts to it: the
  side that just created a new same-fabric CASE session self-reports to
  `matd`, which immediately resubscribes the affected node — no session
  merging, no device-side fix needed, the "newest session" is simply
  repainted onto a live subscription before the device's next report can be
  lost to the abandoned one. Two paths feed the same trigger: 経路1 is
  `mat`'s own direct-path ops (`diag` included) firing a fire-and-forget
  `node_touched` line over the matd socket after the one-shot mechanism's
  close (`OneShotRunner`: establish → op → close → node_touched hint), only
  when a CASE session was actually established (or, since 1.17.0, when the
  op deadline expires — see below); 経路2 is `matd`'s own
  internal cold-establish (or resend-establish) inside a warm op, calling
  the same trigger in-process without a socket round trip. Either path
  cancels the node's pump (if running) or cuts a backoff wait short and
  re-establishes with **zero backoff** — a pump already re-establishing is
  left alone (redundant). This shrinks the blind window from the 330s
  silence deadline (worst case ~5.5min) to one resubscribe cycle (measured
  CASE + priming ≈1.5–10s). Backward compat: a `matd` predating 1.15.0
  answers `node_touched` with `parse_error` (unknown op), which `mat`
  swallows — the hint degrades to a no-op, not a failure, on either side of
  a version-skewed upgrade. Design:
  `docs/superpowers/specs/2026-07-31-node-touched-hint-design.md`.
  1.17.0 (Issue #22) closes 経路1's deadline gap: `--op-timeout-ms` drops
  the whole op future on expiry, so neither close nor hint ran — exactly
  the "unstable node" case the hint exists for, regressing the blind
  window to the 330s deadline. The timeout arm now fires the hint itself
  (unconditionally — whether CASE got established is unknowable from
  outside the dropped future, and a spurious hint is a cheap no-op; the
  close stays unsendable since session ownership died with the future).

- **MRP piggyback ack on responses (Issue #21, 1.16.0).** Second, CASE-free
  FP300 subscription death, wire-proven 2026-07-31: the device delivers a
  needs_ack ReportData, receives and acks our StatusResponse, then 1.7s
  later *retransmits the same report (same message counter)* and goes
  permanently silent toward matd while chatting on with HA. Reading: our
  immediate standalone ack was lost on the weak RF hop, and because
  `respond_status` sealed the SR with `acked_counter: None`, the SR the
  device demonstrably received could not satisfy its MRP — the device
  retransmitted into our dedup path (re-ack + drop, correct per spec) and
  its FW then discarded the subscription. chip-sdk piggybacks pending acks
  on every same-exchange response, which is why HA's subscription to the
  same device survives. Fix: `SecureSession` keeps a one-slot
  `pending_peer_ack` — `screen_with` records the (exchange, counter) of
  every peer-initiated needs_ack message it acks, and `seal` auto-attaches
  it to the next message sent on that same exchange (an explicit
  caller-supplied ack wins; consumed once). This covers the subscription
  StatusResponse and the chunk-continuation StatusResponses in
  priming/reads (`send_reliable` path) alike; the immediate standalone ack
  is kept (double-acking is idempotent). The 07:14 death shape from the
  same capture — clean cycle completion, then the device simply skips its
  next keep-alive during an RF dropout — is device-side subscription
  teardown the controller cannot prevent; the 330s silence deadline plus
  resubscribe remains the recovery for that shape.

Both binaries share a library crate `mat-core` (the `parse` / `output` /
`error` / `group` / `acl` modules: shared value normalization, the JSON
schema, exit-code classification, group key logic) and the shared engine
crate `mat-native` (built on the protocol library `mat-controller`), so the
fragile parts are maintained once.

### Two kinds of groups
There are two "groups." Do not confuse them or define them twice.

- **Logical group** ("the 7 lights in the living room") = a naming concern. Out
  of `mat`'s scope; `mat` holds no human-facing group names.
- **Matter wire group** (a GroupId + Key Set burned into each device, a multicast
  address) = an on-wire protocol operation. `mat` owns it
  (`mat group provision` / `mat group invoke`).

A caller resolves a logical group to a numeric GroupId and calls `mat`'s
wire-group operations to realize it.

---

## Roadmap

Phases go **in order**. Do not start the next phase until the current one is fully
done (all tests pass, acceptance criteria met).

### Phase 0 — scaffold + chip-tool wrapper + commission + KVS  *(done)*
Build a fabric, commission a device, persist its credentials, and discover nodes.
- Cargo project with `clap` (derive), `serde`, `serde_json`, `tracing`,
  `tracing-subscriber`.
- Child-runner module: spawn `chip-tool`, capture stdout/stderr, parse to JSON or
  return an error. `chip-tool` is found on PATH; override the full path with
  `MAT_CHIP_TOOL_BIN`.
- Credential store (`--store` / `MAT_STORE` / default `~/.config/mat/`) with Root
  CA / controller cert bootstrap.
- PAA trust store for attestation of production devices, resolved from
  `MAT_PAA_TRUST_STORE` or `<store>/paa-trust-store/` and passed to `chip-tool`
  as `--paa-trust-store-path` (no built-in certs; the operator supplies them).
- `mat discover`, `mat commission` (first commission and join).
- A multi-stage Docker build that bakes `chip-tool` once and ships only the binary
  in the runtime image.

### Phase 1 — read / write / invoke + describe + on/off  *(done)*
Operate a node daily by node_id (not by name).
- `mat read` / `mat write` / `mat invoke`, normalized to `mat`'s schema with an
  ISO 8601 `timestamp`.
- `mat describe` (introspection).
- `mat on` / `mat off` (mapped to the OnOff **invoke**, not write).
- Classify `chip-tool` failure as `timeout` / `unreachable` / `device_rejected`
  and map to exit `3` / `5` / `4`.

### Phase 2 — multi-admin share (open-window)  *(done)*
Share a `mat`-owned device with another controller.
- `mat open-window` (wraps `chip-tool pairing open-commissioning-window`), returns
  the issued code as JSON.

### Phase 3 — groupcast  *(done)*
Synchronized ON/OFF of many lights via a Matter wire group. This is the original
motivation (lights turning on one by one instead of together), but it is the most
fragile, so it comes last.
- `mat group provision` (KeySetWrite / GroupKeyMap / AddGroup / ACL
  read-merge-write on every node).
- `mat group grant` (repair: just the ACL step, for groups provisioned before
  the ACL step existed; direct chip-tool only).
- `mat group invoke` (one multicast send).
- The return value only reports "sent" (unacknowledged, so no per-device success).

> **Groupcast constraints (build them into the design):**
> - **Unacknowledged:** a fire-and-forget multicast. No per-node result returns.
>   `mat group invoke` can only report "sent," not "all 7 turned on." This
>   conflicts with the AI-native ideas of self-describing errors and
>   read-after-write checks; make that clear to the caller.
> - **Especially unstable on Thread:** multicast retransmits eat airtime, and IPv6
>   multicast packet drops lower delivery. "Full sync" depends on the transport
>   and is weak on Thread lights. Wi-Fi/Ethernet Matter lights are better.
> - **Heavy pre-provisioning:** KeySetWrite / GroupKeyMap / AddGroup / ACL write
>   on every node. This is the most breakable feature in Matter.

### Phase 4 — `matd`, the resident binary for Matter  *(done)*
Make repeated operations fast without breaking `mat`'s one-shot model. Each `mat`
call pays mDNS resolution plus a CASE (Sigma) handshake, so a single call is slow
(hundreds of ms to seconds). That latency is inherent to a stateless CLI and is
**not** cached inside `mat` (design rule 4). Instead, a separate resident binary
keeps the sessions warm.
- **Cargo workspace.** Split a shared library `mat-core` (the `parse` / `output`
  / `error` modules: chip-tool parsing, the JSON schema, exit-code
  classification) so the fragile `Data = ...` parser is maintained once.
- **`mat`** — the one-shot CLI, unchanged behavior; depends on `mat-core`.
- **`matd`** — drives `chip-tool` in interactive mode and holds warm CASE
  sessions behind a local unix socket (ssh `ControlMaster`/`ControlPersist`
  model). It is the resident variant of `mat`'s own layer (Matter-only).
- Both binaries ship from this repo, so one install provides both.

**Backend driver: `chip-tool interactive server` (websocket).** `chip-tool` ships
two long-lived modes: `interactive start` (a human shell over stdin) and
`interactive server` (a websocket another process drives). `matd` uses the
**server** mode — it is the path the Matter SDK's own test harness drives, returns
structured responses, and avoids re-parsing human log output / prompt boundaries
(the fragile path CLAUDE.md warns about). `matd` spawns one `chip-tool interactive
server --port <P>`, holds a single ws connection (warm CASE sessions), and
serializes commands over it.

**Upstream socket protocol.** `matd` listens on a unix socket and speaks
newline-delimited JSON (one line = one request = one response), same "one op = one
JSON object" spirit as the `mat` CLI. A request is `{ "id"?, "op", ... }`;
`op` ∈ `read | write | invoke | on | off | color_temp | color | level | describe | group | ping`. The response
is a mat-schema object (with `timestamp`, echoing `id`) or
`{ "error": { "kind", "detail" } }`. node_id resolution is re-checked against the
KVS per request.

The ws result shape is `{ "results": [...], "logs": [...] }` where `results[i]`
is `{ endpointId, clusterId, attributeId, dataVersion, value }`. `matd` is built
on top of that:
- **`logs` dropped.** The backend strips the verbose base64 `logs` right after
  each ws exchange (count logged at debug) so `matd` never carries it. Responses
  are the pure `mat` schema — the raw ws result is not attached (CLAUDE.md rule 2).
- **`describe`** op: `parts-list` (ep 0) → per-endpoint `server-list`, reading the
  ID arrays from `results[0].value`. Same output shape as `mat describe`.
- **`group`** ops: `group_provision` (controller groupsettings + per-node
  KeySetWrite / GroupKeyMap / AddGroup / ACL read-merge-write) and
  `group_invoke` (multicast, reports `sent`). The shared epoch-key /
  group-node-id logic lives in `mat-core::group`, and the ACL
  interpretation/merge logic in `mat-core::acl`, so `mat` and `matd` use one
  copy. `group grant` (ACL repair) is deliberately **not** a matd op: it is a
  rare repair operation with little warm-session benefit, and keeping it
  direct-only avoids mat/matd version-skew hazards.
- **Error classification:** a device-side error in `results[i].error` is run
  through the existing `classify_failure` text matcher (→ unreachable / timeout /
  device_rejected, unknown falls back to device_rejected). The `error` value is a
  status-name **string** (e.g. `"FAILURE"`), not numeric.
- **`mat` client path — auto-detected by default:** for
  read/write/invoke/on/off/color-temp/color/level/describe/group, `mat` probes the default `matd`
  socket with a connect and, when something answers, routes the call through
  it (std `UnixStream`, newline JSON) instead of spawning chip-tool; on no
  answer it falls back to the direct chip-tool path. `--matd`/`MAT_MATD=1`
  force the matd path (no fallback on connection failure); `MAT_MATD=0`
  disables probing and always goes direct. discover / commission /
  open-window / diag stay direct-only (exit 2 under forced `--matd`; auto
  mode skips probing for them silently).

Inline-JSON tokenization: `group_provision`'s key-set JSON is passed inline on the
ws command line as a single compact (no-space) token, e.g. `groupkeymanagement
key-set-write {"epochKey0":..., "groupKeySetID":77} 5 0`.

> Design rule 4 (no daemon, no session cache) continues to apply to **`mat`**.
> `matd` is a separate binary and layer; it is allowed to be resident precisely
> because it is not `mat`.

### Phase 5 — native backend (from-scratch Rust controller)  *(decided 2026-07-10, in progress)*
Decision record: `docs/superpowers/specs/2026-07-10-phase5-backend-direction-design.md`.
- A from-scratch Rust Matter controller library, crate `mat-controller` in
  this workspace. First stage is operational-only (CASE initiator, IM
  read/invoke, group sessions) riding the existing fabric by reading
  chip-tool's KVS; commissioning stays on chip-tool one-shot. Second stage
  (PASE / BTP / attestation) removes chip-tool entirely.
- rust-matc (tom-code/rust-matc, BSD-2) is a reference to read, never to
  copy.
- Crate layout (as of M7): `mat` / `matd` (command layers, JSON schema,
  chip-tool child-runner adapter) sit on top of **`mat-native`** (shared
  engine crate, extracted in M7 from `matd`'s native module — the
  process-shape-independent core: KVS-backed engine construction, CASE
  establish + unicast invoke/read, group send context), which itself sits on
  **`mat-controller`** (the protocol library: TLV, CASE, session crypto,
  multicast routing, commissioning) and `mat-core` (shared types, errors,
  color, alias resolution used by every crate including chip-tool-only
  code). `mat` and `matd` differ only in what they do with `mat-native`'s
  `Engine`: `matd` holds warm per-node sessions in a `HashMap`, `mat`
  establishes → runs one op → discards (design rule 4).
- Milestones M1–M7 with independent acceptance criteria; the chip-tool
  path stays untouched until M4 swaps matd's adapter in-process.
- The replacement is still one adapter with `mat`'s JSON schema as the
  contract. Subcommands and output schema do not change.
- M1 完了(2026-07-10): TLV/メッセージ層/セッション暗号（unsecured/secured
  unicast）。ローカル + Thread 実機 Nanoleaf 2 ノードで E2E 合格。
- M2 完了: CASE + IM read/invoke（fabric/kvs/cert/case/session/im）。M2b:
  chip-tool の永続 root CA 鍵で operational identity を自己発行し、ローカル
  all-clusters-app に対し CASE + onoff toggle/read の E2E 合格（`task e2e:m2`）。
- M3 完了(2026-07-12): 相乗りの堅牢化（node/fabric id を fabric テーブルの
  NOC subject から取得 — KVS index 非依存）+ 自前 one-shot mDNS 解決
  （TXT SII→MRP 接続）+ colorcontrol。jarvis 実機 Nanoleaf に本番 fabric
  相乗り（fabric index ≠ fabric id 環境）で CASE + onoff/色変更の E2E 合格
  （`task e2e:m3`）。
- M4 完了(2026-07-12): matd のホットパス（on / off / color=move-to-hue-and-saturation
  / color-temp=move-to-color-temperature / onoff の `on-off` read）を、
  `mat-controller` の in-process warm CASE セッションで処理する経路に差し替え。
  有効化は `MAT_MATD_IFACE=<Thread mesh iface>` env（または `matd --iface <name>`）。
  未指定なら従来どおり全 op が chip-tool interactive server 経由（安全な既定挙動）。
  native 構築に失敗した場合（KVS 読み取り不可等）も warn ログの上で chip-tool に
  フォールバックし、matd は落ちない。write / describe / 任意 cluster の read・invoke
  / group 系は引き続き chip-tool 経由（group 送信 3 op は M5 で native 化済み — 次項）。実機 E2E 合格
  （`task e2e:m4`、本番 matd を止めず別 socket/port で検証）: ホットパス往復 + warm
  再利用（cold 1.16s → warm 120ms、mDNS+CASE を払わない）+ describe の chip-tool
  フォールバック（lazy spawn）を実機で確認。
- M5 完了(2026-07-12): matd の group 送信 3 op（`GroupInvoke` の onoff 引数なし
  on/off/toggle、`GroupColor`、`GroupColorTemp`）を native groupcast 化。鍵は
  chip-tool KVS の導出済み operational credentials（GroupKeyMap
  `f/<idx>/gk/<n>` → keyset の GKH + operational key）を送信のたびに読み直し
  （re-provision が即反映される）、AES-CCM で封止して ff35::（site-local
  transient multicast, hop limit 64）へ一発送信（応答なし・MRP なし、chip-tool
  と同じ unacknowledged groupcast の意味論）。counter は
  `<store>/native_group_counter`（10進テキスト、persist-ahead 4096）に永続化し、
  起動時に `max(自前, chip-tool の g/gdc) + 4096` へ jump-ahead する（chip-tool
  と同一 source node id で counter 空間を共有するため、低い値から始めると受信側の
  重複窓判定で全滅する）。`GroupProvision` と汎用 group invoke（onoff 以外・引数
  付き）は引き続き chip-tool。group 未 provision・KVS 不備・`g/gdc` 欠落など native
  で送れない事情は warn ログの上 chip-tool へフォールバックする。応答 JSON
  スキーマは両経路で共通（`group_sent_body`）。native 無効時（`MAT_MATD_IFACE`
  未指定）は全 group op が chip-tool のまま（挙動不変）。設計は
  `docs/superpowers/specs/2026-07-12-phase5-m5-group-native-design.md`。
  **実機 E2E 合格**（2026-07-13、`task e2e:m5`、実 fabric の 7 ノード group）:
  native groupcast の off / on / color-temp が 7/7 配達（各ノードを unicast read
  で検証）、matd 再起動後も jump-ahead した counter（+8192、単調増加をログで
  確認）で 7/7 配達。初回走行は 0/7 不達で、tcpdump により「宛先 sockaddr の
  `sin6_scope_id` だけでは egress iface を選べず、VPN（tailscale0）の広い v6
  経路が multicast の経路解決を勝って LAN に出ていない」ことを特定 —
  `GroupSender::new` で `IPV6_MULTICAST_IF` を明示設定して解決（回帰テスト付き）。
- M6a 完了(2026-07-13): native commissioning（on-network PASE、attestation は
  DAC/PAI/PAA チェーン検証 厳格 + CD signer 検証は warn のみ、RCAC/NOC の
  自己生成による使い捨て第二 fabric、既存 operational セッション上での
  native OpenCommissioningWindow、`_matterc` browse による discriminator
  探索）を `mat-controller` に実装。ライブラリ + E2E のみで、本番の
  `mat commission` / `matd` は無変更（chip-tool 一発コミッショニングのまま）。
  設計は `docs/superpowers/specs/2026-07-13-phase5-m6a-commissioning-design.md`。
  ローカル E2E 合格（`task e2e:m6`、all-clusters-app 相手、5 手順: 誤
  passcode 拒否 / native commission+制御 / native open-window / 第二 admin
  commission / RemoveFabric 撤収で最初の fabric が生存）。実機 E2E ハーネス
  （`task e2e:m6:real` — 本番 fabric の Nanoleaf へ相乗り open-window→
  使い捨て第二 fabric へ native commission→onoff 制御→RemoveFabric 撤収→
  本番 fabric 無傷確認、本物 DAC の厳格 attestation を通す）は実装済みで
  コンパイル確認済みだが、ユーザー立ち会いでの実機実行はまだ行っていない
  （次セッションで実施）。
- M6b 完了(実装 2026-07-13、実機 E2E 合格 2026-07-15 — 玄関ライトで BLE+Thread
  commissioning を chip-tool 無しでフル完走): BTP/BLE native commissioning（bluer 経由、GATT
  ペリフェラル接続 + BTP ハンドシェイクの上に PASE を通す。libdbus にリンクする
  bluer は feature `ble` で隔離 — 本番 `mat`/`matd` の musl クロスビルドは
  この feature を使わず、chip-tool 廃止後も本番バイナリは BLE 依存を持たない）
  + Thread operational dataset 配布（`NetworkCommissioning` cluster への
  `AddOrUpdateThreadNetwork` + `ConnectNetwork` で書き込み、以後は operational
  mDNS 経由で追跡）を追加。BTP 上では MRP は無効（GATT notify 自体が信頼性を
  担保するため、BLE 区間は unreliable-send の単純往復）。本番経路は無変更
  （`mat commission` / `matd` は引き続き chip-tool 一発コミッショニング）。
  テストはモック `GattLink` を使った統合テスト（`tests/btp_pase_plumbing.rs` —
  実際に PASE の最初のメッセージまで通す、feature 不要）+ 実機ハーネス
  （`crates/mat-controller/tests/live_commission_ble.rs`, feature `ble` 必須、
  `task e2e:m6b:real` — 工場リセットした玄関ライトを対象に BLE+Thread native
  commission→使い捨て fabric で onoff 制御→native open-window→別端末で本番
  `mat commission` 実行→使い捨て fabric を RemoveFabric 撤収、という spec の
  実機受け入れ手順そのまま。jarvis 上で実行する前提、BLE は WSL では動かない）。
  実機 E2E はこのタスクでは未実施 — 別途実施後、結果をここに追記して最終化する。
- M7 実装済み(2026-07-15): native 版 mat（one-shot 直経路の native 化）+
  本番 matd の native 化。設計は
  `docs/superpowers/specs/2026-07-15-phase5-m7-native-mat-design.md`。
  決定は 4 つ: **決定1** matd `native.rs`（849 行）からプロセス形態非依存の
  コアを共有 crate **`mat-native`** に抽出（`NativeConfig`/`Engine`
  構築・`Establisher`/`NodeConn`・`GroupCtx`/group 送信/`ErrorKind` 写像。
  matd に残るのは warm セッション slot 管理と `Op`→native 判定のみで、matd の
  外部挙動・既存統合テストは無改変）。**決定2** `mat` one-shot 直経路の配線
  — グローバル `--iface`/`MAT_IFACE`（+ `MAT_FABRIC_INDEX` 既定1 /
  `MAT_ISSUER_INDEX` 既定0）で opt-in、経路優先順位は op 単位で
  matd 自動発見 → native 直 → chip-tool 直、対象 op は matd M4/M5 の
  ホットパスと完全パリティ（unicast on/off/color/color-temp/onoff read、
  group の onoff 引数なし on/off/toggle・color・color-temp）。失敗分岐も
  matd と同型（エンジン構築失敗→ warn+chip-tool フォールバック、unicast 失敗
  →即エラー（フォールバックしない、二重実行回避）、group native 不可→
  chip-tool フォールバック）。one-shot は warm セッションを持たず確立→1 op→
  破棄（設計ルール4維持）。**決定3** group counter のプロセス間共有 —
  `<store>/native_group_counter` を one-shot/matd で `flock` 排他共有
  （`PersistedGroupCounter` に `<path>.lock` の non-blocking exclusive
  flock を追加、保持中の相手がいれば `WouldBlock`→chip-tool フォールバック）。
  **決定4** ブランチ運用 — M7 実装+実機 E2E 合格後に `matter-controller` を
  `main` にマージし main マージ禁止（2026-07-10 決定）を解除、本番=main の
  原則を回復。バージョンは 0.17.0。受け入れ基準は 5 項目（one-shot 直
  native・counter 共有・フォールバック・本番 matd native・`task check` 回帰
  — 詳細は spec 参照）。**実機 E2E 合格 + 本番反映済み（2026-07-15 夜）**:
  受け入れ 1〜3 を jarvis で全通過（one-shot 直 native の unicast 5 形 +
  group 3 形の N/N 配達、counter のプロセス跨ぎ jump-ahead・単調増加、
  describe/diag/write の chip-tool フォールバック健全）。matter-controller を
  main に `--no-ff` マージ（決定 4 の実行）、本番 jarvis の matd を 0.17.0 +
  systemd drop-in（`MAT_MATD_IFACE=eth0` / `MAT_MATD_FABRIC_INDEX=2`）で
  native 有効化。本番受け入れ: warm unicast は native in-process（再起動後も
  chip-tool 未 spawn のまま処理）、group N/N 配達、describe は chip-tool
  lazy spawn フォールバックで成功。ロールバックは drop-in 削除 + restart
  （native 無効化）またはバイナリ退避分（`*.bak-0.16.0`）の復元。
  親 spec（2026-07-10）の未決事項のうち「mat 直経路（one-shot）を新 crate に
  載せ替える時期」は本 M7 で解決（決定2）。「chip-tool KVS のフォーマット
  互換をどのバージョン範囲で保証するか」は未解決のまま **M8**（chip-tool
  完全廃止: write/describe/diag/discover/commission の native 化、汎用
  name→ID テーブル、KVS 書込所有、バイナリ撤去）に送る。
- **M8（chip-tool 完全廃止、ユーザー決定 2026-07-16）**: 規模が大きいため
  M6a/M6b と同様にサブマイルストーンへ 3 分割。各段で実機 E2E 合格を受け入れ
  条件とし、M8a/M8b までは chip-tool フォールバックが生きているため撤退可能。
  設計は `docs/superpowers/specs/2026-07-16-phase5-m8a-generic-im-native-design.md`
  （冒頭に M8 全体分割と横断決定を記録）。
  - **M8a（本節、0.18.0）— 汎用 IM native 化**。
  - **M8b（0.19.0）— discover native 化**: mDNS browse
    （`_matter._tcp` operational + `_matterc._udp` commissionable）+ probe
    reachability。既存 `dnssd/`（operational 解決）の browse 拡張。
    **実装済み**: (1) **dnssd browse**（`mat-controller::dnssd`）: one-shot
    legacy unicast mDNS で `_matterc._udp`（commissionable）/ `_matter._tcp`
    （operational）の PTR を列挙し、instance ごとに SRV/TXT/AAAA を畳み込む。
    resolve 系と違い早期 return せず固定 window（`BROWSE_WINDOW` = 3 秒、
    CLI フラグ化なし）で打ち切り、クエリは 1 秒間隔で再送、フォローアップ
    質問は 1 メッセージ 8 件ずつに分割、受信バッファ 9000 byte。flood 耐性
    キャップ（instance 32 件 / AAAA プール 64 件）、他プロトコルの壊れた
    データグラムは読み捨てて継続。operational は announce のみ（SRV/AAAA
    が期限内に揃わない）でも addresses 空で保持し、commissionable は素材
    ゼロなら skip。browse は現在 **commissionable 専用**（下記実機知見で
    operational 側は targeted resolve に転換し、`browse_operational` は
    撤去済み）。(2) **`mat::probe::mdns` の native 化 = 台帳ノードごとの
    targeted `resolve_operational` を並行実行**（`tokio::task::JoinSet`、
    per-node timeout 3 秒、CFID は KVS（読み取りのみ）から計算。マーカー
    ログ `probe executed (native resolve)`）。IO エラー（iface 解決失敗・
    全ノード送信失敗）は warn ログ + `avahi-browse` フォールバック。
    `discover --probe` と `diag node --deep` の両方が対象（`diag node` の
    他チェックは引き続き chip-tool 経由 — IM 自体の native 化は M8c）。
    (3) **`mat discover` の commissionable 探索の native 化**: `MAT_IFACE`
    設定時は native `browse_commissionable` を既存 `DiscoveredDevice`
    スキーマへそのまま写す（JSON はバイト一致）。IO エラー時は warn ログ +
    chip-tool フォールバック。(4) **フォールバック規則はどちらも共通**:
    フォールバックは IO エラー時のみ、探索/probe が 0 件なのは正常で
    フォールバックしない。(5) discover/probe は matd プロトコルの対象外の
    まま（one-shot 直経路のみ）。(6) **dead API 掃除**: M8a で呼び出し
    ゼロになった matd `NativeBackend::ensure_group_acl` を削除。バージョン
    は 0.19.0。**実機 E2E 合格（2026-07-17、jarvis、検証 1〜5 全 GREEN**
    — 検証 2 の commissionable は玄関ライト非広告のため設計どおり WARN +
    確認続行）。**★実機知見（E2E 中に 2 回 FAIL して確定した設計転換）**:
    ① Thread mesh の advertising proxy は保持全 instance をサービス型 PTR
    列挙に載せない — 集約応答は 1 データグラム（実測 1428B / 29 PTR / TC
    ビット）で切れ、しかも Known-Answer suppression（RFC 6762 §7.1/7.2、
    今回 browse に実装済み・維持）を入れても**残りのノードはワイヤに一切
    出ない**（node 6/8/9 で tcpdump 実証）。一方 targeted な instance
    解決には同じ proxy が正しく答える（native read で実証）。avahi-browse
    が「全部見える」のは常駐デーモンの長期キャッシュ（PTR TTL 75 分）に
    よるもので、キャッシュなし one-shot の列挙では構造的に再現できない。
    → **probe は列挙+照合ではなく targeted resolve が正**（CFID+node_id は
    既知）。② 列挙が本質の commissionable browse には KA suppression +
    `MAX_INSTANCES` 128 を適用（マルチ fabric の実レジストリは 30 件超）。
  - **M8c（chip-tool 完全撤去、ユーザー決定 2026-07-17 に 3 分割）**: 規模が
    大きいため M8a/M8b と同様にサブマイルストーンへ分割。各段で実機 E2E 合格
    を受け入れ条件とし、M8c-2 までは chip-tool フォールバックが生きているため
    撤退可能。設計は
    `docs/superpowers/specs/2026-07-17-phase5-m8c1-commission-native-design.md`
    （冒頭に M8c 全体分割とビルド検証スパイクの結果を記録）。
    - **M8c-1（本節、0.20.0）— commission native 化**: 既存 fabric 上の
      `mat commission` を M6a（on-network）/ M6b（BLE+Thread）実装へ配線。
      KVS 書込なし（既存 fabric 上の commission は read 系 API で足りる）。
    - **M8c-2（本節、0.21.0）— KVS group 書込所有 + diag node 再訪**:
      controller 側 `groupsettings`（chip-tool interactive）の native 化 =
      keyset / group table を mat が chip-tool INI 形式 KVS へ flock 排他で
      書く。matd provision のハイブリッド（M8a）解消。`diag node` の IM
      部分 native 化。**実装済み（本文後段、実機 E2E 未実施 — ハーネス
      `scripts/e2e-m8c2-real.sh` / `task e2e:m8c2:real` 用意済み）**。
    - **M8c-3（0.22.0）— native 既定化 + chip-tool 完全撤去**: 初回 fabric
      bootstrap（root CA 生成 + KVS 新規作成。chip-tool が同じ KVS を読む
      間は「実 chip-tool も受理できる新規 fabric」という互換問題を抱える
      ため、chip-tool 撤去後に回すのが安全）、`MAT_IFACE` 未設定でも
      native（group 送信 iface の自動選択 — multicast egress の罠、
      tailscale0 が経路解決で勝つ問題の設計をここで詰める）、runner.rs /
      chip-tool 分岐 / fake-chip-tool テスト基盤の置換 / Docker・repo 直下
      バイナリ・`MAT_CHIP_TOOL_BIN` の全削除、avahi-browse 撤去、BLE ビルド
      既定化の判断。
  - **横断決定（M8c 全体）**: ① KVS 書込所有は chip-tool INI 形式を継続
    （既存 `kvs.rs` リーダと実機 fabric データを流用、flock 排他で mat が
    書く。chip-tool 撤去後は mat が唯一のライター。M8c-2）。② name→ID は
    全クラスタ生成テーブル（M8a で実施済み）。③ BLE 本番既定化 —
    musl×bluer ビルド検証スパイク（M8c-1 冒頭で実施）の結果は
    **現状ビルド不可**: bluer → dbus → `libdbus-sys` が pkg-config で
    libdbus を見つけられず失敗、vendored ビルドの道はあるが aarch64-musl の
    C クロスツールチェーンが未整備。M8c-1 は確立済みの代替（M6b、
    `cross build --target aarch64-unknown-linux-gnu --features ble`、
    jarvis の glibc/libdbus-1.so.3 で動作実績あり）を使い、musl 経路は
    BLE なしのまま無変更で残す。gnu 一本化 / musl+gnu 二本立て / vendored
    整備のどれにするかは **M8c-3 で判断**。④ native を既定化（`MAT_IFACE`
    未設定でも動作。group 送信の iface は自動選択 + 設定で上書き、
    multicast egress の罠があるため自動選択の設計は M8c-3 spec で詰める）
    し、chip-tool 経路をコード・Docker イメージとも全削除（M8c-3）。
  - **M8c-1 実装済み**: (1) **epoch IPK 設計転換**（起草時点の計画は KVS
    から epoch を読み出す想定だったが、上流 connectedhomeip v1.4.2.0
    `TestGroupData.h`（`DefaultIpkValue::GetDefaultIpk`）の実証で epoch は
    KVS に永続されない（chip-tool は commissioner 初期化のたびに定数
    "temporary ipk 01" を投入し、KDF 導出した *operational* 鍵だけを
    `f/<idx>/k/0` に永続する）と判明したため、既定定数
    `fabric::CHIP_TOOL_DEFAULT_IPK_EPOCH` + 実行時 KDF ガード
    `verify_default_ipk_epoch`（root_public_key・fabric_id・KVS の
    ipk_operational から `compressed_fabric_id`→`derive_ipk_operational` の
    一致を検証）へ設計転換。不一致（IPK ローテーション済み / chip-tool 産
    でない fabric）は native が引き受けず chip-tool フォールバック。
    (2) `CommissioningFabric::from_materials`（`generate()`＝新規 fabric
    パスと対をなす、既存 fabric の `SelfIssueMaterials` から commission 用
    コンテキストを組む新設 API）。(3) **`mat-native::commission`**（薄い
    ラッパー、プロトコル本体は mat-controller）: iface 解決→KVS 読み出し→
    epoch ガード→`CommissioningFabric` 構築（ここまで失敗は全てワイヤ
    未接触＝`Unavailable`）→発見＝**自動 mDNS→BLE**（QR は
    `resolve_commissionable`（long discriminator、5 秒 timeout）で
    on-network、timeout なら feature `ble` かつ `--thread-dataset`/
    `MAT_THREAD_DATASET` 指定時のみ BLE スキャン→`commission_ble_thread`
    へ；manual code は `browse_commissionable`+short discriminator フィルタ
    — 0 件は未発見でフォールバック、2 件以上は曖昧エラー（chip-tool でも
    同じ曖昧さのためフォールバックしない）、manual code に BLE 経路は無く
    mDNS miss は直接フォールバック）→on-network/BLE 実行。(4) **フォール
    バック境界**: ワイヤ未接触（iface/KVS/epoch ガード/発見の空振り、
    `commission_on_network` 内部の事前 resolve 後の狭い競合窓での再空振り
    含む、レビュー修正で `Discovery` エラーも `Unavailable` に是正済み）は
    chip-tool フォールバック可、PASE 開始後の失敗は即エラー（二重
    commission 回避、unicast native の「フォールバックしない」と同じ理屈）。
    (5) **ErrorKind 写像**（M6b fix-later の解消）: Timeout→timeout /
    Attestation・Noc・CommandStatus→device_rejected / NetworkConfig→
    unreachable / Malformed・Csr→parse_error / 他（Ble 含む）→
    commission_failed。(6) CLI: 新引数 `--thread-dataset`（env
    `MAT_THREAD_DATASET`、BLE 経路のみ使用）、PAA と同型解決順の
    `MAT_CD_SIGNER_STORE`→`<store>/cd-signer-store`（無くても続行、CD 検証
    は warn のみ、M6b 決定どおり）。マーカーログ
    `commission executed (native on-network)` /
    `(native ble-thread)`（成功時 info）、`falling back to chip-tool`
    （フォールバック時 warn）。(7) **feature `ble` 貫通**: mat→mat-native→
    mat-controller の 3 層に伝播、musl ビルドは BLE 分岐がコンパイル時に
    消え「このビルドは BLE 非対応」という `Unavailable` にフォールバック
    （ハードエラーにしない）。(8) matd への配線なし（commission は恒久的に
    matd 対象外、diag thread/open-window/group grant と同じ理由）。
    (9) 実機 E2E ハーネス `scripts/e2e-m8c1-real.sh` /
    `task e2e:m8c1:real` 新設（要 jarvis + 玄関ライト + BLE、setup code は
    実行時人力入力、chip-tool バイナリ不在下での成功を持って純 native 実行
    の証明とする方式は M8a Task11 の二重チェック流儀を踏襲）。バージョンは
    0.20.0。**実機 E2E 合格（2026-07-17、jarvis）**: 玄関ライト
    （Nanoleaf、disc 3841 / vid 0x4442 / pid 0x68）を `MAT_CHIP_TOOL_BIN=
    /nonexistent` 下で native BLE+Thread commission → BLE scan→BTP→PASE→
    attestation→CSR→NOC→Thread 参加→operational mDNS→CASE→
    CommissioningComplete まで chip-tool 無しで完走（マーカー
    `commission executed (native ble-thread)`、node 15 として台帳記録、
    native on/off 往復成功）。フォールバック健全性も実証: BLE 未検出時に
    `Unavailable(ble scan: btp timeout)` → `falling back to chip-tool` warn +
    exit 12（未接触失敗のフォールバック規則どおり）。★実機知見: 玄関ライトを
    先に Matter ペアリングモード（commissioning window）に入れておくこと —
    window が閉じていると BLE に `_matterc`(0xFFF6) 広告が出ず native は
    設計どおり Unavailable になる（btmon で 0xFFF6 の有無を事前確認可）。
    この E2E で玄関ライトは mat fabric に復帰（M6b 以来の fabric 無し状態が
    解消）。
  - **M8c-2 実装済み**: 設計は
    `docs/superpowers/specs/2026-07-17-phase5-m8c2-groupsettings-native-design.md`。
    (1) **`KvsTxn`**（`mat-controller::kvs`）: chip-tool の `chip_tool_config.ini`
    を flock 排他（non-blocking exclusive、他プロセス保持中は `KvsError::Locked`
    即エラー）+ 読み・変更・commit は tmp ファイルへ書いてから rename する
    原子置換で書く汎用トランザクション。値は INI 内 base64 の TLV バイト列
    （既存 KVS リーダと同じ表現）。GKH（Group Key Hash = group session id）の
    HKDF-SHA256 導出（`derive_group_session_id`、salt なし・info
    `"GroupKeyHash"`、上流 v1.4.2.0 `CHIPCryptoPAL.cpp
    DeriveGroupSessionId` と同一）を `mat-controller::fabric` に追加。
    (2) **`mat-controller::group_settings`**: `write_group_provision` が
    chip-tool `groupsettings add-group`/`add-keysets`/`(unbind-keyset)`/
    `bind-keyset` 相当の 5 レコード（`g/gfl`, `f/<idx>/g`,
    `f/<idx>/g/<gid>`, `f/<idx>/gk/<id>`, `f/<idx>/k/<ksid>`）を 1 回の
    `KvsTxn`（＝1 flock 区間）内で読み・変更・commit まで完結させる。上流
    v1.4.2.0 `GroupDataProviderImpl` と同じリンク規律を再現（group リストは
    末尾挿入・終端 0、keyset リストは head 挿入・終端 `0xFFFF`（id 0 は IPK
    で有効値）、keymap は末尾連結・id は sparse に `max+1`、走査は count が
    正）。上流との意図的な差分は 2 つ: ①リンク切れ・解釈不能レコードは
    黙って進まず `GroupSettingsError::Corrupt`（不整合ストアをこれ以上
    悪化させない）。②新規 `GroupData` の `first_endpoint` は常に
    `kInvalidEndpointId`（`0xFFFF`）— 上流は直前に走査した他レコードの値が
    漏れ込むが `endpoint_count=0` のとき読者はこの欄を見ないため互換に
    影響しない。`rebind: bool` は chip-tool と同じ意味論（無しで既存 bind
    と衝突すると `DuplicateBind`＝「`--rebind` で解消」を指す detail 付き
    エラー、有りは best-effort unbind→bind）。
    (3) **`mat-native::group_settings`**: 薄いラッパー
    `GroupSettingsCtx { main_ini, fabric_index, cfid }` +
    `write_group_provision`。`GroupSettingsError` は全て `ErrorKind::Other`
    の hard error に写像（フォールバック可否の判断はここでは行わない —
    呼び出し側は「ctx 未構成（KVS 資材が解決できていない）」のときだけ
    フォールバックし、書込を試みた後の失敗（`DuplicateBind` /
    flock `WouldBlock` 含む）は常にそのままエラーとして返す）。
    (4) **配線**: 直経路（`native_direct.rs::run_op`
    `NativeOp::GroupProvision`）は `engine.group_settings` が `None`
    （ctx 未構成＝ワイヤ・KVS とも未接触）なら chip-tool へフォールバック、
    `Some` なら chip-tool を一切 spawn せず native KVS へ書いてからデバイス
    側 4 ステップ（M8a のまま・native unicast）を実行する。matd
    （`server.rs::group_provision`）も対称だった（当時は
    `NativeBackend::group_settings_ctx()` の `Some`/`None` で分岐）。
    現行は mat / matd とも `mat_native::runner::provision` を共有し、
    engine の `group_settings` が無ければフォールバックせず kind `other`
    のハードエラーになる（chip-tool 退役済み）。matd 側はテストで実証:
    `groupsettings` で始まる ws コマンドを受信したら panic する fake ws を
    用意し、native ctx 存在時にそのソケットへ一切トラフィックが飛ばない
    ことを確認。出力: native 書込のときは `--rebind` の有無によらず常に
    `"note": "controller group state written natively to kvs; if matd is
    running, restart it to reload group state"`（`emit_provision_success`
    に `native_kvs: bool` を追加、chip-tool 経路の出力・note は無変更）。
    (5) **`diag node` の IM native 化**（直経路のみ — `diag node` は matd
    プロトコル対象外のまま、`--deep` の ping6/mDNS は M8b のまま無変更）:
    `native_direct::diag_im_probe`/`diag_im_with_engine` が 1 CASE
    セッションで operational（descriptor/parts-list read、
    `mat-core::ids` の名前表から解決）と thread シグナルの両方を賄う。
    thread の field-id 知識（`NEIGHBOR_TABLE_FIELDS` 等）はプロトコル知識を
    `mat` command 層に持ち込まないよう `mat-native::ops::diag_thread` /
    `thread_check_from_snapshot` 経由に一本化（Task7 レビュー修正、
    CLAUDE.md 設計ルール1）。self-CFID はログパースをやめ、
    エンジンが保持する fabric 資材（`engine.group_settings.cfid`）から直接
    計算する — native 経路では `cfid_unavailable` の系がそもそも発生しない
    （chip-tool 経路は従来どおりログ由来）。エンジン構築失敗は
    `diag_im_probe` が `None` を返し、呼び出し側が chip-tool 経路へ
    フォールバックする（他 native op の構築失敗フォールバックと同型）。
    (6) 実機 E2E ハーネス `scripts/e2e-m8c2-real.sh` / `task e2e:m8c2:real`
    新設（jarvis、living_lights の 2 台・既定 node 8/9 を使い捨てグループ
    99 に入れて検証。M8a/M8b/M8c-1 と同じ二重チェック方式 —
    `MAT_CHIP_TOOL_BIN=/nonexistent` での chip-tool spawn ゼロ強制 +
    positive marker（`group provision controller state written (native
    kvs)` / `group provision executed (native direct)` / `diag node
    executed (native)`）grep + `assert_no_fallback`）。検証項目: native
    provision（chip-tool spawn ゼロ、note 付き）/ native groupcast
    往復（各ノード on-off 反転を native read で確認）/ `--rebind`
    再実行が成功・`--rebind` 無しの再実行が `use --rebind` 誘導の detail
    で失敗（exit 1 = `ErrorKind::Other`）/ chip-tool 互換（mat が書いた
    KVS を実 `chip-tool groupsettings show-groups`/`show-keysets` が読める
    ことの実証）/ `diag node --deep` の operational・thread が native で
    完走 / `MAT_IFACE` 未設定時の chip-tool 経路健全性。ハーネスは KVS
    バックアップを取ってから走らせる前提（Task8 レビュー修正で `g/gdc`
    書換をバックアップ実在ガードで保護 — バックアップが無い状態で誤って
    破壊的な書換に入らないようにする安全策）。バージョンは 0.21.0。
    **実機 E2E は本タスクの範囲外（未実施）**。
  - **M8c-3 実装済み（0.22.0、native 既定化 + chip-tool 完全撤去 +
    fabric bootstrap）**: 設計は
    `docs/superpowers/specs/2026-07-17-phase5-m8c3-native-default-design.md`。
    内部二段構え（撤去は不可逆なため間に実機 E2E ゲートを置く）。
    - **Stage 1（native 既定化、フォールバック温存）**: (1) **iface 自動検出**
      （`mat-native::iface_select`）— up（carrier 有）・MULTICAST・非 loopback・
      非 POINTOPOINT（tun/tailscale 除外）・IPv6 link-local 保有の候補を
      `/sys/class/net` + `/proc/net/if_inet6` から集め、ちょうど 1 つで採用、
      0/2+ は kind `other` のハードエラー（候補列挙 + `set MAT_IFACE`）。
      純関数 `select` を表駆動ユニットテスト。`MAT_IFACE`/`MAT_MATD_IFACE`
      未設定でも native 経路に入る（env は明示上書きとして存続、matd は曖昧なら
      起動拒否）。(2) **epoch 採用永続**（`mat-native::commission::resolve_ipk_epoch`）
      — 解決順は (1) KVS の `mat/f/<idx>/ipk-epoch` 読み出し → (2) 無ければ既定定数を
      `verify_default_ipk_epoch` で検証し一致ならその場で同キーへ採用永続（flock
      書込、失敗はハードエラー）→ (3) 不一致は `store_parse` ハードエラー
      （M8c-1 の「不一致→フォールバック」から恒久挙動へ前倒し）。
    - **Stage 2（完全撤去 + fabric bootstrap）**: (1) **chip-tool / avahi-browse
      経路の全削除**（`mat` の runner spawn・各コマンドの chip-tool 分岐・
      `MAT_CHIP_TOOL_BIN`・probe/discover の avahi フォールバック、matd の
      chip-tool ランナーとフォールバック分岐、`Data = ...` パーサ、
      `fake-chip-tool.sh`、統合テストの chip-tool 依存 — Task 9/10/11）。exit
      12（`ChildNotFound`）は歴史的欠番として予約（variant は wire 互換で残置、
      `diag node --deep` が ping6 不在を `unavailable` 配列の `tool_missing`
      へ吸収する内部用途のみ）。新 error kind は追加せず（iface 曖昧 = `other`、
      KVS 系 = `store_missing`/`store_parse`）。(2) **`mat fabric init`**
      （`crates/mat/src/commands/fabric.rs`、直経路のみ・ネットワーク未接触）—
      `CommissioningFabric::generate` で root CA + fabric 資材、OS 乱数で 16 バイト
      ランダム epoch IPK、chip-tool INI 互換 KVS を新規 bootstrap 書込
      （`write_kvs_bootstrap`）。既存 KVS があれば拒否（`--force` 無し、再初期化は
      手動 ini 削除）。出力は fabric 識別子のみ（鍵素材は stdout に出さない）。
      他コマンドは KVS 不在なら `store_missing`（exit 10）+ detail に
      `mat fabric init` 誘導。(3) **ビルド一本化**: deploy 標準を
      `cross build --release --target aarch64-unknown-linux-gnu --features ble`
      に統一（`task dist:arm64`）、musl deploy 経路と Cross.toml の musl 設定を
      撤去。ローカル `task check` は host build・BLE なしのまま無変更。Docker は
      chip-tool 焼込ステージ・avahi/dbus/glib/ssl runtime 依存を撤去し
      mat/matd バイナリ + 最小 runtime（`debian:bookworm-slim` + ca-certificates）
      にスリム化（`docker:test` は維持）。旧 E2E スクリプト（e2e-m2〜m8c2）は
      歴史的アーカイブ注記を付けて残置（0.21.0 タグでのみ動作）、Taskfile の
      対応タスクは削除し `e2e:m8c3:real` のみ残す。
    - **実機 E2E ゲート 1（Stage 1、jarvis 実運用 fabric、env 未設定）**:
      **GREEN**。全 op が native 完走・「falling back to chip-tool」発火ゼロ、
      iface 自動検出が jarvis（eth0+tailscale0）で eth0 を一意選択、初回 native
      commission で epoch 採用永続が発生し `mat/f/<idx>/ipk-epoch` が書かれ 2 回目
      以降は KVS 読み出しで通ることを実測。**文書化した逸脱**: 受け入れ手順の
      「RemoveFabric → on-network 再 commission」は NL68（玄関ライト）では構造的に
      不可能（工場リセットせずに commissioning window を開く手段がデバイス側に
      無い）ため、epoch の検証は手動 native commission を複数回走らせて採用永続の
      冪等性・単調性を確認する形に置換した。
    - **実機 E2E ゲート 2（Stage 2、最終受け入れ、2026-07-18）**: **PASS**（検証 3 は
      文書化した逸脱）。検証 1（chip-tool を PATH から外した `PATH=/usr/bin:/bin`
      環境で全 op が native 完走・直経路/matd 経路とも成功・「falling back to
      chip-tool」発火ゼロ・配布バイナリに当該文字列も存在しない）= GREEN。検証 2
      （`mat fabric init` 新規 KVS 生成 + 再 init 拒否 exit 1/kind:other）= GREEN。
      検証 4（gnu+BLE 配布バイナリが `libdbus-1.so.3` をリンクし bluer シンボルを
      含む = BLE コンパイル済。加えてゲート 1 で native BLE+Thread commission が実機
      2 回成功）= GREEN。検証 5（`task check` 全 green + `docker build` 成功、イメージ
      `mat 0.22.0`・chip-tool 不在を確認）= GREEN。**文書化した逸脱（検証 3、
      cross-fabric commission）**: `mat fabric init` で作った新 fabric へ実機を
      on-network で multi-admin join する検証は、実機 Thread デバイスの ECM（拡張
      commissioning window）の commissionable 広告が on-network の targeted resolve
      で安定して解決できない（+ open-window の window 状態競合、IM cluster status
      0x02）ため実施できなかった — ゲート 1 の NL68 と同じクラスの実機環境の難しさで
      あり mat のバグではない（commission は正しく unreachable/device_rejected を
      返す）。commission 機構自体はゲート 1（BLE×2）/ M8c-1（on-network）で実証済、
      `mat fabric init` の資材は `write_kvs_bootstrap` の round-trip 単体テスト
      （epoch→operational 導出チェーンを実リーダで検証）で構造検証済。唯一ライブ
      未実証なのは「fabric-init 資材 → ライブ AddNOC」の組合せで、ユーザー判断で
      逸脱を受容してマージした。
    - **native resolve 回帰の恒久修正（0.23.0）**: ゲート 2 の jarvis 本番 matd で
      weak-link Thread ノード（node 5/14）の establish がランダムに失敗し、0.22.0
      本番デプロイをロールバック（回帰要因の特定まで）。実機 tcpdump 分析
      （2026-07-19）により、OTBR mDNS proxy が weak-link ノードの operational
      SRV/AAAA を ff02::fb へ multicast でのみ返し QU ビットを無視、かつ ~30 秒周期
      でしか広告しないことが判明。旧 resolver は ephemeral socket で group 未 join
      のため受信不可、一発 resolve では周期を跨げず取りこぼし。修正は 2 層:
      **層 1**（`mat-controller::dnssd`）resolver を 5353 bind + SO_REUSEADDR +
      ff02::fb group join + QU + hop 255 に。**層 2**（matd）常駐 mDNS キャッシュ
      `dnssd::run_operational_cache` + `OperationalCache` + `CachingResolver` を追加し
      establish/再確立を確実化。mat 直経路は無変更（設計ルール 4）。設計 spec は
      `docs/superpowers/specs/2026-07-19-matd-resident-mdns-cache-design.md`。実機 E2E
      はデプロイ時に実施予定（本ブランチ時点では未実施）。
    - **検証 3（cross-fabric commission）の逸脱解消（0.23.1、2026-07-19 実機合格）**:
      0.23.0 の層 1 修正は `resolve_operational` と常駐キャッシュにのみ適用されて
      おり、`resolve_commissionable`（commission の QR 経路の targeted resolve）と
      `browse`（discover の commissionable 列挙）は ephemeral socket のままだった —
      ゲート 2 検証 3 が「commissionable 広告を安定解決できない」で失敗した真因は
      この未適用（OTBR proxy のマルチキャスト応答が構造的に受信不能）。0.23.1 で
      `bind_mdns_socket` を両関数へ適用し、マルチキャストでのみ応答する responder
      模擬の単体テスト（実行時 iface 発見方式）で受信可否をピン留め。実機（jarvis、
      node 6）で検証 3 のフルシーケンス — fresh store `fabric init` → 実運用 fabric
      から open-window → fresh store から on-network commission（multi-admin join、
      `commission executed (native on-network)`）→ 新 fabric read → 新 fabric のみ
      RemoveFabric → 元 fabric read 無傷 — が合格し、M8c-3 ゲート 2 の文書化した
      逸脱は解消。あわせて実機で判明: fresh store は `paa-trust-store/` を持たない
      ため commission が attestation「no matching PAA in trust store」で落ちる —
      ハーネス `run_native_fresh` に `MAT_PAA_TRUST_STORE=$REMOTE_STORE/paa-trust-store`
      を追加（PAA は公開ルート証明書なので実運用 store のもので良い）。
    - **将来候補（M8c-3 でやらないと決めたもの、記録のみ）**: (1) fake Matter
      デバイス（UDP loopback で PASE/CASE/IM 応答するテスト基盤 — バックエンド
      挙動を実機なしで回帰させる）。(2) ~~汎用 list/struct TLV エンコード（現状
      scalar のみが仕様、汎用 write/invoke の後退を受容）~~【訂正 2026-09-03:
      実装済み — float/list/struct を生成テーブルの struct スキーマで符号化、
      docs/superpowers/specs/2026-09-03-write-types-design.md】。(3) ~~IPK ローテーション
      （全ノード KeySetWrite での epoch 完全移行 — 現状は既存 fabric の定数 epoch を
      検証して採用永続するのみ）~~【訂正 2026-09-05: 実装済み — `mat fabric rotate-ipk`、
      docs/superpowers/specs/2026-09-05-ipk-rotation-design.md】。(4) ~~CASE の多アドレス試行~~【訂正
      2026-07-20: これは記録が不正確だった。resolve は SRV target に一致する
      全 AAAA を返し（重複排除・非 link-local 優先）、establish は M7 以来
      全アドレスへ順次 CASE 試行する（`for peer in peers`）。ゲート 1 の
      「1 アドレスしか試さない」観測の実体は、当時の resolver が ephemeral
      socket で multicast 応答を受信できず AAAA が 1 本しか取れていなかった
      resolve 回帰（0.23.0/0.23.1 で修正）への誤帰属とみられる。残余の未実装
      は 2 点のみで実害未観測: (a) resolve は SRV+AAAA が揃った最初の応答で
      早期 return するため、複数応答に分かれた後着 AAAA は取りこぼし得る、
      (b) ~~死んだアドレス 1 本あたりの CASE 失敗待ちは MRP 予算依存（SII=5000ms なら
      最大 ~80 秒）で、上限キャップ・並行試行は無い~~【解消 2026-09-03: 候補
      アドレスは `mat-controller::case::establish_any` が Happy Eyeballs 方式で
      確立する — 候補ごとに専用 UDP ソケットを bind し、500ms stagger
      （`case::RACE_STAGGER`）で `case::establish` を起動、最初の成功を採用して
      残りを drop（`mat-controller::race::race_staggered`）。死んだ先頭アドレスの
      損失は ~80 秒 → 0.5 秒。試行ごとの MRP 上限キャップは設けず、全体は従来
      どおり op deadline（`--op-timeout-ms`）が縛る。候補 1 本の完全到達不能
      ノードの所要は不変。Sigma3 まで進んだ敗者はデバイス側の idle 期限で消える。
      mat / matd / 常駐 Subscribe は `mat-native::CaseEstablisher` 経由で同じ
      関数を呼ぶので全経路に効く。(a) は未解消のまま】。
  - **M8a 実装済み**: (1) **name→ID 全クラスタ生成テーブル**
    （`mat-core::ids` / `ids_gen.rs`、connectedhomeip v1.4.2.0 data-model
    XML から `scripts/gen-ids.py` で生成しチェックイン — ビルド時に XML・
    ネットワーク不要。140 クラスタ / 属性 1844 / コマンド 371、global ZCL
    属性 5 種は全クラスタに合流。cluster/attribute/command 名→ID・型タグ・
    フィールド順序と逆引きを保持。数値 ID 直指定は全経路で常に許可、
    cluster/attribute の意味論は従来どおり chip-tool 記法のまま
    — CLAUDE.md の「Cluster / attribute names stay chip-tool notation」は
    不変）。(2) **IM 拡張**（`mat-controller`）: WriteRequest/WriteResponse
    の encode/decode（timed write は M6a 実装済みの
    `encode_timed_request` を流用）、attribute wildcard read（cluster 内
    全属性の一括 read、describe/diag が使う）、チャンク/リスト追記対応
    ReportData、TLV→JSON（深さ上限 32、チャンク上限 64）。(3) **native 化
    op**（経路優先順位・失敗分岐は M7 と同型）: `read`（汎用形）/ `write` /
    `invoke`（汎用形）/ `describe` / `group invoke`（汎用形）/
    `group provision`（コントローラ側 groupsettings は M8c まで chip-tool、
    デバイス側 4 ステップのみ native のハイブリッド）は one-shot 直経路
    （`MAT_IFACE`）と matd（`MAT_MATD_IFACE`）の**両方**に配線。
    `diag thread`（`diag node` は対象外、M8c で再訪）/ `open-window`
    （M6b 実装済みの配線のみ）/ `group grant`（デバイス側のみ）は
    matd プロトコルが元々扱わない op 群のため（warm session の恩恵が薄い
    稀な操作、M8a 以前からの設計）one-shot 直経路 `MAT_IFACE` のみに配線 —
    matd 経由では従来どおり常に chip-tool（`mat` 側が `matd` に op を送らず
    直接処理する）。(4) ~~**JSON→TLV の型サポートはスカラーのみ**（bool/int/uint/
    enum/bitmap/string/octstr、bytes は `hex:` 形式）。既知名で list/struct/
    float を指定した汎用 write/invoke は `parse_error` で明示拒否。~~【訂正
    2026-09-03: 実装済み — float/list/struct を生成テーブルの struct
    スキーマで符号化、docs/superpowers/specs/2026-09-03-write-types-design.md】。
    未知名は従来どおり chip-tool にフォールバック。list/struct 書込が要る
    group provision/grant（KeySetWrite・GroupKeyMap write・binding
    write・ACL read-modify-write）は生成テーブルに依存しない専用エンコーダ
    （`group.rs`/`acl.rs` の延長）。(5) **group-key-map はデバイス側で
    read-merge-write 化**（chip-tool 経路の全置換より安全な意図的改善）。
    (6) 判定中核 **`classify_write` / `classify_invoke`** は `mat-core::ids`
    に一本化し mat/matd で共有。バージョンは 0.18.0。受け入れ基準は
    5 項目（spec 参照）。**実機 E2E 合格（2026-07-16 夜、jarvis）**:
    検証 11 項目全 PASS — 直経路 native の read 汎用/write（読み返し+null
    後始末）/未対応型 write の parse_error 拒否/invoke 汎用/describe（chip-tool
    経路と構造一致）/diag thread（主要キー一致 — field-id テーブルの実機実証）/
    open-window/grant 冪等（2回目全ノード unchanged）/provision --rebind +
    groupcast N/N（Matter 状態で 7/7 確認）、matd 経由の同 op native
    （`chip-tool ws raw response` ログ不在 = 実トラフィックゼロの実アサーション）、
    `MAT_IFACE` 未設定のフォールバック健全性（同項目を chip-tool 経路で全通過）。
    ACL は全 7 ノードで前後とも 2 エントリのまま（provision×3・grant×4 を経て
    汚染・重複ゼロ — IsFabricFiltered 修正の実機実証）。**実機知見 2 点**:
    ① 本番 matd（native）が group counter の flock を保持している間は one-shot
    native の group 送信は設計どおり chip-tool へフォールバックする — E2E で
    native group 送信を実証するには事前に `systemctl restart matd` で flock を
    解放しておくこと（M7 E2E 時は本番がまだ 0.16.0 で顕在化しなかった）。
    ② E2E 中の chip-tool spawn 群が g/gdc を進めるため、送信経路を跨ぐと
    counter 窓の逆転で silent drop が起きる（既知の混在知見の再確認。matd
    再起動で回復）。フォールバック検証はメッシュ不調の node を避けて実施
    （node の一過性 CASE 失敗 ×2 で 2 回中断 → 検証 1〜10 は同一走行で PASS、
    検証 11 は同ハーネスから抽出した同一手順を安定 node で PASS）。

### Phase 5 拡張 — matd 常駐 Subscribe + `mat listen`（0.25.0、2026-07-20）

設計 spec: `docs/superpowers/specs/2026-07-20-matd-subscribe-listen-design.md`。
目的は人感(OccupancySensing)・開閉(BooleanState)・温湿度などの計測系センサーを
mat 系だけで扱えるようにすること（脱 HA の一段）。オートメーション（「人感→
ライトON」ルール）は引き続き casa の責務 — mat/matd はイベント配信までで、
「scenes, automation はスコープ外」の設計ルールは不変。

- **`listen` は matd の op 列挙に加わった初の matd 専用 op（direct fallback
  なし）**。常駐なしに購読は成立しないため、`--matd` の強制/自動検出という
  従来の経路解決を経ず、`matd` が見つからなければ direct へフォールバックせず
  即 `matd_unavailable`（exit 13、`MAT_MATD=0` でも同じ）で終わる。既存の
  matd-only / direct-only op（`group grant` 等）とは逆方向の非対称が新たに
  1 種類増えたことになる。
- **構造判断（購読は専用ソケット + 専用 CASE）**: 既存 `SecureSession` は
  request-response 前提で、同一 UDP ソケットを既存 op とポンプが同時に recv
  すると相手のメッセージを吸って壊れる。単一 recv ループ + session/exchange id
  ルーティングへの demux 全面改修は**やらない**という設計判断をした —
  ノードごとに購読専用の `UdpTransport` + CASE セッションを別途確立し、ポンプが
  独占する。既存 op 経路（warm session）は無改変。コストは購読ノードあたり
  CASE セッション 1 本の常駐。
- **購読パラメータ**: `MinIntervalFloor = 0`（人感の即応性優先）、
  `MaxIntervalCeiling = 300s`（当初 3600s だったが、実機 E2E で「flaky リンクの
  デバイスはレポート配送失敗時に購読を黙って破棄し、subscriber の死活検知は
  keepalive 周期 ×1.5 の無音でしか効かない」ことが判明。3600s では盲目窓が
  最長 90 分になり核心機能が沈黙するため、300s（盲目窓 ≤7.5 分）へ短縮した —
  2026-07-21 fix spec）、`KeepSubscriptions = false`（matd 再購読時に古い購読を
  掃除）。失敗・死亡（max_interval + 30s の無音 deadline — 0.28.0 で
  ×1.5 を置換）時は指数 backoff（5s 開始、上限 60s — 1.6.0 で 5min から
  短縮、issue #15）で再購読。リトライは debug ログ、確立/喪失の状態遷移
  のみ info。
- **イベント配信**: 各ノードの購読ポンプ → `tokio::sync::broadcast` → `mat
  listen` 接続ごとの購読者へフィルタ付きでファンアウト。遅い listener の lag
  は黙って欠落させず、その listener にだけエラー行
  (`{"error":{"kind":"other","detail":"event stream lagged"}}`) を送って切断。
  イベント形式は `mat` スキーマ（`timestamp`/`node_id`/`endpoint`/`cluster`/
  `attribute`/`value`/`priming`/`recovered`）。scalar 値のみイベント化（list/struct は
  listen だけの制限 — Subscribe 経路は ReportData を 1 通ずつ処理しチャンク
  再組み立てを持たないため途中 list しか作れず、list-diff recovery も誤爆する。
  generic read/write は list/struct を JSON で扱う。docs/commands.md「Listen」
  参照）。`priming: true`
  は購読(再)確立直後の初回全量 report 由来であることを示すフラグ — casa が
  matd 再起動直後の残留状態を新規トリガと誤認しないために存在する。
- **matd は状態を持たない**: イベントのリングバッファ/リプレイはやらない（
  聞いている間だけ届く、`enl listen` と同じ契約）。設計ルール4（KVS 以外の
  永続状態を持たない）は listen の実装でも破っていない — 購読状態はプロセス
  メモリ上のみで、matd 再起動で消え、起動時に commissioned 全ノードへの
  wildcard 再購読からやり直す。
- **v1 スコープ外（将来）**: EventReport 受信（Generic Switch 等のボタン、
  `im/read.rs` の EventRequests/EventReportIB デコード追加で載る設計余地は確保
  済み）→ 2026-09-06 にスコープへ取り込み（下記「Phase 5 拡張 — イベント購読
  フェーズ A」）。残る将来項目: `DataVersionFilter`、LIT ICD 対応（ICDManagement register-client +
  check-in 受信、対象は常時給電 + SIT sleepy まで）、`<store>/subscriptions.toml`
  （対象ノード/パスの絞り込み — 無ければ v1 既定どおり全ノード、aliases.toml
  と同じ「無ければ既定動作」規律）、状態スナップショット op / イベント
  リプレイ。
- テストは実デバイス不要の既存パターン（`ReliableChannel` ペアでの購読
  ハンドシェイク/ポンプ/死亡検知、matd server の listen op ack→ストリーム→
  フィルタ→lag 切断、バイナリ統合テストの count/timeout/exit code）で fragile
  part を釘打ち。実機 E2E（人感未着でも Nanoleaf の on-off 変化で検証可能）は
  実装・デプロイ後の別セッションで実施予定 — 本タスクの時点では未実施。

---

### Phase 5 拡張 — イベント購読 フェーズ A（mat-controller / mat-device / matv、2026-09-06）

設計 spec: `docs/superpowers/specs/2026-09-06-events-subscribe-design.md`。実装計画は
`docs/superpowers/plans/2026-09-06-events-phase-a-controller-device.md`。上の「v1 スコープ外」に
置いていた EventReport 受信を、controller のコーデック / セッション API と仮想デバイス側の
発生源まで先に用意する 2 フェーズ構成の前半（matd と `mat listen` はフェーズ B）。

- **`mat-controller::im`**: `EventPathIB` / `EventFilterIB` / `EventReportIB`（`EventDataIB` |
  `EventStatusIB`）のコーデックと SubscribeRequest の `EventRequests` / `EventFilters`。
  Delta タイムスタンプは復号時に解決する。
- **`mat-controller::session`**: イベント付きの新 API `subscribe` /
  `next_subscription_report_full`。既存 `subscribe_wildcard` / `next_subscription_report` は
  **無改変のラッパ**として残す。
- **`mat-device`**: `EventLog`（cap 64 の FIFO、初期 EventNumber は**起動時の Unix ms** —
  永続 I/O なしに再起動を跨いだ単調増加を満たす）、外部刺激 `Stimulus`（`Device::stimulus_handle`）、
  Generic Switch（momentary MS|MSR|MSL|MSM、bridged kind `switch`）と Boolean State
  （kind `contact-sensor`）。報告規則は urgent = min-interval レジーム（最小間隔が来たら送る）、
  non-urgent = 次の報告に相乗り。priming は EventFilters の EventMin を尊重する。
  dirty / keep-alive 報告は従来どおり 1 メッセージ（分割しない）で、イベントは
  `REPORT_CHUNK_BUDGET`（900 B、Switch のイベント約 20 件）に収まる古い順の接頭辞だけ載せ、
  `next_event` は実送信分だけ進める（残りは `pending_urgent` のまま次の min-interval で続く —
  最終レビューで「64 件が 1 通に乗って送信失敗 → 購読落ち」を潰した是正）。
- **`matv`**: `--stdin-control` — stdin の JSON 1 行 = 刺激 1 件（成功は stdout の JSON 行、
  失敗は stderr の error 行）。フェーズ B の e2e とデモの入口。
- **互換境界（matd を触らないための約束、spec §3.4）**: `ReportDataMessage` にフィールドを
  足さない（`matd` / `mat-native::test_support` に struct literal がある）、既存の符号化 /
  復号 API はシグネチャ・出力とも無改変、追加は全部新しい名前。`matd` / `mat-native::runner` /
  `mat` は本フェーズで 1 行も触っていない。
- **判断（イベント path の Status）**: `Node::event_entries` は**完全に具体的な path**
  （endpoint + cluster + event が全部指定）にだけ Status を返し、wildcard を含む path は
  一致が無くても黙る（spec §8.9 — `read_entries` の attribute path より狭い規則）。
- 実機 E2E は未実施。matv 相手の e2e スクリプトと実機（Aqara 系のボタン / 開閉）はフェーズ B
  （`docs/superpowers/plans/2026-09-06-events-phase-b-matd-listen.md`、着手条件 = S2 の matd
  reload op が main にマージ済み）で行う → **フェーズ B で実施済み（下記）**。

### Phase 5 拡張 — イベント購読 フェーズ B（matd / mat listen、2026-09-07）

設計 spec: `docs/superpowers/specs/2026-09-06-events-subscribe-design.md` §6。実装計画は
`docs/superpowers/plans/2026-09-06-events-phase-b-matd-listen.md`。フェーズ A が用意した
controller のコーデック / セッション API と仮想デバイス側の発生源を、`matd` の常駐購読と
`mat listen --event` まで配線する後半。

- **設計判断**:
  - `EventRequests` は**常に urgent 固定**（`IsUrgent = true`）。non-urgent を選べる
    ノブは作らない — 落とすと次の keep-alive（≤300s）まで届かず、ボタンの用途に
    間に合わない（spec §6.3、フェーズ A レビュー由来の注意でもある。下記「ロールアウト
    注意」参照）。
  - ノードごとの `last_event_number: Option<u64>` は**プロセスメモリのみ**（`matd`
    再起動で失われる、設計ルール 4）。`matd` 起動直後（`last = None`）は
    `EventFilters` 無しで購読するため、デバイスのイベントログ全量が
    `priming: true` で届く。同一プロセス内の再購読では `EventMin = last + 1` を
    `EventFilters` に載せ、それ以上の EventNumber は盲目窓中の実イベントとして
    `priming: false` で届く — 属性側の `recovered` 推定に相当する仕組みを、
    推定ではなく EventNumber の厳密な照合で実現する。デバイスがフィルタを無視して
    `EventMin` 未満のイベントを再送してきた場合は `priming: true` に格下げする
    （盲目窓の契約を守る是正、`d98e5da`）。
  - ワイヤは `Op::Listen` に `event: Option<String>` を 1 個追加しただけ
    （`#[serde(default)]`、enum に `deny_unknown_fields` 無し）。`--event <name>` は
    その名前/数値、bare `--event` は `"*"`（全イベント名）、省略は `None` —
    旧 `mat` クライアントはこのキーを送らないため属性行のみを受け続け、新しい
    デフォルト `mat listen`（フィルタ無指定）は属性行・イベント行の両方を受ける
    ようになる（判別点は行が `attribute` キーを持つか `event` キーを持つか。
    casa 側の消費者改修は 1 行の追記で足りる想定）。
  - `matd` 内部の配信物は `Emitted::{ Attribute(Event) | Event(EventItem) }`
    （`crates/matd/src/subscription/events.rs`）。属性行・イベント行は同じ
    `tokio::sync::broadcast` チャネルに相乗りし、`ListenFilter::matches` が
    行ごとに振り分ける — 遅延切断（lagged consumer）の規律もチャネル 1 本で
    両方に効く。
  - `mat-native::SubscribeConn` トレイトの `subscribe` / `next_report_full` が
    フェーズ A で用意したイベント対応 API を実際に呼ぶ経路になった
    （`crates/mat-native/src/lib.rs`、fake 実装は `test_support.rs`）。
  - `subscriptions.toml` の `events` キー（`clusters` と独立、`abc6422`）は
    属性側の narrowing と完全に別の narrowing 軸 — 詳細は
    `docs/configuration.md` の `events` 節。
- **e2e**: `scripts/e2e-device-m3.sh` に 3 脚を追加（matv `--stdin-control` →
  matd → `mat listen --event`）:
  - **脚 A**: Generic Switch への短押し → `mat listen --cluster switch --event
    --count 2` が `initial-press` → `short-release` を EventNumber 昇順・
    `priming:false`・`attribute` キー無しで受ける。
  - **脚 B**: `--cluster booleanstate --count 2` で接点センサーの閉塞 1 回から
    属性行（`state-value` = true）とイベント行（`state-change` /
    `data.state-value` = true）の両方を受ける（どちらが先でも可）。
  - **脚 C**: EventMin 回収。`MAT_MATD_SOCKET` 無しの直経路 op が matd の
    購読セッションを気付かれずに追い出す → 盲目窓中にセンサーが開状態になる →
    `mat listen` クライアントが接続 → 今度は `MAT_MATD_SOCKET` 付きの直経路 op
    が `node_touched` ヒントを送り matd が `EventMin = last + 1` で再購読
    （実測 ~4.8 秒）→ 盲目窓中のイベントが priming ペイロードの中で
    `priming:false` として戻る（matd がフィルタに頼らず自分で番号を再チェック
    する契約）。
- **実機スモーク（2026-09-07、hogar-matd コンテナ、本ブランチからビルドした
  隔離 matd、store コピー、`events = ["switch","booleanstate"]`、本番 19 ノード）**:
  全 19 ノードが ~2.5 分で established、全ノードが `EventRequests` を受理
  （`INVALID_ACTION` 無し）、接点センサーの実 `booleanstate` `state-change` が
  `mat listen --event` に届いた（実機が送った実測ライン。**node_id と
  timestamp は本リポジトリが public なので仮値に置換**: `{"timestamp":
  "2026-09-07T00:37:33+09:00","node_id":25,"endpoint":1,"cluster":
  "booleanstate","event":"state-change","event_number":590151,"priority":
  "info","data":{"state-value":false},"device_time":{"system_ms":577001426},
  "priming":true}`）、旧 1.35.0 の
  `mat listen` クライアントは属性行を無改変のまま受け続けた、`--attribute` +
  `--event` は exit `2`。
  - **副次観測**: 同一ファブリックへの 2 つ目の controller セッション（このスモーク
    自体）が、本番 matd が持っていた眠りがちなデバイスの購読セッションを何本か
    追い出した（無音 deadline → 再購読、1 台は CASE BUSY を ~2 分応答）。本番は
    無介入で 19/19 に自己回復した。**教訓**: 今後のスモークは隔離 matd をもう1本
    立てるのではなく、本番 matd を再起動して行う方が安全。
- **ロールアウト注意（フェーズ A レビュー由来）**: `IsUrgent` は必ず on のまま
  にする。将来 non-urgent を選べる設定を足すと、報告は max-interval（≤300s）
  まで待ち、溜まったイベントはデバイス側の 1 レポート予算
  （`REPORT_CHUNK_BUDGET`）で分割配送になる — 欠落はしないが遅延が積む。
  本番投入は `subscriptions.toml` に `events = ["switch","booleanstate"]` を
  まず置いて priming 所要時間と拒否の有無を見てから wildcard（`events` キー
  削除）へ広げる。`events = []` が即時の切り戻し（詳細は
  `docs/configuration.md` の `events` 節）。
- リリース（minor bump / crates.io publish）と本番デプロイは本フェーズの外
  （別セッション）。

### Phase 5 保守 — op 単一ソース化（監査④、2026-09-02）

1 op 追加で `mat` / `matd` の 6 箇所以上の網羅 match と 2 系統の op 実行本体
（TLV 符号化 + 成功 body 組立）を書いていた構造を解消した。

- **`mat-native::op`**: 解決済み op 型 `NodeOp` / `GroupOp` / `ProvisionParams` と
  名前解決・換算コンストラクタ（`mat-core::ids` / `color` の規則をここで 1 回だけ
  適用）、`run_node_op` / `run_group_op` / `run_group_bump` = op → TLV → body の
  唯一の場所。`budget_applies`（`--op-timeout-ms` / matd `deadline_ms` の対象）もここ。
- **`mat-native::runner`**: `NodeRunner::with_node` がセッション取得戦略の差し替え点。
  `mat` = `OneShotRunner`（確立 → 1 op → close → matd へ node_touched ヒント、
  設計ルール 4）、`matd` = `NativeBackend`（per-node warm slot、Timeout で 1 回だけ
  再確立、Issue #16 の予算）。`run_node` / `provision` / `grant` は両経路共通。
- **`mat`**: `device_op::classify` が `Command` → `DeviceOp` の match 1 本
  （旧 `classify` / `classify_strict` の 2 段は chip-tool fallback の遺物として撤去）。
  `matd_client::to_op` は `DeviceOp` から wire JSON を組む（wire は名前のまま、契約不変）。
  matd 経路でも名前解決を mat 側で先に行うため、未知名は matd に送る前に
  `parse_error` になる（kind / exit / JSON 形は同一）。
- **`matd`**: `server::to_device_op` が wire `Op` → `MatdOp` の match 1 本
  （旧 `is_native_hotpath` / `native_op` / `native_group_params` / `group_provision` を撤去）。
  `protocol.rs` の `Op` と helper、born-dead 判定（`op_state_target`）は不変。
- 1 op 追加で触る場所: cli / resolve / `device_op::classify` / `to_op` / `protocol::Op` /
  `to_device_op` / `NodeOpKind` + `run_node_op` の 7 箇所（旧 ~15）。
- **単一ソース化に伴う挙動差分**（旧経路との差、いずれも kind/exit code 表は不変）:
  - matd 経路の「group ctx 未構成」エラー（テスト注入時のみ発生 — 本番の
    `Engine::build` は常に `Some` を返す）は `store_parse` から `other` に
    変わった（直経路と同一に統一）。未 provision / KVS 不備由来の
    `GroupOutcome::Unavailable` は従来どおり `store_parse`。
  - matd 経路でも名前解決と値の符号化（`Reject`）が `require_node` より先に
    走るようになったため、未 commission ノード × 符号化不能な値の組み合わせは
    `node_not_commissioned`(11) ではなく `parse_error`(1) になる（直経路と
    同順に収束）。
  - 直経路の `group provision` / `grant` は establish 失敗時の `detail` にも
    `node N: ` を前置するようになった（matd と同一化。kind / exit code 不変）。
- spec: `docs/superpowers/specs/2026-09-02-op-single-source-design.md`。

### Phase 5 拡張 — CLI 欠けの補完（監査バックログ レーン B、2026-09-03）

2026-08-31 監査「足りない機能 3: CLI の欠け」を一括で埋めた。新しい Matter
プロトコル機能は増やしていない（欠けていたのは CLI / op 配管とローカル台帳の
削除経路だけ）。追加は 6 件: `mat unpair`（RemoveFabric + 台帳 `nodes.json` /
aliases.toml の削除、`--force` はデバイス側の到達不能／拒否だけを畳んで台帳のみ、
直経路専用。台帳は `next_node_id` high-water mark を持ち、外した node_id は
再利用しない）、`mat group list` /
`mat group remove`（provision の逆順 4 ステップ + コントローラ KVS の撤収、
`--nodes` 必須）、`mat fabric list`（KVS の fabric identity 一覧、鍵素材なし）、
cluster wildcard read（`mat read` の `--attribute` 省略 = `attributes`
オブジェクト。単一属性 read のチャンク拒否の回避策でもある）、
`mat listen --reconnect`（backoff 1s→30s、`--count` は再接続を跨いで累積、
deadline は 1 本）、`--timed`（`invoke` / `write` の timed を true へ上書き。
`ids.rs` は不変で `mat-native::op` が `def.timed || override`）。台帳から
消えたノードの常駐購読は `matd` が `LEDGER_RESCAN_INTERVAL`（60s）の rescan で
abort し `status` からも外すので、unpair 後の matd 再起動は要らない。
`fabric list` / `group list` はローカル KVS 読み取りのみで route dispatch より
前に処理する（`--matd` は無視）。wire は `Op::Read.attribute` を optional に、
`Op::{Write,Invoke}` に `timed`（default false）を追加 — 新 mat → 旧 matd
（1.30.0 以前）は wildcard read が matd 側 `parse_error`、`--timed` は無視
（`MAT_MATD=0` で直経路）。
- spec: `docs/superpowers/specs/2026-09-03-cli-gaps-design.md`。

- **2026-09-09 RustCrypto 新系列へ**: sha1/sha2 0.11、hmac/hkdf/pbkdf2 0.13、aes 0.9、ccm 0.6、p256 0.14（digest 0.11 / cipher 0.5 / aead 0.6 / elliptic-curve 0.14、generic-array → hybrid-array）に一括更新。更新前に採取したゴールデン 5 件（CCM 暗号文・ECDSA 署名・SPAKE2+ w0/w1・CASE セッション鍵・group privacy 鍵）と RFC 9383 / spec ベクタで暗号出力の不変を固定し、matv 相手の E2E M1/M3/M4 で PASE・CASE・CCM・groupcast の実配線を確認。呼び出しコードのロジック変更なし（実際の差分は elliptic-curve 0.14 の sec1 API 改名 `EncodedPoint`/`to_encoded_point` → `Sec1Point`/`to_sec1_point` と `hmac::KeyInit` import の追従のみ）。public API のうち `case::random_p256_secret` / `x509::generate_csr` / `spake2p::derive_w0_w1` は p256 0.14 の型を露出する（`task semver` には映らない下流ソース互換の変更、リリースは minor のまま）。MSRV を `[workspace.package] rust-version = "1.87"` に明記（新系列の下限 1.85 と、既存コードの `usize::is_multiple_of`（1.87 安定化）の大きい方）。

---

## Things we never do

- Implement TLV / CASE / multicast routing inside `mat` or `matd` command
  layers (protocol code lives only in the `mat-controller` / `mat-native`
  backend crates).
- Hold human names or logical groups in `mat` (out of scope; exception: the
  optional `aliases.toml` name→number map for node / group / endpoint, see
  above — it resolves to numbers before anything reaches the backend or
  `matd`).
- Add session cache, subscriptions, a daemon, or an internal scheduler to `mat`
  (that is `matd`'s role, a separate binary).
- Bring a Matter bridge (becoming a Matter device) into the `mat`/`matd`
  binaries. The device role lives in the sibling crate `mat-device` plus a
  separate binary `matv` (see the 2026-08-15 spec).
- Hold scenes, automation, or voice/UI entry points in `mat`.
- Render or display QR images on stdout (emit the `qr_payload` string only).
- Commit credentials, real topology, or real certificates to the repo.
