use aes::Aes128;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use cbc::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::time::{Duration, Instant, sleep};
use velox_dm::manager::DownloadManager;
use velox_dm::models::{
    AddDownloadRequest, DownloadKind, DownloadStatus, GrabRequest, RefreshUrlRequest,
    SiteCredential,
};
use velox_dm::server::build_router;

type Aes128CbcEnc = cbc::Encryptor<Aes128>;

#[derive(Clone)]
struct MockOriginState {
    payload: Arc<Vec<u8>>,
    throttle_first_range: Arc<AtomicBool>,
    etag: Arc<tokio::sync::RwLock<String>>,
}

async fn start_mock_origin(state: MockOriginState) -> String {
    let app = Router::new()
        .route("/blob.bin", get(serve_blob).head(head_blob))
        .route("/blob_fresh.bin", get(serve_blob).head(head_blob))
        .route("/protected.bin", get(serve_digest_protected).head(serve_digest_protected))
        .route("/index.m3u8", get(serve_m3u8))
        .route("/media.ts", get(serve_encrypted_ts))
        .route("/key.bin", get(serve_key))
        .route("/manifest.mpd", get(serve_mpd))
        .route("/init-720.mp4", get(serve_dash_chunk))
        .route("/chunk-720-1.m4s", get(serve_dash_chunk))
        .route("/chunk-720-2.m4s", get(serve_dash_chunk))
        .route("/gallery.html", get(serve_gallery))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://127.0.0.1:{}", addr.port())
}

async fn serve_digest_protected(
    State(st): State<MockOriginState>,
    req_hdrs: HeaderMap,
) -> Response {
    let auth = req_hdrs
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !auth.starts_with("Digest ") || !auth.contains("username=\"alice\"") || !auth.contains("realm=\"velox\"") {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(
                header::WWW_AUTHENTICATE,
                "Digest realm=\"velox\", qop=\"auth\", nonce=\"abc123def456\", opaque=\"op123\"",
            )
            .body(Body::empty())
            .unwrap();
    }
    serve_blob(State(st), req_hdrs).await
}

async fn head_blob(State(st): State<MockOriginState>) -> Response {
    let etag = st.etag.read().await.clone();
    (
        [
            (header::CONTENT_LENGTH, st.payload.len().to_string()),
            (header::ACCEPT_RANGES, "bytes".to_string()),
            (header::ETAG, etag),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"fixture_payload.bin\"".to_string(),
            ),
        ],
        "",
    )
        .into_response()
}

async fn serve_blob(State(st): State<MockOriginState>, req_hdrs: HeaderMap) -> Response {
    let cur_etag = st.etag.read().await.clone();

    if let Some(if_range) = req_hdrs.get(header::IF_RANGE).and_then(|v| v.to_str().ok()) {
        if if_range != cur_etag {
            return (
                StatusCode::OK,
                [(header::ETAG, cur_etag)],
                st.payload.as_ref().clone(),
            )
                .into_response();
        }
    }

    if let Some(range_val) = req_hdrs.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some(spec) = range_val.strip_prefix("bytes=") {
            let (s_raw, e_raw) = spec.split_once('-').unwrap_or((spec, ""));
            let start: usize = s_raw.parse().unwrap_or(0);
            let total = st.payload.len();
            let end = if e_raw.is_empty() {
                total.saturating_sub(1)
            } else {
                e_raw.parse::<usize>().unwrap_or(total - 1).min(total - 1)
            };
            let slice = st.payload[start..=end].to_vec();
            let content_range = format!("bytes {}-{}/{}", start, end, total);

            if start == 0 && end > 0 && st.throttle_first_range.load(Ordering::Relaxed) {
                let slow_stream =
                    futures_util::stream::unfold((slice, 0usize), |(buf, pos)| async move {
                        if pos >= buf.len() {
                            return None;
                        }
                        sleep(Duration::from_millis(12)).await;
                        let next = (pos + 4096).min(buf.len());
                        Some((
                            Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::copy_from_slice(
                                &buf[pos..next],
                            )),
                            (buf, next),
                        ))
                    });
                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, content_range)
                    .header(header::CONTENT_LENGTH, (end - start + 1).to_string())
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::ETAG, cur_etag)
                    .header(
                        header::CONTENT_DISPOSITION,
                        HeaderValue::from_static("attachment; filename=\"fixture_payload.bin\""),
                    )
                    .body(Body::from_stream(slow_stream))
                    .unwrap();
            }

            return Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, content_range)
                .header(header::CONTENT_LENGTH, slice.len().to_string())
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::ETAG, cur_etag)
                .header(
                    header::CONTENT_DISPOSITION,
                    HeaderValue::from_static("attachment; filename=\"fixture_payload.bin\""),
                )
                .body(Body::from(slice))
                .unwrap();
        }
    }

    (StatusCode::OK, st.payload.as_ref().clone()).into_response()
}

async fn start_mock_ftp(payload: Arc<Vec<u8>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let data = payload.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let _ = w.write_all(b"220 Velox Mock FTP Ready\r\n").await;
                let mut data_listener: Option<TcpListener> = None;
                let mut rest_offset = 0usize;

                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let cmd = line.trim();
                    if cmd.starts_with("USER ") {
                        let _ = w.write_all(b"331 Password required\r\n").await;
                    } else if cmd.starts_with("PASS ") {
                        let _ = w.write_all(b"230 Logged in\r\n").await;
                    } else if cmd.starts_with("TYPE ") {
                        let _ = w.write_all(b"200 Binary mode\r\n").await;
                    } else if cmd.starts_with("SIZE ") {
                        let _ = w
                            .write_all(format!("213 {}\r\n", data.len()).as_bytes())
                            .await;
                    } else if cmd == "PASV" {
                        let dl = TcpListener::bind("127.0.0.1:0").await.unwrap();
                        let dp = dl.local_addr().unwrap().port();
                        data_listener = Some(dl);
                        let _ = w
                            .write_all(
                                format!(
                                    "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                                    dp >> 8,
                                    dp & 0xFF
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if let Some(off) = cmd.strip_prefix("REST ") {
                        rest_offset = off.trim().parse().unwrap_or(0);
                        let _ = w.write_all(b"350 Restarting\r\n").await;
                    } else if cmd.starts_with("RETR ") {
                        let _ = w.write_all(b"150 Opening data connection\r\n").await;
                        if let Some(dl) = data_listener.take() {
                            if let Ok((mut ds, _)) = dl.accept().await {
                                let _ = ds.write_all(&data[rest_offset.min(data.len())..]).await;
                                let _ = ds.shutdown().await;
                            }
                        }
                        let _ = w.write_all(b"226 Transfer complete\r\n").await;
                    } else if cmd == "QUIT" {
                        let _ = w.write_all(b"221 Bye\r\n").await;
                        break;
                    } else {
                        let _ = w.write_all(b"200 OK\r\n").await;
                    }
                    line.clear();
                }
            });
        }
    });

    port
}

async fn serve_key() -> Vec<u8> {
    b"0123456789ABCDEF".to_vec()
}

async fn serve_m3u8() -> String {
    r#"#EXTM3U
#EXT-X-VERSION:4
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-KEY:METHOD=AES-128,URI="/key.bin"
#EXTINF:4.0,
#EXT-X-BYTERANGE:32@0
/media.ts
#EXTINF:4.0,
#EXT-X-BYTERANGE:32@32
/media.ts
#EXT-X-ENDLIST"#
        .to_string()
}

async fn serve_encrypted_ts(req_hdrs: HeaderMap) -> Vec<u8> {
    let key = b"0123456789ABCDEF";
    let seg0_plain = vec![b'A'; 16];
    let seg1_plain = vec![b'B'; 16];

    let mut iv0_bytes = [0u8; 16];
    iv0_bytes[8..16].copy_from_slice(&0u64.to_be_bytes());
    let mut iv1_bytes = [0u8; 16];
    iv1_bytes[8..16].copy_from_slice(&1u64.to_be_bytes());

    let mut enc0 = vec![0u8; 32];
    enc0[..16].copy_from_slice(&seg0_plain);
    let ct0 = Aes128CbcEnc::new(key.into(), &iv0_bytes.into())
        .encrypt_padded_mut::<Pkcs7>(&mut enc0, 16)
        .unwrap()
        .to_vec();

    let mut enc1 = vec![0u8; 32];
    enc1[..16].copy_from_slice(&seg1_plain);
    let ct1 = Aes128CbcEnc::new(key.into(), &iv1_bytes.into())
        .encrypt_padded_mut::<Pkcs7>(&mut enc1, 16)
        .unwrap()
        .to_vec();

    let mut combined = Vec::with_capacity(64);
    combined.extend_from_slice(&ct0);
    combined.extend_from_slice(&ct1);

    if let Some(range_val) = req_hdrs.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some(spec) = range_val.strip_prefix("bytes=") {
            let (s_raw, e_raw) = spec.split_once('-').unwrap_or((spec, ""));
            let s: usize = s_raw.parse().unwrap_or(0);
            let e: usize = e_raw.parse().unwrap_or(combined.len() - 1);
            return combined[s..=e].to_vec();
        }
    }
    combined
}

async fn serve_mpd() -> String {
    r#"<?xml version="1.0"?>
<MPD>
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="720" bandwidth="2500000" width="1280" height="720">
        <SegmentTemplate initialization="/init-$RepresentationID$.mp4" media="/chunk-$RepresentationID$-$Number$.m4s" startNumber="1">
          <SegmentTimeline>
            <S t="0" d="1000" r="1"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#
        .to_string()
}

async fn serve_dash_chunk() -> Vec<u8> {
    b"DASH_ATOM_PAYLOAD_".to_vec()
}

async fn serve_gallery() -> Html<&'static str> {
    Html(
        r#"<html><body>
        <a href="/files/archive.zip">Zip</a>
        <video src="/videos/trailer.mp4"></video>
        <script>const url = "https://cdn.example.com/live/master.m3u8";</script>
        </body></html>"#,
    )
}

async fn wait_until_terminal(mgr: &DownloadManager, id: &str) -> velox_dm::models::DownloadTask {
    for _ in 0..200 {
        if let Some(t) = mgr.get_task(id).await {
            if matches!(t.status, DownloadStatus::Completed | DownloadStatus::Failed) {
                return t;
            }
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for download {}", id);
}

#[tokio::test]
async fn direct_multi_segment_with_dynamic_work_stealing_and_multi_hashes() {
    let payload: Vec<u8> = (0..(1536 * 1024)).map(|i| (i % 251) as u8).collect();
    let expected_hash = hex::encode(Sha256::digest(&payload));

    let origin = start_mock_origin(MockOriginState {
        payload: Arc::new(payload.clone()),
        throttle_first_range: Arc::new(AtomicBool::new(true)),
        etag: Arc::new(tokio::sync::RwLock::new("\"v1\"".to_string())),
    })
    .await;

    let temp_dir = std::env::temp_dir().join(format!("velox_e2e_{}", uuid::Uuid::new_v4()));
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();

    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = temp_dir.join("out");
    settings.min_split_size_bytes = 64 * 1024;
    mgr.update_settings(settings).await.unwrap();

    let task = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/blob.bin", origin),
            max_connections: Some(4),
            expected_sha256: Some(expected_hash.clone()),
            ..Default::default()
        })
        .await
        .unwrap();

    let finished = wait_until_terminal(&mgr, &task.id).await;
    assert_eq!(finished.status, DownloadStatus::Completed, "err={:?}", finished.error);
    assert_eq!(finished.filename, "fixture_payload.bin");
    assert_eq!(finished.checksum_verified, Some(true));
    assert_eq!(finished.actual_sha256.as_deref(), Some(expected_hash.as_str()));
    assert!(finished.actual_md5.is_some());
    assert!(finished.actual_crc32.is_some());
    assert!(finished.work_steals > 0, "expected work-steals > 0");
    assert_eq!(std::fs::read(finished.target_path()).unwrap(), payload);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn pause_resume_if_range_and_refresh_expired_url() {
    let payload: Vec<u8> = (0..(800 * 1024)).map(|i| ((i * 7) % 256) as u8).collect();
    let expected_hash = hex::encode(Sha256::digest(&payload));
    let etag = Arc::new(tokio::sync::RwLock::new("\"v1\"".to_string()));
    let throttle = Arc::new(AtomicBool::new(true));

    let origin = start_mock_origin(MockOriginState {
        payload: Arc::new(payload.clone()),
        throttle_first_range: throttle.clone(),
        etag: etag.clone(),
    })
    .await;

    let temp_dir = std::env::temp_dir().join(format!("velox_resume_{}", uuid::Uuid::new_v4()));
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = temp_dir.join("out");
    settings.min_split_size_bytes = 64 * 1024;
    mgr.update_settings(settings).await.unwrap();

    let task = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/blob.bin", origin),
            max_connections: Some(1),
            expected_sha256: Some(expected_hash.clone()),
            ..Default::default()
        })
        .await
        .unwrap();

    // Wait deterministically until initial bytes are durably recorded before pausing.
    for _ in 0..80 {
        if mgr
            .get_task(&task.id)
            .await
            .map(|t| t.downloaded_bytes > 0)
            .unwrap_or(false)
        {
            break;
        }
        sleep(Duration::from_millis(40)).await;
    }
    let paused = mgr.pause_download(&task.id).await.unwrap();
    assert_eq!(paused.status, DownloadStatus::Paused);
    assert!(paused.downloaded_bytes > 0);
    sleep(Duration::from_millis(120)).await;

    // 1) Upstream ETag rotation triggers safe If-Range rejection
    *etag.write().await = "\"v2-changed\"".to_string();
    mgr.resume_download(&task.id).await.unwrap();
    let failed = wait_until_terminal(&mgr, &task.id).await;
    assert_eq!(failed.status, DownloadStatus::Failed);

    // 2) Refresh Expired URL (IDM's signature feature) resumes intact from existing .velox.part!
    throttle.store(false, Ordering::Relaxed);
    mgr.refresh_download_url(
        &task.id,
        RefreshUrlRequest {
            url: format!("{}/blob_fresh.bin", origin),
            headers: None,
        },
    )
    .await
    .unwrap();
    let completed = wait_until_terminal(&mgr, &task.id).await;
    assert_eq!(completed.status, DownloadStatus::Completed, "err={:?}", completed.error);
    assert_eq!(completed.checksum_verified, Some(true));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn digest_auth_site_vault_and_native_ftp_download() {
    let payload: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 199) as u8).collect();
    let expected_hash = hex::encode(Sha256::digest(&payload));

    let origin = start_mock_origin(MockOriginState {
        payload: Arc::new(payload.clone()),
        throttle_first_range: Arc::new(AtomicBool::new(false)),
        etag: Arc::new(tokio::sync::RwLock::new("\"auth1\"".to_string())),
    })
    .await;
    let ftp_port = start_mock_ftp(Arc::new(payload.clone())).await;

    let temp_dir = std::env::temp_dir().join(format!("velox_auth_ftp_{}", uuid::Uuid::new_v4()));
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = temp_dir.join("out");
    mgr.update_settings(settings).await.unwrap();

    // Save credentials into Site Logins Vault — must auto-apply to Digest 401 endpoint!
    mgr.upsert_site_credential(SiteCredential {
        host_pattern: "127.0.0.1".to_string(),
        username: "alice".to_string(),
        password: "secret".to_string(),
    })
    .await
    .unwrap();

    let auth_task = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/protected.bin", origin),
            expected_sha256: Some(expected_hash.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    let auth_done = wait_until_terminal(&mgr, &auth_task.id).await;
    assert_eq!(auth_done.status, DownloadStatus::Completed, "digest err={:?}", auth_done.error);
    assert_eq!(auth_done.checksum_verified, Some(true));

    // Native async FTP download test
    let ftp_task = mgr
        .add_download(AddDownloadRequest {
            url: format!("ftp://127.0.0.1:{}/pub/file.bin", ftp_port),
            expected_sha256: Some(expected_hash.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    let ftp_done = wait_until_terminal(&mgr, &ftp_task.id).await;
    assert_eq!(ftp_done.status, DownloadStatus::Completed, "ftp err={:?}", ftp_done.error);
    assert_eq!(ftp_done.kind, DownloadKind::Ftp);
    assert_eq!(ftp_done.checksum_verified, Some(true));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn rate_limiter_throttles_transfer_cleanly() {
    let payload = vec![0x42u8; 320 * 1024];
    let origin = start_mock_origin(MockOriginState {
        payload: Arc::new(payload),
        throttle_first_range: Arc::new(AtomicBool::new(false)),
        etag: Arc::new(tokio::sync::RwLock::new("\"r1\"".to_string())),
    })
    .await;

    let temp_dir = std::env::temp_dir().join(format!("velox_limit_{}", uuid::Uuid::new_v4()));
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = temp_dir.join("out");
    mgr.update_settings(settings).await.unwrap();

    let t0 = Instant::now();
    let task = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/blob.bin", origin),
            max_connections: Some(2),
            speed_limit_kbps: Some(400),
            ..Default::default()
        })
        .await
        .unwrap();

    let done = wait_until_terminal(&mgr, &task.id).await;
    assert_eq!(done.status, DownloadStatus::Completed);
    assert!(t0.elapsed() >= Duration::from_millis(300));
    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn hls_aes128_dash_grabber_ef2_batch_and_http_api() {
    let origin = start_mock_origin(MockOriginState {
        payload: Arc::new(vec![1, 2, 3]),
        throttle_first_range: Arc::new(AtomicBool::new(false)),
        etag: Arc::new(tokio::sync::RwLock::new("\"s1\"".to_string())),
    })
    .await;

    let temp_dir = std::env::temp_dir().join(format!("velox_streams_{}", uuid::Uuid::new_v4()));
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = temp_dir.join("out");
    mgr.update_settings(settings).await.unwrap();

    // HLS AES-128 + BYTERANGE
    let hls = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/index.m3u8", origin),
            filename: Some("clip.ts".to_string()),
            kind: Some(DownloadKind::Hls),
            ..Default::default()
        })
        .await
        .unwrap();
    let hls_done = wait_until_terminal(&mgr, &hls.id).await;
    assert_eq!(hls_done.status, DownloadStatus::Completed, "hls err={:?}", hls_done.error);
    let expected_ts: Vec<u8> = [vec![b'A'; 16], vec![b'B'; 16]].concat();
    assert_eq!(std::fs::read(hls_done.target_path()).unwrap(), expected_ts);

    // DASH MPD + Variant Inspection
    let variants = mgr
        .inspect_streams(&format!("{}/manifest.mpd", origin), None)
        .await
        .unwrap();
    assert_eq!(variants.len(), 1);
    let dash = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/manifest.mpd", origin),
            filename: Some("dash_out.m4s".to_string()),
            kind: Some(DownloadKind::Dash),
            ..Default::default()
        })
        .await
        .unwrap();
    let dash_done = wait_until_terminal(&mgr, &dash.id).await;
    assert_eq!(dash_done.status, DownloadStatus::Completed, "dash err={:?}", dash_done.error);
    assert_eq!(
        std::fs::read(dash_done.target_path()).unwrap(),
        b"DASH_ATOM_PAYLOAD_DASH_ATOM_PAYLOAD_DASH_ATOM_PAYLOAD_"
    );

    // Site grabber + .ef2 export
    let assets = mgr
        .grab(GrabRequest {
            url: format!("{}/gallery.html", origin),
            depth: Some(0),
            same_origin_only: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(assets.iter().any(|a| a.filename == "archive.zip"));
    assert!(assets.iter().any(|a| a.filename == "master.m3u8" && a.kind == "stream"));

    let ef2_out = mgr.export_batch_text(true).await;
    assert!(ef2_out.contains("index.m3u8"));
    assert!(ef2_out.starts_with("<\r\n"));

    // Axum REST API health & extension-config
    let app = build_router(mgr.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let health: serde_json::Value = reqwest::get(format!("http://127.0.0.1:{}/api/v1/health", api_port))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["ui"], "gpui");

    let ext_cfg: serde_json::Value =
        reqwest::get(format!("http://127.0.0.1:{}/api/v1/extension-config", api_port))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert!(ext_cfg["monitored_extensions"].as_array().unwrap().len() > 20);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn cookie_and_referer_protected_media_cdn_download_with_mirrors() {
    let payload: Vec<u8> = (0..(192 * 1024)).map(|i| ((i * 13) % 251) as u8).collect();
    let expected_hash = hex::encode(Sha256::digest(&payload));
    let payload_arc = Arc::new(payload.clone());

    let app = Router::new().route(
        "/video/tos/clip.mp4",
        get({
            let data = payload_arc.clone();
            move |hdrs: HeaderMap| {
                let data = data.clone();
                async move {
                    let cookie = hdrs
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let referer = hdrs
                        .get(header::REFERER)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if !cookie.contains("tt_chain_token=tok123") || !referer.contains("tiktok.com") {
                        return StatusCode::FORBIDDEN.into_response();
                    }
                    if let Some(range_val) = hdrs.get(header::RANGE).and_then(|v| v.to_str().ok()) {
                        if let Some(spec) = range_val.strip_prefix("bytes=") {
                            let (s_raw, e_raw) = spec.split_once('-').unwrap_or((spec, ""));
                            let start: usize = s_raw.parse().unwrap_or(0);
                            let total = data.len();
                            let end = if e_raw.is_empty() {
                                total - 1
                            } else {
                                e_raw.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                            };
                            let slice = data[start..=end].to_vec();
                            return Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(header::CONTENT_TYPE, "video/mp4")
                                .header(header::ACCEPT_RANGES, "bytes")
                                .header(header::CONTENT_RANGE, format!("bytes {}-{}/{}", start, end, total))
                                .header(header::CONTENT_LENGTH, slice.len().to_string())
                                .body(Body::from(slice))
                                .unwrap();
                        }
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "video/mp4")
                        .header(header::ACCEPT_RANGES, "bytes")
                        .header(header::CONTENT_LENGTH, data.len().to_string())
                        .body(Body::from(data.as_ref().clone()))
                        .unwrap()
                }
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let temp_dir = std::env::temp_dir().join(format!("velox_ttcdn_{}", uuid::Uuid::new_v4()));
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = temp_dir.join("out");
    settings.min_split_size_bytes = 32 * 1024;
    mgr.update_settings(settings).await.unwrap();

    let mut headers = std::collections::HashMap::new();
    headers.insert("Cookie".to_string(), "tt_chain_token=tok123; ttwid=abc".to_string());
    headers.insert("Referer".to_string(), "https://www.tiktok.com/".to_string());

    let task = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://127.0.0.1:{}/video/tos/clip.mp4", port),
            filename: Some("tiktok_demo.mp4".to_string()),
            headers: Some(headers),
            max_connections: Some(4),
            expected_sha256: Some(expected_hash.clone()),
            ..Default::default()
        })
        .await
        .unwrap();

    let done = wait_until_terminal(&mgr, &task.id).await;
    assert_eq!(done.status, DownloadStatus::Completed, "err={:?}", done.error);
    assert_eq!(done.filename, "tiktok_demo.mp4");
    assert_eq!(done.checksum_verified, Some(true));
    assert_eq!(std::fs::read(done.target_path()).unwrap(), payload);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn universal_html_video_auto_resolution_and_worker_step_down() {
    use std::sync::atomic::AtomicUsize;

    let payload: Vec<u8> = (0..(256 * 1024)).map(|i| ((i * 29 + 7) % 251) as u8).collect();
    let expected_hash = hex::encode(Sha256::digest(&payload));
    let payload_arc = Arc::new(payload.clone());
    let in_flight = Arc::new(AtomicUsize::new(0));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{}", port);

    let page_html = format!(
        r#"<!doctype html><html><head>
        <title>Universal Demo Clip</title>
        <script type="application/ld+json">{{"@type":"VideoObject","name":"Universal Demo Clip","contentUrl":"{}/cdn/video.mp4"}}</script>
        </head><body><p>Watch page</p></body></html>"#,
        base
    );

    let app = Router::new()
        .route(
            "/watch/clip-42",
            get({
                let html = page_html.clone();
                move || {
                    let html = html.clone();
                    async move { Html(html) }
                }
            }),
        )
        .route(
            "/cdn/video.mp4",
            get({
                let data = payload_arc.clone();
                let inflight = in_flight.clone();
                move |hdrs: HeaderMap| {
                    let data = data.clone();
                    let inflight = inflight.clone();
                    async move {
                        let referer = hdrs
                            .get(header::REFERER)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if !referer.contains("/watch/clip-42") {
                            return StatusCode::FORBIDDEN.into_response();
                        }
                        if let Some(range_val) = hdrs.get(header::RANGE).and_then(|v| v.to_str().ok()) {
                            if let Some(spec) = range_val.strip_prefix("bytes=") {
                                let (s_raw, e_raw) = spec.split_once('-').unwrap_or((spec, ""));
                                let start: usize = s_raw.parse().unwrap_or(0);
                                let total = data.len();
                                let end = if e_raw.is_empty() {
                                    total - 1
                                } else {
                                    e_raw.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                                };
                                // Enforce strict 1-connection server limit (return 503 to extra workers on non-probe range).
                                if !(start == 0 && end == 0) {
                                    let prev = inflight.fetch_add(1, Ordering::SeqCst);
                                    if prev >= 1 {
                                        inflight.fetch_sub(1, Ordering::SeqCst);
                                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                                    }
                                    sleep(Duration::from_millis(25)).await;
                                    inflight.fetch_sub(1, Ordering::SeqCst);
                                }
                                let slice = data[start..=end].to_vec();
                                return Response::builder()
                                    .status(StatusCode::PARTIAL_CONTENT)
                                    .header(header::CONTENT_TYPE, "video/mp4")
                                    .header(header::ACCEPT_RANGES, "bytes")
                                    .header(header::CONTENT_RANGE, format!("bytes {}-{}/{}", start, end, total))
                                    .header(header::CONTENT_LENGTH, slice.len().to_string())
                                    .body(Body::from(slice))
                                    .unwrap();
                            }
                        }
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "video/mp4")
                            .header(header::ACCEPT_RANGES, "bytes")
                            .header(header::CONTENT_LENGTH, data.len().to_string())
                            .body(Body::from(data.as_ref().clone()))
                            .unwrap()
                    }
                }
            }),
        );

    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let temp_dir = std::env::temp_dir().join(format!("velox_univ_{}", uuid::Uuid::new_v4()));
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = temp_dir.join("out");
    settings.min_split_size_bytes = 32 * 1024;
    mgr.update_settings(settings).await.unwrap();

    // Paste a generic webpage URL directly — VeloxDM must auto-discover VideoObject, preserve Referer,
    // step down from 4 workers cleanly when server rejects concurrent connections with 503, and finish!
    let task = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/watch/clip-42", base),
            max_connections: Some(4),
            expected_sha256: Some(expected_hash),
            ..Default::default()
        })
        .await
        .unwrap();

    let done = wait_until_terminal(&mgr, &task.id).await;
    assert_eq!(done.status, DownloadStatus::Completed, "err={:?}", done.error);
    assert_eq!(done.filename, "Universal Demo Clip.mp4");
    assert_eq!(done.checksum_verified, Some(true));
    assert_eq!(std::fs::read(done.target_path()).unwrap(), payload);

    // Verify IDM "Download File Info" confirmation flow (`prompt_confirm: true` -> Paused -> confirm -> Completed).
    let mut rx = mgr.subscribe();
    let custom_dir = temp_dir.join("custom_saved");
    let pending = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/watch/clip-42", base),
            prompt_confirm: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(pending.status, DownloadStatus::Paused);

    let mut saw_confirm_ev = false;
    for _ in 0..16 {
        if let Ok(ev) = rx.try_recv() {
            if matches!(ev, velox_dm::models::EngineEvent::ConfirmDownload { ref task } if task.id == pending.id) {
                saw_confirm_ev = true;
                break;
            }
        }
    }
    assert!(saw_confirm_ev, "expected EngineEvent::ConfirmDownload");

    let confirmed = mgr
        .confirm_download(
            &pending.id,
            velox_dm::models::ConfirmDownloadRequest {
                filename: Some("Renamed By User.mp4".to_string()),
                save_dir: Some(custom_dir.clone()),
                category: Some(velox_dm::models::DownloadCategory::Video),
                queue_name: Some("Video".to_string()),
                max_connections: Some(2),
                start_immediately: true,
                description: Some("Verified IDM confirm dialog".to_string()),
                remember_category_path: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(confirmed.filename, "Renamed By User.mp4");
    assert_eq!(confirmed.description.as_deref(), Some("Verified IDM confirm dialog"));
    let saved_settings = mgr.get_settings().await;
    assert_eq!(
        saved_settings.category_default_dirs.get("video"),
        Some(&custom_dir)
    );
    let done2 = wait_until_terminal(&mgr, &pending.id).await;
    assert_eq!(done2.status, DownloadStatus::Completed, "err={:?}", done2.error);
    assert_eq!(done2.target_path(), custom_dir.join("Renamed By User.mp4"));
    assert_eq!(std::fs::read(done2.target_path()).unwrap(), payload);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn idm_auto_retry_connection_truncation_task_scheduler_retry_after_and_404_fail_fast() {
    use std::sync::atomic::AtomicUsize;

    let payload: Vec<u8> = (0..(192 * 1024)).map(|i| ((i * 13 + 5) % 251) as u8).collect();
    let expected_hash = hex::encode(Sha256::digest(&payload));

    let conn_get_hits = Arc::new(AtomicUsize::new(0));
    let task_get_hits = Arc::new(AtomicUsize::new(0));
    let missing_hits = Arc::new(AtomicUsize::new(0));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{}", port);

    let p_head = Arc::new(payload.clone());
    let p_conn = p_head.clone();
    let p_task = p_head.clone();
    let hits_conn = conn_get_hits.clone();
    let hits_task = task_get_hits.clone();
    let hits_404 = missing_hits.clone();

    let app = Router::new()
        // 1) Per-connection live retry:
        //    - GET #1 streams 64 KB then truncates abruptly
        //    - GET #2 returns HTTP 503 with Retry-After: 1
        //    - GET #3 resumes cleanly from Range start (must be >= 65536!) without losing bytes!
        .route(
            "/flaky_conn.bin",
            get({
                let data = p_conn.clone();
                let hits = hits_conn.clone();
                move |req_hdrs: HeaderMap| {
                    let data = data.clone();
                    let hits = hits.clone();
                    async move {
                        let attempt = hits.fetch_add(1, Ordering::SeqCst) + 1;
                        let total = data.len();
                        let (start, end) = req_hdrs
                            .get(header::RANGE)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|r| r.strip_prefix("bytes="))
                            .map(|spec| {
                                let (s, e) = spec.split_once('-').unwrap_or((spec, ""));
                                let start = s.parse::<usize>().unwrap_or(0);
                                let end = if e.is_empty() {
                                    total - 1
                                } else {
                                    e.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                                };
                                (start, end)
                            })
                            .unwrap_or((0, total - 1));

                        if attempt == 1 {
                            // Claim full Content-Length, flush 64 KB to client, then abruptly drop!
                            let partial = data[start..(start + 64 * 1024).min(total)].to_vec();
                            let err_stream = futures_util::stream::unfold(
                                (Some(partial), false),
                                |(chunk_opt, failed)| async move {
                                    if let Some(buf) = chunk_opt {
                                        return Some((
                                            Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from(buf)),
                                            (None, false),
                                        ));
                                    }
                                    if !failed {
                                        sleep(Duration::from_millis(80)).await;
                                        return Some((
                                            Err(std::io::Error::new(
                                                std::io::ErrorKind::ConnectionReset,
                                                "simulated mid-stream disconnect",
                                            )),
                                            (None, true),
                                        ));
                                    }
                                    None
                                },
                            );
                            return Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(header::CONTENT_RANGE, format!("bytes {}-{}/{}", start, end, total))
                                .header(header::CONTENT_LENGTH, (end - start + 1).to_string())
                                .header(header::ACCEPT_RANGES, "bytes")
                                .body(Body::from_stream(err_stream))
                                .unwrap();
                        }
                        if attempt == 2 {
                            return Response::builder()
                                .status(StatusCode::SERVICE_UNAVAILABLE)
                                .header(header::RETRY_AFTER, "1")
                                .body(Body::empty())
                                .unwrap();
                        }
                        assert!(
                            start >= 64 * 1024,
                            "expected resume at >= 65536 after truncation, got start={}",
                            start
                        );
                        let slice = data[start..=end].to_vec();
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(header::CONTENT_RANGE, format!("bytes {}-{}/{}", start, end, total))
                            .header(header::CONTENT_LENGTH, slice.len().to_string())
                            .header(header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(slice))
                            .unwrap()
                    }
                }
            })
            .head({
                let data = p_head.clone();
                move || {
                    let len = data.len();
                    async move {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_LENGTH, len.to_string())
                            .header(header::ACCEPT_RANGES, "bytes")
                            .body(Body::empty())
                            .unwrap()
                    }
                }
            }),
        )
        // 2) Queue/task-level auto-retry: fails first 2 GETs with HTTP 503 + Retry-After: 1, succeeds on #3.
        .route(
            "/flaky_task.bin",
            get({
                let data = p_task.clone();
                let hits = hits_task.clone();
                move |req_hdrs: HeaderMap| {
                    let data = data.clone();
                    let hits = hits.clone();
                    async move {
                        let attempt = hits.fetch_add(1, Ordering::SeqCst) + 1;
                        if attempt <= 2 {
                            return Response::builder()
                                .status(StatusCode::SERVICE_UNAVAILABLE)
                                .header(header::RETRY_AFTER, "1")
                                .body(Body::empty())
                                .unwrap();
                        }
                        let total = data.len();
                        if let Some(spec) = req_hdrs
                            .get(header::RANGE)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|r| r.strip_prefix("bytes="))
                        {
                            let (s, e) = spec.split_once('-').unwrap_or((spec, ""));
                            let start = s.parse::<usize>().unwrap_or(0);
                            let end = if e.is_empty() {
                                total - 1
                            } else {
                                e.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                            };
                            let slice = data[start..=end].to_vec();
                            return Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(header::CONTENT_RANGE, format!("bytes {}-{}/{}", start, end, total))
                                .header(header::CONTENT_LENGTH, slice.len().to_string())
                                .header(header::ACCEPT_RANGES, "bytes")
                                .body(Body::from(slice))
                                .unwrap();
                        }
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_LENGTH, total.to_string())
                            .header(header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(data.as_ref().clone()))
                            .unwrap()
                    }
                }
            })
            .head({
                let data = p_head.clone();
                move || {
                    let len = data.len();
                    async move {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_LENGTH, len.to_string())
                            .header(header::ACCEPT_RANGES, "bytes")
                            .body(Body::empty())
                            .unwrap()
                    }
                }
            }),
        )
        // 3) Permanent 404 — HEAD succeeds so probe passes, GET returns 404 -> must fail fast with 0 retries!
        .route(
            "/missing_404.bin",
            get({
                let hits = hits_404.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        StatusCode::NOT_FOUND
                    }
                }
            })
            .head(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_LENGTH, "1024")
                    .header(header::ACCEPT_RANGES, "bytes")
                    .body(Body::empty())
                    .unwrap()
            }),
        );

    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let temp_dir = std::env::temp_dir().join(format!("velox_retry_{}", uuid::Uuid::new_v4()));
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();

    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = temp_dir.join("out");
    settings.auto_retry_enabled = true;
    settings.connection_retries = 4;
    settings.retry_delay_secs = 1;
    mgr.update_settings(settings.clone()).await.unwrap();

    // Case 1: In-transfer per-connection retry preserves partial bytes after reset + honors Retry-After!
    let t1 = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/flaky_conn.bin", base),
            max_connections: Some(1),
            expected_sha256: Some(expected_hash.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    let d1 = wait_until_terminal(&mgr, &t1.id).await;
    assert_eq!(d1.status, DownloadStatus::Completed, "case1 err={:?}", d1.error);
    assert_eq!(d1.checksum_verified, Some(true));
    assert_eq!(std::fs::read(d1.target_path()).unwrap(), payload);
    assert_eq!(conn_get_hits.load(Ordering::SeqCst), 3);

    // Case 2: Task/Queue-level auto-retry scheduler (connection_retries=0 forces handoff to queue scheduler!).
    settings.connection_retries = 0;
    mgr.update_settings(settings).await.unwrap();
    mgr.upsert_queue(velox_dm::models::QueueConfig {
        name: "Main".to_string(),
        max_concurrent: 4,
        start_at_utc: None,
        stop_at_utc: None,
        paused: false,
        retry_interval_secs: 1,
        max_retries: 4,
        on_complete: Default::default(),
    })
    .await
    .unwrap();

    let t2 = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/flaky_task.bin", base),
            max_connections: Some(1),
            expected_sha256: Some(expected_hash.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    let d2 = wait_until_terminal(&mgr, &t2.id).await;
    assert_eq!(d2.status, DownloadStatus::Completed, "case2 err={:?}", d2.error);
    assert_eq!(d2.checksum_verified, Some(true));
    assert_eq!(d2.retry_count, 2, "expected 2 queue auto-retries before 3rd attempt succeeded");
    assert_eq!(d2.next_retry_at, None);
    assert_eq!(std::fs::read(d2.target_path()).unwrap(), payload);
    assert_eq!(task_get_hits.load(Ordering::SeqCst), 3);

    // Case 3: Permanent HTTP 404 fails immediately without wasting auto-retries!
    let t0 = Instant::now();
    let t3 = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/missing_404.bin", base),
            max_connections: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    let d3 = wait_until_terminal(&mgr, &t3.id).await;
    assert_eq!(d3.status, DownloadStatus::Failed);
    assert_eq!(d3.retry_count, 0, "404 must not trigger auto-retry");
    assert_eq!(d3.next_retry_at, None);
    assert_eq!(missing_hits.load(Ordering::SeqCst), 1, "404 should only hit origin once");
    assert!(t0.elapsed() < Duration::from_secs(2));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn youtube_sabr_ump_redirect_cookie_and_dedup_assembly() {
    use base64::Engine as _;
    use std::sync::atomic::AtomicUsize;
    use velox_dm::models::{SabrDownloadSpec, SabrFormatSpec};

    fn pb_v(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                out.push(b | 0x80);
            } else {
                out.push(b);
                break;
            }
        }
    }
    fn pb_var(fnum: u32, val: u64, out: &mut Vec<u8>) {
        pb_v(((fnum as u64) << 3) | 0, out);
        pb_v(val, out);
    }
    fn pb_bytes(fnum: u32, data: &[u8], out: &mut Vec<u8>) {
        pb_v(((fnum as u64) << 3) | 2, out);
        pb_v(data.len() as u64, out);
        out.extend_from_slice(data);
    }
    fn ump_varint(v: u32, out: &mut Vec<u8>) {
        if v < 128 {
            out.push(v as u8);
        } else if v < 16384 {
            out.push(((v & 0x3F) as u8) | 0x80);
            out.push((v >> 6) as u8);
        } else {
            out.push(0xF0);
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    fn ump_part(ptype: u32, payload: &[u8], out: &mut Vec<u8>) {
        ump_varint(ptype, out);
        ump_varint(payload.len() as u32, out);
        out.extend_from_slice(payload);
    }

    let init_bytes: Vec<u8> = b"FTYP_MOOV_INIT_HEADER_1234567890".to_vec();
    let seg1_part_a: Vec<u8> = vec![0xAA; 16 * 1024];
    let seg1_part_b: Vec<u8> = vec![0xBB; 16 * 1024];
    let seg2_bytes: Vec<u8> = vec![0xCC; 24 * 1024];

    let mut expected_file = Vec::new();
    expected_file.extend_from_slice(&init_bytes);
    expected_file.extend_from_slice(&seg1_part_a);
    expected_file.extend_from_slice(&seg1_part_b);
    expected_file.extend_from_slice(&seg2_bytes);
    let expected_hash = hex::encode(Sha256::digest(&expected_file));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{}", addr);

    let redirect_hits = Arc::new(AtomicUsize::new(0));
    let stream_hits = Arc::new(AtomicUsize::new(0));
    let saw_po_token = Arc::new(AtomicBool::new(false));
    let saw_cookie_turn2 = Arc::new(AtomicBool::new(false));
    let saw_buffered_range = Arc::new(AtomicBool::new(false));

    let rh = redirect_hits.clone();
    let sh = stream_hits.clone();
    let spt = saw_po_token.clone();
    let sck = saw_cookie_turn2.clone();
    let sbr = saw_buffered_range.clone();
    let redirect_target = format!("{}/sabr_redirected?sabr=1", base);
    let init_c = Arc::new(init_bytes);
    let seg1a_c = Arc::new(seg1_part_a);
    let seg1b_c = Arc::new(seg1_part_b);
    let seg2_c = Arc::new(seg2_bytes);

    let app = Router::new()
        .route(
            "/sabr_entry",
            axum::routing::post(move |body: axum::body::Bytes| {
                let rh = rh.clone();
                let spt = spt.clone();
                let target = redirect_target.clone();
                async move {
                    rh.fetch_add(1, Ordering::SeqCst);
                    if body.windows(b"LIVE_PO_TOKEN_XYZ".len()).any(|w| w == b"LIVE_PO_TOKEN_XYZ") {
                        spt.store(true, Ordering::SeqCst);
                    }
                    let mut redir_pb = Vec::new();
                    pb_bytes(1, target.as_bytes(), &mut redir_pb);
                    let mut wire = Vec::new();
                    ump_part(43, &redir_pb, &mut wire); // UMP_SABR_REDIRECT
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/vnd.yt-ump")
                        .body(Body::from(wire))
                        .unwrap()
                }
            }),
        )
        .route(
            "/sabr_redirected",
            axum::routing::post(move |body: axum::body::Bytes| {
                let sh = sh.clone();
                let sck = sck.clone();
                let sbr = sbr.clone();
                let init_b = init_c.clone();
                let s1a = seg1a_c.clone();
                let s1b = seg1b_c.clone();
                let s2 = seg2_c.clone();
                async move {
                    let turn = sh.fetch_add(1, Ordering::SeqCst) + 1;
                    let mut wire = Vec::new();
                    if turn == 1 {
                        // FORMAT_INITIALIZATION_METADATA (42): itag=140, end_segment_num=2, end_time_ms=10000
                        let mut fid = Vec::new();
                        pb_var(1, 140, &mut fid);
                        let mut fim = Vec::new();
                        pb_bytes(2, &fid, &mut fim);
                        pb_var(3, 10_000, &mut fim);
                        pb_var(4, 2, &mut fim);
                        ump_part(42, &fim, &mut wire);

                        // Init segment (header_id=1, is_init=1)
                        let mut mh_init = Vec::new();
                        pb_var(1, 1, &mut mh_init);
                        pb_bytes(2, b"7kr9ILeFJzY", &mut mh_init);
                        pb_var(3, 140, &mut mh_init);
                        pb_var(8, 1, &mut mh_init);
                        ump_part(20, &mh_init, &mut wire);
                        let mut m_init = vec![1u8];
                        m_init.extend_from_slice(&init_b);
                        ump_part(21, &m_init, &mut wire);
                        ump_part(22, &[1u8], &mut wire);

                        // Segment 1 split across two UMP_MEDIA chunks (header_id=2)
                        let mut mh1 = Vec::new();
                        pb_var(1, 2, &mut mh1);
                        pb_bytes(2, b"7kr9ILeFJzY", &mut mh1);
                        pb_var(3, 140, &mut mh1);
                        pb_var(9, 1, &mut mh1);
                        pb_var(11, 0, &mut mh1);
                        pb_var(12, 5_000, &mut mh1);
                        ump_part(20, &mh1, &mut wire);
                        let mut m1a = vec![2u8];
                        m1a.extend_from_slice(&s1a);
                        ump_part(21, &m1a, &mut wire);
                        let mut m1b = vec![2u8];
                        m1b.extend_from_slice(&s1b);
                        ump_part(21, &m1b, &mut wire);
                        ump_part(22, &[2u8], &mut wire);

                        // NEXT_REQUEST_POLICY (35) with playback_cookie = "COOKIE_TURN_2"
                        let mut nrp = Vec::new();
                        pb_var(4, 10, &mut nrp);
                        pb_bytes(7, b"COOKIE_TURN_2", &mut nrp);
                        ump_part(35, &nrp, &mut wire);
                    } else {
                        if body.windows(b"COOKIE_TURN_2".len()).any(|w| w == b"COOKIE_TURN_2") {
                            sck.store(true, Ordering::SeqCst);
                        }
                        // Tag 3 (buffered_ranges, wire 2 => 0x1A) must be sent on turn 2!
                        if body.contains(&0x1A) {
                            sbr.store(true, Ordering::SeqCst);
                        }

                        // Re-send Segment 1 as a duplicate — engine must deduplicate it!
                        let mut mh1_dup = Vec::new();
                        pb_var(1, 3, &mut mh1_dup);
                        pb_bytes(2, b"7kr9ILeFJzY", &mut mh1_dup);
                        pb_var(3, 140, &mut mh1_dup);
                        pb_var(9, 1, &mut mh1_dup);
                        ump_part(20, &mh1_dup, &mut wire);
                        let mut m1_dup = vec![3u8];
                        m1_dup.extend_from_slice(&s1a);
                        ump_part(21, &m1_dup, &mut wire);
                        ump_part(22, &[3u8], &mut wire);

                        // Send final Segment 2 (header_id=4)
                        let mut mh2 = Vec::new();
                        pb_var(1, 4, &mut mh2);
                        pb_bytes(2, b"7kr9ILeFJzY", &mut mh2);
                        pb_var(3, 140, &mut mh2);
                        pb_var(9, 2, &mut mh2);
                        pb_var(11, 5_000, &mut mh2);
                        pb_var(12, 5_000, &mut mh2);
                        ump_part(20, &mh2, &mut wire);
                        let mut m2 = vec![4u8];
                        m2.extend_from_slice(&s2);
                        ump_part(21, &m2, &mut wire);
                        ump_part(22, &[4u8], &mut wire);
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/vnd.yt-ump")
                        .body(Body::from(wire))
                        .unwrap()
                }
            }),
        );

    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let temp_dir = std::env::temp_dir().join(format!("velox_sabr_{}", uuid::Uuid::new_v4()));
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = temp_dir.join("out");
    mgr.update_settings(settings).await.unwrap();

    let b64 = base64::engine::general_purpose::STANDARD;
    let sabr_url = format!("{}/sabr_entry?sabr=1", base);
    let task = mgr
        .add_download(AddDownloadRequest {
            url: sabr_url.clone(),
            filename: Some("siraya_tech_audio.m4a".to_string()),
            kind: Some(DownloadKind::Sabr),
            expected_sha256: Some(expected_hash.clone()),
            sabr: Some(SabrDownloadSpec {
                video_id: "7kr9ILeFJzY".to_string(),
                sabr_url,
                ustreamer_config_b64: b64.encode(b"MOCK_USTREAMER_CFG"),
                po_token_b64: Some(b64.encode(b"LIVE_PO_TOKEN_XYZ")),
                client_info_b64: Some(b64.encode(b"\x0a\x02en\x80\x01\x01")),
                playback_cookie_b64: None,
                sabr_contexts: vec![],
                video_format: None,
                audio_format: Some(SabrFormatSpec {
                    itag: 140,
                    last_modified: 1732567890123456,
                    xtags: None,
                    mime_type: Some("audio/mp4; codecs=\"mp4a.40.2\"".to_string()),
                    content_length: Some(expected_file.len() as u64),
                    width: None,
                    height: None,
                    approx_duration_ms: Some(10_000),
                }),
                duration_ms: Some(10_000),
            }),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(task.kind, DownloadKind::Sabr);
    assert_eq!(task.total_bytes, Some(expected_file.len() as u64));

    let done = wait_until_terminal(&mgr, &task.id).await;
    assert_eq!(done.status, DownloadStatus::Completed, "sabr err={:?}", done.error);
    assert_eq!(done.checksum_verified, Some(true));
    assert_eq!(done.actual_sha256.as_deref(), Some(expected_hash.as_str()));
    assert_eq!(std::fs::read(done.target_path()).unwrap(), expected_file);
    assert_eq!(redirect_hits.load(Ordering::SeqCst), 1);
    assert_eq!(stream_hits.load(Ordering::SeqCst), 2);
    assert!(saw_po_token.load(Ordering::SeqCst), "SABR POST must carry live po_token");
    assert!(saw_cookie_turn2.load(Ordering::SeqCst), "turn 2 must echo playback_cookie");
    assert!(saw_buffered_range.load(Ordering::SeqCst), "turn 2 must report buffered_ranges");

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn hls_custom_header_replay_and_cross_origin_403_header_fallback() {
    let seg_a = vec![0x11u8; 20 * 1024];
    let seg_b = vec![0x22u8; 20 * 1024];
    let seg_c = vec![0x33u8; 20 * 1024];
    let mut expected = Vec::new();
    expected.extend_from_slice(&seg_a);
    expected.extend_from_slice(&seg_b);
    expected.extend_from_slice(&seg_c);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{}", addr);

    let manifest_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seg_403_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seg_ok_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let mh = manifest_hits.clone();
    let b_for_pl = base.clone();
    let s403 = seg_403_hits.clone();
    let sok = seg_ok_hits.clone();
    let sa = Arc::new(seg_a);
    let sb = Arc::new(seg_b);
    let sc = Arc::new(seg_c);

    let app = Router::new()
        .route(
            "/playlist.m3u8",
            get(move |headers: axum::http::HeaderMap| {
                let mh = mh.clone();
                let b = b_for_pl.clone();
                async move {
                    mh.fetch_add(1, Ordering::SeqCst);
                    // Require custom header (like X-Client-Env) on manifest!
                    let ok_env = headers
                        .get("x-client-env")
                        .and_then(|v| v.to_str().ok())
                        == Some("env-sig-123");
                    if !ok_env {
                        return Response::builder()
                            .status(StatusCode::FORBIDDEN)
                            .body(Body::from(r#"{"error":"Missing X-Client-Env"}"#))
                            .unwrap();
                    }
                    let m3u8 = format!(
                        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:5\n#EXTINF:5.0,\n{b}/seg/0\n#EXTINF:5.0,\n{b}/seg/1\n#EXTINF:5.0,\n{b}/seg/2\n#EXT-X-ENDLIST\n"
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                        .body(Body::from(m3u8))
                        .unwrap()
                }
            }),
        )
        .route(
            "/seg/{idx}",
            get(move |axum::extract::Path(idx): axum::extract::Path<usize>, headers: axum::http::HeaderMap| {
                let s403 = s403.clone();
                let sok = sok.clone();
                let sa = sa.clone();
                let sb = sb.clone();
                let sc = sc.clone();
                async move {
                    // Simulate strict CDN segment host that rejects Origin header with HTTP 403
                    // (profile 0 fails, profile 1 drops Origin and succeeds + caches winning profile!)
                    if headers.contains_key(header::ORIGIN) {
                        s403.fetch_add(1, Ordering::SeqCst);
                        return Response::builder()
                            .status(StatusCode::FORBIDDEN)
                            .body(Body::from(r#"{"error":"Origin rejected on segment CDN"}"#))
                            .unwrap();
                    }
                    if headers.get("x-client-env").and_then(|v| v.to_str().ok()) != Some("env-sig-123") {
                        return Response::builder()
                            .status(StatusCode::FORBIDDEN)
                            .body(Body::from(r#"{"error":"Missing X-Client-Env on segment"}"#))
                            .unwrap();
                    }
                    sok.fetch_add(1, Ordering::SeqCst);
                    let data = match idx {
                        0 => sa.as_ref().clone(),
                        1 => sb.as_ref().clone(),
                        _ => sc.as_ref().clone(),
                    };
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "video/mp2t")
                        .body(Body::from(data))
                        .unwrap()
                }
            }),
        );

    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let temp_dir = std::env::temp_dir().join(format!("velox_hls_403_{}", uuid::Uuid::new_v4()));
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = temp_dir.join("out");
    mgr.update_settings(settings).await.unwrap();

    let mut hdrs = std::collections::HashMap::new();
    hdrs.insert("Origin".to_string(), "https://player.example.com".to_string());
    hdrs.insert("Referer".to_string(), "https://player.example.com/embed/1".to_string());
    hdrs.insert("X-Client-Env".to_string(), "env-sig-123".to_string());

    let task = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/playlist.m3u8", base),
            filename: Some("episode_01.ts".to_string()),
            kind: Some(DownloadKind::Hls),
            max_connections: Some(2),
            headers: Some(hdrs),
            ..Default::default()
        })
        .await
        .unwrap();

    // Known HLS skips HEAD/Range manifest probe, so total_bytes starts None (not manifest text size).
    assert_eq!(task.kind, DownloadKind::Hls);

    let done = wait_until_terminal(&mgr, &task.id).await;
    assert_eq!(done.status, DownloadStatus::Completed, "hls err={:?}", done.error);
    assert_eq!(std::fs::read(done.target_path()).unwrap(), expected);
    assert_eq!(manifest_hits.load(Ordering::SeqCst), 1, "manifest should be fetched once (no wasted probe)");
    assert_eq!(seg_ok_hits.load(Ordering::SeqCst), 3);
    assert!(seg_403_hits.load(Ordering::SeqCst) >= 1, "should have recovered automatically from initial 403");
    assert!(done.segments.len() <= 2, "segments table should use clean worker slots, got {}", done.segments.len());

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn direct_range_403_falls_back_to_full_get_like_idm() {
    use std::sync::atomic::AtomicUsize;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://127.0.0.1:{}", addr.port());

    let payload = b"IDM_RANGE_403_FALLBACK_PAYLOAD_DATA_OK_1234567890".repeat(256);
    let expected_hash = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(&payload);
        hex::encode(h.finalize())
    };
    let payload_arc = Arc::new(payload);
    let range_403_hits = Arc::new(AtomicUsize::new(0));
    let full_200_hits = Arc::new(AtomicUsize::new(0));

    let p_clone = payload_arc.clone();
    let r_hits = range_403_hits.clone();
    let f_hits = full_200_hits.clone();

    let app = Router::new().route(
        "/strict.bin",
        get(move |headers: axum::http::HeaderMap| {
            let p_clone = p_clone.clone();
            let r_hits = r_hits.clone();
            let f_hits = f_hits.clone();
            async move {
                if headers.contains_key(header::RANGE) {
                    r_hits.fetch_add(1, Ordering::SeqCst);
                    return Response::builder()
                        .status(StatusCode::FORBIDDEN)
                        .body(Body::from("Range requests blocked"))
                        .unwrap();
                }
                f_hits.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_LENGTH, p_clone.len().to_string())
                    .body(Body::from(p_clone.as_ref().clone()))
                    .unwrap()
            }
        }),
    );

    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let temp_dir = std::env::temp_dir().join(format!("velox_r403_{}", uuid::Uuid::new_v4()));
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = temp_dir.join("out");
    mgr.update_settings(settings).await.unwrap();

    let task = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/strict.bin", base),
            filename: Some("strict.bin".to_string()),
            expected_sha256: Some(expected_hash.clone()),
            max_connections: Some(4),
            ..Default::default()
        })
        .await
        .unwrap();

    let done = wait_until_terminal(&mgr, &task.id).await;
    assert_eq!(done.status, DownloadStatus::Completed, "err={:?}", done.error);
    assert_eq!(done.checksum_verified, Some(true));
    assert_eq!(std::fs::read(done.target_path()).unwrap(), *payload_arc);
    assert!(range_403_hits.load(Ordering::SeqCst) >= 1);
    assert!(full_200_hits.load(Ordering::SeqCst) >= 1);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn protected_extensionless_hls_playlist_recovers_via_browser_relay() {
    use base64::Engine;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://127.0.0.1:{}", addr.port());

    let seg0 = b"SEG0_TS_BYTES_ALPHA_".repeat(120);
    let seg1 = b"SEG1_TS_BYTES_OMEGA_".repeat(120);
    let mut expected = Vec::new();
    expected.extend_from_slice(&seg0);
    expected.extend_from_slice(&seg1);

    let app = Router::new()
        .route(
            "/playlist/cde4f27",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FORBIDDEN)
                    .body(Body::from("Edge TLS/session forbidden"))
                    .unwrap()
            }),
        )
        .route(
            "/cdn/chunk/{idx}",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FORBIDDEN)
                    .body(Body::from("Segment forbidden"))
                    .unwrap()
            }),
        );

    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let temp_dir = std::env::temp_dir().join(format!("velox_relay_{}", uuid::Uuid::new_v4()));
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = temp_dir.join("out");
    mgr.update_settings(settings).await.unwrap();

    let relay = mgr.relay();
    let b_url = base.clone();
    let s0 = seg0.clone();
    let s1 = seg1.clone();
    let relay_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let relay_stop_w = relay_stop.clone();
    let relay_handle = tokio::spawn(async move {
        let b64 = base64::engine::general_purpose::STANDARD;
        while !relay_stop_w.load(Ordering::SeqCst) {
            if let Some(job) = relay.poll_next_job(std::time::Duration::from_millis(200)).await {
                let (ct, body): (&str, Vec<u8>) = if job.url.contains("/playlist/") {
                    let m3u8 = format!(
                        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\n{b_url}/cdn/chunk/0\n#EXTINF:4.0,\n{b_url}/cdn/chunk/1\n#EXT-X-ENDLIST\n"
                    );
                    ("application/vnd.apple.mpegurl", m3u8.into_bytes())
                } else if job.url.ends_with("/0") {
                    ("video/mp2t", s0.clone())
                } else {
                    ("video/mp2t", s1.clone())
                };
                relay
                    .complete_job(
                        &job.id,
                        velox_dm::relay::RelayFetchResponse {
                            ok: true,
                            status: 200,
                            content_type: ct.to_string(),
                            body_b64: b64.encode(&body),
                            error: None,
                        },
                    )
                    .await;
            }
        }
    });

    tokio::time::sleep(std::time::Duration::from_millis(40)).await;

    let task = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/playlist/cde4f27", base),
            filename: Some("protected_hls.ts".to_string()),
            kind: None,
            max_connections: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(task.kind, DownloadKind::Hls, "extensionless #EXTM3U must auto-upgrade to HLS");

    let done = wait_until_terminal(&mgr, &task.id).await;
    relay_stop.store(true, Ordering::SeqCst);
    let _ = relay_handle.await;

    assert_eq!(done.status, DownloadStatus::Completed, "relay hls err={:?}", done.error);
    assert_eq!(std::fs::read(done.target_path()).unwrap(), expected);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

fn parse_test_http_range(rh: &str, total: usize) -> Option<(usize, usize)> {
    let spec = rh.strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    let start: usize = a.trim().parse().ok()?;
    let end: usize = if b.trim().is_empty() {
        total.saturating_sub(1)
    } else {
        b.trim().parse().ok()?
    };
    (start < total && end >= start).then_some((start, end.min(total - 1)))
}

#[tokio::test]
async fn auto_refresh_from_owner_page_recovers_403_and_preserves_partial_bytes() {
    let payload: Vec<u8> = (0..(128 * 1024)).map(|i| ((i * 31 + 7) % 251) as u8).collect();
    let tok2_range_headers = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));

    let p_cdn = payload.clone();
    let r_log = tok2_range_headers.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{}", addr);
    let b_watch = base.clone();

    let app = Router::new()
        .route(
            "/watch",
            get(move || async move {
                let html = format!(
                    r#"<html><body><video controls src="{}/cdn/video.mp4?token=fresh_tok2"></video></body></html>"#,
                    b_watch
                );
                Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", "text/html")
                    .body(Body::from(html))
                    .unwrap()
            }),
        )
        .route(
            "/cdn/video.mp4",
            get(move |axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>, req: axum::http::Request<Body>| {
                let bytes = p_cdn.clone();
                let ranges = r_log.clone();
                async move {
                    let tok = q.get("token").map(String::as_str).unwrap_or("");
                    if tok != "fresh_tok2" {
                        return Response::builder()
                            .status(StatusCode::FORBIDDEN)
                            .body(Body::from("Signed URL expired"))
                            .unwrap();
                    }
                    let total = bytes.len();
                    if let Some(rh) = req.headers().get(axum::http::header::RANGE).and_then(|v| v.to_str().ok()) {
                        ranges.lock().await.push(rh.to_string());
                        if let Some((start, end)) = parse_test_http_range(rh, total) {
                            let slice = bytes[start..=end].to_vec();
                            return Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header("Accept-Ranges", "bytes")
                                .header("Content-Range", format!("bytes {}-{}/{}", start, end, total))
                                .header("Content-Length", slice.len())
                                .body(Body::from(slice))
                                .unwrap();
                        }
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("Accept-Ranges", "bytes")
                        .header("Content-Length", total)
                        .body(Body::from(bytes))
                        .unwrap()
                }
            }),
        );

    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let temp_dir = std::env::temp_dir().join(format!("velox_autoref_{}", uuid::Uuid::new_v4()));
    let out_dir = temp_dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = out_dir.clone();
    settings.min_split_size_bytes = 256 * 1024;
    mgr.update_settings(settings).await.unwrap();

    // 1. Automatic owner-page refresh triggered automatically on HTTP 403 expiration.
    let mut hdrs = std::collections::HashMap::new();
    hdrs.insert("Referer".to_string(), format!("{}/watch", base));

    let t1 = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/cdn/video.mp4?token=expired_tok1", base),
            filename: Some("auto_recovered.mp4".to_string()),
            kind: Some(DownloadKind::Direct),
            headers: Some(hdrs.clone()),
            max_connections: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();

    let done1 = wait_until_terminal(&mgr, &t1.id).await;
    assert_eq!(done1.status, DownloadStatus::Completed, "err={:?}", done1.error);
    assert!(done1.url.contains("token=fresh_tok2"), "url={}", done1.url);
    assert_eq!(std::fs::read(done1.target_path()).unwrap(), payload);

    // 2. Explicit auto_refresh_from_owner_page swaps expired URL, probes liveness, and resumes cleanly.
    tok2_range_headers.lock().await.clear();
    let t2 = mgr
        .add_download(AddDownloadRequest {
            url: format!("{}/cdn/video.mp4?token=expired_tok1", base),
            filename: Some("partial_resume.mp4".to_string()),
            kind: Some(DownloadKind::Direct),
            headers: Some(hdrs),
            max_connections: Some(1),
            start_immediately: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();

    let _ = mgr
        .confirm_download(
            &t2.id,
            velox_dm::models::ConfirmDownloadRequest {
                filename: Some("partial_resume.mp4".to_string()),
                save_dir: Some(out_dir.clone()),
                category: None,
                queue_name: None,
                max_connections: Some(1),
                description: None,
                remember_category_path: false,
                start_immediately: false,
            },
        )
        .await
        .unwrap();

    let refreshed = mgr.auto_refresh_from_owner_page(&t2.id).await.unwrap();
    assert!(refreshed.url.contains("token=fresh_tok2"));
    assert!(!tok2_range_headers.lock().await.is_empty());
    let done2 = wait_until_terminal(&mgr, &t2.id).await;
    assert_eq!(done2.status, DownloadStatus::Completed, "err={:?}", done2.error);
    assert_eq!(std::fs::read(done2.target_path()).unwrap(), payload);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn cleanup_orphaned_temp_files_removes_stale_and_preserves_live() {
    let temp_dir = std::env::temp_dir().join(format!("velox_cleanup_{}", uuid::Uuid::new_v4()));
    let out_dir = temp_dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = out_dir.clone();
    mgr.update_settings(settings).await.unwrap();

    let live_task = mgr
        .add_download(AddDownloadRequest {
            url: "https://example.com/live.zip".to_string(),
            filename: Some("live.zip".to_string()),
            kind: Some(DownloadKind::Direct),
            start_immediately: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();

    let live_part = live_task.part_path();
    std::fs::create_dir_all(live_part.parent().unwrap()).unwrap();
    let orphan_part = out_dir.join("abandoned.mp4.velox.part");
    let orphan_sabr = out_dir.join("abandoned.mp4.velox.sabr.v");
    let keep_normal = out_dir.join("readme.txt");
    std::fs::write(&live_part, b"live-bytes").unwrap();
    std::fs::write(&orphan_part, b"dead-bytes").unwrap();
    std::fs::write(&orphan_sabr, b"dead-sabr").unwrap();
    std::fs::write(&keep_normal, b"hello").unwrap();

    let removed = mgr
        .cleanup_orphaned_temp_files_older_than(std::time::Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(removed, 2);
    assert!(live_part.exists());
    assert!(keep_normal.exists());
    assert!(!orphan_part.exists());
    assert!(!orphan_sabr.exists());

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn direct_server_ignores_range_200_ok_steps_down_cleanly() {
    use axum::{
        body::Body,
        http::{header, Method, StatusCode},
        response::Response,
        routing::any,
        Router,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let payload: Vec<u8> = (0..(256 * 1024))
        .map(|i| ((i * 131 + 17) % 251) as u8)
        .collect();
    let payload_len = payload.len();
    let get_hits = Arc::new(AtomicUsize::new(0));
    let body_bytes = Arc::new(payload.clone());
    let hits_clone = get_hits.clone();

    let app = Router::new().route(
        "/blob.bin",
        any(move |method: Method| {
            let b = body_bytes.clone();
            let hits = hits_clone.clone();
            async move {
                if method == Method::HEAD {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_LENGTH, b.len().to_string())
                        .header(header::ACCEPT_RANGES, "bytes")
                        .body(Body::empty())
                        .unwrap()
                } else {
                    hits.fetch_add(1, Ordering::Relaxed);
                    // Ignore any `Range` header and always respond `200 OK` full entity.
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_LENGTH, b.len().to_string())
                        .header(header::CONTENT_TYPE, "application/octet-stream")
                        .body(Body::from((*b).clone()))
                        .unwrap()
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let temp_dir = std::env::temp_dir().join(format!("velox_stepdown_{}", uuid::Uuid::new_v4()));
    let out_dir = temp_dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = out_dir.clone();
    settings.min_split_size_bytes = 64 * 1024;
    mgr.update_settings(settings).await.unwrap();

    let task = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{}/blob.bin", addr),
            filename: Some("blob.bin".to_string()),
            kind: Some(DownloadKind::Direct),
            max_connections: Some(4),
            start_immediately: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();

    let done = wait_until_terminal(&mgr, &task.id).await;
    assert_eq!(done.status, DownloadStatus::Completed, "err={:?}", done.error);
    assert_eq!(done.downloaded_bytes, payload_len as u64);
    let on_disk = std::fs::read(done.save_dir.join(&done.filename)).unwrap();
    assert_eq!(on_disk, payload);
    assert!(get_hits.load(Ordering::Relaxed) >= 1);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn html_poisoning_guard_aborts_before_corrupting_file() {
    use axum::{
        body::Body,
        http::{header, Method, StatusCode},
        response::Response,
        routing::any,
        Router,
    };

    let app = Router::new().route(
        "/report.zip",
        any(|method: Method| async move {
            if method == Method::HEAD {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_LENGTH, "4096")
                    .header(header::CONTENT_TYPE, "application/zip")
                    .header(header::ACCEPT_RANGES, "bytes")
                    .body(Body::empty())
                    .unwrap()
            } else {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .body(Body::from("<!DOCTYPE html><html><body>Login required</body></html>"))
                    .unwrap()
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let temp_dir = std::env::temp_dir().join(format!("velox_htmlguard_{}", uuid::Uuid::new_v4()));
    let out_dir = temp_dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = out_dir.clone();
    mgr.update_settings(settings).await.unwrap();

    let task = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{}/report.zip", addr),
            filename: Some("report.zip".to_string()),
            kind: Some(DownloadKind::Direct),
            start_immediately: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();

    let done = wait_until_terminal(&mgr, &task.id).await;
    assert_eq!(done.status, DownloadStatus::Failed);
    let err = done.error.unwrap_or_default();
    assert!(
        err.to_ascii_lowercase().contains("html"),
        "unexpected error: {}",
        err
    );
    assert!(!done.save_dir.join(&done.filename).exists());

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn post_download_and_duplicate_policy_work_end_to_end() {
    use axum::{
        body::to_bytes,
        extract::Request,
        http::{header, Method, StatusCode},
        response::Response,
        routing::any,
        Router,
    };

    let expected_csv = b"date,count\n2026-11-27,42\n".to_vec();
    let csv_clone = expected_csv.clone();

    let app = Router::new().route(
        "/export.php",
        any(move |req: Request| {
            let body_out = csv_clone.clone();
            async move {
                if req.method() != Method::POST {
                    return Response::builder()
                        .status(StatusCode::METHOD_NOT_ALLOWED)
                        .body(axum::body::Body::empty())
                        .unwrap();
                }
                let raw = to_bytes(req.into_body(), 1024 * 64).await.unwrap();
                if raw.as_ref() != b"report=daily&fmt=csv" {
                    return Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .body(axum::body::Body::from("bad body"))
                        .unwrap();
                }
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/csv")
                    .header(header::CONTENT_DISPOSITION, "attachment; filename=\"daily_2026.csv\"")
                    .header(header::CONTENT_LENGTH, body_out.len().to_string())
                    .body(axum::body::Body::from(body_out))
                    .unwrap()
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let temp_dir = std::env::temp_dir().join(format!("velox_postdup_{}", uuid::Uuid::new_v4()));
    let out_dir = temp_dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = out_dir.clone();
    settings.duplicate_policy = velox_dm::models::DuplicatePolicy::ResumeIfIncomplete;
    mgr.update_settings(settings).await.unwrap();

    // 1. Verify POST form download skips HEAD/Range pre-flight and adopts Content-Disposition name.
    let task = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{}/export.php", addr),
            method: Some("POST".to_string()),
            post_body: Some("report=daily&fmt=csv".to_string()),
            start_immediately: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();

    let done = wait_until_terminal(&mgr, &task.id).await;
    assert_eq!(done.status, DownloadStatus::Completed, "err={:?}", done.error);
    assert_eq!(done.filename, "daily_2026.csv");
    assert_eq!(std::fs::read(done.save_dir.join(&done.filename)).unwrap(), expected_csv);

    // 2. Verify DuplicatePolicy::ResumeIfIncomplete deduplicates identical GET URL.
    let dup1 = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{}/item.bin", addr),
            filename: Some("item.bin".to_string()),
            kind: Some(DownloadKind::Direct),
            start_immediately: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    let dup2 = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{}/item.bin", addr),
            filename: Some("item.bin".to_string()),
            kind: Some(DownloadKind::Direct),
            start_immediately: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(dup1.id, dup2.id);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn recovers_on_403_via_no_synt_ref_and_guards_206_start_offset() {
    use axum::{
        Router,
        extract::Request,
        http::{Method, StatusCode, header},
        response::Response,
        routing::any,
    };
    use std::collections::HashMap;

    let payload: Vec<u8> = (0..180_000u32).map(|i| ((i * 19 + 5) % 251) as u8).collect();
    let payload_nosynt = payload.clone();
    let payload_bad206 = payload.clone();

    let app = Router::new()
        .route(
            "/hotlink-strict.bin",
            any(move |req: Request| {
                let data = payload_nosynt.clone();
                async move {
                    if req.method() == Method::HEAD {
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_LENGTH, data.len().to_string())
                            .header(header::ACCEPT_RANGES, "bytes")
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    // Reject any request carrying a synthesized external Referer (IDM noSyntRef scenario).
                    if req.headers().contains_key(header::REFERER) {
                        return Response::builder()
                            .status(StatusCode::FORBIDDEN)
                            .body(axum::body::Body::from("no external referer allowed"))
                            .unwrap();
                    }
                    if let Some(rng) = req.headers().get(header::RANGE).and_then(|v| v.to_str().ok()) {
                        if let Some(spec) = rng.strip_prefix("bytes=") {
                            let mut parts = spec.split('-');
                            let s: usize = parts.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                            let e: usize = parts
                                .next()
                                .and_then(|x| x.parse().ok())
                                .unwrap_or(data.len() - 1)
                                .min(data.len() - 1);
                            return Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(header::CONTENT_RANGE, format!("bytes {}-{}/{}", s, e, data.len()))
                                .header(header::CONTENT_LENGTH, (e - s + 1).to_string())
                                .body(axum::body::Body::from(data[s..=e].to_vec()))
                                .unwrap();
                        }
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_LENGTH, data.len().to_string())
                        .body(axum::body::Body::from(data))
                        .unwrap()
                }
            }),
        )
        .route(
            "/broken-206.bin",
            any(move |req: Request| {
                let data = payload_bad206.clone();
                async move {
                    if req.method() == Method::HEAD {
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_LENGTH, data.len().to_string())
                            .header(header::ACCEPT_RANGES, "bytes")
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    // Misbehaving server: responds `206` with `bytes 0-...` even for non-zero Range requests.
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::CONTENT_RANGE, format!("bytes 0-{}/{}", data.len() - 1, data.len()))
                        .header(header::CONTENT_LENGTH, data.len().to_string())
                        .body(axum::body::Body::from(data))
                        .unwrap()
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let temp_dir = std::env::temp_dir().join(format!("velox_synt206_{}", uuid::Uuid::new_v4()));
    let out_dir = temp_dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut settings = mgr.get_settings().await;
    settings.default_download_dir = out_dir.clone();
    settings.min_split_size_bytes = 32 * 1024;
    settings.default_max_connections = 4;
    mgr.update_settings(settings).await.unwrap();

    let mut hdrs = HashMap::new();
    hdrs.insert("Referer".to_string(), "https://thirdparty-blog.example/post".to_string());
    let t_nosynt = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{}/hotlink-strict.bin", addr),
            headers: Some(hdrs),
            start_immediately: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let d_nosynt = wait_until_terminal(&mgr, &t_nosynt.id).await;
    assert_eq!(d_nosynt.status, DownloadStatus::Completed, "err={:?}", d_nosynt.error);
    assert_eq!(std::fs::read(d_nosynt.target_path()).unwrap(), payload);

    let t_bad206 = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{}/broken-206.bin", addr),
            max_connections: Some(4),
            start_immediately: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let d_bad206 = wait_until_terminal(&mgr, &t_bad206.id).await;
    assert_eq!(d_bad206.status, DownloadStatus::Completed, "err={:?}", d_bad206.error);
    assert_eq!(std::fs::read(d_bad206.target_path()).unwrap(), payload);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn recovers_via_mirror_failover_ua_switch_and_f4m_mpd_inspection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let temp_dir = std::env::temp_dir().join(format!("velox_idm_batch2_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(temp_dir.join("out")).unwrap();
    let mgr = DownloadManager::open(temp_dir.join("state.db")).unwrap();
    let mut cfg = mgr.get_settings().await;
    cfg.default_download_dir = temp_dir.join("out");
    cfg.retry_delay_secs = 0;
    cfg.connection_retries = 3;
    mgr.update_settings(cfg).await.unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let payload: Vec<u8> = (0..32_768).map(|i| (i % 251) as u8).collect();
    let payload_srv = payload.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let p = payload_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let ua_line = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("user-agent:"))
                    .unwrap_or("");

                let (status, ctype, body): (&str, &str, Vec<u8>) = if path.starts_with("/primary.bin") {
                    ("403 Forbidden", "text/plain", b"blocked on primary".to_vec())
                } else if path.starts_with("/mirror.bin") {
                    ("200 OK", "application/octet-stream", p)
                } else if path.starts_with("/ua-gated.bin") {
                    if ua_line.contains("Firefox/") {
                        ("200 OK", "application/octet-stream", p)
                    } else {
                        ("403 Forbidden", "text/plain", b"browser ua required".to_vec())
                    }
                } else if path.starts_with("/entry.mpd") {
                    let xml = format!(
                        r#"<MPD><Location>http://{}/real.mpd?sig=ok</Location></MPD>"#,
                        addr
                    );
                    ("200 OK", "application/dash+xml", xml.into_bytes())
                } else if path.starts_with("/real.mpd") {
                    let xml = format!(
                        r#"<MPD><Period duration="PT2S"><AdaptationSet mimeType="video/mp4"><SegmentTemplate initialisation="http://{}/init.mp4" media="http://{}/seg-$Number$.m4s" startNumber="1" duration="2" timescale="1"/><Representation id="720" width="1280" height="720" bandwidth="1500000"/></AdaptationSet></Period></MPD>"#,
                        addr, addr
                    );
                    ("200 OK", "application/dash+xml", xml.into_bytes())
                } else if path.starts_with("/movie.f4m") {
                    let xml = format!(
                        r#"<?xml version="1.0"?><manifest><baseURL>http://{}/vod/</baseURL><media url="high.mp4" bitrate="2000" width="1920" height="1080"/></manifest>"#,
                        addr
                    );
                    ("200 OK", "application/f4m+xml", xml.into_bytes())
                } else {
                    ("404 Not Found", "text/plain", Vec::new())
                };

                let head = format!(
                    "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    status,
                    ctype,
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                if method != "HEAD" {
                    let _ = sock.write_all(&body).await;
                }
            });
        }
    });

    // 1. Primary 403 -> automatic mirror failover (`Try next server`)
    let t_mirror = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{}/primary.bin", addr),
            mirrors: Some(vec![format!("http://{}/mirror.bin", addr)]),
            max_connections: Some(1),
            start_immediately: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let d_mirror = wait_until_terminal(&mgr, &t_mirror.id).await;
    assert_eq!(d_mirror.status, DownloadStatus::Completed, "err={:?}", d_mirror.error);
    assert_eq!(std::fs::read(d_mirror.target_path()).unwrap(), payload);

    // 2. Chrome UA 403 -> automatic alternate browser UA switch (`Restart type 25`)
    let mut ua_hdr = std::collections::HashMap::new();
    ua_hdr.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 Chrome/134.0.0.0".to_string(),
    );
    let t_ua = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{}/ua-gated.bin", addr),
            headers: Some(ua_hdr),
            max_connections: Some(1),
            start_immediately: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let d_ua = wait_until_terminal(&mgr, &t_ua.id).await;
    assert_eq!(d_ua.status, DownloadStatus::Completed, "err={:?}", d_ua.error);
    assert_eq!(std::fs::read(d_ua.target_path()).unwrap(), payload);

    // 3. MPD `<Location>` redirect + `<SegmentTemplate initialisation=...>` & F4M manifest inspection
    let mpd_vars = mgr
        .inspect_streams(&format!("http://{}/entry.mpd", addr), None)
        .await
        .unwrap();
    assert_eq!(mpd_vars.len(), 1);
    assert_eq!(mpd_vars[0].resolution.as_deref(), Some("1280x720"));

    let f4m_vars = mgr
        .inspect_streams(&format!("http://{}/movie.f4m", addr), None)
        .await
        .unwrap();
    assert_eq!(f4m_vars.len(), 1);
    assert!(f4m_vars[0].url.ends_with("/vod/high.mp4"));

    let _ = std::fs::remove_dir_all(&temp_dir);
}
