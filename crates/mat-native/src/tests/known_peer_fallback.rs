//! spec `2026-11-23-matd-known-peer-fallback-design.md` の釘打ち: mDNS の答えが
//! 古い・無いときは覚えたアドレスでつながり、mDNS が正しいときは今と同じく
//! mDNS のアドレスでつながって覚え直す。

use crate::*;
use mat_controller::cert::MatterCert;
use mat_controller::im::{ATTR_ON_OFF, CLUSTER_ON_OFF};
use mat_controller::kvs::SelfIssueMaterials;
use mat_controller::test_support as case_ts;
use mat_controller::transport::UdpTransport;
use std::net::{Ipv6Addr, SocketAddr};
use std::time::Instant;

/// `delay` 待ってから、`answer` のポート（`[::1]`）か mDNS の時間切れを返す。
struct ScriptedResolver {
    delay: Duration,
    answer: Option<u16>,
}

#[async_trait]
impl Resolver for ScriptedResolver {
    async fn resolve(
        &self,
        _scope_id: u32,
        _cfid: [u8; 8],
        _node_id: u64,
        _timeout: Duration,
    ) -> Result<dnssd::ResolvedNode, dnssd::DnssdError> {
        tokio::time::sleep(self.delay).await;
        match self.answer {
            Some(port) => Ok(dnssd::ResolvedNode {
                port,
                addresses: vec![Ipv6Addr::LOCALHOST],
                session_idle_interval_ms: Some(50),
                session_active_interval_ms: Some(50),
            }),
            None => Err(dnssd::DnssdError::Timeout {
                instance: "test".into(),
            }),
        }
    }
}

fn answer_now(port: u16) -> ScriptedResolver {
    ScriptedResolver {
        delay: Duration::ZERO,
        answer: Some(port),
    }
}

struct Fixture {
    node: u64,
    creds: FabricCredentials,
    op_priv: [u8; 32],
}

fn fixture() -> Fixture {
    let noc = MatterCert::parse(case_ts::NODE01_NOC).expect("parse fixture NOC");
    let materials = SelfIssueMaterials {
        rcac: case_ts::ROOT01_CHIP.to_vec(),
        root_private_key: case_ts::ROOT01_PRIV.try_into().unwrap(),
        ipk_operational: case_ts::IPK,
        node_id: case_ts::INITIATOR_NODE_ID,
        fabric_id: noc.fabric_id().expect("fabric id"),
    };
    Fixture {
        node: noc.node_id().expect("node id"),
        creds: FabricCredentials::from_self_issued(materials).expect("creds"),
        op_priv: case_ts::NODE01_PRIV.try_into().unwrap(),
    }
}

/// ループバックに CASE 応答器を 1 つ立てる（CASE と on-off の読みに答える）。
async fn live_responder(f: &Fixture) -> (u16, tokio::task::JoinHandle<SocketAddr>) {
    let t = UdpTransport::bind_addr("[::1]:0".parse().unwrap())
        .await
        .unwrap();
    let port = t.local_addr().unwrap().port();
    let h = tokio::spawn(case_ts::responder_task(
        t,
        case_ts::INITIATOR_NODE_ID,
        f.node,
        case_ts::NODE01_NOC.to_vec(),
        case_ts::ICA01.to_vec(),
        f.op_priv,
        case_ts::ROOT01_CHIP.to_vec(),
    ));
    (port, h)
}

/// 何も答えないポート。返すソケットを持っている間は bind したままなので、
/// 送った Sigma1 は黙って捨てられる（MRP が尽きて失敗する）。
async fn dead_port() -> (u16, UdpTransport) {
    let t = UdpTransport::bind_addr("[::1]:0".parse().unwrap())
        .await
        .unwrap();
    (t.local_addr().unwrap().port(), t)
}

fn known_at(port: u16) -> KnownPeer {
    KnownPeer {
        addr: Ipv6Addr::LOCALHOST,
        port,
        idle_ms: 50,
        active_ms: 50,
    }
}

fn store(dir: &tempfile::TempDir) -> Arc<KnownPeers> {
    Arc::new(KnownPeers::load(dir.path().join(KNOWN_PEERS_FILE)))
}

fn test_cfg() -> NativeConfig {
    NativeConfig {
        store: std::path::PathBuf::from("/nonexistent"),
        iface: "lo".into(),
        thread_iface: None,
        group_egress: Default::default(),
        fabric_index: 1,
        issuer_index: 0,
    }
}

fn establisher(
    f: &Fixture,
    resolver: ScriptedResolver,
    known: Option<Arc<KnownPeers>>,
    grace: Duration,
) -> CaseEstablisher {
    CaseEstablisher {
        creds: std::sync::RwLock::new(Arc::new(f.creds.clone())),
        scope_id: 0,
        resolver: Arc::new(resolver),
        cfg: test_cfg(),
        known,
        known_grace: grace,
    }
}

fn sa(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

#[test]
fn mdns_candidates_appends_known_last_once() {
    let a = sa("[2001:db8::1]:5540");
    let k = sa("[2001:db8::2]:5540");
    assert_eq!(mdns_candidates(vec![a], k, false), vec![a, k]);
    assert_eq!(mdns_candidates(vec![k, a], k, false), vec![k, a]);
    assert_eq!(mdns_candidates(vec![], k, false), vec![k]);
}

#[test]
fn mdns_candidates_drops_known_once_its_path_started() {
    let a = sa("[2001:db8::1]:5540");
    let k = sa("[2001:db8::2]:5540");
    assert_eq!(mdns_candidates(vec![a, k], k, true), vec![a]);
    assert_eq!(mdns_candidates(vec![k], k, true), Vec::<SocketAddr>::new());
}

#[test]
fn known_race_error_prefers_mdns_kind_and_mentions_known() {
    let k = sa("[2001:db8::2]:5540");
    let e = known_race_error(
        PathErr::Failed(MatError::new(
            ErrorKind::Timeout,
            "native: mDNS resolve node 7: timeout",
        )),
        PathErr::Failed(MatError::new(
            ErrorKind::SessionFailed,
            "native: CASE failed",
        )),
        k,
    );
    assert_eq!(e.kind, ErrorKind::Timeout);
    assert!(
        e.detail.starts_with("native: mDNS resolve node 7: timeout"),
        "{}",
        e.detail
    );
    assert!(
        e.detail
            .contains("last-known address [2001:db8::2]:5540: native: CASE failed"),
        "{}",
        e.detail
    );
}

#[test]
fn known_race_error_uses_known_error_when_mdns_yielded() {
    let k = sa("[2001:db8::2]:5540");
    let e = known_race_error(
        PathErr::Yielded,
        PathErr::Failed(MatError::new(ErrorKind::SessionFailed, "known failed")),
        k,
    );
    assert_eq!(
        (e.kind, e.detail.as_str()),
        (ErrorKind::SessionFailed, "known failed")
    );
    let e = known_race_error(
        PathErr::Failed(MatError::new(ErrorKind::Unreachable, "mdns failed")),
        PathErr::Yielded,
        k,
    );
    assert_eq!(
        (e.kind, e.detail.as_str()),
        (ErrorKind::Unreachable, "mdns failed")
    );
}

#[tokio::test]
async fn stale_mdns_answer_falls_back_to_known_peer() {
    let f = fixture();
    let (live, responder) = live_responder(&f).await;
    let (dead, _dead_guard) = dead_port().await;
    let dir = tempfile::tempdir().unwrap();
    let known = store(&dir);
    known.remember(f.node, known_at(live));

    let est = establisher(&f, answer_now(dead), Some(known.clone()), KNOWN_PEER_GRACE);
    let mut conn = est
        .establish(f.node)
        .await
        .expect("establish via known peer");
    assert_eq!(
        conn.read_json(1, CLUSTER_ON_OFF, ATTR_ON_OFF)
            .await
            .expect("read"),
        serde_json::json!(false)
    );
    assert_eq!(known.recall(f.node), Some(known_at(live)));
    responder.abort();
}

#[tokio::test]
async fn missing_mdns_answer_uses_known_peer_after_grace() {
    let f = fixture();
    let (live, responder) = live_responder(&f).await;
    let dir = tempfile::tempdir().unwrap();
    let known = store(&dir);
    known.remember(f.node, known_at(live));

    let silent = ScriptedResolver {
        delay: Duration::from_secs(60),
        answer: None,
    };
    let est = establisher(&f, silent, Some(known), Duration::from_millis(100));
    let t0 = Instant::now();
    tokio::time::timeout(Duration::from_secs(5), est.establish(f.node))
        .await
        .expect("must not wait for the resolver")
        .expect("establish via known peer");
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    responder.abort();
}

#[tokio::test]
async fn mdns_answer_wins_and_replaces_a_dead_known_peer() {
    let f = fixture();
    let (live, responder) = live_responder(&f).await;
    let (dead, _dead_guard) = dead_port().await;
    let dir = tempfile::tempdir().unwrap();
    let known = store(&dir);
    known.remember(f.node, known_at(dead));

    let est = establisher(&f, answer_now(live), Some(known.clone()), KNOWN_PEER_GRACE);
    est.establish(f.node).await.expect("establish via mDNS");
    assert_eq!(known.recall(f.node), Some(known_at(live)));

    // 書き出しは spawn_blocking なので、少し待ってファイルを見る。
    let path = dir.path().join(KNOWN_PEERS_FILE);
    let line = format!("{} ::1 {live} 50 50", f.node);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        if text.lines().any(|l| l == line) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "file never got {line:?}: {text:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    responder.abort();
}

#[tokio::test]
async fn both_paths_failing_keeps_the_mdns_error_kind() {
    let f = fixture();
    let (dead, _dead_guard) = dead_port().await;
    let dir = tempfile::tempdir().unwrap();
    let known = store(&dir);
    known.remember(f.node, known_at(dead));

    let failing = ScriptedResolver {
        delay: Duration::ZERO,
        answer: None,
    };
    let est = establisher(&f, failing, Some(known.clone()), KNOWN_PEER_GRACE);
    let err = match est.establish(f.node).await {
        Err(e) => e,
        Ok(_) => panic!("nothing answers, so establish must fail"),
    };
    assert_eq!(err.kind, ErrorKind::Timeout, "detail={}", err.detail);
    assert!(err.detail.contains("last-known address"), "{}", err.detail);
    assert_eq!(
        known.recall(f.node),
        Some(known_at(dead)),
        "a failure keeps the entry"
    );
}

#[tokio::test]
async fn first_success_is_remembered() {
    let f = fixture();
    let (live, responder) = live_responder(&f).await;
    let dir = tempfile::tempdir().unwrap();
    let known = store(&dir);

    let est = establisher(&f, answer_now(live), Some(known.clone()), KNOWN_PEER_GRACE);
    est.establish(f.node).await.expect("establish via mDNS");
    assert_eq!(known.recall(f.node), Some(known_at(live)));
    responder.abort();
}

#[tokio::test]
async fn case_establisher_passes_the_memory_through() {
    let f = fixture();
    let (live, responder) = live_responder(&f).await;
    let dir = tempfile::tempdir().unwrap();
    let known = store(&dir);

    let est = case_establisher(
        &test_cfg(),
        f.creds.clone(),
        Arc::new(answer_now(live)),
        Some(known.clone()),
        0,
    );
    est.establish(f.node).await.expect("establish via mDNS");
    assert_eq!(known.recall(f.node), Some(known_at(live)));
    responder.abort();
}
