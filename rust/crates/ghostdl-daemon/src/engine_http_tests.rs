use super::*;
use crate::tests::make_test_record;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

#[test]
fn commit_small_first_and_slow_batches_without_waiting_for_a_full_write() {
    let started = Instant::now();
    assert!(batch_ready(LEASE_CHUNK_BYTES, true, started));
    assert!(batch_ready(WRITE_BATCH_BYTES, false, started));
    assert!(batch_ready(LEASE_CHUNK_BYTES, false, started - WRITE_BATCH_WINDOW));
    assert!(!batch_ready(LEASE_CHUNK_BYTES - 1, false, started - WRITE_BATCH_WINDOW));
}

#[tokio::test]
async fn only_skip_sync_when_no_new_data_has_been_written() {
    let tmp = tempfile::tempdir().unwrap();
    let writer = DiskWriter::open(tmp.path().join("out.part"), Some(5), false, true).await.unwrap();
    assert!(writer.file.lock().await.needs_sync);
    writer.sync_barrier().await.unwrap();
    assert!(!writer.file.lock().await.needs_sync);
    writer.write_at(2, Bytes::from_static(b"abc")).await.unwrap();
    assert!(writer.file.lock().await.needs_sync);
    writer.sync_barrier().await.unwrap();
    writer.check_existing(2, Bytes::from_static(b"abc")).await.unwrap();
    assert!(!writer.file.lock().await.needs_sync);
    writer.close().await.unwrap();
    let resumed = DiskWriter::open(tmp.path().join("out.part"), Some(5), true, false).await.unwrap();
    assert!(!resumed.file.lock().await.needs_sync);
    resumed.close().await.unwrap();
    let resized = DiskWriter::open(tmp.path().join("out.part"), Some(8), true, false).await.unwrap();
    assert!(resized.file.lock().await.needs_sync);
    resized.close().await.unwrap();
}

#[test]
fn account_for_delayed_and_short_speed_samples() {
    assert_eq!(bytes_per_second(1500, Duration::from_millis(1500)), 1000);
    assert_eq!(bytes_per_second(500, Duration::from_millis(500)), 1000);
    assert_eq!(bytes_per_second(1000, Duration::ZERO), 0);
}

async fn download(root: &Path, responses: Vec<String>, expected: Option<String>) -> TaskRecord {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/payload.bin", listener.local_addr().unwrap());
    let serve = async move {
        for response in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = socket.split();
            let mut request = BufReader::new(reader).lines();
            while let Some(line) = request.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
            }
            writer.write_all(response.as_bytes()).await.unwrap();
        }
    };
    let mut record = make_test_record(&root.join("out"), url, "payload.bin", 1);
    record.options.sha256 = expected;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let ctx = TaskRunContext {
        config: AppConfig {
            download_folder: record.output_folder.clone(),
            initial_workers: 1,
            max_workers: 1,
            ..Default::default()
        },
        record,
        files: Default::default(),
        clients: HttpClients {
            primary: client.clone(),
            direct: client,
            bypass_proxy_for_mirrors: false,
        },
        hf_token: None,
        storage: Storage::open(root.join("state")).unwrap(),
        limiter: Arc::new(GlobalLimiter::new(None)),
        worker_budget: Arc::new(ConnectionPool::new(1)),
        cancel: CancellationToken::new(),
        events_tx,
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(serve, run_download_task(ctx));
    })
    .await
    .unwrap();
    while let Ok(event) = events.try_recv() {
        match event {
            EngineEvent::Completed { record, .. } | EngineEvent::Failed { record, .. } => {
                return record;
            }
            _ => {}
        }
    }
    panic!("missing terminal event");
}

#[tokio::test]
async fn empty_range_probe_checks_digest_before_publication() {
    let empty = concat!(
        "HTTP/1.1 416 Range Not Satisfiable\r\n",
        "Content-Range: bytes */0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    let tmp = tempfile::tempdir().unwrap();
    let failed = download(tmp.path(), vec![empty.to_owned()], Some("0".repeat(64))).await;
    assert_eq!(failed.last_error.unwrap().code, "sha256_mismatch");
    assert!(!tmp.path().join("out/payload.bin").exists());

    let digest = format!("{:X}", Sha256::digest(b""));
    let completed = download(tmp.path(), vec![empty.to_owned()], Some(digest)).await;
    assert_eq!(completed.status, TaskStatus::Completed);
    assert_eq!(std::fs::metadata(completed.output_path()).unwrap().len(), 0);
}

#[tokio::test]
async fn server_capped_ranges_continue_without_a_retry_delay_per_response() {
    let tmp = tempfile::tempdir().unwrap();
    let limit = LEASE_CHUNK_BYTES;
    let size = 12 * limit;
    let mut responses = vec![format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-1/{size}\r\n\
         Content-Length: 1\r\nConnection: close\r\n\r\nx",
    )];
    for start in (0..size).step_by(limit) {
        let last = start + limit - 1;
        responses.push(format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{last}/{size}\r\n\
             Content-Length: {limit}\r\nConnection: close\r\n\r\n{}", "x".repeat(limit),
        ));
    }
    // download() has a ten-second timeout. Eleven one-second backoffs cannot pass.
    let task = download(tmp.path(), responses, None).await;
    assert_eq!(task.status, TaskStatus::Completed, "{:?}", task.last_error);
    assert_eq!(task.checkpoint_generation, 1);
    assert_eq!(std::fs::read(task.output_path()).unwrap(), vec![b'x'; size]);
}

#[tokio::test]
async fn ignored_range_uses_the_only_response_and_verifies_the_complete_body() {
    for headers in [
        "Content-Length: 5\r\nConnection: close\r\n\r\nhello",
        "Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let digest = format!("{:x}", Sha256::digest(b"hello"));
        let task = download(tmp.path(), vec![format!("HTTP/1.1 200 OK\r\n{headers}")], Some(digest)).await;
        assert_eq!(task.status, TaskStatus::Completed, "{:?}", task.last_error);
        assert!(!task.supports_range);
        assert_eq!(std::fs::read(task.output_path()).unwrap(), b"hello");
    }
}

#[tokio::test]
async fn ignored_range_retries_an_early_disconnect_only_with_a_matching_plain_body() {
    let short = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nETag: \"a\"\r\nConnection: close\r\n\r\nhe";
    for (tag, success) in [("a", true), ("b", false)] {
        let tmp = tempfile::tempdir().unwrap();
        let full = format!("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nETag: \"{tag}\"\r\nConnection: close\r\n\r\nhello");
        let task = download(tmp.path(), vec![short.into(), full], None).await;
        assert_eq!(task.status == TaskStatus::Completed, success, "{:?}", task.last_error);
        if success {
            assert_eq!(std::fs::read(task.output_path()).unwrap(), b"hello");
        } else {
            assert!(!task.output_path().exists());
            assert_eq!(task.last_error.unwrap().code, "stream_changed");
        }
    }
}

#[tokio::test]
async fn ignored_range_rejects_repeated_truncation() {
    let tmp = tempfile::tempdir().unwrap();
    let response = "HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\nhello";
    let task = download(tmp.path(), vec![response.into(), response.into()], None).await;
    assert_eq!(task.status, TaskStatus::Failed);
    assert!(!task.output_path().exists());
    assert_eq!(task.received_bytes, 0);
}

async fn chunked_download(root: &Path, ranged: bool, extra: bool) -> TaskRecord {
    let size = LEASE_CHUNK_BYTES;
    let (probe, status) = if ranged {
        (
            format!(
                "206 Partial Content\r\nContent-Range: bytes 1-1/{size}\r\n\
                 Content-Length: 1\r\nConnection: close\r\n\r\nx"
            ),
            format!("206 Partial Content\r\nContent-Range: bytes 0-{}/{size}", size - 1),
        )
    } else {
        // A contradictory Content-Range on 200 is not a reusable full body.
        // Exercise the separate sequential GET with a known expected size.
        (
            format!("200 OK\r\nContent-Range: bytes 0-{}/{size}\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n{}", size - 1, "x".repeat(size)),
            "200 OK".to_owned(),
        )
    };
    let tail = if extra { "1\r\n!\r\n" } else { "" };
    let response = format!(
        "HTTP/1.1 {status}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
         {size:x}\r\n{}\r\n{tail}0\r\n\r\n",
        "x".repeat(size),
    );
    download(root, vec![format!("HTTP/1.1 {probe}"), response], None).await
}

#[tokio::test]
async fn chunked_range_rejects_extra_bytes_after_a_full_lease() {
    let tmp = tempfile::tempdir().unwrap();
    let record = chunked_download(tmp.path(), true, true).await;
    assert_eq!(record.last_error.unwrap().code, "oversize_range");
    assert!(!tmp.path().join("out/payload.bin").exists());
    assert_eq!(record.received_bytes, 0);
    assert_eq!(record.checkpoint_generation, 0);
    assert!(!record.progress_path.exists());
}

#[tokio::test]
async fn ignored_range_rejects_extra_bytes_before_saving_full_progress() {
    let tmp = tempfile::tempdir().unwrap();
    let record = chunked_download(tmp.path(), false, true).await;
    assert_eq!(record.last_error.unwrap().code, "oversize_body");
    assert_eq!(record.received_bytes, 0);
    assert!(!tmp.path().join("out/payload.bin").exists());
}

#[tokio::test]
async fn chunked_body_ending_at_a_full_lease_completes() {
    for ranged in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let record = chunked_download(tmp.path(), ranged, false).await;
        assert_eq!(record.status, TaskStatus::Completed);
        assert_eq!(
            std::fs::read(record.output_path()).unwrap(),
            vec![b'x'; LEASE_CHUNK_BYTES],
        );
    }
}
