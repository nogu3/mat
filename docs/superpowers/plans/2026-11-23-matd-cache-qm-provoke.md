# matd 常駐キャッシュの QM 化と聞き直し Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** matd の常駐 mDNS キャッシュが、5353 を共有する他プロセスより古いソケットになっても応答を受け取れるようにする。

**Architecture:** provoke クエリを QM にして、応答を multicast で受ける（`dnssd::codec` に `encode_qm_query`、`dnssd::cache` に `provoke_query`）。`CachingResolver` は、ミスの待ち窓 35 秒の中で provoke の依頼を 1 秒から倍々の間隔で出し直す。一発経路は QU のまま。

**Tech Stack:** Rust、tokio（テストは paused time）、`task check`

**Spec:** `docs/superpowers/specs/2026-11-23-matd-cache-qm-provoke-design.md`

## Global Constraints

- 版は 1.40.1。
- 出力スキーマ・エラー種別・socket プロトコル・`CACHE_MISS_TIMEOUT`（35 秒）・`CACHE_POLL`（500 ms）は変えない。
- 一発経路（`resolve_operational` / `resolve_operational_many` / `browse`）は QU のまま。`encode_query` の出力は変えない。
- IPv4 は足さない。
- public リポジトリなので、コード・コメント・doc・コミットに家のアドレス・プレフィックス・機器の ID を書かない（例は文書用アドレス）。
- コミットは既存の形（`fix(matd): …` など、本文は日本語）。

## Review Focus

- listener がいない（受信端が drop 済み）: 依頼は捨てられ、35 秒で `Timeout` になる（panic しない）。→ Task 2 `caching_resolver_times_out_without_listener`
- 聞き直しの直後にキャッシュが埋まる: それ以降は依頼しない。→ Task 2 `caching_resolver_stops_reprovoking_once_filled`
- 聞き直しても、待ちは 35 秒を超えない。→ Task 2 `caching_resolver_reprovokes_with_doubling_gaps`（経過時間を検査）
- 依頼の間隔は 1 秒未満にならず、毎回 2 倍に延びる（RFC 6762 §5.2）。→ 同上（時刻列を検査）
- 一発経路の QU が消える回帰。→ 既存 `every_question_sets_qu_unicast_response_bit` をそのまま残す（Task 1 で通ることを確認）

---

### Task 1: provoke を QM にする

**Files:**
- Modify: `crates/mat-controller/src/dnssd/codec.rs`（`encode_query` の隣に `encode_qm_query`、tests）
- Modify: `crates/mat-controller/src/dnssd/cache.rs`（`provoke_query` を切り出して `run_operational_cache` で使う、doc、tests）
- Modify: `crates/mat-controller/src/dnssd/mod.rs`（`QU_CLASS_IN` と `bind_mdns_socket` の doc）

**Interfaces:**
- Produces: `pub(super) fn encode_qm_query(id: u16, questions: &[(&str, u16)]) -> Vec<u8>`（`encode_query` と同じ形で、qclass が `CLASS_IN`）、`fn provoke_query(instance: &str) -> Vec<u8>`（cache.rs の private）

- [ ] **Step 1: 失敗するテストを書く**

codec.rs の tests:

```rust
#[test]
fn encodes_qm_srv_query_without_unicast_response_bit() {
    let q = encode_qm_query(0, &[("a.local", TYPE_SRV)]);
    assert_eq!(
        q,
        [
            0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, // header: id 0, 1 question
            1, b'a', 5, b'l', b'o', b'c', b'a', b'l', 0, // qname a.local
            0, 33, 0, 1, // SRV, QM|IN (unicast-response bit clear)
        ]
    );
}
```

cache.rs の tests:

```rust
#[test]
fn provoke_query_asks_srv_and_txt_as_qm() {
    let inst = "0000000000000000-0000000000000005._matter._tcp.local";
    assert_eq!(
        provoke_query(inst),
        encode_qm_query(0, &[(inst, TYPE_SRV), (inst, TYPE_TXT)])
    );
}
```

- [ ] **Step 2: 失敗を確認する**

Run: `cargo test -p mat-controller dnssd::`
Expected: コンパイルエラー（`encode_qm_query` / `provoke_query` が無い）

- [ ] **Step 3: 実装する**

`encode_query` の本体を qclass を引数に取る private 関数へ移し、`encode_query`（`QU_CLASS_IN`）と `encode_qm_query`（`CLASS_IN`）はそれを呼ぶだけにする。`run_operational_cache` の provoke 送信を `provoke_query(&instance)` に置き換える。

- [ ] **Step 4: doc を直す**

- `QU_CLASS_IN`: 「全 question に立てる」を「一発経路用。常駐キャッシュは QM（spec 参照）」に。
- `bind_mdns_socket`: 「unicast は最後に bind した 1 本にしか届かない」段落に、常駐ソケットは後から bind する他プロセス（avahi や OTBR の再起動）に負けるので QM で聞く、を RFC 6762 §15.1 とともに追記。
- `run_operational_cache` / `provoke_query`: QM にしている理由を 1〜2 行。

- [ ] **Step 5: テストを通す**

Run: `cargo test -p mat-controller`
Expected: 全 PASS（`every_question_sets_qu_unicast_response_bit` を含む）

- [ ] **Step 6: コミット**

`fix(matd): 常駐キャッシュの provoke を QM にする（unicast 応答の横取り対策）`

### Task 2: ミスで待つ間の聞き直し

**Files:**
- Modify: `crates/mat-native/src/resolver.rs`（`CachingResolver::resolve`、doc、tests）

**Interfaces:**
- Consumes: `OperationalCache::request(&self, instance: String)`（既存。listener がいなくても無害）
- Produces: `const PROVOKE_FIRST_GAP: Duration = Duration::from_secs(1);`（private）

- [ ] **Step 1: 失敗するテストを書く**（すべて `#[tokio::test(start_paused = true)]`）

共通の補助: 受信端から依頼を読み、テスト開始からの経過時間を `Arc<Mutex<Vec<Duration>>>` に記録するタスク。

- `caching_resolver_reprovokes_with_doubling_gaps`: 埋まらない → `Err(Timeout)`。経過はちょうど `CACHE_MISS_TIMEOUT`。記録は `[0, 1, 3, 7, 15, 31]` 秒。
- `caching_resolver_stops_reprovoking_once_filled`: 2 秒後に別タスクが insert → `Ok`。記録は `[0, 1]` 秒。
- `caching_resolver_times_out_without_listener`: 受信端を drop → `Err(Timeout)`。経過は 35 秒。

- [ ] **Step 2: 失敗を確認する**

Run: `cargo test -p mat-native resolver`
Expected: 1 件目と 2 件目が FAIL（記録が `[0]` だけ）。3 件目は今のコードでも通る（回帰の固定用）。

- [ ] **Step 3: 実装する**

最初の `request` のあと、poll ループでキャッシュを確かめ、外れていて「次の依頼時刻」を過ぎていたら `request` する。そのたびに間隔を倍にし、次の時刻は `now + gap` に置く（gap の初期値は `PROVOKE_FIRST_GAP`）。

- [ ] **Step 4: doc を直す**

`CachingResolver` の doc に「ミスの間は provoke を 1 秒から倍々で出し直す（Wi-Fi で問い合わせが落ちても窓を無駄にしない。RFC 6762 §5.2）」を足す。

- [ ] **Step 5: テストを通す**

Run: `cargo test -p mat-native`
Expected: 全 PASS（既存の `caching_resolver_*` を含む）

- [ ] **Step 6: コミット**

`fix(matd): キャッシュミスの待ち中に provoke を倍々で聞き直す`

### Task 3: 版上げ・配備・実機確認

- [ ] **Step 1:** ルートの `Cargo.toml` で 1.40.0 を 1.40.1 にする（v1.40.0 のコミット 8e8889b と同じ箇所）。`cargo check --workspace` で `Cargo.lock` も更新する。
- [ ] **Step 2:** `task check` → 全 PASS
- [ ] **Step 3:** コミット `chore: v1.40.1 — matd の常駐キャッシュを QM で聞き直す`
- [ ] **Step 4:** main にローカルでマージする（`--no-ff`）。push の前に、main との差分に家のアドレス・プレフィックス・機器の ID が無いことを確かめてから `git push origin main`。
- [ ] **Step 5:** 配備（運用側の手順。このリポジトリの外）。
- [ ] **Step 6:** 実機 E2E: matd より後に 5353 を bind する観測用ソケットを置いた状態で、キャッシュ切れのノードへ matd 経由で read する → 数秒で成功する。観測用ソケットにも応答が multicast で届く。
