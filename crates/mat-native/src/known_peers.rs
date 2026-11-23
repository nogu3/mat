//! matd が覚える「最後に CASE が通った相手のアドレス」（spec
//! `2026-11-23-matd-known-peer-fallback-design.md`）。mDNS の答えが古い・
//! 欠けているとき、establish は覚えたアドレスでも CASE を試す。CASE が相手を
//! 認証するので、古いアドレスを試しても別の機器にはつながらない。
//!
//! ファイルは `<store>/native_known_peers`。読み書きするのは matd だけ
//! （`mat` 単発は持たない — 設計ルール 4）。機械が書くファイルで、消して
//! よい（空から覚え直す）。

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use mat_controller::exchange::MrpConfig;

/// store ディレクトリ内のファイル名。
pub const KNOWN_PEERS_FILE: &str = "native_known_peers";

/// 覚えたアドレスがあるとき、mDNS の経路を待たずに覚えたアドレスの経路を
/// 起動するまでの猶予。キャッシュミスの provoke は 0・1 秒に出るので、答えの
/// ある機器は普通 1 秒以内に返る（spec「2 秒の根拠」）。
pub const KNOWN_PEER_GRACE: Duration = Duration::from_secs(2);

/// MRP 間隔の上限（`dnssd::MRP_MAX_INTERVAL_MS` と同じ値）。手で書かれた
/// 行の極端な値もここに丸める。
const MRP_MS_MAX: u32 = 3_600_000;

const HEADER: &str =
    "# matd: last address each node completed CASE on (machine-written; safe to delete)\n\
                      # <node_id> <ipv6> <port> <idle_ms> <active_ms>\n";

/// 1 ノード分: 最後に CASE が通った相手のアドレスと、そのとき使った MRP 間隔。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownPeer {
    pub addr: Ipv6Addr,
    pub port: u16,
    pub idle_ms: u32,
    pub active_ms: u32,
}

impl KnownPeer {
    /// 確立に成功した相手と MRP から作る。IPv4 の相手は覚えない（`None`）。
    pub fn from_established(peer: SocketAddr, mrp: &MrpConfig) -> Option<KnownPeer> {
        let SocketAddr::V6(v6) = peer else {
            return None;
        };
        Some(KnownPeer {
            addr: *v6.ip(),
            port: v6.port(),
            idle_ms: clamp_ms(mrp.initial_interval.as_millis()),
            active_ms: clamp_ms(mrp.active_interval.as_millis()),
        })
    }

    /// 試す先。link-local だけ今の op iface の scope_id を付ける（scope は
    /// 保存しない — 再起動で ifindex が変わりうる。`ResolvedNode::socket_addrs`
    /// と同じ規則）。
    pub fn socket_addr(&self, scope_id: u32) -> SocketAddr {
        let scope = if is_link_local(&self.addr) {
            scope_id
        } else {
            0
        };
        SocketAddr::V6(SocketAddrV6::new(self.addr, self.port, 0, scope))
    }

    /// 覚えた間隔の MRP（残りは既定値）。
    pub fn mrp_config(&self) -> MrpConfig {
        MrpConfig {
            initial_interval: Duration::from_millis(u64::from(self.idle_ms)),
            active_interval: Duration::from_millis(u64::from(self.active_ms)),
            ..MrpConfig::default()
        }
    }
}

fn clamp_ms(ms: u128) -> u32 {
    u32::try_from(ms).unwrap_or(u32::MAX).clamp(1, MRP_MS_MAX)
}

fn is_link_local(a: &Ipv6Addr) -> bool {
    (a.segments()[0] & 0xffc0) == 0xfe80
}

/// ノード → [`KnownPeer`] の表とその置き場所。`remember` はメモリだけを
/// 書き換え、`persist`（ブロッキング I/O）で丸ごと書き出す。
pub struct KnownPeers {
    path: PathBuf,
    peers: Mutex<HashMap<u64, KnownPeer>>,
    /// 書き出しを直列にする。中身は書く直前に読み直すので、最後に終わった
    /// 書き出しがいつも最新の表になる。
    write: Mutex<()>,
}

impl KnownPeers {
    /// `path` から読む。ファイルが無ければ空。読めない行は warn して飛ばし、
    /// 読めないファイルは warn して空で始める（matd の起動は止めない）。
    pub fn load(path: PathBuf) -> KnownPeers {
        let mut peers = HashMap::new();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                for (i, line) in text.lines().enumerate() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    match parse_line(line) {
                        Some((node_id, peer)) => {
                            peers.insert(node_id, peer);
                        }
                        None => tracing::warn!(
                            path = %path.display(),
                            line = i + 1,
                            "known peers: skipping unreadable line"
                        ),
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                path = %path.display(),
                error = %e,
                "known peers: cannot read the file; starting empty"
            ),
        }
        KnownPeers {
            path,
            peers: Mutex::new(peers),
            write: Mutex::new(()),
        }
    }

    pub fn len(&self) -> usize {
        self.table().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn recall(&self, node_id: u64) -> Option<KnownPeer> {
        self.table().get(&node_id).copied()
    }

    /// 覚える。前と違えば true（呼び出し側はそのときだけ `persist` する）。
    pub fn remember(&self, node_id: u64, peer: KnownPeer) -> bool {
        self.table().insert(node_id, peer) != Some(peer)
    }

    /// 表を丸ごと書き出す（tmp + fsync + rename、0600）。ブロッキングなので
    /// async からは `spawn_blocking` で呼ぶ。
    pub fn persist(&self) -> io::Result<()> {
        let _serial = self.write.lock().unwrap_or_else(PoisonError::into_inner);
        let mut rows: Vec<(u64, KnownPeer)> = self.table().iter().map(|(n, p)| (*n, *p)).collect();
        rows.sort_by_key(|(n, _)| *n);
        let mut out = String::from(HEADER);
        for (n, p) in rows {
            let _ = writeln!(
                out,
                "{n} {} {} {} {}",
                p.addr, p.port, p.idle_ms, p.active_ms
            );
        }
        mat_controller::kvs::fs_util::atomic_replace(&self.path, out.as_bytes())
    }

    /// poison は中身をそのまま使う（表の不変条件を壊せる途中状態は無い）。
    fn table(&self) -> MutexGuard<'_, HashMap<u64, KnownPeer>> {
        self.peers.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// `<node_id> <ipv6> <port> <idle_ms> <active_ms>`。欄の数・型が違えば `None`。
fn parse_line(line: &str) -> Option<(u64, KnownPeer)> {
    let mut it = line.split_whitespace();
    let node_id = it.next()?.parse().ok()?;
    let addr = it.next()?.parse().ok()?;
    let port = it.next()?.parse().ok()?;
    let idle_ms: u32 = it.next()?.parse().ok()?;
    let active_ms: u32 = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some((
        node_id,
        KnownPeer {
            addr,
            port,
            idle_ms: idle_ms.clamp(1, MRP_MS_MAX),
            active_ms: active_ms.clamp(1, MRP_MS_MAX),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4, SocketAddrV6};

    fn path_in(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join(KNOWN_PEERS_FILE)
    }

    fn peer(addr: &str, port: u16, idle_ms: u32, active_ms: u32) -> KnownPeer {
        KnownPeer {
            addr: addr.parse().unwrap(),
            port,
            idle_ms,
            active_ms,
        }
    }

    #[test]
    fn missing_file_loads_empty() {
        let dir = tempfile::tempdir().unwrap();
        let k = KnownPeers::load(path_in(&dir));
        assert_eq!(k.len(), 0);
        assert!(k.is_empty());
        assert_eq!(k.recall(7), None);
    }

    #[test]
    fn remember_then_reload_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let k = KnownPeers::load(path_in(&dir));
        let p = peer("2001:db8::7", 5540, 5000, 300);
        assert!(k.remember(7, p));
        k.persist().expect("persist");
        let again = KnownPeers::load(path_in(&dir));
        assert_eq!(again.len(), 1);
        assert_eq!(again.recall(7), Some(p));
    }

    #[test]
    fn remembering_the_same_peer_is_not_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let k = KnownPeers::load(path_in(&dir));
        let p = peer("2001:db8::7", 5540, 5000, 300);
        assert!(k.remember(7, p));
        assert!(!k.remember(7, p));
        assert!(k.remember(7, KnownPeer { port: 5541, ..p }));
    }

    #[test]
    fn bad_lines_are_skipped_and_good_lines_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            path_in(&dir),
            "# comment\n\
             7 2001:db8::7 5540 5000 300\n\
             x y z\n\
             8 2001:db8::8 5540 5000\n\
             9 2001:db8::9 5540 99999999 0\n",
        )
        .unwrap();
        let k = KnownPeers::load(path_in(&dir));
        assert_eq!(k.len(), 2);
        assert_eq!(k.recall(7), Some(peer("2001:db8::7", 5540, 5000, 300)));
        assert_eq!(k.recall(8), None);
        // 手で書かれた極端な MRP 値は 1..=3_600_000 ms に丸める。
        assert_eq!(k.recall(9), Some(peer("2001:db8::9", 5540, 3_600_000, 1)));
    }

    #[test]
    fn persist_into_a_missing_directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let k = KnownPeers::load(dir.path().join("missing").join(KNOWN_PEERS_FILE));
        k.remember(7, peer("2001:db8::7", 5540, 5000, 300));
        assert!(k.persist().is_err());
    }

    #[test]
    fn link_local_gets_the_current_scope_others_none() {
        let SocketAddr::V6(ll) = peer("fe80::1", 5540, 300, 300).socket_addr(9) else {
            panic!("v6 expected");
        };
        assert_eq!(ll.scope_id(), 9);
        let SocketAddr::V6(g) = peer("2001:db8::1", 5540, 300, 300).socket_addr(9) else {
            panic!("v6 expected");
        };
        assert_eq!(g.scope_id(), 0);
        assert_eq!(g.port(), 5540);
    }

    #[test]
    fn from_established_keeps_mrp_and_rejects_ipv4() {
        let mrp = MrpConfig {
            initial_interval: Duration::from_millis(5000),
            active_interval: Duration::from_millis(300),
            ..MrpConfig::default()
        };
        let v6 = SocketAddr::V6(SocketAddrV6::new(
            "2001:db8::7".parse().unwrap(),
            5540,
            0,
            0,
        ));
        assert_eq!(
            KnownPeer::from_established(v6, &mrp),
            Some(peer("2001:db8::7", 5540, 5000, 300))
        );
        let v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 5540));
        assert_eq!(KnownPeer::from_established(v4, &mrp), None);

        let back = peer("2001:db8::7", 5540, 5000, 300).mrp_config();
        assert_eq!(back.initial_interval, Duration::from_millis(5000));
        assert_eq!(back.active_interval, Duration::from_millis(300));
        assert_eq!(back.max_retries, MrpConfig::default().max_retries);
    }
}
