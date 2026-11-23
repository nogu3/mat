//! `matd` — Matter の常駐レイヤ（Phase 4、M8c-3 で native 一本化）。
//!
//! 埋め込みの native Matter コントローラ（`mat-controller`/`mat-native`）で
//! 温かい CASE セッションを保持したまま unix socket で read/invoke 等を中継する。
//! 各呼び出しが mDNS 解決 + CASE ハンドシェイクを払う one-shot の `mat` に対し、
//! ハンドシェイクを省いて高速化する（ssh `ControlMaster`/`ControlPersist`
//! モデル）。Matter 専用。設計は ARCHITECTURE.md を参照。
//!
//! M8c-3: chip-tool 経路を完全撤去した。native backend の構築に失敗しても
//! （KVS 資材が読めない等）matd は起動を続け、以後のリクエストへ構築エラーを
//! per-op で返す（[`matd::server::NativeState::Unavailable`]）——
//! `mat fabric init` で資材を用意すれば再起動で解消できる。
//!
//! `mat` 本体の設計ルール 4（常駐・セッションキャッシュ禁止）は `mat` に効き続ける。
//! `matd` は別バイナリ・別レイヤなので常駐してよい。

use std::path::Path;
use std::path::PathBuf;

use clap::Parser;
use serde_json::Value;

use mat_core::error::{ErrorKind, MatError};
use mat_core::store::Store;

use matd::server;

/// matd — warm CASE sessions for Matter over a local unix socket.
#[derive(Parser, Debug)]
#[command(name = "matd", version)]
struct Cli {
    /// 認証情報ストア（KVS）。未指定なら MAT_STORE / XDG_CONFIG_HOME / ~/.config/mat。
    #[arg(long)]
    store: Option<PathBuf>,

    /// 上流 unix socket のパス。未指定なら $XDG_RUNTIME_DIR/matd/matd.sock
    /// （dir は 0700 で自動作成）。XDG 不在なら既定は無く、指定必須（共有 /tmp
    /// への fallback は偽 socket を先置きされうるので廃止）。serve / admin op 共通。
    /// socket は bind 直後に 0600 にする（権限が唯一のアクセス制御）。
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    /// native warm session に使う Thread mesh の iface 名。未指定なら自動検出
    /// （M8c-3 native 既定化。曖昧なら起動拒否）。
    #[arg(long, env = "MAT_MATD_IFACE")]
    iface: Option<String>,

    /// groupcast を追加送出する Thread TUN の iface 名（例: wpan0）。未設定なら
    /// `wpan*` がちょうど 1 本あるとき自動採用。明示指定の解決失敗は以後の
    /// 全 op がエラーになる（matd status で確認可。起動そのものは拒否しない）。
    #[arg(long, env = "MAT_MATD_THREAD_IFACE")]
    thread_iface: Option<String>,

    /// groupcast をどの egress に出すか。`all`（既定）= 運用 iface と Thread TUN の
    /// 両方。`thread` = Thread TUN が張れている間は運用 iface（LAN）に出さない
    /// （LAN 側の 1 発も Border Router が Thread へ中継するため、両方に出すと
    /// mesh には 2 回注入される。group に Wi-Fi の Matter 機器が無い構成向け）。
    /// Thread TUN が無いときは warn の上 LAN に出す。
    #[arg(long, env = "MAT_MATD_GROUP_EGRESS", value_enum, default_value_t)]
    group_egress: GroupEgressArg,

    /// KVS fabric テーブルの index（本番機で 2、検証機で 1 のような使い分け）。
    #[arg(long, env = "MAT_MATD_FABRIC_INDEX", default_value_t = 1)]
    fabric_index: u8,

    /// CA issuer index。
    #[arg(long, env = "MAT_MATD_ISSUER_INDEX", default_value_t = 0)]
    issuer_index: u8,

    #[command(subcommand)]
    command: Option<Command>,
}

/// matd のサブコマンド。無指定は serve（従来どおり）。
#[derive(clap::Subcommand, Debug)]
enum Command {
    /// 稼働中の matd を停止する（socket 経由で graceful shutdown）。
    Stop,
    /// 稼働中 matd の購読とデーモンの現況を JSON で返す（socket 経由）。
    Status,
    /// 稼働中 matd に KVS の資格情報（IPK）を読み直させる（socket 経由、
    /// `mat fabric rotate-ipk` の後に。warm session と購読はそのまま）。
    Reload,
}

fn main() -> std::process::ExitCode {
    // `matd status | jq` のようにパイプ先が先に閉じても EPIPE panic しない
    // （常駐 serve は stdout に書かないので影響しない）。
    mat_core::log::reset_sigpipe();
    // レベルは mat 本体と同じく `MAT_LOG`（無ければ `RUST_LOG`）、既定は info
    // （常駐デーモンなので状態遷移は既定で残す）。デーモンなので ANSI は常に
    // 無効 — tracing-subscriber は tty 判定をせず、既定では journald に
    // `^[[3mnode_id^[[0m^[[2m=^[[0m42` を書いて `grep node_id=42` が空振りする。
    mat_core::log::init_stderr("info", false);

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            return MatError::new(
                ErrorKind::Other,
                format!("failed to start tokio runtime: {e}"),
            )
            .emit_exit();
        }
    };

    match runtime.block_on(run(Cli::parse())) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => e.emit_exit(),
    }
}

async fn run(cli: Cli) -> Result<(), MatError> {
    match cli.command {
        Some(Command::Stop) => admin_op(cli.socket, "shutdown").await,
        Some(Command::Status) => admin_op(cli.socket, "status").await,
        Some(Command::Reload) => admin_op(cli.socket, "reload").await,
        None => serve_daemon(cli).await,
    }
}

/// serve: 単一インスタンスロックを取ってから native backend を構築し、socket を bind する。
async fn serve_daemon(cli: Cli) -> Result<(), MatError> {
    // 既定パス（$XDG_RUNTIME_DIR/matd/matd.sock）のときだけ親 dir を 0700 で
    // 用意する。明示 --socket の親不在は従来どおり bind エラーに任せる。
    // lock ファイル（<socket>.lock）も同 dir なので acquire より前に作る。
    // XDG 不在で --socket も無ければ、iface 選択等より前にここで止まる。
    let socket = match cli.socket.clone() {
        Some(p) => p,
        None => {
            let p = default_socket_or_err()?;
            mat_core::socket::ensure_socket_dir(&p).map_err(|e| {
                MatError::new(
                    ErrorKind::Other,
                    format!("failed to create socket dir for {}: {e}", p.display()),
                )
            })?;
            p
        }
    };

    // 二重起動ガード。socket bind より前に取る。_lock はプロセス生存中保持する
    // （Drop でロック解放）。
    let _lock = matd::lock::acquire(&socket)?;

    let store_path = Store::locate(cli.store);
    // M8c-3: KVS 不在でも matd は起動する（後から `mat fabric init` できるよう、
    // per-op store_missing で応答する — 下の native 構築失敗の扱いを参照）。
    // ここで早期 exit 10 にはしない。

    // native warm session バックエンド。iface は env / --iface、未設定なら自動
    // 検出（M8c-3 native 既定化）。自動検出の候補 0 / 複数は起動拒否 —
    // 全 op が死ぬ設定不備なので per-op エラーではなく fail-fast にする
    // （本番機の systemd unit は env 設定済みで影響なし）。
    let iface =
        mat_native::iface_select::select_iface(cli.iface.as_deref(), "matd native default")?;

    // groupcast の Thread TUN 追加送出先: 明示指定を優先、未設定なら wpan* を
    // 自動検出（失敗は None のまま — LAN 単独送出。mat 本体 main.rs と同じ流儀）。
    let thread_iface = mat_native::iface_select::select_thread_iface(
        cli.thread_iface.as_deref(),
        "matd groupcast egress",
    );

    // native 構築失敗（KVS 資材が読めない等）は致命にしない。matd は起動を続け、
    // 以後の全リクエストへこの構築エラーをそのまま返す（M8c-3: chip-tool
    // フォールバックが撤去されたため、per-op ハードエラーで運転する）。thread_iface
    // 明示指定の解決失敗（Engine::build がハードエラーを返す、Task 3）もこの
    // 既存の分岐に合流する — 追加コードは不要（Step 2 確認事項、詳細は下記）。
    let cfg = matd::native::NativeConfig {
        store: store_path.clone(),
        iface: iface.clone(),
        thread_iface: thread_iface.clone(),
        group_egress: cli.group_egress.to_native(),
        fabric_index: cli.fabric_index,
        issuer_index: cli.issuer_index,
    };
    // 常駐 mDNS キャッシュ（周期アナウンス依存の弱リンク Thread ノードの
    // establish を確実化）。bind 失敗時は OneShotResolver に degrade。
    let resolver: std::sync::Arc<dyn mat_native::Resolver> =
        match mat_controller::dnssd::iface_index(&cfg.iface) {
            Ok(scope_id) => match mat_controller::dnssd::spawn_operational_cache(scope_id) {
                Ok(cache) => {
                    tracing::info!("matd: resident mDNS operational cache enabled");
                    std::sync::Arc::new(mat_native::CachingResolver::new(cache))
                }
                Err(e) => {
                    tracing::warn!(error = %e, "matd: mDNS cache bind failed; using one-shot resolver");
                    std::sync::Arc::new(mat_native::OneShotResolver)
                }
            },
            Err(e) => {
                tracing::warn!(error = %e, "matd: iface index unresolved; using one-shot resolver");
                std::sync::Arc::new(mat_native::OneShotResolver)
            }
        };

    // 最後に CASE が通ったアドレスの記憶（spec 2026-11-23-matd-known-peer-fallback）。
    // 無ければ空で始める。mDNS の答えが古い・無いノードは、このアドレスでも張る。
    let known = std::sync::Arc::new(mat_native::KnownPeers::load(
        store_path.join(mat_native::KNOWN_PEERS_FILE),
    ));
    tracing::info!(
        nodes = known.len(),
        "matd: last-known peer addresses loaded"
    );
    let native = match matd::native::NativeBackend::build_with_resolver(&cfg, resolver, Some(known))
        .await
    {
        Ok(b) => {
            tracing::info!(%iface, thread_iface = ?thread_iface, group_egress = ?cli.group_egress, fabric_index = cli.fabric_index, "native backend enabled");
            server::NativeState::Ready(Box::new(b))
        }
        Err(e) => {
            // mat 側の直経路（native_direct::with_engine）と同じ写像。
            let e = e.with_fabric_init_hint();
            tracing::warn!(
                error = %e.detail,
                "native backend build failed; matd will start but every op will \
                 error until this is resolved (e.g. `mat fabric init`)"
            );
            server::NativeState::Unavailable(e)
        }
    };

    let native = std::sync::Arc::new(native);
    // listen へのイベント配信路。購読 → broadcast → listen 接続（spec ②）。
    // 初期 receiver は即 drop する（status の listen_clients を 1 過大にしない
    // — 受信者ゼロの send エラーは購読側で正常扱い済み）。
    let (events_tx, initial_rx) = tokio::sync::broadcast::channel(1024);
    drop(initial_rx);
    // 常駐購読のクラスタ絞り込み（subscriptions.toml、無し = full wildcard）。
    // 設定不備は fail-fast: 黙って wildcard に落ちると弱リンク対策が無効化
    // されたことに気づけない（ambiguous iface autodetect と同じ規律）。
    let sub_config = matd::subscribe_config::load(&store_path)?;
    // 属性の絞り込み（`clusters`）とイベント範囲（`events`）は独立。ファイルが
    // 無ければ属性 = full wildcard、イベント = 全クラスタ urgent（spec §6.2）。
    let (sub_clusters, event_scope) = match sub_config {
        Some(c) => (c.clusters, c.events),
        None => (None, matd::subscribe_config::EventScope::Wildcard),
    };
    if let Some(c) = &sub_clusters {
        tracing::info!(
            clusters = c.len(),
            "subscriptions.toml loaded; narrowing resident subscribe paths"
        );
    }
    tracing::info!(
        event_scope = match &event_scope {
            matd::subscribe_config::EventScope::Wildcard => "wildcard".to_string(),
            matd::subscribe_config::EventScope::Clusters(ids) => format!("{} clusters", ids.len()),
            matd::subscribe_config::EventScope::Off => "off".to_string(),
        },
        "resident subscribe event scope"
    );
    // op 相関ヘルス表: server（note_op）と購読 pump（判定）の共有。
    let sub_health = std::sync::Arc::new(matd::subscription::SubHealth::new(sub_clusters.clone()));
    // 常駐購読は native が使えるときだけ張る（Unavailable なら listen は
    // ack だけ返り、イベントは流れない — `mat fabric init` 後の再起動で解消）。
    // supervisor は 60s 周期で台帳を再読し、稼働中に commission された
    // ノードにも購読を張る（監査#4）。
    let _sub_handle = matd::subscription::spawn_subscription_manager(
        std::sync::Arc::clone(&native),
        store_path.clone(),
        events_tx.clone(),
        sub_clusters,
        event_scope,
        std::sync::Arc::clone(&sub_health),
    );

    // 内部トリガ（Issue #20 経路2）: native が新規 CASE セッションを確立する
    // たび（cold establish / resend-establish）に SubHealth へ即時張り直しを
    // 合図する。native.rs は subscription.rs を知らない汎用コールバックなので、
    // 注入は組み立てが揃うここ（sub_health 構築後・server::serve より前）で行う。
    if let server::NativeState::Ready(b) = native.as_ref() {
        let sub_health_for_hint = std::sync::Arc::clone(&sub_health);
        b.set_on_new_session(Box::new(move |n| sub_health_for_hint.note_touched(n)));
    }

    let daemon = std::sync::Arc::new(server::DaemonInfo {
        version: env!("CARGO_PKG_VERSION"),
        started: std::time::Instant::now(),
        iface: iface.clone(),
        fabric_index: cli.fabric_index,
        reloads: server::ReloadStats::default(),
    });
    server::serve(&socket, store_path, native, events_tx, sub_health, daemon)
        .await
        .map_err(|e| MatError::new(ErrorKind::Other, format!("socket server failed: {e}")))
}

/// `--socket` 省略時の既定 socket。`XDG_RUNTIME_DIR` が無い（空・相対を含む）
/// ときは既定を持たないので、直し方を言う `other`（exit 1）で止める。
fn default_socket_or_err() -> Result<PathBuf, MatError> {
    mat_core::socket::default_socket_path().ok_or_else(|| {
        MatError::new(
            ErrorKind::Other,
            "no default matd socket path: XDG_RUNTIME_DIR is not set (or not an absolute path); \
             pass --socket <PATH> (in a directory only you can write to) or set XDG_RUNTIME_DIR",
        )
    })
}

/// stop / status / reload: 稼働中 matd の socket へ admin op を 1 行送り、応答 JSON を
/// stdout へ出す。居なければ「not running」で exit 1。matd がエラー応答を返した
/// ときは stdout に出さず、その kind の exit code で終わる（`reload` は identity
/// 不一致・store_missing・native Unavailable で実際にエラーを返す op）。
async fn admin_op(socket: Option<PathBuf>, op: &str) -> Result<(), MatError> {
    let socket = match socket {
        Some(p) => p,
        None => default_socket_or_err()?,
    };
    let resp = send_admin_op(&socket, op).await?;
    // 成功応答だけが stdout（純粋 JSON）。
    println!("{}", admin_response_to_result(resp)?);
    Ok(())
}

/// admin op の応答 JSON を CLI の結果へ写す。`{"error":{"kind","detail"}}` は
/// `MatError` にして返し（stdout ではなく stderr + kind の exit code へ回す）、
/// それ以外はそのまま通す。`mat` 側の [`matd_client::emit_response`] と同じ規律
/// （未知 kind は warn して `other` = exit 1）。
fn admin_response_to_result(resp: Value) -> Result<Value, MatError> {
    let Some(err) = resp.get("error") else {
        return Ok(resp);
    };
    let kind = ErrorKind::from_wire(err.get("kind"));
    let detail = err
        .get("detail")
        .and_then(|d| d.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("matd returned an error without a detail: {resp}"));
    Err(MatError::new(kind, detail))
}

/// socket に `{"op":"<op>"}` を送り応答 1 行を読む。接続不能は「not running」
/// （応答なし拒否 = stale socket はどの op でも掃除してよい）。
async fn send_admin_op(socket: &Path, op: &str) -> Result<Value, MatError> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    let stream = UnixStream::connect(socket).await.map_err(|e| {
        // 応答なしで拒否 = stale socket が残っているだけのことがある。掃除する。
        if e.kind() == std::io::ErrorKind::ConnectionRefused {
            let _ = std::fs::remove_file(socket);
        }
        MatError::new(
            ErrorKind::Other,
            format!("matd not running at {} ({e})", socket.display()),
        )
    })?;

    let (read_half, mut write_half) = stream.into_split();
    let mut line = serde_json::to_vec(&serde_json::json!({ "op": op }))
        .map_err(|e| MatError::new(ErrorKind::Other, format!("failed to encode {op}: {e}")))?;
    line.push(b'\n');
    write_half
        .write_all(&line)
        .await
        .map_err(|e| MatError::new(ErrorKind::Other, format!("failed to send {op}: {e}")))?;

    let mut lines = BufReader::new(read_half).lines();
    let line = lines
        .next_line()
        .await
        .map_err(|e| MatError::new(ErrorKind::Other, format!("failed to read response: {e}")))?
        .ok_or_else(|| {
            MatError::new(
                ErrorKind::Other,
                "matd closed the connection without responding".to_string(),
            )
        })?;
    serde_json::from_str(&line)
        .map_err(|e| MatError::parse_error(format!("matd response was not JSON: {e}; body={line}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 成功応答はそのまま素通し（stdout に出る JSON）。
    #[test]
    fn admin_response_success_passes_through() {
        let resp = json!({"reloaded": true, "ipk": "changed", "reload_count": 1});
        let out = admin_response_to_result(resp.clone()).expect("success body");
        assert_eq!(out, resp);
    }

    /// `{"error":{...}}` は Err に写す（main が stderr + kind の exit code へ回す）。
    #[test]
    fn admin_response_error_maps_to_mat_error_with_kind() {
        let resp = json!({"error": {"kind": "store_missing", "detail": "no KVS materials"}});
        let err = admin_response_to_result(resp).expect_err("error body");
        assert_eq!(err.kind, ErrorKind::StoreMissing);
        assert_eq!(err.detail, "no KVS materials");
        assert_eq!(err.kind.exit_code(), 10);
    }

    /// 未知の kind（新しい matd / 壊れた応答）は other = exit 1 へ倒す。
    #[test]
    fn admin_response_unknown_kind_falls_back_to_other() {
        let resp = json!({"error": {"kind": "not_a_kind_we_know", "detail": "??"}});
        let err = admin_response_to_result(resp).expect_err("error body");
        assert_eq!(err.kind, ErrorKind::Other);
        assert_eq!(err.detail, "??");
        assert_eq!(err.kind.exit_code(), 1);
    }

    /// detail 欠落でも panic せず、何が起きたか分かる detail を作る。
    #[test]
    fn admin_response_error_without_detail_is_still_an_error() {
        let resp = json!({"error": {"kind": "other"}});
        let err = admin_response_to_result(resp).expect_err("error body");
        assert_eq!(err.kind, ErrorKind::Other);
        assert!(!err.detail.is_empty(), "detail should never be empty");
    }
}

/// `--group-egress` の受け口（`mat-native` は clap に依存しない）。
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
enum GroupEgressArg {
    #[default]
    All,
    Thread,
}

impl GroupEgressArg {
    fn to_native(self) -> mat_native::GroupEgressPolicy {
        match self {
            GroupEgressArg::All => mat_native::GroupEgressPolicy::All,
            GroupEgressArg::Thread => mat_native::GroupEgressPolicy::ThreadOnly,
        }
    }
}
