use crate::coordinator::{CoordinatorOptions, run_daemon};
use crate::engine::{EngineEvent, GlobalLimiter, TaskRunContext, run_download_task};
use crate::http::{
    CredentialPolicy, HttpClients, allow_hf_auth, build_hop_headers, send_with_redirects,
};
use crate::storage::Storage;
use crate::win32;
use futures_util::{SinkExt, StreamExt};
use ghostdl_core::IPC_PROTOCOL_VERSION;
use ghostdl_core::config::{AppConfig, ConflictPolicy, GITHUB_SITES, ProxyConfig, ThemeMode};
use ghostdl_core::ipc::{
    ClientFrame, ClientRole, IpcClientMsg, IpcServerMsg, ServerFrame, encode_ipc_frame,
    validate_ipc_frame_len,
};
use ghostdl_core::segment::{decode_and_validate_ghd, total_completed_bytes};
use ghostdl_core::task::{CreateTaskSpec, ProviderKind, TaskAction, TaskRecord, TaskStatus};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use crate::scheduler::ConnectionPool;
use tokio_tungstenite::client_async_with_config;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_util::sync::CancellationToken;
use url::Url;

#[test]
fn long_checkpoint_and_publish_paths_keep_the_download_and_no_replace_policy() {
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let folder = tmp.path().join("nested".repeat(16));
    fs::create_dir_all(&folder).unwrap();
    let name = format!("{}.tar.gz", "资料🎉".repeat(43));
    let checkpoint = folder.join(format!("{name}.tsk_123.ghostdl.ghd"));
    let partial = folder.join(format!("{name}.tsk_123.ghostdl.part"));
    let output = folder.join(name);
    assert!(output.to_string_lossy().encode_utf16().count() >= 260);
    for bytes in [b"first", b"later"] {
        crate::storage::atomic_write_bytes(&checkpoint, bytes).unwrap();
        assert_eq!(fs::read(&checkpoint).unwrap().as_slice(), bytes);
    }
    fs::write(&partial, b"download").unwrap();
    fs::write(&output, b"existing").unwrap();
    assert!(win32::move_file_no_replace(&partial, &output).is_err());
    assert_eq!(fs::read(&output).unwrap().as_slice(), b"existing");
    let identity = crate::outputs::identity(&partial).unwrap();
    win32::move_file_no_replace(&partial, &output.with_extension("new")).unwrap();
    assert_eq!(crate::outputs::identity(&output.with_extension("new")).unwrap(), identity);
    assert!(!partial.exists());
}

fn make_payload(size: usize) -> Vec<u8> {
    (0..size)
        .map(|i| ((i.wrapping_mul(37).wrapping_add(i >> 8).wrapping_add(13)) & 0xFF) as u8)
        .collect()
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

async fn start_mock_http_server(
    data: Arc<Vec<u8>>,
    support_range: bool,
    throttle_delay: Option<Duration>,
    throttle_flag: Arc<AtomicBool>,
) -> (SocketAddr, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel = CancellationToken::new();
    let c = cancel.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = c.cancelled() => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { break };
                    let d = data.clone();
                    let tf = throttle_flag.clone();
                    let c2 = c.clone();
                    tokio::spawn(async move {
                        handle_mock_http(stream, d, support_range, throttle_delay, tf, c2).await;
                    });
                }
            }
        }
    });

    (addr, cancel)
}

async fn read_http_request(stream: &mut TcpStream) -> Option<(String, BTreeMap<String, String>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16384 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let req_line = lines.next()?.to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some((req_line, headers))
}

async fn handle_mock_http(
    mut stream: TcpStream,
    data: Arc<Vec<u8>>,
    support_range: bool,
    throttle_delay: Option<Duration>,
    throttle_flag: Arc<AtomicBool>,
    cancel: CancellationToken,
) {
    let Some((req_line, headers)) = read_http_request(&mut stream).await else {
        return;
    };
    let total = data.len();
    let etag = "\"ghostdl-test-etag\"";

    let (status, range_hdr, slice_start, slice_end) = if support_range {
        if let Some(raw_range) = headers.get("range") {
            let spec = raw_range.strip_prefix("bytes=").unwrap_or("");
            let (s_str, e_str) = spec.split_once('-').unwrap_or(("0", ""));
            let start = s_str.parse::<usize>().unwrap_or(0);
            let end = if e_str.is_empty() {
                total.saturating_sub(1)
            } else {
                e_str.parse::<usize>().unwrap_or(total.saturating_sub(1))
            }
            .min(total.saturating_sub(1));
            if start >= total || start > end {
                let hdr = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                return;
            }
            (
                "206 Partial Content",
                Some(format!("bytes {start}-{end}/{total}")),
                start,
                end + 1,
            )
        } else {
            ("200 OK", None, 0, total)
        }
    } else {
        ("200 OK", None, 0, total)
    };

    let body_len = slice_end - slice_start;
    let mut resp = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {body_len}\r\nETag: {etag}\r\nConnection: close\r\n"
    );
    if req_line.starts_with("GET /disposition ") {
        resp.push_str("Content-Disposition: attachment; filename=\"paper.pdf\"\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n");
    }
    if support_range {
        resp.push_str("Accept-Ranges: bytes\r\n");
    }
    if let Some(cr) = range_hdr {
        resp.push_str(&format!("Content-Range: {cr}\r\n"));
    }
    resp.push_str("\r\n");
    if stream.write_all(resp.as_bytes()).await.is_err() {
        return;
    }

    let chunk_size = if throttle_delay.is_some() && throttle_flag.load(Ordering::Relaxed) {
        16 * 1024
    } else {
        64 * 1024
    };
    let mut pos = slice_start;
    while pos < slice_end {
        let end = (pos + chunk_size).min(slice_end);
        if stream.write_all(&data[pos..end]).await.is_err() {
            return;
        }
        pos = end;
        if let Some(d) = throttle_delay {
            if throttle_flag.load(Ordering::Relaxed) {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(d) => {}
                }
            }
        }
    }
}

pub(crate) fn make_test_record(dir: &std::path::Path, url: String, name: &str, workers: u16) -> TaskRecord {
    let tid = win32::generate_id("tsk");
    TaskRecord {
        schema_version: 1,
        options:Default::default(),
        task_id: tid.clone(),
        generation: 1,
        source_url: url,
        resolved_url: None,
        headers: BTreeMap::new(),
        provider: ProviderKind::Direct,
        name: name.to_string(),
        output_folder: dir.to_path_buf(),
        partial_path: dir.join(format!("{name}.{tid}.ghostdl.part")),
        progress_path: dir.join(format!("{name}.{tid}.ghostdl.ghd")),
        status: TaskStatus::Probing,
        created_at: 1_700_000_000,
        updated_at: 1_700_000_000,
        completed_at: None,
        file_size: None,
        received_bytes: 0,
        supports_range: false,
        requested_workers: workers,
        has_explicit_name: true,
        conflict_policy: ConflictPolicy::Rename,
        output_owned: false,
        validator: Default::default(),
        pinned_revision: None,
        expected_sha256: None,
        active_route: String::new(),
        checkpoint_generation: 0,
        last_error: None,
    }
}

#[tokio::test]
async fn multi_segment_ranged_download_matches_sha256() {
    let payload = Arc::new(make_payload(1024 * 1024 + 137));
    let expected_sha = sha256_hex(&payload);
    let (addr, server_cancel) =
        start_mock_http_server(payload.clone(), true, None, Arc::new(AtomicBool::new(false))).await;

    let tmp = tempfile::tempdir().unwrap();
    let storage = Storage::open(tmp.path().join("data")).unwrap();
    let dl_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).unwrap();

    let mut cfg = AppConfig::default();
    cfg.download_folder = dl_dir.clone();
    cfg.min_segment_bytes = 256 * 1024;
    cfg.initial_workers = 4;
    cfg.max_workers = 4;
    cfg.auto_speedup = false;

    let url = format!("http://{addr}/blob.bin");
    let rec = make_test_record(&dl_dir, url, "blob.bin", 4);
    let out_path = rec.output_path();
    let progress_path = rec.progress_path.clone();

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let ctx = TaskRunContext {
        record: rec,
        files: Default::default(),
        config: cfg,
        clients: HttpClients::build(&ProxyConfig::default()).unwrap(),
        hf_token: None,
        storage,
        limiter: Arc::new(GlobalLimiter::new(None)),
        worker_budget: Arc::new(ConnectionPool::new(8)),
        cancel: CancellationToken::new(),
        events_tx: ev_tx,
    };

    run_download_task(ctx).await;
    server_cancel.cancel();

    let mut completed = None;
    while let Ok(ev) = ev_rx.try_recv() {
        if let EngineEvent::Completed { record, .. } = ev {
            completed = Some(record);
        }
    }
    let rec = completed.expect("task should complete");
    assert!(rec.supports_range);
    assert_eq!(rec.file_size, Some(payload.len() as u64));
    let actual = std::fs::read(&out_path).unwrap();
    assert_eq!(sha256_hex(&actual), expected_sha);
    assert!(!progress_path.exists());
}

#[tokio::test]
async fn pause_persists_ghd_checkpoint_and_resume_completes_sha256() {
    let payload = Arc::new(make_payload(1024 * 1024));
    let expected_sha = sha256_hex(&payload);
    let throttle = Arc::new(AtomicBool::new(true));
    let (addr, server_cancel) = start_mock_http_server(
        payload.clone(),
        true,
        Some(Duration::from_millis(25)),
        throttle.clone(),
    )
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let storage = Storage::open(tmp.path().join("data")).unwrap();
    let dl_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).unwrap();

    let mut cfg = AppConfig::default();
    cfg.download_folder = dl_dir.clone();
    cfg.min_segment_bytes = 256 * 1024;
    cfg.initial_workers = 2;
    cfg.max_workers = 2;
    cfg.auto_speedup = false;

    let url = format!("http://{addr}/paused.bin");
    let rec = make_test_record(&dl_dir, url, "paused.bin", 2);
    let partial_path = rec.partial_path.clone();
    let progress_path = rec.progress_path.clone();
    let out_path = rec.output_path();

    let cancel = CancellationToken::new();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let clients = HttpClients::build(&ProxyConfig::default()).unwrap();
    let limiter = Arc::new(GlobalLimiter::new(None));
    let budget = Arc::new(ConnectionPool::new(8));

    let ctx = TaskRunContext {
        record: rec,
        files: Default::default(),
        config: cfg.clone(),
        clients: clients.clone(),
        hf_token: None,
        storage: storage.clone(),
        limiter: limiter.clone(),
        worker_budget: budget.clone(),
        cancel: cancel.clone(),
        events_tx: ev_tx,
    };

    let task = tokio::spawn(run_download_task(ctx));

    // Wait until some bytes have committed, then pause.
    let paused_rec = loop {
        let ev = tokio::time::timeout(Duration::from_secs(10), ev_rx.recv())
            .await
            .expect("event timeout")
            .expect("channel closed");
        match ev {
            EngineEvent::Progress { received_bytes, .. } if received_bytes > 0 => {
                cancel.cancel();
            }
            EngineEvent::Paused { record, .. } => break record,
            EngineEvent::Failed { record, .. } => panic!("unexpected failure: {:?}", record.last_error),
            EngineEvent::Completed { .. } => panic!("finished before pause"),
            _ => {}
        }
    };
    task.await.unwrap();

    assert!(partial_path.exists());
    assert!(progress_path.exists());
    let ghd_bytes = std::fs::read(&progress_path).unwrap();
    let segs = decode_and_validate_ghd(&ghd_bytes, payload.len() as u64, 64).unwrap();
    let committed = total_completed_bytes(&segs);
    assert!(committed > 0 && committed < payload.len() as u64);
    assert_eq!(paused_rec.received_bytes, committed);

    // Resume without throttling.
    throttle.store(false, Ordering::Relaxed);
    let mut resume_rec = paused_rec;
    resume_rec.generation += 1;
    resume_rec.status = TaskStatus::Probing;
    let (ev_tx2, mut ev_rx2) = mpsc::unbounded_channel();
    let ctx2 = TaskRunContext {
        record: resume_rec,
        files: Default::default(),
        config: cfg,
        clients,
        hf_token: None,
        storage,
        limiter,
        worker_budget: budget,
        cancel: CancellationToken::new(),
        events_tx: ev_tx2,
    };
    run_download_task(ctx2).await;
    server_cancel.cancel();

    let mut done = false;
    while let Ok(ev) = ev_rx2.try_recv() {
        if let EngineEvent::Completed { .. } = ev {
            done = true;
        }
    }
    assert!(done, "resumed task must complete");
    let actual = std::fs::read(&out_path).unwrap();
    assert_eq!(sha256_hex(&actual), expected_sha);
    assert!(!progress_path.exists());
    assert!(!partial_path.exists());
}

#[tokio::test]
async fn non_range_server_falls_back_to_sequential_and_matches_sha256() {
    let payload = Arc::new(make_payload(200 * 1024 + 55));
    let expected_sha = sha256_hex(&payload);
    let (addr, server_cancel) =
        start_mock_http_server(payload.clone(), false, None, Arc::new(AtomicBool::new(false))).await;

    let tmp = tempfile::tempdir().unwrap();
    let storage = Storage::open(tmp.path().join("data")).unwrap();
    let dl_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).unwrap();

    let url = format!("http://{addr}/seq.bin");
    let rec = make_test_record(&dl_dir, url, "seq.bin", 4);
    let out_path = rec.output_path();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let ctx = TaskRunContext {
        record: rec,
        files: Default::default(),
        config: AppConfig::default(),
        clients: HttpClients::build(&ProxyConfig::default()).unwrap(),
        hf_token: None,
        storage,
        limiter: Arc::new(GlobalLimiter::new(None)),
        worker_budget: Arc::new(ConnectionPool::new(4)),
        cancel: CancellationToken::new(),
        events_tx: ev_tx,
    };
    run_download_task(ctx).await;
    server_cancel.cancel();

    let mut completed = None;
    while let Ok(ev) = ev_rx.try_recv() {
        if let EngineEvent::Completed { record, .. } = ev {
            completed = Some(record);
        }
    }
    let rec = completed.expect("sequential task should complete");
    assert!(!rec.supports_range);
    let actual = std::fs::read(&out_path).unwrap();
    assert_eq!(sha256_hex(&actual), expected_sha);
}

#[tokio::test]
async fn github_proxy_strips_auth_and_cookie_headers_on_hops() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(std::sync::Mutex::new(Vec::<BTreeMap<String, String>>::new()));
    let cap_srv = captured.clone();

    tokio::spawn(async move {
        for i in 0..2 {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            let Some((_, hdrs)) = read_http_request(&mut stream).await else { continue };
            cap_srv.lock().unwrap().push(hdrs);
            let resp = if i == 0 {
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string()
            };
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let mut user_headers = BTreeMap::new();
    user_headers.insert("Authorization".to_string(), "Bearer secret-gh".to_string());
    user_headers.insert("Proxy-Authorization".to_string(), "Basic xxx".to_string());
    user_headers.insert("Cookie".to_string(), "session=abc".to_string());
    user_headers.insert("Cookie2".to_string(), "foo=bar".to_string());
    user_headers.insert("X-Api-Key".to_string(), "key123".to_string());
    user_headers.insert("Referer".to_string(), "https://private.example/secret".to_string());

    let clients = HttpClients::build(&ProxyConfig::default()).unwrap();
    let url = format!("http://{addr}/gh-proxy");
    let (resp, _) = send_with_redirects(
        &clients.direct,
        &url,
        &user_headers,
        &CredentialPolicy::Anonymous,
        &[],
        Some(Duration::from_secs(5)),
    )
    .await
    .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    let hops = captured.lock().unwrap();
    assert_eq!(hops.len(), 2);
    for hdrs in hops.iter() {
        for forbidden in [
            "authorization",
            "proxy-authorization",
            "cookie",
            "cookie2",
            "x-api-key",
            "referer",
        ] {
            assert!(
                !hdrs.contains_key(forbidden),
                "header {forbidden} leaked on anonymous hop: {hdrs:?}"
            );
        }
    }
}

#[test]
fn custom_headers_stay_at_their_origin_even_with_default_mirrors() {
    let default_cfg = AppConfig::default();
    assert!(default_cfg.github.enabled && default_cfg.huggingface.enabled);
    let original = Url::parse("https://example.org/private").unwrap();
    let redirect = Url::parse("https://cdn.example.org/file").unwrap();
    let headers = BTreeMap::from([
        ("X-Company-Session".to_owned(), "private".to_owned()),
        ("Referer".to_owned(), "https://example.org/account".to_owned()),
    ]);
    let same = build_hop_headers(&headers, &original, &original, &CredentialPolicy::OriginalOriginOnly(original.origin()), &[]);
    assert!(same.contains_key("x-company-session"));
    for policy in [CredentialPolicy::OriginalOriginOnly(original.origin()), CredentialPolicy::Anonymous] {
        let out = build_hop_headers(&headers, &original, &redirect, &policy, &[]);
        assert!(!out.contains_key("x-company-session") && !out.contains_key("referer"));
        assert!(out.contains_key("user-agent"));
        // The payload request starts on the final CDN host, unlike the initial probe.
        let payload=build_hop_headers(&headers,&redirect,&redirect,&policy,&[("range","bytes=1-")]);
        assert!(!payload.contains_key("x-company-session") && !payload.contains_key("referer"));
        assert!(payload.contains_key("range"));
    }
    assert!(crate::http::parse_http_url("https://user@example.org/file").is_err());
}

#[tokio::test]
async fn public_github_plan_chooses_one_mirror_without_network_io() {
    let cfg=AppConfig::default();
    let clients=HttpClients::build(&cfg.proxy).unwrap();
    let url="https://github.com/owner/sample/releases/download/v1/test.zip";
    let plan=tokio::time::timeout(Duration::from_millis(150),
        crate::providers::plan_download(&clients,url,&BTreeMap::new(),&cfg,None,None)).await.unwrap().unwrap();
    assert_eq!(plan.candidates.len(),2);
    assert!(plan.candidates[0].is_mirror);
    assert_eq!(plan.candidates[1].url,url);
    assert!(!plan.candidates[1].is_mirror);
}

#[test]
fn paper_and_wrapped_links_are_resolved_before_routing(){
    use base64::Engine as _;
    let settings=Default::default();
    let translated=crate::link_packs::resolve("https://arxiv.org/abs/2501.12345",&settings).unwrap().unwrap();
    assert!(translated.url.starts_with("https://arxiv.org/pdf/2501.12345"));
    assert!(translated.filename.unwrap().ends_with(".pdf"));
    let payload=base64::engine::general_purpose::STANDARD.encode(b"AAhttps://example.org/archive.zipZZ");
    let result=crate::link_packs::resolve(&format!("thunder://{payload}"),&settings).unwrap().unwrap();
    assert_eq!(result.url,"https://example.org/archive.zip");
}

#[tokio::test]
async fn private_provider_links_never_start_a_mirror_race() {
    let mut cfg = AppConfig::default();
    cfg.github.enabled = true;
    cfg.huggingface.enabled = true;
    let clients = HttpClients::build(&cfg.proxy).unwrap();
    for url in [
        "https://github.com/test/project/releases/download/v1/file.zip?arbitrary_signature=value",
        "https://huggingface.co/test/project/resolve/main/file.zip?authorization=value",
    ] {
        let plan = crate::providers::plan_download(&clients, url, &BTreeMap::new(), &cfg, None, None)
            .await.unwrap();
        assert_eq!(plan.candidates.len(), 1);
        assert_eq!(plan.candidates[0].url, url);
        assert!(!plan.candidates[0].is_mirror);
    }
}

#[test]
fn huggingface_bearer_token_origin_scoping() {
    let official = Url::parse("https://huggingface.co/org/repo/resolve/main/file.bin").unwrap();
    let trusted = Url::parse("https://hf-trusted.example").unwrap();
    let trusted_file = Url::parse("https://hf-trusted.example/org/repo/resolve/main/file.bin").unwrap();
    let untrusted_cdn = Url::parse("https://cdn-lfs.huggingface.co/blob/123").unwrap();
    let downgrade_http = Url::parse("http://huggingface.co/org/repo/resolve/main/file.bin").unwrap();

    assert!(allow_hf_auth(&official, None));
    assert!(allow_hf_auth(&trusted_file, Some(&trusted)));
    assert!(!allow_hf_auth(&trusted_file, None));
    assert!(!allow_hf_auth(&untrusted_cdn, Some(&trusted)));
    assert!(!allow_hf_auth(&downgrade_http, Some(&trusted)));

    let policy = CredentialPolicy::TrustedHuggingFaceOrigins {
        trusted_mirror: Some(trusted.clone()),
        hf_token: Some("hf_secret_token".to_string()),
    };
    let user = BTreeMap::new();

    let h_official = build_hop_headers(&user, &official, &official, &policy, &[]);
    assert_eq!(
        h_official.get("authorization").and_then(|v| v.to_str().ok()),
        Some("Bearer hf_secret_token")
    );

    let h_trusted = build_hop_headers(&user, &official, &trusted_file, &policy, &[]);
    assert_eq!(
        h_trusted.get("authorization").and_then(|v| v.to_str().ok()),
        Some("Bearer hf_secret_token")
    );

    let h_cdn = build_hop_headers(&user, &official, &untrusted_cdn, &policy, &[]);
    assert!(h_cdn.get("authorization").is_none());

    let h_http = build_hop_headers(&user, &official, &downgrade_http, &policy, &[]);
    assert!(h_http.get("authorization").is_none());
}

async fn ipc_connect(pipe_name: &str) -> NamedPipeClient {
    for _ in 0..40 {
        if let Ok(c) = ClientOptions::new().open(pipe_name) {
            return c;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("failed to connect to named pipe {pipe_name}");
}

#[tokio::test]
async fn launcher_never_receives_hello_if_shutdown_wins_before_registration() {
    use crate::ipc_server::{IpcCommand, run_ipc_server};

    let name = format!(r"\\.\pipe\{}", win32::generate_id("pending-launcher"));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let stop = CancellationToken::new();
    let server = tokio::spawn(run_ipc_server(
        name.clone(), "test".into(), false, tx, stop.clone(), stop.child_token(),
    ));
    let mut pipe = ipc_connect(&name).await;
    ipc_send(&mut pipe, 1, IpcClientMsg::Hello {
        client_id: "launcher".into(), role: ClientRole::Launcher,
    }).await;
    let Some(IpcCommand::LauncherConnected { ready, .. }) =
        tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap()
    else { panic!("missing launcher registration") };
    // The coordinator already selected idle shutdown, so it drops the request.
    drop(ready);
    let read = tokio::time::timeout(Duration::from_secs(2), pipe.read_u8()).await;
    assert!(read.expect("launcher connection left open").is_err());
    stop.cancel();
    server.await.unwrap().unwrap();
}

async fn ipc_send(pipe: &mut NamedPipeClient, req_id: u64, command: IpcClientMsg) {
    let frame = ClientFrame {
        version: IPC_PROTOCOL_VERSION,
        request_id: req_id,
        command,
    };
    let bytes = encode_ipc_frame(&frame).unwrap();
    pipe.write_all(&bytes).await.unwrap();
    pipe.flush().await.unwrap();
}

async fn ipc_recv(pipe: &mut NamedPipeClient) -> ServerFrame {
    let mut len_buf = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(5), pipe.read_exact(&mut len_buf))
        .await
        .expect("ipc read len timeout")
        .unwrap();
    let len = validate_ipc_frame_len(u32::from_le_bytes(len_buf)).unwrap();
    let mut buf = vec![0u8; len];
    tokio::time::timeout(Duration::from_secs(5), pipe.read_exact(&mut buf))
        .await
        .expect("ipc read body timeout")
        .unwrap();
    serde_json::from_slice(&buf).unwrap()
}

async fn ipc_recv_reply(pipe: &mut NamedPipeClient, expected_req_id: u64) -> ServerFrame {
    loop {
        let f = ipc_recv(pipe).await;
        if f.request_id == Some(expected_req_id) {
            return f;
        }
    }
}

async fn ws_connect(
    port: u16,
    origin: Option<&str>,
) -> Result<
    tokio_tungstenite::WebSocketStream<TcpStream>,
    tokio_tungstenite::tungstenite::Error,
> {
    let tcp = TcpStream::connect(format!("127.0.0.1:{port}")).await.unwrap();
    let mut req = format!("ws://127.0.0.1:{port}/").into_client_request().unwrap();
    if let Some(o) = origin {
        req.headers_mut()
            .insert("Origin", HeaderValue::from_str(o).unwrap());
    }
    let (ws, _) = client_async_with_config(req, tcp, None).await?;
    Ok(ws)
}

async fn ws_recv_json(
    ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    seen_types: &mut Vec<String>,
) -> serde_json::Value {
    loop {
        let item = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("ws recv timeout")
            .expect("ws stream ended")
            .expect("ws error");
        if let Message::Text(t) = item {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            if let Some(ty) = v.get("type").and_then(|s| s.as_str()) {
                seen_types.push(ty.to_string());
            }
            return v;
        }
    }
}

#[tokio::test]
async fn daemon_ipc_and_browser_ws_v2_full_protocol_suite() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let dl_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let pipe_name = format!(r"\\.\pipe\GhostDownloaderRS.Test.{}", win32::generate_id("p"));
    let shutdown = CancellationToken::new();

    // Seed default download folder so created tasks write into temp dir.
    let storage = Storage::open(data_dir.clone()).unwrap();
    let mut seed_cfg = storage.load_or_init_config().unwrap();
    seed_cfg.download_folder = dl_dir.clone();
    seed_cfg.auto_speedup = false;
    seed_cfg.min_segment_bytes = 256 * 1024;
    storage.save_config(&seed_cfg).unwrap();

    // Local file server for WS create_task and IPC CreateTask tests.
    let payload = Arc::new(make_payload(256 * 1024));
    let expected_sha = sha256_hex(&payload);
    let throttle = Arc::new(AtomicBool::new(false));
    let (http_addr, http_cancel) = start_mock_http_server(
        payload.clone(),
        true,
        Some(Duration::from_millis(40)),
        throttle.clone(),
    )
    .await;

    let opts = CoordinatorOptions {
        data_dir,
        pipe_name: pipe_name.clone(),
        enable_ui_launch: false,
        enable_autostart_sync: false,
        agent_mode: false,
        auto_exit_override: Some(false),
        idle_exit_override: None,
        ws_port_override: Some(0),
        startup_route: None,
        startup_urls: Vec::new(),
        tray_rx: None,
        tray_handle: None,
        shutdown_token: shutdown.clone(),
    };
    let daemon_task = tokio::spawn(run_daemon(opts));

    // --- IPC Named-Pipe roundtrip ---
    let mut ipc = ipc_connect(&pipe_name).await;
    ipc_send(
        &mut ipc,
        1,
        IpcClientMsg::Hello {
            client_id: "test-ui".to_string(),
            role: ClientRole::Ui,
        },
    )
    .await;
    let ack = ipc_recv_reply(&mut ipc, 1).await;
    assert!(matches!(ack.message, IpcServerMsg::HelloAck { .. }));

    // Initial State push for Ui role.
    let init_state_frame = ipc_recv(&mut ipc).await;
    assert!(matches!(init_state_frame.message, IpcServerMsg::State(_)));

    // Explicit GetState.
    ipc_send(&mut ipc, 2, IpcClientMsg::GetState).await;
    let state_frame = ipc_recv_reply(&mut ipc, 2).await;
    let app_state = match state_frame.message {
        IpcServerMsg::State(s) => s,
        other => panic!("expected State, got {other:?}"),
    };
    assert_eq!(app_state.config_revision, 1);
    assert_eq!(app_state.github_sites.len(), GITHUB_SITES.len());
    let ws_port = app_state.listen_state.port.expect("ws listener should bind");
    let state_rev_before_save = state_frame.revision;

    // SaveConfig conflict check (stale revision).
    let mut modified_cfg = app_state.config.clone();
    modified_cfg.max_active_tasks = 5;
    ipc_send(
        &mut ipc,
        3,
        IpcClientMsg::SaveConfig {
            expected_revision: 99,
            config: modified_cfg.clone(),
        },
    )
    .await;
    let err_frame = ipc_recv_reply(&mut ipc, 3).await;
    assert!(matches!(err_frame.message, IpcServerMsg::Error(_)));

    // SaveConfig valid revision.
    ipc_send(
        &mut ipc,
        4,
        IpcClientMsg::SaveConfig {
            expected_revision: 1,
            config: modified_cfg,
        },
    )
    .await;
    let save_ack = ipc_recv_reply(&mut ipc, 4).await;
    assert!(matches!(save_ack.message, IpcServerMsg::Ack));
    assert!(save_ack.revision > state_rev_before_save);

    // IPC CreateTask -> completes with exact SHA-256.
    let mut task_headers = BTreeMap::new();
    task_headers.insert("X-Custom".to_string(), "val1".to_string());
    ipc_send(
        &mut ipc,
        5,
        IpcClientMsg::CreateTask(CreateTaskSpec {
            url: format!("http://{http_addr}/ipc_file.bin"),
            filename: Some("ipc_file.bin".to_string()),
            folder: Some(dl_dir.clone()),
            headers: task_headers.clone(),
            workers: Some(2),
            conflict_policy: None,
            draft_id: None,
            auto_start: true,
        }),
    )
    .await;
    let ipc_created = ipc_recv_reply(&mut ipc, 5).await;
    let ipc_tid = match ipc_created.message {
        IpcServerMsg::Created {
            task_id,
            drafted,
            draft_id,
        } => {
            assert!(!drafted);
            assert!(draft_id.is_none());
            task_id
        }
        other => panic!("expected Created, got {other:?}"),
    };
    let ipc_out = dl_dir.join("ipc_file.bin");
    for _ in 0..80 {
        if ipc_out.exists() && std::fs::metadata(&ipc_out).map(|m| m.len()).unwrap_or(0) == payload.len() as u64 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(sha256_hex(&std::fs::read(&ipc_out).unwrap()), expected_sha);
    assert!(!ipc_tid.is_empty());

    ipc_send(&mut ipc, 6, IpcClientMsg::GetState).await;
    let after_done = match ipc_recv_reply(&mut ipc, 6).await.message {
        IpcServerMsg::State(s) => s,
        other => panic!("expected State, got {other:?}"),
    };
    assert_eq!(after_done.config_revision, 2);
    let done_task = after_done.tasks.iter().find(|t| t.task_id == ipc_tid).unwrap();
    assert_eq!(done_task.requested_workers, 2);
    assert_eq!(done_task.generation, 1);
    assert!(done_task.completed_at.is_some());
    assert_eq!(done_task.headers, task_headers);

    // --- WebSocket v2 protocol suite ---
    let mut seen_types = Vec::<String>::new();

    // The unmodified 3.x background worker first runs fetch(..., {mode:
    // "no-cors"}). A successful WebSocket handshake alone is insufficient.
    let mut discovery = TcpStream::connect(("127.0.0.1", ws_port)).await.unwrap();
    discovery.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r").await.unwrap();
    tokio::task::yield_now().await;
    discovery.write_all(b"\n\r\n").await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(1), discovery.read_to_string(&mut response))
        .await.unwrap().unwrap();
    assert!(response.starts_with("HTTP/1.1 204 No Content\r\n"));
    assert_eq!(response.split_once("\r\n\r\n").unwrap().1, "");
    assert!(!response.contains("Access-Control-Allow-Origin"));

    // 1. Origin rejection (403 Forbidden for normal web page origin).
    let evil_res = ws_connect(ws_port, Some("https://evil.example")).await;
    match evil_res {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status().as_u16(), 403);
        }
        other => panic!("expected 403 Forbidden for evil origin, got {other:?}"),
    }

    // 2. PairRequest approve flow (allowed extension origin).
    let mut ws_pair = ws_connect(ws_port, Some("chrome-extension://testext"))
        .await
        .expect("extension origin must be allowed");
    ws_pair
        .send(Message::Text(
            serde_json::json!({
                "type": "pair_request",
                "requestId": "p_ok",
                "protocolVersion": 2,
                "extensionVersion": "2.4.1",
                "clientKind": "browser_extension"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    // Read PairRequestChanged from IPC UI.
    let pair_handle = loop {
        let f = ipc_recv(&mut ipc).await;
        if let IpcServerMsg::PairRequestChanged(Some(view)) = f.message {
            assert_eq!(view.request_id, "p_ok");
            break view.handle;
        }
    };
    ipc_send(&mut ipc, 10, IpcClientMsg::ApprovePair { handle: pair_handle }).await;
    let appr_ack = ipc_recv_reply(&mut ipc, 10).await;
    assert!(matches!(appr_ack.message, IpcServerMsg::Ack));

    let pair_res = ws_recv_json(&mut ws_pair, &mut seen_types).await;
    assert_eq!(pair_res["type"], "pair_result");
    assert_eq!(pair_res["requestId"], "p_ok");
    assert_eq!(pair_res["ok"], true);
    let pair_token = pair_res["token"].as_str().unwrap().to_string();
    assert!(!pair_token.is_empty());

    // 3. PairRequest reject flow.
    ws_pair
        .send(Message::Text(
            serde_json::json!({
                "type": "pair_request",
                "requestId": "p_no",
                "protocolVersion": 2
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let pair_handle2 = loop {
        let f = ipc_recv(&mut ipc).await;
        if let IpcServerMsg::PairRequestChanged(Some(view)) = f.message {
            assert_eq!(view.request_id, "p_no");
            break view.handle;
        }
    };
    ipc_send(&mut ipc, 11, IpcClientMsg::RejectPair { handle: pair_handle2 }).await;
    let _ = ipc_recv_reply(&mut ipc, 11).await;
    let pair_rej = ws_recv_json(&mut ws_pair, &mut seen_types).await;
    assert_eq!(pair_rej["type"], "pair_result");
    assert_eq!(pair_rej["ok"], false);
    assert!(pair_rej.get("token").is_none());

    // 4. Hello auth failure (wrong token) and protocol mismatch.
    let mut ws_bad = ws_connect(ws_port, None).await.unwrap();
    ws_bad
        .send(Message::Text(
            serde_json::json!({
                "type": "hello",
                "requestId": "h_bad_ver",
                "protocolVersion": 1,
                "token": pair_token
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let bad_ver = ws_recv_json(&mut ws_bad, &mut seen_types).await;
    assert_eq!(bad_ver["type"], "error");
    assert_eq!(bad_ver["code"], "protocol_mismatch");

    let mut ws_bad2 = ws_connect(ws_port, None).await.unwrap();
    ws_bad2
        .send(Message::Text(
            serde_json::json!({
                "type": "hello",
                "requestId": "h_bad_tok",
                "protocolVersion": 2,
                "token": "wrong-token"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let bad_tok = ws_recv_json(&mut ws_bad2, &mut seen_types).await;
    assert_eq!(bad_tok["type"], "error");
    assert_eq!(bad_tok["code"], "unauthorized");

    // 5. Hello auth success + authenticated metadata exposed in ListenState.sessions + SubscribeTasks.
    let mut ws = ws_connect(ws_port, None).await.unwrap();
    ws.send(Message::Text(
        serde_json::json!({
            "type": "hello",
            "protocolVersion": 2,
            "token": pair_token,
            "extensionVersion": "3.0.2",
            "clientKind": "chromium",
            "installType": "normal"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let hello_ack = ws_recv_json(&mut ws, &mut seen_types).await;
    assert_eq!(hello_ack["type"], "hello_ack");
    assert_eq!(hello_ack["protocolVersion"], 2);
    assert_eq!(hello_ack["capabilities"]["taskSnapshots"], true);

    ipc_send(&mut ipc, 12, IpcClientMsg::GetState).await;
    let ls_state = match ipc_recv_reply(&mut ipc, 12).await.message {
        IpcServerMsg::State(s) => s,
        other => panic!("expected State, got {other:?}"),
    };
    assert_eq!(ls_state.listen_state.sessions.len(), 1);
    assert_eq!(ls_state.listen_state.sessions[0].version, "3.0.2");
    assert_eq!(ls_state.listen_state.sessions[0].client_kind, "chromium");
    assert_eq!(ls_state.listen_state.sessions[0].install_type, "normal");

    ws.send(Message::Text(
        serde_json::json!({ "type": "subscribe_tasks" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let snap0 = ws_recv_json(&mut ws, &mut seen_types).await;
    assert_eq!(snap0["type"], "task_snapshot");

    // 6. CreateTask: CREATED -> verify create_task_result arrives BEFORE task_snapshot!
    throttle.store(true, Ordering::Relaxed);
    ws.send(Message::Text(
        serde_json::json!({
            "type": "create_task",
            "requestId": "c_ok",
            "source": "download",
            "title": "WsFile",
            "draft": false,
            "payload": {
                "url": format!("http://{http_addr}/ws_src.bin"),
                "path": dl_dir.to_string_lossy(),
                "preBlockNum": 2
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let first_msg = ws_recv_json(&mut ws, &mut seen_types).await;
    let second_msg = ws_recv_json(&mut ws, &mut seen_types).await;
    assert_eq!(first_msg["type"], "create_task_result", "create_task_result must precede task_snapshot");
    assert_eq!(first_msg["requestId"], "c_ok");
    assert_eq!(first_msg["status"], "created");
    let ws_tid = first_msg["taskId"].as_str().unwrap().to_string();
    assert_eq!(second_msg["type"], "task_snapshot");

    // 7. CreateTask: DRAFTED.
    ws.send(Message::Text(
        serde_json::json!({
            "type": "create_task",
            "requestId": "c_draft",
            "source": "resource",
            "draft": true,
            "payload": {
                "url": format!("http://{http_addr}/draft.bin"),
                "filename": "draft.bin"
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let d1 = ws_recv_json(&mut ws, &mut seen_types).await;
    assert_eq!(d1["type"], "create_task_result");
    assert_eq!(d1["status"], "drafted");
    let _d2 = ws_recv_json(&mut ws, &mut seen_types).await;
    assert_eq!(_d2["type"], "task_snapshot");

    // 8. CreateTask: REJECTED for unsupported modes (resource_merge, page_media, decryption_keys, non-http).
    let reject_cases = vec![
        serde_json::json!({
            "type": "create_task",
            "requestId": "c_unknown",
            "source": "unknown",
            "payload": { "url": format!("http://{http_addr}/unknown.bin") }
        }),
        serde_json::json!({
            "type": "create_task",
            "requestId": "c_merge",
            "source": "resource_merge",
            "payload": {
                "resources": [
                    { "url": format!("http://{http_addr}/v.mp4") },
                    { "url": format!("http://{http_addr}/a.m4a") }
                ]
            }
        }),
        serde_json::json!({
            "type": "create_task",
            "requestId": "c_media",
            "source": "page_media",
            "payload": { "url": format!("http://{http_addr}/m.mp4") }
        }),
        serde_json::json!({
            "type": "create_task",
            "requestId": "c_enc",
            "source": "resource",
            "payload": {
                "url": format!("http://{http_addr}/e.mp4"),
                "decryptionKeys": ["deadbeef"]
            }
        }),
        serde_json::json!({
            "type": "create_task",
            "requestId": "c_ftp",
            "source": "resource",
            "payload": { "url": "ftp://example.org/file.bin" }
        }),
    ];
    for case in reject_cases {
        let req_id = case["requestId"].as_str().unwrap().to_string();
        ws.send(Message::Text(case.to_string().into())).await.unwrap();
        loop {
            let m = ws_recv_json(&mut ws, &mut seen_types).await;
            if m["type"] == "create_task_result" {
                assert_eq!(m["requestId"], req_id);
                assert_eq!(m["status"], "rejected");
                assert!(m["message"].as_str().is_some_and(|message| !message.is_empty()));
                break;
            }
            // Ignore asynchronous task_snapshot updates from the live `c_ok` task.
            assert_eq!(m["type"], "task_snapshot");
        }
    }

    // 9. TaskAction: pause -> resume -> cancel (deletes files).
    ws.send(Message::Text(
        serde_json::json!({
            "type": "task_action",
            "requestId": "a_pause",
            "taskId": ws_tid,
            "action": "pause"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    loop {
        let m = ws_recv_json(&mut ws, &mut seen_types).await;
        if m["type"] == "task_action_result" {
            assert_eq!(m["requestId"], "a_pause");
            assert_eq!(m["ok"], true);
            break;
        }
    }

    ws.send(Message::Text(
        serde_json::json!({
            "type": "task_action",
            "requestId": "a_cancel",
            "taskId": ws_tid,
            "action": "cancel"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    loop {
        let m = ws_recv_json(&mut ws, &mut seen_types).await;
        if m["type"] == "task_action_result" {
            assert_eq!(m["requestId"], "a_cancel");
            assert_eq!(m["ok"], true);
            break;
        }
    }

    // Remove the completed IPC task and assert its output file is KEPT on disk.
    ws.send(Message::Text(
        serde_json::json!({
            "type": "task_action",
            "requestId": "a_remove",
            "taskId": ipc_tid,
            "action": "remove"
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    loop {
        let m = ws_recv_json(&mut ws, &mut seen_types).await;
        if m["type"] == "task_action_result" {
            assert_eq!(m["requestId"], "a_remove");
            assert_eq!(m["ok"], true);
            break;
        }
    }
    assert!(ipc_out.exists(), "remove must keep downloaded file");

    // Assert ZERO `reload` messages were ever emitted.
    assert!(
        !seen_types.iter().any(|t| t == "reload"),
        "daemon must never emit reload messages; saw {seen_types:?}"
    );

    // Shutdown cleanly via IPC and confirm ShuttingDown is flushed before disconnect.
    ipc_send(&mut ipc, 99, IpcClientMsg::ShutdownDaemon).await;
    let mut saw_shutting_down = false;
    let mut saw_ack = false;
    while !(saw_shutting_down && saw_ack) {
        let f = ipc_recv(&mut ipc).await;
        match f.message {
            IpcServerMsg::ShuttingDown => saw_shutting_down = true,
            IpcServerMsg::Ack if f.request_id == Some(99) => saw_ack = true,
            _ => {}
        }
    }
    assert!(saw_shutting_down && saw_ack);
    http_cancel.cancel();
    daemon_task.await.unwrap().unwrap();
}

#[test]
fn config_v1_migration_and_speed_limit_toggle_preserves_value() {
    let v1_raw = serde_json::json!({
        "schemaVersion": 1,
        "speedLimitBps": 4194304u64,
        "minSegmentBytes": 1024u64
    });
    let mut cfg = AppConfig::from_json_with_migration(v1_raw.to_string().as_bytes()).unwrap();
    assert_eq!(cfg.schema_version, 2);
    assert!(cfg.speed_limit_enabled);
    assert_eq!(cfg.effective_speed_limit_bps(), Some(4_194_304));
    assert_eq!(cfg.min_segment_bytes, 64 * 1024);
    assert_eq!(cfg.theme, ThemeMode::Auto);

    cfg.speed_limit_enabled = false;
    cfg.min_segment_bytes = 250 * 1024 * 1024;
    cfg.normalize();
    assert_eq!(cfg.speed_limit_bps, Some(4_194_304));
    assert_eq!(cfg.effective_speed_limit_bps(), None);
    assert_eq!(cfg.min_segment_bytes, 100 * 1024 * 1024);

    let v2_bytes = serde_json::to_vec(&cfg).unwrap();
    let reloaded = AppConfig::from_json_with_migration(&v2_bytes).unwrap();
    assert!(!reloaded.speed_limit_enabled);
    assert_eq!(reloaded.speed_limit_bps, Some(4_194_304));
    assert_eq!(reloaded.effective_speed_limit_bps(), None);

    cfg.speed_limit_enabled = true;
    assert_eq!(cfg.effective_speed_limit_bps(), Some(4_194_304));
}

#[test]
fn github_custom_site_url_template_and_prefix_fallback() {
    let target = "https://github.com/org/repo/releases/download/v1/app.zip";
    assert_eq!(
        crate::providers::github_proxy_url("https://proxy.example/fetch?u={url}", target),
        format!("https://proxy.example/fetch?u={target}")
    );
    assert_eq!(
        crate::providers::github_proxy_url("https://gh-proxy.com/", target),
        format!("https://gh-proxy.com/{target}")
    );
}

#[test]
fn storage_completion_timestamp_migration_and_waiting_order_persistence() {
    let tmp = tempfile::tempdir().unwrap();
    let storage = Storage::open(tmp.path().join("data")).unwrap();
    let dl_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).unwrap();

    let mut done = make_test_record(&dl_dir, "http://example.com/a.bin".into(), "a.bin", 2);
    done.status = TaskStatus::Completed;
    done.updated_at = 1_700_123_456;
    done.completed_at = None;
    storage.save_task(&done).unwrap();

    let mut fin = make_test_record(&dl_dir, "http://example.com/b.bin".into(), "b.bin", 2);
    fin.status = TaskStatus::Finalizing;
    fin.file_size = Some(3);
    fin.received_bytes = 3;
    std::fs::write(&fin.partial_path, b"abc").unwrap();
    fin.options.output_identity = crate::outputs::identity(&fin.partial_path);
    storage.save_task(&fin).unwrap();
    win32::move_file_no_replace(&fin.partial_path, &fin.output_path()).unwrap();

    let recovered = storage.load_and_recover_tasks();
    let r_done = recovered.iter().find(|t| t.task_id == done.task_id).unwrap();
    assert_eq!(r_done.completed_at, Some(1_700_123_456));
    let r_fin = recovered.iter().find(|t| t.task_id == fin.task_id).unwrap();
    assert_eq!(r_fin.status, TaskStatus::Completed);
    assert!(r_fin.completed_at.is_some());
    assert!(r_fin.output_owned);
    assert!(crate::outputs::still_owned(&r_fin.output_path(), r_fin.options.output_identity.as_deref()));

    let order = vec!["tsk_b".to_string(), "tsk_a".to_string()];
    storage.save_waiting_order(&order).unwrap();
    assert_eq!(storage.load_waiting_order(), order);
}

#[test]
fn http_preallocation_without_a_checkpoint_does_not_restore_progress() {
    let tmp = tempfile::tempdir().unwrap();
    let storage = Storage::open(tmp.path().join("data")).unwrap();
    let mut record = make_test_record(tmp.path(), "https://example.com/a".into(), "a.bin", 1);
    record.status = TaskStatus::Running;
    record.file_size = Some(4096);
    record.received_bytes = 2048;
    std::fs::File::create(&record.partial_path).unwrap().set_len(4096).unwrap();
    storage.save_task(&record).unwrap();
    for _ in 0..2 {
        let cached = storage.load_and_recover_tasks().pop().unwrap();
        assert_eq!(cached.status, TaskStatus::Paused);
        assert_eq!(cached.received_bytes, 0);
        assert!(!cached.progress_path.exists() && !cached.output_path().exists());
    }
}

#[test]
fn finalizing_recovers_verified_http_output_across_late_collisions() {
    // Both sides of the rename, including a stream without a range map and
    // the zero-byte case. Restart must reuse the exact file without a GET.
    for moved in [false, true] {
        for body in [b"".as_slice(), b"abc".as_slice()] {
            let tmp = tempfile::tempdir().unwrap();
            let folder = tmp.path();
            let storage = Storage::open(folder.join("data")).unwrap();
            let mut record = make_test_record(folder, "https://example.com/a".into(), "a.bin", 1);
            record.status = TaskStatus::Finalizing;
            record.file_size = Some(body.len() as u64);
            record.received_bytes = body.len() as u64;
            std::fs::write(&record.partial_path, body).unwrap();
            let stamp = crate::outputs::identity(&record.partial_path).unwrap();
            record.options.output_identity = Some(stamp.clone());
            let occupied = record.output_path();
            std::fs::write(&occupied, vec![b'x'; body.len()]).unwrap();
            if moved {
                record.name = "a (1).bin".into();
                std::fs::write(&record.progress_path, b"old map").unwrap();
            }
            storage.save_task(&record).unwrap();
            let files = crate::engine::TransferFiles::default();
            files.save_category(&storage, &record.task_id, Some("documents".into())).unwrap();
            if moved {
                win32::move_file_no_replace(&record.partial_path, &record.output_path()).unwrap();
            }
            for _ in 0..2 {
                let recovered = storage.load_and_recover_tasks().pop().unwrap();
                assert_eq!(recovered.status, TaskStatus::Completed);
                assert_eq!(recovered.options.category_id.as_deref(), Some("documents"));
                assert_eq!(recovered.name, "a (1).bin");
                assert!(recovered.output_owned);
                assert_eq!(recovered.options.output_identity.as_ref(), Some(&stamp));
                assert!(crate::outputs::still_owned(&recovered.output_path(), Some(&stamp)));
                assert_eq!(std::fs::read(recovered.output_path()).unwrap(), body);
                assert_eq!(std::fs::read(&occupied).unwrap(), vec![b'x'; body.len()]);
                assert!(!record.partial_path.exists());
                assert!(!record.progress_path.exists());
                assert!(!folder.join("a (2).bin").exists());
            }
        }
    }
}

#[test]
fn finalizing_never_claims_a_replacement_or_overwrites_on_startup() {
    for (keep_partial, legacy) in [(false, false), (false, true), (true, false)] {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path();
        let storage = Storage::open(folder.join("data")).unwrap();
        let mut record = make_test_record(folder, "https://example.com/a".into(), "a.bin", 1);
        record.status = TaskStatus::Finalizing;
        record.conflict_policy = ghostdl_core::config::ConflictPolicy::Overwrite;
        record.file_size = Some(3);
        record.received_bytes = 3;
        std::fs::write(&record.partial_path, b"abc").unwrap();
        if !legacy {
            record.options.output_identity = crate::outputs::identity(&record.partial_path);
        }
        storage.save_task(&record).unwrap();
        if !keep_partial {
            win32::move_file_no_replace(&record.partial_path, &folder.join("elsewhere.bin")).unwrap();
        }
        std::fs::write(record.output_path(), b"xyz").unwrap();
        let recovered = storage.load_and_recover_tasks().pop().unwrap();
        assert_eq!(recovered.status, TaskStatus::Paused);
        assert!(!recovered.output_owned);
        assert!(recovered.options.output_identity.is_none());
        assert_eq!(std::fs::read(record.output_path()).unwrap(), b"xyz");
        assert_eq!(record.partial_path.exists(), keep_partial);
    }
}

async fn start_test_daemon(
    data_dir: std::path::PathBuf,
    dl_dir: std::path::PathBuf,
    max_active: u16,
) -> (
    String,
    CancellationToken,
    tokio::task::JoinHandle<Result<Option<u16>, String>>,
) {
    let storage = Storage::open(data_dir.clone()).unwrap();
    let mut cfg = storage.load_or_init_config().unwrap();
    cfg.download_folder = dl_dir;
    // The isolated suite only owns its disposable test outputs. Never touch the system recycle bin.
    cfg.recycle_deleted=false;
    cfg.max_active_tasks = max_active;
    cfg.auto_speedup = false;
    cfg.min_segment_bytes = 64 * 1024;
    storage.save_config(&cfg).unwrap();

    let pipe_name = format!(r"\\.\pipe\GhostDownloaderRS.Test.{}", win32::generate_id("p"));
    let shutdown = CancellationToken::new();
    let handle = tokio::spawn(run_daemon(CoordinatorOptions {
        data_dir,
        pipe_name: pipe_name.clone(),
        enable_ui_launch: false,
        enable_autostart_sync: false,
        agent_mode: false,
        auto_exit_override: Some(false),
        idle_exit_override: None,
        ws_port_override: Some(0),
        startup_route: None,
        startup_urls: Vec::new(),
        tray_rx: None,
        tray_handle: None,
        shutdown_token: shutdown.clone(),
    }));
    (pipe_name, shutdown, handle)
}

#[tokio::test]
async fn pause_resume_and_move_to_front_queue_reorder() {
    let tmp = tempfile::tempdir().unwrap();
    let dl_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let (pipe, _shut, daemon) = start_test_daemon(tmp.path().join("data"), dl_dir.clone(), 1).await;

    let payload = Arc::new(make_payload(256 * 1024));
    let throttle = Arc::new(AtomicBool::new(true));
    let (addr, http_cancel) = start_mock_http_server(
        payload,
        true,
        Some(Duration::from_millis(80)),
        throttle.clone(),
    )
    .await;

    let mut ipc = ipc_connect(&pipe).await;
    ipc_send(
        &mut ipc,
        1,
        IpcClientMsg::Hello {
            client_id: "t".into(),
            role: ClientRole::Ui,
        },
    )
    .await;
    let _ = ipc_recv_reply(&mut ipc, 1).await;

    let storage = Storage::open(tmp.path().join("data")).unwrap();
    let mut ids = Vec::new();
    for i in 1..=3 {
        ipc_send(
            &mut ipc,
            10 + i,
            IpcClientMsg::CreateTask(CreateTaskSpec {
                url: format!("http://{addr}/q{i}.bin"),
                filename: Some(format!("q{i}.bin")),
                folder: Some(dl_dir.clone()),
                headers: BTreeMap::new(),
                workers: Some(1),
                conflict_policy: None,
                draft_id: None,
                auto_start: true,
            }),
        )
        .await;
        match ipc_recv_reply(&mut ipc, 10 + i).await.message {
            IpcServerMsg::Created { task_id, .. } => ids.push(task_id),
            other => panic!("unexpected {other:?}"),
        }
        if i == 1 {
            assert!(!storage.waiting_order_path().exists(), "no transient queue for an immediate start");
        }
        assert_eq!(storage.load_waiting_order(), ids[1..]);
    }

    ipc_send(&mut ipc, 20, IpcClientMsg::GetState).await;
    let st = match ipc_recv_reply(&mut ipc, 20).await.message {
        IpcServerMsg::State(s) => s,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(st.waiting_order, vec![ids[1].clone(), ids[2].clone()]);

    ipc_send(
        &mut ipc,
        21,
        IpcClientMsg::MoveToFront {
            task_ids: vec![ids[2].clone()],
        },
    )
    .await;
    assert!(matches!(ipc_recv_reply(&mut ipc, 21).await.message, IpcServerMsg::Ack));

    ipc_send(&mut ipc, 22, IpcClientMsg::GetState).await;
    let st2 = match ipc_recv_reply(&mut ipc, 22).await.message {
        IpcServerMsg::State(s) => s,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(st2.waiting_order, vec![ids[2].clone(), ids[1].clone()]);
    assert_eq!(storage.load_waiting_order(), st2.waiting_order);

    // Explicit Pause and idempotent double-Pause.
    ipc_send(
        &mut ipc,
        23,
        IpcClientMsg::TaskAction {
            task_id: ids[1].clone(),
            action: TaskAction::Pause,
        },
    )
    .await;
    assert!(matches!(ipc_recv_reply(&mut ipc, 23).await.message, IpcServerMsg::Ack));
    ipc_send(
        &mut ipc,
        24,
        IpcClientMsg::TaskAction {
            task_id: ids[1].clone(),
            action: TaskAction::Pause,
        },
    )
    .await;
    assert!(matches!(ipc_recv_reply(&mut ipc, 24).await.message, IpcServerMsg::Ack));

    // Explicit Resume on already waiting task is a no-op Ack.
    ipc_send(
        &mut ipc,
        25,
        IpcClientMsg::TaskAction {
            task_id: ids[2].clone(),
            action: TaskAction::Resume,
        },
    )
    .await;
    assert!(matches!(ipc_recv_reply(&mut ipc, 25).await.message, IpcServerMsg::Ack));

    ipc_send(&mut ipc, 99, IpcClientMsg::ShutdownDaemon).await;
    let _ = ipc_recv_reply(&mut ipc, 99).await;
    http_cancel.cancel();
    daemon.await.unwrap().unwrap();
}

#[tokio::test]
async fn cancel_unowned_file_preserves_existing_file_and_owned_file_is_deleted() {
    let tmp = tempfile::tempdir().unwrap();
    let dl_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let existing = dl_dir.join("keep_me.bin");
    std::fs::write(&existing, b"precious-user-data").unwrap();

    let (pipe, _shut, daemon) = start_test_daemon(tmp.path().join("data"), dl_dir.clone(), 2).await;
    let payload = Arc::new(make_payload(256 * 1024));
    let throttle = Arc::new(AtomicBool::new(true));
    let (addr, http_cancel) = start_mock_http_server(
        payload.clone(),
        true,
        Some(Duration::from_millis(80)),
        throttle.clone(),
    )
    .await;

    let mut ipc = ipc_connect(&pipe).await;
    ipc_send(
        &mut ipc,
        1,
        IpcClientMsg::Hello {
            client_id: "t".into(),
            role: ClientRole::Ui,
        },
    )
    .await;
    let _ = ipc_recv_reply(&mut ipc, 1).await;

    // 1. Overwrite task canceled BEFORE completion MUST NOT delete pre-existing user file.
    ipc_send(
        &mut ipc,
        2,
        IpcClientMsg::CreateTask(CreateTaskSpec {
            url: format!("http://{addr}/keep_me.bin"),
            filename: Some("keep_me.bin".into()),
            folder: Some(dl_dir.clone()),
            headers: BTreeMap::new(),
            workers: Some(1),
            conflict_policy: Some(ConflictPolicy::Overwrite),
            draft_id: None,
            auto_start: true,
        }),
    )
    .await;
    let tid1 = match ipc_recv_reply(&mut ipc, 2).await.message {
        IpcServerMsg::Created { task_id, .. } => task_id,
        other => panic!("unexpected {other:?}"),
    };
    tokio::time::sleep(Duration::from_millis(60)).await;
    ipc_send(
        &mut ipc,
        3,
        IpcClientMsg::TaskAction {
            task_id: tid1,
            action: TaskAction::Cancel,
        },
    )
    .await;
    assert!(matches!(ipc_recv_reply(&mut ipc, 3).await.message, IpcServerMsg::Ack));
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(std::fs::read(&existing).unwrap(), b"precious-user-data");
    let data = Storage::open(tmp.path().join("data")).unwrap();
    assert!(data.load_and_recover_tasks().is_empty(), "canceled task reappeared on restart");

    // 2. Task that finishes owns its output file, so Cancel deletes it.
    throttle.store(false, Ordering::Relaxed);
    let owned = dl_dir.join("owned.bin");
    ipc_send(
        &mut ipc,
        4,
        IpcClientMsg::CreateTask(CreateTaskSpec {
            url: format!("http://{addr}/owned.bin"),
            filename: Some("owned.bin".into()),
            folder: Some(dl_dir.clone()),
            headers: BTreeMap::new(),
            workers: Some(2),
            conflict_policy: None,
            draft_id: None,
            auto_start: true,
        }),
    )
    .await;
    let tid2 = match ipc_recv_reply(&mut ipc, 4).await.message {
        IpcServerMsg::Created { task_id, .. } => task_id,
        other => panic!("unexpected {other:?}"),
    };
    for _ in 0..80 {
        if owned.exists() && std::fs::metadata(&owned).unwrap().len() == payload.len() as u64 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(owned.exists());
    ipc_send(
        &mut ipc,
        5,
        IpcClientMsg::TaskAction {
            task_id: tid2,
            action: TaskAction::Cancel,
        },
    )
    .await;
    assert!(matches!(ipc_recv_reply(&mut ipc, 5).await.message, IpcServerMsg::Ack));
    for _ in 0..40 {
        if !owned.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!owned.exists(), "cancel must delete task-owned output file");

    ipc_send(&mut ipc, 99, IpcClientMsg::ShutdownDaemon).await;
    let _ = ipc_recv_reply(&mut ipc, 99).await;
    http_cancel.cancel();
    daemon.await.unwrap().unwrap();
}

#[tokio::test]
async fn removing_active_transfer_does_not_recreate_task_json() {
    let tmp = tempfile::tempdir().unwrap();
    let dl = tmp.path().join("dl");
    std::fs::create_dir_all(&dl).unwrap();
    let data = tmp.path().join("data");
    let (pipe, shutdown, daemon) = start_test_daemon(data.clone(), dl.clone(), 1).await;
    let (addr, http_cancel) = start_mock_http_server(
        Arc::new(make_payload(1_048_621)), true, Some(Duration::from_millis(25)),
        Arc::new(AtomicBool::new(true)),
    ).await;
    let mut ipc = ipc_connect(&pipe).await;
    ipc_send(&mut ipc, 1, IpcClientMsg::Hello {
        client_id: "remove".into(), role: ClientRole::Ui,
    }).await;
    let _ = ipc_recv_reply(&mut ipc, 1).await;
    ipc_send(&mut ipc, 2, IpcClientMsg::CreateTask(CreateTaskSpec {
        url: format!("http://{addr}/active.bin"),
        filename: Some("active.bin".into()), folder: Some(dl.clone()),
        headers: BTreeMap::new(), workers: Some(1), conflict_policy: None,
        draft_id: None, auto_start: true,
    })).await;
    let IpcServerMsg::Created { task_id, .. } = ipc_recv_reply(&mut ipc, 2).await.message else {
        panic!("missing task id");
    };
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            ipc_send(&mut ipc, 3, IpcClientMsg::GetState).await;
            let IpcServerMsg::State(s) = ipc_recv_reply(&mut ipc, 3).await.message else { panic!() };
            if s.tasks[0].received_bytes > 0 {
                assert_eq!(s.tasks[0].status, TaskStatus::Running);
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }).await.unwrap();
    ipc_send(&mut ipc, 4, IpcClientMsg::TaskAction {
        task_id: task_id.clone(), action: TaskAction::Remove,
    }).await;
    assert!(matches!(ipc_recv_reply(&mut ipc, 4).await.message, IpcServerMsg::Ack));
    tokio::time::sleep(Duration::from_millis(300)).await;
    shutdown.cancel();
    daemon.await.unwrap().unwrap();
    http_cancel.cancel();
    let db = Storage::open(data).unwrap();
    assert!(!db.task_path(&task_id).exists(), "late checkpoint revived a removed download");
    assert!(db.load_and_recover_tasks().is_empty());
    assert!(!dl.join("active.bin").exists());
}

#[tokio::test]
async fn redownload_waits_for_old_worker_and_isolates_generation() {
    exercise_redownload(false).await;
}

#[tokio::test]
async fn pausing_during_redownload_preserves_the_join_barrier() {
    exercise_redownload(true).await;
}

async fn exercise_redownload(pause: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let dl_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let (pipe, _shut, daemon) = start_test_daemon(tmp.path().join("data"), dl_dir.clone(), 2).await;

    let payload = Arc::new(make_payload(256 * 1024));
    let expected_sha = sha256_hex(&payload);
    let throttle = Arc::new(AtomicBool::new(true));
    let (addr, http_cancel) = start_mock_http_server(
        payload.clone(),
        true,
        Some(Duration::from_millis(60)),
        throttle.clone(),
    )
    .await;

    let mut ipc = ipc_connect(&pipe).await;
    ipc_send(
        &mut ipc,
        1,
        IpcClientMsg::Hello {
            client_id: "t".into(),
            role: ClientRole::Ui,
        },
    )
    .await;
    let _ = ipc_recv_reply(&mut ipc, 1).await;

    ipc_send(
        &mut ipc,
        2,
        IpcClientMsg::CreateTask(CreateTaskSpec {
            url: format!("http://{addr}/redown.bin"),
            filename: Some("redown.bin".into()),
            folder: Some(dl_dir.clone()),
            headers: BTreeMap::new(),
            workers: Some(2),
            conflict_policy: Some(ConflictPolicy::Overwrite),
            draft_id: None,
            auto_start: true,
        }),
    )
    .await;
    let tid = match ipc_recv_reply(&mut ipc, 2).await.message {
        IpcServerMsg::Created { task_id, .. } => task_id,
        other => panic!("unexpected {other:?}"),
    };
    tokio::time::sleep(Duration::from_millis(80)).await;

    if !pause {
        throttle.store(false, Ordering::Relaxed);
    }
    ipc_send(
        &mut ipc,
        3,
        IpcClientMsg::TaskAction {
            task_id: tid.clone(),
            action: TaskAction::Redownload,
        },
    )
    .await;
    assert!(matches!(ipc_recv_reply(&mut ipc, 3).await.message, IpcServerMsg::Ack));

    let out = dl_dir.join("redown.bin");
    if pause {
        ipc_send(&mut ipc, 4, IpcClientMsg::TaskAction {
            task_id: tid.clone(), action: TaskAction::Pause,
        }).await;
        assert!(matches!(ipc_recv_reply(&mut ipc, 4).await.message, IpcServerMsg::Ack));
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                ipc_send(&mut ipc, 5, IpcClientMsg::GetState).await;
                let IpcServerMsg::State(state) = ipc_recv_reply(&mut ipc, 5).await.message else { panic!() };
                if state.tasks[0].status == TaskStatus::Paused {
                    assert!(state.tasks[0].generation >= 2);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert!(!out.exists());
        throttle.store(false, Ordering::Relaxed);
        ipc_send(&mut ipc, 6, IpcClientMsg::TaskAction {
            task_id: tid.clone(), action: TaskAction::Resume,
        }).await;
        assert!(matches!(ipc_recv_reply(&mut ipc, 6).await.message, IpcServerMsg::Ack));
    }
    let mut completed = None;
    for i in 0..80 {
        ipc_send(&mut ipc, 100 + i, IpcClientMsg::GetState).await;
        if let IpcServerMsg::State(st) = ipc_recv_reply(&mut ipc, 100 + i).await.message {
            if let Some(t) = st.tasks.iter().find(|t| t.task_id == tid) {
                if t.status == TaskStatus::Completed {
                    completed = Some(t.clone());
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let t = completed.expect("redownloaded task should complete");
    assert!(t.generation >= 2);
    assert!(t.completed_at.is_some());
    assert_eq!(sha256_hex(&std::fs::read(&out).unwrap()), expected_sha);
    assert_eq!(std::fs::read_dir(&dl_dir).unwrap().count(), 1);
    let storage = Storage::open(tmp.path().join("data")).unwrap();
    let saved = storage.load_and_recover_tasks();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].generation, t.generation);
    assert_eq!(saved[0].status, TaskStatus::Completed);

    let file_before = out.metadata().unwrap().modified().unwrap();
    ipc_send(&mut ipc, 991, IpcClientMsg::HashFile { task_id: tid.clone() }).await;
    match ipc_recv_reply(&mut ipc, 991).await.message {
        IpcServerMsg::FileHash { task_id, sha256 } => {
            assert_eq!(task_id, tid);
            assert_eq!(sha256, expected_sha);
        }
        other => panic!("unexpected hash response {other:?}"),
    }
    assert_eq!(file_before, out.metadata().unwrap().modified().unwrap());
    ipc_send(&mut ipc, 992, IpcClientMsg::HashFile { task_id: "missing".into() }).await;
    assert!(matches!(ipc_recv_reply(&mut ipc, 992).await.message, IpcServerMsg::Error(_)));

    ipc_send(&mut ipc, 999, IpcClientMsg::ShutdownDaemon).await;
    let _ = ipc_recv_reply(&mut ipc, 999).await;
    http_cancel.cancel();
    daemon.await.unwrap().unwrap();
}

#[tokio::test]
async fn conflict_policy_rename_skip_ask_and_zero_byte_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dl_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let storage = Storage::open(tmp.path().join("data")).unwrap();

    // 1. Two simultaneous Rename downloads to the same path never overwrite each other.
    let payload = Arc::new(make_payload(128 * 1024));
    let (addr, http_cancel) =
        start_mock_http_server(payload.clone(), true, None, Arc::new(AtomicBool::new(false))).await;

    let mut cfg = AppConfig::default();
    cfg.download_folder = dl_dir.clone();
    cfg.min_segment_bytes = 64 * 1024;
    cfg.auto_speedup = false;

    let clients = HttpClients::build(&ProxyConfig::default()).unwrap();
    let limiter = Arc::new(GlobalLimiter::new(None));
    let budget = Arc::new(ConnectionPool::new(8));
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();

    let mut handles = Vec::new();
    for _ in 0..2 {
        let mut rec = make_test_record(&dl_dir, format!("http://{addr}/same.bin"), "same.bin", 1);
        rec.conflict_policy = ConflictPolicy::Rename;
        handles.push(tokio::spawn(run_download_task(TaskRunContext {
            record: rec,
            files: Default::default(),
            config: cfg.clone(),
            clients: clients.clone(),
            hf_token: None,
            storage: storage.clone(),
            limiter: limiter.clone(),
            worker_budget: budget.clone(),
            cancel: CancellationToken::new(),
            events_tx: ev_tx.clone(),
        })));
    }
    for h in handles {
        h.await.unwrap();
    }
    assert!(dl_dir.join("same.bin").exists());
    assert!(dl_dir.join("same (1).bin").exists());

    // 2. Zero-byte server with pre-existing non-empty file under Rename keeps existing data intact.
    let empty_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let empty_addr = empty_listener.local_addr().unwrap();
    let empty_cancel = CancellationToken::new();
    let ec = empty_cancel.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = ec.cancelled() => break,
                res = empty_listener.accept() => {
                    let Ok((mut s, _)) = res else { break };
                    let _ = read_http_request(&mut s).await;
                    let resp = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            }
        }
    });

    std::fs::write(dl_dir.join("zero.bin"), b"do-not-truncate").unwrap();
    let mut z_rename = make_test_record(&dl_dir, format!("http://{empty_addr}/zero.bin"), "zero.bin", 1);
    z_rename.conflict_policy = ConflictPolicy::Rename;
    run_download_task(TaskRunContext {
        record: z_rename,
        files: Default::default(),
        config: cfg.clone(),
        clients: clients.clone(),
        hf_token: None,
        storage: storage.clone(),
        limiter: limiter.clone(),
        worker_budget: budget.clone(),
        cancel: CancellationToken::new(),
        events_tx: ev_tx.clone(),
    })
    .await;
    assert_eq!(std::fs::read(dl_dir.join("zero.bin")).unwrap(), b"do-not-truncate");
    assert_eq!(std::fs::read(dl_dir.join("zero (1).bin")).unwrap(), b"");

    // 3. Skip fails cleanly without modifying existing file.
    let mut skip_rec = make_test_record(&dl_dir, format!("http://{addr}/same.bin"), "same.bin", 1);
    skip_rec.conflict_policy = ConflictPolicy::Skip;
    let skip_id = skip_rec.task_id.clone();
    run_download_task(TaskRunContext {
        record: skip_rec,
        files: Default::default(),
        config: cfg,
        clients,
        hf_token: None,
        storage,
        limiter,
        worker_budget: budget,
        cancel: CancellationToken::new(),
        events_tx: ev_tx,
    })
    .await;
    let mut skip_failed = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if let EngineEvent::Failed { task_id, record, .. } = ev {
            if task_id == skip_id {
                assert_eq!(record.last_error.unwrap().code, "file_exists");
                skip_failed = true;
            }
        }
    }
    assert!(skip_failed);
    empty_cancel.cancel();
    http_cancel.cancel();
}

#[tokio::test]
async fn failed_confirm_draft_preserves_draft_on_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let dl_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let clash = dl_dir.join("clash.bin");
    std::fs::write(&clash, b"existing").unwrap();

    let (pipe, _shut, daemon) = start_test_daemon(tmp.path().join("data"), dl_dir.clone(), 1).await;
    let mut ipc = ipc_connect(&pipe).await;
    ipc_send(
        &mut ipc,
        1,
        IpcClientMsg::Hello {
            client_id: "t".into(),
            role: ClientRole::Ui,
        },
    )
    .await;
    let _ = ipc_recv_reply(&mut ipc, 1).await;

    ipc_send(
        &mut ipc,
        2,
        IpcClientMsg::CreateTask(CreateTaskSpec {
            url: "http://127.0.0.1:1/clash.bin".into(),
            filename: Some("clash.bin".into()),
            folder: Some(dl_dir.clone()),
            headers: BTreeMap::new(),
            workers: Some(2),
            conflict_policy: Some(ConflictPolicy::Ask),
            draft_id: None,
            auto_start: true,
        }),
    )
    .await;
    let draft_id = match ipc_recv_reply(&mut ipc, 2).await.message {
        IpcServerMsg::Created {
            drafted, draft_id, ..
        } => {
            assert!(drafted);
            draft_id.expect("draft_id must be returned")
        }
        other => panic!("unexpected {other:?}"),
    };

    // Failing ConfirmDraft (ConflictPolicy::Skip on existing file) MUST preserve draft.
    ipc_send(
        &mut ipc,
        3,
        IpcClientMsg::ConfirmDraft {
            draft_id: draft_id.clone(),
            filename: "clash.bin".into(),
            folder: dl_dir.clone(),
            workers: 2,
            auto_start: false,
            conflict_policy: Some(ConflictPolicy::Skip),
            headers: None,
            category_id: None,
            torrent_files: None,
        },
    )
    .await;
    assert!(matches!(ipc_recv_reply(&mut ipc, 3).await.message, IpcServerMsg::Error(_)));

    let draft_file = tmp.path().join("data").join("drafts").join(format!("{draft_id}.json"));
    assert!(draft_file.exists(), "draft file must remain after failed confirm");

    // Valid ConfirmDraft with auto_start=false and edited headers succeeds and removes draft.
    let mut hdrs = BTreeMap::new();
    hdrs.insert("X-Draft".into(), "ok".into());
    ipc_send(
        &mut ipc,
        4,
        IpcClientMsg::ConfirmDraft {
            draft_id: draft_id.clone(),
            filename: "clash.bin".into(),
            folder: dl_dir,
            workers: 3,
            auto_start: false,
            conflict_policy: Some(ConflictPolicy::Rename),
            headers: Some(hdrs.clone()),
            category_id: None,
            torrent_files: None,
        },
    )
    .await;
    let tid = match ipc_recv_reply(&mut ipc, 4).await.message {
        IpcServerMsg::Created {
            task_id,
            drafted,
            draft_id: returned_did,
        } => {
            assert!(!drafted);
            assert_eq!(returned_did.as_deref(), Some(draft_id.as_str()));
            task_id
        }
        other => panic!("unexpected {other:?}"),
    };
    assert!(!draft_file.exists(), "draft file must be deleted after commit");

    ipc_send(&mut ipc, 5, IpcClientMsg::GetState).await;
    let st = match ipc_recv_reply(&mut ipc, 5).await.message {
        IpcServerMsg::State(s) => s,
        other => panic!("unexpected {other:?}"),
    };
    assert!(st.drafts.is_empty());
    let task = st.tasks.iter().find(|t| t.task_id == tid).unwrap();
    assert_eq!(task.status, TaskStatus::Paused);
    assert_eq!(task.headers, hdrs);
    assert_eq!(task.requested_workers, 3);

    ipc_send(&mut ipc, 99, IpcClientMsg::ShutdownDaemon).await;
    let _ = ipc_recv_reply(&mut ipc, 99).await;
    daemon.await.unwrap().unwrap();
}

#[tokio::test]
async fn concurrent_ipc_during_slow_probe_never_blocks_control_commands() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_addr = listener.local_addr().unwrap();
    let slow_cancel = CancellationToken::new();
    let sc = slow_cancel.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = sc.cancelled() => break,
                res = listener.accept() => {
                    let Ok((mut stream, _)) = res else { break };
                    let sc2 = sc.clone();
                    tokio::spawn(async move {
                        let _ = read_http_request(&mut stream).await;
                        tokio::select! {
                            biased;
                            _ = sc2.cancelled() => return,
                            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                        }
                        let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                        let _ = stream.write_all(resp.as_bytes()).await;
                    });
                }
            }
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let dl_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let (pipe, _shut, daemon) = start_test_daemon(tmp.path().join("data"), dl_dir, 1).await;

    let mut ipc = ipc_connect(&pipe).await;
    ipc_send(
        &mut ipc,
        1,
        IpcClientMsg::Hello {
            client_id: "t".into(),
            role: ClientRole::Ui,
        },
    )
    .await;
    let _ = ipc_recv_reply(&mut ipc, 1).await;

    let started = std::time::Instant::now();
    ipc_send(
        &mut ipc,
        100,
        IpcClientMsg::ProbeUrl {
            url: format!("http://{slow_addr}/slow.bin"),
            headers: BTreeMap::new(),
        },
    )
    .await;
    ipc_send(&mut ipc, 101, IpcClientMsg::GetState).await;
    let state_reply = ipc_recv_reply(&mut ipc, 101).await;
    assert!(matches!(state_reply.message, IpcServerMsg::State(_)));
    assert!(
        started.elapsed() < Duration::from_millis(1000),
        "GetState was blocked by slow ProbeUrl ({:?})",
        started.elapsed()
    );

    ipc_send(&mut ipc, 99, IpcClientMsg::ShutdownDaemon).await;
    let _ = ipc_recv_reply(&mut ipc, 99).await;
    slow_cancel.cancel();
    daemon.await.unwrap().unwrap();
}

async fn start_auto_exit_test_daemon(
    data_dir: std::path::PathBuf,
    dl_dir: std::path::PathBuf,
    configure: impl FnOnce(&mut ghostdl_core::config::AppConfig),
) -> (String, CancellationToken, tokio::task::JoinHandle<Result<Option<u16>, String>>) {
    start_desktop_test_daemon(data_dir, dl_dir, Some(Duration::from_millis(80)), configure).await
}

async fn start_desktop_test_daemon(
    data_dir: std::path::PathBuf,
    dl_dir: std::path::PathBuf,
    idle_exit_override: Option<Duration>,
    configure: impl FnOnce(&mut AppConfig),
) -> (String, CancellationToken, tokio::task::JoinHandle<Result<Option<u16>, String>>) {
    let storage = Storage::open(data_dir.clone()).unwrap();
    let mut cfg = storage.load_or_init_config().unwrap();
    cfg.download_folder = dl_dir;
    cfg.recycle_deleted = false;
    cfg.auto_speedup = false;
    configure(&mut cfg);
    storage.save_config(&cfg).unwrap();

    let pipe_name = format!(r"\\.\pipe\GhostDownloaderRS.Test.{}", win32::generate_id("p"));
    let shutdown = CancellationToken::new();
    let handle = tokio::spawn(run_daemon(CoordinatorOptions {
        data_dir,
        pipe_name: pipe_name.clone(),
        enable_ui_launch: false,
        enable_autostart_sync: false,
        agent_mode: false,
        auto_exit_override: None,
        idle_exit_override,
        ws_port_override: Some(0),
        startup_route: None,
        startup_urls: Vec::new(),
        tray_rx: None,
        tray_handle: None,
        shutdown_token: shutdown.clone(),
    }));
    (pipe_name, shutdown, handle)
}

#[tokio::test]
async fn auto_exit_waits_until_the_last_cli_disconnects() {
    let tmp = tempfile::tempdir().unwrap();
    let (pipe, _shutdown, daemon) =
        start_auto_exit_test_daemon(tmp.path().join("data"), tmp.path().join("dl"), |_| {}).await;
    let mut callers = Vec::new();
    for _ in 0..2 {
        let mut cli = ipc_connect(&pipe).await;
        ipc_send(&mut cli, 1, IpcClientMsg::Hello {
            client_id: "cli".into(), role: ClientRole::Launcher,
        }).await;
        assert!(matches!(ipc_recv_reply(&mut cli, 1).await.message, IpcServerMsg::HelloAck { .. }));
        callers.push(cli);
    }
    callers.pop();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!daemon.is_finished(), "one CLI is still connected");
    ipc_send(&mut callers[0], 2, IpcClientMsg::GetState).await;
    assert!(matches!(ipc_recv_reply(&mut callers[0], 2).await.message, IpcServerMsg::State(_)));
    drop(callers);
    tokio::time::timeout(Duration::from_secs(2), daemon).await
        .expect("daemon stayed alive after both clients disconnected").unwrap().unwrap();
}

#[tokio::test]
async fn auto_exit_waits_for_ui_and_task_then_exits_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let dl_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let (pipe, _shut, daemon) =
        start_auto_exit_test_daemon(tmp.path().join("data"), dl_dir.clone(), |cfg| {
            cfg.auto_exit_idle = true;
        })
        .await;

    let mut ipc = ipc_connect(&pipe).await;
    ipc_send(
        &mut ipc,
        1,
        IpcClientMsg::Hello {
            client_id: "auto-exit-ui".into(),
            role: ClientRole::Ui,
        },
    )
    .await;
    assert!(matches!(ipc_recv_reply(&mut ipc, 1).await.message, IpcServerMsg::HelloAck { .. }));

    // Stays alive while UI is attached even with zero tasks.
    tokio::time::sleep(Duration::from_millis(180)).await;
    assert!(!daemon.is_finished());
    ipc_send(&mut ipc, 2, IpcClientMsg::GetState).await;
    assert!(matches!(ipc_recv_reply(&mut ipc, 2).await.message, IpcServerMsg::State(_)));

    // Run a small loopback download to completion while UI stays attached.
    let payload = Arc::new(make_payload(64 * 1024));
    let (addr, http_cancel) = start_mock_http_server(
        payload.clone(),
        true,
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .await;
    ipc_send(
        &mut ipc,
        3,
        IpcClientMsg::CreateTask(CreateTaskSpec {
            url: format!("http://{addr}/small.bin"),
            filename: Some("small.bin".into()),
            folder: Some(dl_dir.clone()),
            headers: BTreeMap::new(),
            workers: Some(1),
            conflict_policy: Some(ConflictPolicy::Overwrite),
            draft_id: None,
            auto_start: true,
        }),
    )
    .await;
    let task_id = match ipc_recv_reply(&mut ipc, 3).await.message {
        IpcServerMsg::Created { task_id, drafted: false, .. } => task_id,
        other => panic!("unexpected {other:?}"),
    };
    let mut completed = false;
    for req_id in 10..110 {
        ipc_send(&mut ipc, req_id, IpcClientMsg::GetState).await;
        if let IpcServerMsg::State(state) = ipc_recv_reply(&mut ipc, req_id).await.message {
            if state.tasks.iter().any(|t| t.task_id == task_id && t.status == TaskStatus::Completed) {
                completed = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(completed, "task did not complete");
    http_cancel.cancel();

    // Still stays alive past idle_exit_delay while UI remains connected.
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert!(!daemon.is_finished());

    // Disconnecting the last UI client triggers clean auto-exit.
    drop(ipc);
    tokio::time::timeout(Duration::from_secs(1), daemon)
        .await
        .expect("daemon did not auto-exit after UI disconnected")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn auto_exit_respects_config_drafts_and_clipboard() {
    // 1. auto_exit_idle = false keeps the daemon alive with no clients.
    {
        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let (_pipe, shut, daemon) =
            start_auto_exit_test_daemon(tmp.path().join("data"), dl_dir, |cfg| {
                cfg.auto_exit_idle = false;
            })
            .await;
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(!daemon.is_finished(), "daemon exited with auto_exit_idle=false");
        shut.cancel();
        daemon.await.unwrap().unwrap();
    }

    // 2. clipboard_suggestions = true keeps the daemon alive with no clients.
    {
        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let (_pipe, shut, daemon) =
            start_auto_exit_test_daemon(tmp.path().join("data"), dl_dir, |cfg| {
                cfg.clipboard_suggestions = true;
            })
            .await;
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(!daemon.is_finished(), "daemon exited with clipboard_suggestions=true");
        shut.cancel();
        daemon.await.unwrap().unwrap();
    }

    // 3. A pending draft keeps the daemon alive after UI disconnects.
    {
        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::write(dl_dir.join("clash.bin"), b"existing").unwrap();
        let (pipe, shut, daemon) =
            start_auto_exit_test_daemon(tmp.path().join("data"), dl_dir.clone(), |cfg| {
                cfg.auto_exit_idle = true;
            })
            .await;
        let mut ipc = ipc_connect(&pipe).await;
        ipc_send(
            &mut ipc,
            1,
            IpcClientMsg::Hello {
                client_id: "draft-ui".into(),
                role: ClientRole::Ui,
            },
        )
        .await;
        assert!(matches!(ipc_recv_reply(&mut ipc, 1).await.message, IpcServerMsg::HelloAck { .. }));
        ipc_send(
            &mut ipc,
            2,
            IpcClientMsg::CreateTask(CreateTaskSpec {
                url: "http://127.0.0.1:1/clash.bin".into(),
                filename: Some("clash.bin".into()),
                folder: Some(dl_dir),
                headers: BTreeMap::new(),
                workers: Some(1),
                conflict_policy: Some(ConflictPolicy::Ask),
                draft_id: None,
                auto_start: true,
            }),
        )
        .await;
        assert!(matches!(
            ipc_recv_reply(&mut ipc, 2).await.message,
            IpcServerMsg::Created { drafted: true, .. }
        ));
        drop(ipc);
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(!daemon.is_finished(), "daemon exited with a pending draft");
        shut.cancel();
        daemon.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn app_state_idle_secs_tracks_idle_state_with_ws_session_connected() {
    let tmp = tempfile::tempdir().unwrap();
    let dl_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let (pipe, shut, daemon) =
        start_test_daemon(tmp.path().join("data"), dl_dir.clone(), 0).await;

    let mut launcher = ipc_connect(&pipe).await;
    ipc_send(
        &mut launcher,
        1,
        IpcClientMsg::Hello {
            client_id: "magicdeck-launcher".into(),
            role: ClientRole::Launcher,
        },
    )
    .await;
    assert!(matches!(
        ipc_recv_reply(&mut launcher, 1).await.message,
        IpcServerMsg::HelloAck { .. }
    ));

    // Idle with no UI, no tasks, no drafts -> Some(secs) and WS listener bound.
    ipc_send(&mut launcher, 2, IpcClientMsg::GetState).await;
    let initial = match ipc_recv_reply(&mut launcher, 2).await.message {
        IpcServerMsg::State(s) => s,
        other => panic!("expected State, got {other:?}"),
    };
    assert!(initial.idle_secs.is_some(), "expected Some idle_secs when idle");
    assert_eq!(
        initial.listen_state.status,
        ghostdl_core::ipc::ListenStatus::Listening
    );
    let ws_port = initial.listen_state.port.expect("WS listener must bind a real port");

    // Connect an authenticated browser extension WS session; idle_secs MUST remain Some.
    let mut ws = ws_connect(ws_port, Some("chrome-extension://testext"))
        .await
        .unwrap();
    let hello = serde_json::json!({
        "type": "hello",
        "protocolVersion": 2,
        "token": initial.config.browser.pair_token,
        "extensionVersion": "3.0.2",
        "clientKind": "chromium",
        "installType": "normal"
    });
    ws.send(Message::Text(hello.to_string().into())).await.unwrap();
    assert_eq!(ws_recv_json(&mut ws, &mut Vec::new()).await["type"], "hello_ack");

    tokio::time::sleep(Duration::from_millis(1100)).await;
    ipc_send(&mut launcher, 3, IpcClientMsg::GetState).await;
    let with_ws = match ipc_recv_reply(&mut launcher, 3).await.message {
        IpcServerMsg::State(s) => s,
        other => panic!("expected State, got {other:?}"),
    };
    assert!(
        with_ws.idle_secs.is_some_and(|s| s >= 1),
        "idle_secs should keep counting with an idle WS session connected, got {:?}",
        with_ws.idle_secs
    );

    // Rejected WS CreateTask resets the idle grace window.
    let bad_create = serde_json::json!({
        "type": "create_task",
        "requestId": "bad-reset",
        "source": "resource",
        "payload": { "url": "" }
    });
    ws.send(Message::Text(bad_create.to_string().into()))
        .await
        .unwrap();
    assert_eq!(
        ws_recv_json(&mut ws, &mut Vec::new()).await["status"],
        "rejected"
    );
    ipc_send(&mut launcher, 4, IpcClientMsg::GetState).await;
    let after_ws_create = match ipc_recv_reply(&mut launcher, 4).await.message {
        IpcServerMsg::State(s) => s,
        other => panic!("expected State, got {other:?}"),
    };
    assert!(
        after_ws_create.idle_secs.is_none_or(|s| s == 0),
        "WS CreateTask must reset idle_secs, got {:?}",
        after_ws_create.idle_secs
    );

    // Pending draft -> idle_secs is None; dismissing draft restores Some.
    std::fs::write(dl_dir.join("clash.bin"), b"existing").unwrap();
    ipc_send(
        &mut launcher,
        5,
        IpcClientMsg::CreateTask(CreateTaskSpec {
            url: "http://127.0.0.1:1/clash.bin".into(),
            filename: Some("clash.bin".into()),
            folder: Some(dl_dir.clone()),
            headers: BTreeMap::new(),
            workers: Some(1),
            conflict_policy: Some(ConflictPolicy::Ask),
            draft_id: None,
            auto_start: true,
        }),
    )
    .await;
    let draft_id = match ipc_recv_reply(&mut launcher, 5).await.message {
        IpcServerMsg::Created {
            drafted: true,
            draft_id: Some(id),
            ..
        } => id,
        other => panic!("expected drafted task, got {other:?}"),
    };
    ipc_send(&mut launcher, 6, IpcClientMsg::GetState).await;
    let with_draft = match ipc_recv_reply(&mut launcher, 6).await.message {
        IpcServerMsg::State(s) => s,
        other => panic!("expected State, got {other:?}"),
    };
    assert_eq!(with_draft.idle_secs, None);

    ipc_send(&mut launcher, 7, IpcClientMsg::DismissDraft { draft_id }).await;
    assert!(matches!(ipc_recv_reply(&mut launcher, 7).await.message, IpcServerMsg::Ack));
    ipc_send(&mut launcher, 8, IpcClientMsg::GetState).await;
    let after_dismiss = match ipc_recv_reply(&mut launcher, 8).await.message {
        IpcServerMsg::State(s) => s,
        other => panic!("expected State, got {other:?}"),
    };
    assert!(after_dismiss.idle_secs.is_some());

    // Attached UI -> idle_secs is None.
    let mut ui = ipc_connect(&pipe).await;
    ipc_send(
        &mut ui,
        1,
        IpcClientMsg::Hello {
            client_id: "test-ui".into(),
            role: ClientRole::Ui,
        },
    )
    .await;
    assert!(matches!(
        ipc_recv_reply(&mut ui, 1).await.message,
        IpcServerMsg::HelloAck { .. }
    ));
    ipc_send(&mut launcher, 9, IpcClientMsg::GetState).await;
    let with_ui = match ipc_recv_reply(&mut launcher, 9).await.message {
        IpcServerMsg::State(s) => s,
        other => panic!("expected State, got {other:?}"),
    };
    assert_eq!(with_ui.idle_secs, None);
    drop(ui);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Active task -> idle_secs is None.
    let payload = Arc::new(make_payload(64 * 1024));
    let (addr, http_cancel) = start_mock_http_server(
        payload,
        true,
        Some(Duration::from_millis(200)),
        Arc::new(AtomicBool::new(true)),
    )
    .await;
    ipc_send(
        &mut launcher,
        10,
        IpcClientMsg::CreateTask(CreateTaskSpec {
            url: format!("http://{addr}/slow.bin"),
            filename: Some("slow.bin".into()),
            folder: Some(dl_dir),
            headers: BTreeMap::new(),
            workers: Some(1),
            conflict_policy: Some(ConflictPolicy::Overwrite),
            draft_id: None,
            auto_start: true,
        }),
    )
    .await;
    let task_id = match ipc_recv_reply(&mut launcher, 10).await.message {
        IpcServerMsg::Created {
            task_id,
            drafted: false,
            ..
        } => task_id,
        other => panic!("expected created task, got {other:?}"),
    };
    ipc_send(&mut launcher, 11, IpcClientMsg::GetState).await;
    let with_task = match ipc_recv_reply(&mut launcher, 11).await.message {
        IpcServerMsg::State(s) => s,
        other => panic!("expected State, got {other:?}"),
    };
    assert_eq!(with_task.idle_secs, None);

    ipc_send(
        &mut launcher,
        12,
        IpcClientMsg::TaskAction {
            task_id,
            action: TaskAction::Cancel,
        },
    )
    .await;
    let _ = ipc_recv_reply(&mut launcher, 12).await;
    http_cancel.cancel();

    drop(ws);
    shut.cancel();
    daemon.await.unwrap().unwrap();
}

async fn connect_launcher(pipe: &str) -> NamedPipeClient {
    let mut cli = ipc_connect(pipe).await;
    ipc_send(
        &mut cli,
        1,
        IpcClientMsg::Hello {
            client_id: "cli".into(),
            role: ClientRole::Launcher,
        },
    )
    .await;
    assert!(matches!(
        ipc_recv_reply(&mut cli, 1).await.message,
        IpcServerMsg::HelloAck { .. }
    ));
    cli
}

#[tokio::test]
async fn release_idle_respects_auto_exit_flag_and_exits_promptly_when_enabled() {
    {
        let tmp = tempfile::tempdir().unwrap();
        let (pipe, _shut, daemon) = start_desktop_test_daemon(
            tmp.path().join("data"),
            tmp.path().join("dl"),
            Some(Duration::from_secs(30)),
            |cfg| cfg.auto_exit_idle = true,
        )
        .await;
        let mut cli = connect_launcher(&pipe).await;
        ipc_send(&mut cli, 2, IpcClientMsg::ReleaseIdle).await;
        assert!(matches!(ipc_recv_reply(&mut cli, 2).await.message, IpcServerMsg::Ack));
        drop(cli);
        tokio::time::timeout(Duration::from_secs(2), daemon)
            .await
            .expect("daemon did not exit promptly after ReleaseIdle")
            .unwrap()
            .unwrap();
    }
    {
        let tmp = tempfile::tempdir().unwrap();
        let (pipe, shut, daemon) = start_desktop_test_daemon(
            tmp.path().join("data"),
            tmp.path().join("dl"),
            Some(Duration::from_millis(80)),
            |cfg| cfg.auto_exit_idle = false,
        )
        .await;
        let mut cli = connect_launcher(&pipe).await;
        ipc_send(&mut cli, 2, IpcClientMsg::ReleaseIdle).await;
        assert!(matches!(ipc_recv_reply(&mut cli, 2).await.message, IpcServerMsg::Ack));
        drop(cli);
        tokio::time::sleep(Duration::from_millis(220)).await;
        assert!(!daemon.is_finished(), "ReleaseIdle must not stop daemon when auto_exit_idle=false");
        shut.cancel();
        daemon.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn release_idle_waits_for_other_clients_ui_and_tasks_and_clears_on_new_work() {
    // Active second CLI and UI connection both defer immediate exit; UI resets the flag.
    {
        let tmp = tempfile::tempdir().unwrap();
        let (pipe, shut, daemon) = start_desktop_test_daemon(
            tmp.path().join("data"),
            tmp.path().join("dl"),
            Some(Duration::from_secs(30)),
            |cfg| cfg.auto_exit_idle = true,
        )
        .await;
        let mut cli1 = connect_launcher(&pipe).await;
        let cli2 = connect_launcher(&pipe).await;
        ipc_send(&mut cli1, 2, IpcClientMsg::ReleaseIdle).await;
        assert!(matches!(ipc_recv_reply(&mut cli1, 2).await.message, IpcServerMsg::Ack));
        drop(cli1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!daemon.is_finished(), "second CLI kept daemon alive");

        let mut ui = ipc_connect(&pipe).await;
        ipc_send(&mut ui, 1, IpcClientMsg::Hello {
            client_id: "ui".into(),
            role: ClientRole::Ui,
        }).await;
        assert!(matches!(ipc_recv_reply(&mut ui, 1).await.message, IpcServerMsg::HelloAck { .. }));
        drop(cli2);
        drop(ui);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!daemon.is_finished(), "UI connect must clear immediate_idle_exit");
        shut.cancel();
        daemon.await.unwrap().unwrap();
    }

    // Active transfer delays immediate exit until completion; creating a new task clears it.
    {
        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let (pipe, _shut, daemon) = start_desktop_test_daemon(
            tmp.path().join("data"),
            dl_dir.clone(),
            Some(Duration::from_secs(30)),
            |cfg| {
                cfg.auto_exit_idle = true;
                cfg.initial_workers = 1;
            },
        )
        .await;
        let payload = Arc::new(make_payload(256 * 1024));
        let throttle = Arc::new(AtomicBool::new(true));
        let (addr, http_cancel) = start_mock_http_server(
            payload,
            false,
            Some(Duration::from_millis(100)),
            throttle.clone(),
        )
        .await;
        let mut cli = connect_launcher(&pipe).await;
        ipc_send(
            &mut cli,
            2,
            IpcClientMsg::CreateTask(CreateTaskSpec {
                url: format!("http://{addr}/job.bin"),
                filename: Some("job.bin".into()),
                folder: Some(dl_dir),
                headers: BTreeMap::new(),
                workers: Some(1),
                conflict_policy: Some(ConflictPolicy::Overwrite),
                draft_id: None,
                auto_start: true,
            }),
        )
        .await;
        assert!(matches!(ipc_recv_reply(&mut cli, 2).await.message, IpcServerMsg::Created { drafted: false, .. }));
        ipc_send(&mut cli, 3, IpcClientMsg::ReleaseIdle).await;
        assert!(matches!(ipc_recv_reply(&mut cli, 3).await.message, IpcServerMsg::Ack));
        drop(cli);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!daemon.is_finished(), "ReleaseIdle must not interrupt an active transfer");
        throttle.store(false, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(5), daemon)
            .await
            .expect("daemon did not exit promptly after task completed")
            .unwrap()
            .unwrap();
        http_cancel.cancel();
    }

    // Creating a new task after ReleaseIdle clears immediate_idle_exit.
    {
        let tmp = tempfile::tempdir().unwrap();
        let dl_dir = tmp.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let (pipe, shut, daemon) = start_desktop_test_daemon(
            tmp.path().join("data"),
            dl_dir.clone(),
            Some(Duration::from_secs(30)),
            |cfg| cfg.auto_exit_idle = true,
        )
        .await;
        let mut cli = connect_launcher(&pipe).await;
        ipc_send(&mut cli, 2, IpcClientMsg::ReleaseIdle).await;
        assert!(matches!(ipc_recv_reply(&mut cli, 2).await.message, IpcServerMsg::Ack));
        ipc_send(
            &mut cli,
            3,
            IpcClientMsg::CreateTask(CreateTaskSpec {
                url: "http://127.0.0.1:1/paused.bin".into(),
                filename: Some("paused.bin".into()),
                folder: Some(dl_dir),
                headers: BTreeMap::new(),
                workers: Some(1),
                conflict_policy: Some(ConflictPolicy::Overwrite),
                draft_id: None,
                auto_start: false,
            }),
        )
        .await;
        assert!(matches!(ipc_recv_reply(&mut cli, 3).await.message, IpcServerMsg::Created { drafted: false, .. }));
        drop(cli);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!daemon.is_finished(), "new task must clear immediate_idle_exit");
        shut.cancel();
        daemon.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn agent_instance_daemon_exits_on_release_idle_even_if_config_disables_auto_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("instance-data");
    let storage = Storage::open(data_dir.clone()).unwrap();
    let mut cfg = storage.load_or_init_config().unwrap();
    cfg.auto_exit_idle = false;
    cfg.download_folder = tmp.path().join("dl");
    storage.save_config(&cfg).unwrap();

    let pipe_name = format!(r"\\.\pipe\GhostDownloaderRS.Test.{}", win32::generate_id("inst"));
    let shutdown = CancellationToken::new();
    let daemon = tokio::spawn(run_daemon(CoordinatorOptions {
        data_dir,
        pipe_name: pipe_name.clone(),
        enable_ui_launch: false,
        enable_autostart_sync: false,
        agent_mode: true,
        auto_exit_override: Some(true),
        idle_exit_override: Some(Duration::from_secs(30)),
        ws_port_override: Some(0),
        startup_route: None,
        startup_urls: Vec::new(),
        tray_rx: None,
        tray_handle: None,
        shutdown_token: shutdown.clone(),
    }));

    let mut cli = connect_launcher(&pipe_name).await;
    ipc_send(&mut cli, 2, IpcClientMsg::ReleaseIdle).await;
    assert!(matches!(ipc_recv_reply(&mut cli, 2).await.message, IpcServerMsg::Ack));
    drop(cli);
    tokio::time::timeout(Duration::from_secs(2), daemon)
        .await
        .expect("agent instance daemon did not exit promptly after ReleaseIdle")
        .unwrap()
        .unwrap();
}

include!("browser_regression_tests.rs");

#[path = "direct_write_tests.rs"]
mod direct_write;

#[path = "control_tests.rs"]
mod controls;
