//! End-to-end assertions for byte ownership, independent of socket timing.
use super::*;
use crate::engine::{AUDIT_WRITES, WriteAudit};
use std::sync::Mutex;
use tokio::time::timeout;

fn check_intervals(writes: &WriteAudit, expected: u64) {
    let mut runs = writes.lock().unwrap().clone();
    runs.sort_unstable();
    let mut through = 0;
    for (start, end) in runs {
        assert_eq!(start, through, "gap or repeated payload write at {start}");
        assert!(end > start);
        through = end;
    }
    assert_eq!(through, expected, "each byte must have exactly one writer");
}

fn context(
    data: &std::path::Path,
    record: TaskRecord,
    budget: Arc<ConnectionPool>,
    events_tx: mpsc::UnboundedSender<EngineEvent>,
) -> TaskRunContext {
    let config = AppConfig {
        download_folder: record.output_folder.clone(),
        min_segment_bytes: 128 * 1024,
        initial_workers: 8,
        max_workers: 12,
        auto_speedup: true,
        ..Default::default()
    };
    TaskRunContext {
        record,
        config,
        worker_budget: budget,
        events_tx,
        files: Default::default(),
        clients: HttpClients::build(&ProxyConfig::default()).unwrap(),
        hf_token: None,
        storage: Storage::open(data.to_owned()).unwrap(),
        limiter: Arc::new(GlobalLimiter::new(None)),
        cancel: CancellationToken::new(),
    }
}

#[tokio::test]
async fn resize_then_pause_resume_writes_every_byte_exactly_once() {
    let payload = Arc::new(make_payload(4 * 1024 * 1024 + 331));
    let throttle = Arc::new(AtomicBool::new(true));
    let (addr, server) = start_mock_http_server(
        payload.clone(),
        true,
        Some(Duration::from_millis(15)),
        throttle.clone(),
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("state");
    let out = tmp.path().join("target");
    // Exercise the same four-to-one transition regardless of the automatic start ceiling.
    let original = make_test_record(&out, format!("http://{addr}/resize"), "resize.bin", 4);
    let total = payload.len() as u64;
    let final_path = original.output_path();
    let part = original.partial_path.clone();
    let progress = original.progress_path.clone();
    let budget = Arc::new(ConnectionPool::new(8));
    let writes: WriteAudit = Arc::new(Mutex::new(Vec::new()));
    let (tx, mut events) = mpsc::unbounded_channel();
    let ctx = context(&data, original, budget.clone(), tx);
    let cancel = ctx.cancel.clone();
    let first = tokio::spawn(AUDIT_WRITES.scope(writes.clone(), run_download_task(ctx)));
    let mut reduced = false;
    let mut paused = timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await.unwrap() {
                EngineEvent::Progress {
                    received_bytes,
                    active_workers: 4,
                    ..
                } if received_bytes > 0 && !reduced => {
                    assert_eq!(std::fs::metadata(&part).unwrap().len(), total);
                    assert!(!final_path.exists());
                    reduced = true;
                    budget.resize(1);
                }
                EngineEvent::Progress {
                    active_workers: 1, ..
                } if reduced => cancel.cancel(),
                EngineEvent::Paused { record, .. } => break record,
                EngineEvent::Completed { .. } => panic!("task finished without shrinking"),
                EngineEvent::Failed { record, .. } => panic!("failed: {:?}", record.last_error),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    first.await.unwrap();
    let checkpoint = std::fs::read(&progress).unwrap();
    let states = decode_and_validate_ghd(&checkpoint, total, 512).unwrap();
    assert!(reduced && paused.received_bytes > 0 && paused.received_bytes < total);
    assert_eq!(total_completed_bytes(&states), paused.received_bytes);
    assert_eq!(
        writes
            .lock()
            .unwrap()
            .iter()
            .map(|(a, b)| b - a)
            .sum::<u64>(),
        paused.received_bytes
    );
    assert_eq!(
        std::fs::read_dir(&out).unwrap().count(),
        2,
        "one .part plus a small binary checkpoint"
    );
    paused.status = TaskStatus::Probing;
    paused.generation += 1;
    budget.resize(9);
    throttle.store(false, Ordering::Relaxed);
    let (tx, mut events) = mpsc::unbounded_channel();
    let ctx = context(&data, paused, budget, tx);
    timeout(
        Duration::from_secs(10),
        AUDIT_WRITES.scope(writes.clone(), run_download_task(ctx)),
    )
    .await
    .unwrap();
    server.cancel();
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| matches!(e, EngineEvent::Completed { .. }))
    );
    assert_eq!(
        sha256_hex(&std::fs::read(&final_path).unwrap()),
        sha256_hex(&payload)
    );
    assert!(!part.exists() && !progress.exists());
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
    check_intervals(&writes, total);
}

#[test]
fn more_downloads_than_blocking_threads_do_not_starve_checkpoints() {
    // The shipping runtime has four blocking threads but may have sixteen
    // active tasks. A permanent blocking_recv per file used to deadlock it.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(2)
        .build()
        .unwrap();
    rt.block_on(async {
        let payload = Arc::new(make_payload(512 * 1024 + 1027));
        let (addr, server) = start_mock_http_server(
            payload.clone(),
            true,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("state");
        let out = tmp.path().join("target");
        let budget = Arc::new(ConnectionPool::new(3));
        let mut transfers = Vec::new();
        for n in 0..8 {
            let record = make_test_record(
                &out,
                format!("http://{addr}/{n}"),
                &format!("task{n}.bin"),
                8,
            );
            let path = record.output_path();
            let writes: WriteAudit = Arc::new(Mutex::new(Vec::new()));
            let (tx, _rx) = mpsc::unbounded_channel();
            let ctx = context(&data, record, budget.clone(), tx);
            let join = tokio::spawn(AUDIT_WRITES.scope(writes.clone(), run_download_task(ctx)));
            transfers.push((join, writes, path));
        }
        timeout(Duration::from_secs(12), async {
            for (join, writes, path) in transfers {
                join.await.unwrap();
                check_intervals(&writes, payload.len() as u64);
                assert_eq!(std::fs::read(path).unwrap(), *payload);
            }
        })
        .await
        .unwrap();
        server.cancel();
    });
}

#[derive(Clone, Copy)]
enum Unstable {
    LostRange,
    NoValidator,
    ChangedTotal,
    ChangedTag,
    BeyondEnd,
}

async fn shifting_server(
    data: Arc<Vec<u8>>,
    behavior: Unstable,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let data = data.clone();
            tokio::spawn(async move {
                let Some((_, headers)) = read_http_request(&mut stream).await else {
                    return;
                };
                let range = headers.get("range").map(String::as_str);
                let tag = match behavior {
                    Unstable::NoValidator => "",
                    Unstable::ChangedTag if range != Some("bytes=1-1") => "ETag: \"different\"\r\n",
                    _ => "ETag: \"stable\"\r\n",
                };
                let total = data.len();
                let (status, content_range, body) = if range == Some("bytes=1-1") {
                    (
                        "206 Partial Content",
                        format!("Content-Range: bytes 1-1/{total}\r\n"),
                        &data[1..2],
                    )
                } else if let (
                    Some(request),
                    Unstable::ChangedTotal | Unstable::ChangedTag | Unstable::BeyondEnd,
                ) = (range, behavior)
                {
                    let (lo, hi) = request[6..].split_once('-').unwrap();
                    let start = lo.parse::<usize>().unwrap();
                    let end = hi.parse::<usize>().unwrap();
                    let reported = total + usize::from(matches!(behavior, Unstable::ChangedTotal));
                    let last = end + usize::from(matches!(behavior, Unstable::BeyondEnd));
                    (
                        "206 Partial Content",
                        format!("Content-Range: bytes {start}-{last}/{reported}\r\n"),
                        &data[start..=end],
                    )
                } else {
                    ("200 OK", String::new(), &data[..])
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{tag}{content_range}\r\n",
                    body.len()
                );
                if stream.write_all(header.as_bytes()).await.is_ok() {
                    let _ = stream.write_all(body).await;
                }
            });
        }
    });
    (addr, handle)
}

async fn audited_transfer(
    record: TaskRecord,
    data: &std::path::Path,
    writes: &WriteAudit,
) -> TaskRecord {
    let (tx, mut events) = mpsc::unbounded_channel();
    let ctx = context(data, record, Arc::new(ConnectionPool::new(8)), tx);
    timeout(
        Duration::from_secs(10),
        AUDIT_WRITES.scope(writes.clone(), run_download_task(ctx)),
    )
    .await
    .unwrap();
    while let Ok(event) = events.try_recv() {
        if let EngineEvent::Completed { record, .. } | EngineEvent::Failed { record, .. } = event {
            return record;
        }
    }
    panic!("missing terminal event");
}

fn seed_partial(record: &mut TaskRecord, payload: &[u8], saved: &[(u64, u64)]) -> WriteAudit {
    use ghostdl_core::segment::{SegmentState, encode_ghd};
    std::fs::create_dir_all(&record.output_folder).unwrap();
    let size = payload.len() as u64;
    let mut bytes = vec![0; payload.len()];
    let states: Vec<_> = saved
        .iter()
        .enumerate()
        .map(|(i, &(start, pos))| {
            let end = saved.get(i + 1).map_or(size, |s| s.0);
            bytes[start as usize..pos as usize]
                .copy_from_slice(&payload[start as usize..pos as usize]);
            SegmentState { start, pos, end }
        })
        .collect();
    std::fs::write(&record.partial_path, bytes).unwrap();
    std::fs::write(&record.progress_path, encode_ghd(&states)).unwrap();
    record.file_size = Some(size);
    record.received_bytes = total_completed_bytes(&states);
    record.supports_range = true;
    Arc::new(Mutex::new(saved.to_vec()))
}

#[tokio::test]
async fn failed_checkpoint_publishes_no_new_ranges_and_preserves_the_old_map() {
    for ranged in [true, false] {
        check_failed_checkpoint(ranged).await;
    }
}

async fn check_failed_checkpoint(ranged: bool) {
    let payload = Arc::new(make_payload(768 * 1024 + 11));
    let (addr, server) = start_mock_http_server(
        payload.clone(), ranged, None, Arc::new(AtomicBool::new(false)),
    ).await;
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let out = tmp.path().join("files");
    let mut original = make_test_record(&out, format!("http://{addr}/resume"), "resume.bin", 4);
    original.validator.strong_etag = Some("\"ghostdl-test-etag\"".into());
    let prefix = 131_073u64;
    let known = seed_partial(&mut original, &payload, &[(0, prefix)]);
    original.checkpoint_generation = 7;
    let map = std::fs::read(&original.progress_path).unwrap();
    // The payload can be flushed, but writing the next .ghd.tmp must fail.
    let blocked = original.progress_path.with_extension("ghd.tmp");
    std::fs::create_dir(&blocked).unwrap();
    let attempt = Arc::new(Mutex::new(Vec::new()));
    let failed = audited_transfer(original, &data, &attempt).await;
    assert_eq!(failed.status, TaskStatus::Failed);
    assert_eq!(failed.last_error.as_ref().unwrap().code, "ckpt_io");
    assert_eq!(failed.received_bytes, prefix);
    assert_eq!(failed.checkpoint_generation, 7);
    assert!(!failed.output_path().exists());
    assert_eq!(std::fs::read(failed.progress_path).unwrap(), map);
    assert!(!attempt.lock().unwrap().is_empty());
    assert!(attempt.lock().unwrap().iter().all(|&(start, _)| start >= prefix));
    std::fs::remove_dir(blocked).unwrap();
    let storage = Storage::open(data.clone()).unwrap();
    let mut recovered = storage.load_and_recover_tasks().pop().unwrap();
    assert_eq!(recovered.received_bytes, prefix);
    assert_eq!(recovered.checkpoint_generation, 7);
    recovered.status = TaskStatus::Probing;
    let done = audited_transfer(recovered, &data, &known).await;
    server.cancel();
    assert_eq!(done.status, TaskStatus::Completed, "{:?}", done.last_error);
    check_intervals(&known, payload.len() as u64);
    assert_eq!(std::fs::read(done.output_path()).unwrap(), *payload);
}

#[tokio::test]
async fn saving_an_older_engine_snapshot_preserves_the_new_category() {
    let tmp = tempfile::tempdir().unwrap();
    let task = make_test_record(tmp.path(), "https://example.com/a".into(), "a.bin", 1);
    let (tx, _) = mpsc::unbounded_channel();
    let ctx = context(&tmp.path().join("state"), task, Arc::new(ConnectionPool::new(1)), tx);
    ctx.save_record(&ctx.record).unwrap();
    ctx.files.save_category(&ctx.storage, &ctx.record.task_id, Some("archive".into())).unwrap();
    assert_eq!(ctx.record.options.category_id, None);
    ctx.save_record(&ctx.record).unwrap();
    let persisted = ctx.storage.load_and_recover_tasks().pop().unwrap();
    assert_eq!(persisted.options.category_id.as_deref(), Some("archive"));
    ctx.files.save_category(&ctx.storage, &ctx.record.task_id, None).unwrap();
    ctx.save_record(&persisted).unwrap();
    let cleared = ctx.storage.load_and_recover_tasks().pop().unwrap();
    assert_eq!(cleared.options.category_id, None);
}

#[tokio::test]
async fn eight_workers_write_once_across_periodic_checkpoints() {
    check_parallel_writes(20 * 1024 * 1024 + 313).await;
}

#[tokio::test]
async fn large_auto_transfer_writes_once_across_connection_changes() {
    check_parallel_writes(64 * 1024 * 1024 + 313).await;
}

async fn check_parallel_writes(size: usize) {
    let payload = Arc::new(make_payload(size));
    let (addr, server) = start_mock_http_server(
        payload.clone(), true, None, Arc::new(AtomicBool::new(false)),
    ).await;
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("target");
    let mut record = make_test_record(&out, format!("http://{addr}/large"), "large.bin", 8);
    record.options.sha256 = Some(sha256_hex(&payload));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let done = audited_transfer(record, &tmp.path().join("data"), &writes).await;
    server.cancel();
    assert_eq!(done.status, TaskStatus::Completed, "{:?}", done.last_error);
    assert!(done.checkpoint_generation >= 2, "periodic and final checkpoints");
    check_intervals(&writes, payload.len() as u64);
    assert!(crate::outputs::still_owned(&done.output_path(), done.options.output_identity.as_deref()));
    assert_eq!(std::fs::read(done.output_path()).unwrap(), *payload);
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
}

#[tokio::test]
async fn fallback_200_fills_only_missing_bytes_even_without_an_etag() {
    for mode in [Unstable::LostRange, Unstable::NoValidator] {
        let payload = Arc::new(make_payload(1_024_311));
        let (addr, server) = shifting_server(payload.clone(), mode).await;
        let tmp = tempfile::tempdir().unwrap();
        let mut task = make_test_record(
            &tmp.path().join("out"),
            format!("http://{addr}/map"),
            "map.bin",
            6,
        );
        if matches!(mode, Unstable::LostRange) {
            task.validator.strong_etag = Some("\"stable\"".into());
        }
        let writes = seed_partial(
            &mut task,
            &payload,
            &[(0, 91_003), (265_079, 415_107), (647_423, 722_321)],
        );
        let done = audited_transfer(task, &tmp.path().join("data"), &writes).await;
        server.abort();
        assert_eq!(done.status, TaskStatus::Completed, "{:?}", done.last_error);
        assert!(!done.supports_range && !done.progress_path.exists());
        assert_eq!(
            &std::fs::read(done.output_path()).unwrap(),
            payload.as_ref()
        );
        check_intervals(&writes, payload.len() as u64);
    }
}

#[tokio::test]
async fn fallback_200_rejects_changed_saved_bytes_before_writing() {
    let payload = Arc::new(make_payload(832_107));
    let (addr, server) = shifting_server(payload.clone(), Unstable::NoValidator).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut task = make_test_record(
        &tmp.path().join("out"),
        format!("http://{addr}/changed"),
        "changed.bin",
        6,
    );
    let mut saved = (*payload).clone();
    saved[27] ^= 1;
    let writes = seed_partial(&mut task, &saved, &[(0, 11_003)]);
    let failed = audited_transfer(task, &tmp.path().join("data"), &writes).await;
    server.abort();
    assert_eq!(failed.status, TaskStatus::Failed);
    assert_eq!(failed.last_error.unwrap().code, "saved_bytes_changed");
    assert_eq!(*writes.lock().unwrap(), vec![(0, 11_003)]);
}

#[tokio::test]
async fn new_etag_does_not_authorize_old_unknown_bytes() {
    let payload = Arc::new(make_payload(850_007));
    let (addr, server) = shifting_server(payload.clone(), Unstable::LostRange).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut task = make_test_record(
        &tmp.path().join("out"),
        format!("http://{addr}/new"),
        "etag.bin",
        6,
    );
    let mut saved = (*payload).clone();
    saved[901] ^= 1;
    let writes = seed_partial(&mut task, &saved, &[(0, 145_639)]);
    let data = tmp.path().join("data");
    for _ in 0..2 {
        let failed = audited_transfer(task, &data, &writes).await;
        assert_eq!(failed.status, TaskStatus::Failed);
        assert_eq!(failed.last_error.unwrap().code, "saved_bytes_changed");
        assert_eq!(*writes.lock().unwrap(), vec![(0, 145_639)]);
        task = Storage::open(data.clone())
            .unwrap()
            .load_and_recover_tasks()
            .pop()
            .unwrap();
        assert!(task.validator.strong_etag.is_none());
        task.generation += 1;
    }
    server.abort();
}

#[tokio::test]
async fn unexpected_range_total_tag_or_end_never_reaches_disk() {
    for behavior in [
        Unstable::ChangedTotal,
        Unstable::ChangedTag,
        Unstable::BeyondEnd,
    ] {
        let payload = Arc::new(make_payload(512 * 1024 + 11));
        let (addr, server) = shifting_server(payload, behavior).await;
        let tmp = tempfile::tempdir().unwrap();
        let task = make_test_record(
            &tmp.path().join("out"),
            format!("http://{addr}/bad"),
            "bad.bin",
            8,
        );
        let writes = Arc::new(Mutex::new(Vec::new()));
        let failed = audited_transfer(task, &tmp.path().join("data"), &writes).await;
        server.abort();
        assert_eq!(failed.status, TaskStatus::Failed);
        assert!(!failed.output_path().exists());
        assert_eq!(failed.last_error.unwrap().code, "invalid_content_range");
        assert!(writes.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn saved_complete_map_only_needs_a_rename() {
    let payload = Arc::new(make_payload(832_107));
    let (addr, server) = shifting_server(payload.clone(), Unstable::ChangedTag).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut task = make_test_record(
        &tmp.path().join("out"),
        format!("http://{addr}/done"),
        "done.bin",
        6,
    );
    task.validator.strong_etag = Some("\"stable\"".into());
    let writes = seed_partial(&mut task, &payload, &[(0, payload.len() as u64)]);
    let done = audited_transfer(task, &tmp.path().join("data"), &writes).await;
    server.abort();
    assert_eq!(done.status, TaskStatus::Completed, "{:?}", done.last_error);
    assert_eq!(
        &std::fs::read(done.output_path()).unwrap(),
        payload.as_ref()
    );
    assert_eq!(writes.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn sequential_pause_restart_keeps_disk_progress_without_range() {
    let payload = Arc::new(make_payload(2 * 1024 * 1024 + 33));
    let throttle = Arc::new(AtomicBool::new(true));
    let (addr, server) = start_mock_http_server(
        payload.clone(),
        false,
        Some(Duration::from_millis(10)),
        throttle.clone(),
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let task = make_test_record(
        &tmp.path().join("out"),
        format!("http://{addr}/plain"),
        "plain.bin",
        8,
    );
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (tx, mut events) = mpsc::unbounded_channel();
    let ctx = context(&data, task, Arc::new(ConnectionPool::new(8)), tx);
    let cancel = ctx.cancel.clone();
    let transfer = tokio::spawn(AUDIT_WRITES.scope(writes.clone(), run_download_task(ctx)));
    timeout(Duration::from_secs(5), async {
        while let Some(event) = events.recv().await {
            match event {
                EngineEvent::Progress { received_bytes, .. } if received_bytes > 0 => {
                    cancel.cancel()
                }
                EngineEvent::Paused { .. } => return,
                _ => {}
            }
        }
        panic!("no pause");
    })
    .await
    .unwrap();
    transfer.await.unwrap();
    let mut cached = Storage::open(data.clone())
        .unwrap()
        .load_and_recover_tasks()
        .pop()
        .unwrap();
    assert!(cached.received_bytes > 0 && cached.received_bytes < payload.len() as u64);
    assert!(!cached.supports_range && cached.progress_path.exists());
    cached.generation += 1;
    throttle.store(false, Ordering::Relaxed);
    let done = audited_transfer(cached, &data, &writes).await;
    server.cancel();
    assert_eq!(done.status, TaskStatus::Completed, "{:?}", done.last_error);
    assert_eq!(
        &std::fs::read(done.output_path()).unwrap(),
        payload.as_ref()
    );
    check_intervals(&writes, payload.len() as u64);
}
