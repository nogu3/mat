---
title: matd の常駐キャッシュは QM で聞き、待つ間は聞き直す
tags: [meta]
---

# matd の常駐キャッシュは QM で聞き、待つ間は聞き直す

## 意図

matd の常駐 mDNS キャッシュ（`dnssd::cache`）は、キャッシュミスのときに provoke クエリを 1 回だけ、QU（unicast 応答の要求）で送っている。同じホストで avahi-daemon や otbr-agent（OpenThread の mDNS）も UDP 5353 を `SO_REUSEADDR` で共有していると、unicast 応答は最後に bind したソケット 1 本にしか届かない（Linux。`bind_mdns_socket` の doc のとおり）。matd は常駐なので、あとから avahi や OTBR が再起動すると matd のソケットが最古になり、応答はすべて他のプロセスに行く。

実機（Wi-Fi 接続の Matter ブリッジ、NAS 上の matd）で確かめたこと:

- 応答者は QU の provoke に 0.2 秒で unicast で答えていた。それを受け取ったのは、あとから 5353 を bind した観測用ソケットだった。matd 経由の read は `CACHE_MISS_TIMEOUT`（35 秒）待って `Timeout` になった。
- 同じ応答者は、QM には multicast で答える（IPv6・IPv4 とも）。multicast は 5353 を共有する全ソケットに届く。
- このホストの avahi は数時間おきに再起動することがある。matd を再起動して最新のソケットに戻しても長持ちしない。

RFC 6762 もこの形を勧めている:

- §15.1: unicast は 1 つのソケットにしか届かないので、ほかの実装と 5353 を共有していると分かったら QU を要求しない。
- §5.4: QU を立てるのは、スリープ復帰やインターフェース起動の直後に送る最初の質問だけ。その後に作る新しい質問と再送は QM。
- §5.2: 再送するときは、最初の 2 回の間隔を 1 秒以上空け、以後の間隔は 2 倍以上ずつ延ばす。

## 決めたこと

1. **常駐キャッシュの provoke を QM にする。** `codec` に QU ビットを立てない符号化（`encode_qm_query`）を足し、`cache` の provoke だけがそれを使う（`provoke_query` に切り出してテストで固定する）。
2. **ミスで待つ間は聞き直す。** `CachingResolver` は 35 秒の待ち窓の中で、provoke の依頼を 1 秒から倍々の間隔で出し直す（依頼は 0・1・3・7・15・31 秒）。キャッシュが埋まったら止める。Wi-Fi で問い合わせの multicast が 1 回落ちても、窓を丸ごと無駄にしない。
3. **doc を実態に合わせる。** `QU_CLASS_IN`（「全 question に立てる」→ 一発経路用）、`bind_mdns_socket`（常駐ソケットは最新でなくなりうるので QM で聞く）、`run_operational_cache`、`CachingResolver`。
4. 版は 1.40.1。出力スキーマ・エラー種別・socket プロトコル・`CACHE_MISS_TIMEOUT` / `CACHE_POLL` は変えない。

## 変えないもの

- 一発経路（`resolve_operational` / `resolve_operational_many` / `browse`、`mat` の単発と probe）は QU のまま。問い合わせの直前に bind するので常に最新のソケットで、unicast 応答が届く（2026-08-05 spec の前提）。
- IPv4 は足さない。応答者は IPv4 でも同じ内容（AAAA を含む）を返すうえ、avahi は `0.0.0.0:5353` も持つので、IPv4 で聞いても同じ横取りが起きる。

## 却下した案

- matd を別ホストに置く、またはコンテナに専用アドレス（macvlan）を持たせる: 移した先にも avahi がいれば同じことが起きる。macvlan はホスト側（OTBR）と直接話せない。
- 送信元ポートを 5353 以外にする（§6.7 の legacy unicast）: 実機の応答者が答えなかった。
- matd を最新のソケットに保つ（定期的な再 bind や再起動）: avahi や OTBR が再起動するたびに崩れ、配達規則への依存も深まる。
- 最後に解決できたアドレスで代用する: 原因を隠すだけ。直したあとも、応答者がつながっているのに失敗が続くなら改めて考える。
- 解決を avahi（D-Bus）に任せる: ホストの avahi とその再起動に依存し、コンテナに D-Bus を渡す必要がある。mat は単体で動く実装を保つ。

## 確かめ方

- 単体: `provoke_query` の全 question で QU ビットが立たない。`CachingResolver` は、キャッシュが埋まらない間は依頼を 0・1・3・7・15・31 秒に出す（paused time で時刻を記録する）。埋まったら以後の依頼は出ない。既存テストは全部通る（`task check`）。
- 実機 E2E: matd より後に 5353 を bind した観測用ソケットを置いた状態で、キャッシュ切れのノードへ matd 経由で read し、数秒で成功する。観測用ソケットにも応答者の応答が multicast で届く。
