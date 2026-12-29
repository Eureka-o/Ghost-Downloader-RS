mod browser_regression {
    use super::*;
    use ghostdl_core::ipc::{AppState, UiRoute};
    use ghostdl_core::task::DraftSummary;
    use serde_json::{Value, json};
    use tokio_tungstenite::WebSocketStream;

    async fn connect_ui(pipe: &str) -> NamedPipeClient {
        let mut ipc = ipc_connect(pipe).await;
        ipc_send(
            &mut ipc,
            1,
            IpcClientMsg::Hello {
                client_id: "browser-regression".into(),
                role: ClientRole::Ui,
            },
        )
        .await;
        assert!(matches!(
            ipc_recv_reply(&mut ipc, 1).await.message,
            IpcServerMsg::HelloAck { .. }
        ));
        ipc
    }

    async fn state(ipc: &mut NamedPipeClient, request_id: u64) -> AppState {
        ipc_send(ipc, request_id, IpcClientMsg::GetState).await;
        match ipc_recv_reply(ipc, request_id).await.message {
            IpcServerMsg::State(state) => state,
            other => panic!("expected app state, got {other:?}"),
        }
    }

    async fn connect_extension(state: &AppState) -> WebSocketStream<TcpStream> {
        let mut ws = ws_connect(
            state.listen_state.port.unwrap(),
            Some("chrome-extension://testext"),
        )
        .await
        .unwrap();
        let hello = json!({
            "type": "hello",
            "protocolVersion": 2,
            "token": state.config.browser.pair_token,
            "extensionVersion": "3.0.3",
            "clientKind": "chromium",
            "installType": "normal"
        });
        ws.send(Message::Text(hello.to_string().into()))
            .await
            .unwrap();
        assert_eq!(
            ws_recv_json(&mut ws, &mut Vec::new()).await["type"],
            "hello_ack"
        );
        ws
    }

    async fn request(
        ws: &mut WebSocketStream<TcpStream>,
        message: Value,
        reply_type: &str,
    ) -> Value {
        let request_id = message["requestId"].as_str().unwrap();
        ws.send(Message::Text(message.to_string().into()))
            .await
            .unwrap();
        let reply = ws_recv_json(ws, &mut Vec::new()).await;
        assert_eq!(reply["type"], reply_type);
        assert_eq!(reply["requestId"], request_id);
        reply
    }

    #[tokio::test]
    async fn desktop_delay_is_saved_and_reopening_resets_it_even_with_an_idle_extension() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let (pipe, _shutdown, daemon) =
            start_desktop_test_daemon(data.clone(), tmp.path().join("dl"), None, |_| {}).await;
        let mut ipc = connect_ui(&pipe).await;
        let initial = state(&mut ipc, 2).await;
        assert_eq!(initial.config.idle_exit_secs, 15);
        let _extension = connect_extension(&initial).await;
        let mut config = initial.config;
        config.idle_exit_secs = 1;
        ipc_send(&mut ipc, 3, IpcClientMsg::SaveConfig {
            expected_revision: initial.config_revision,
            config,
        }).await;
        assert!(matches!(ipc_recv_reply(&mut ipc, 3).await.message, IpcServerMsg::Ack));
        drop(ipc);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let mut reopened = connect_ui(&pipe).await;
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(!daemon.is_finished());
        assert_eq!(state(&mut reopened, 2).await.config.idle_exit_secs, 1);
        let closed = std::time::Instant::now();
        drop(reopened);
        tokio::time::timeout(Duration::from_secs(4), daemon)
            .await.expect("extension held the idle desktop open").unwrap().unwrap();
        assert!(closed.elapsed() >= Duration::from_millis(950));
        assert_eq!(Storage::open(data).unwrap().load_or_init_config().unwrap().idle_exit_secs, 1);
    }

    #[tokio::test]
    async fn closing_desktop_does_not_start_countdown_until_transfer_finishes() {
        let tmp = tempfile::tempdir().unwrap();
        let dl = tmp.path().join("dl");
        let (pipe, _shutdown, daemon) =
            start_desktop_test_daemon(tmp.path().join("data"), dl.clone(), None, |cfg| {
                cfg.idle_exit_secs = 1;
                cfg.initial_workers = 1;
            }).await;
        let mut ipc = connect_ui(&pipe).await;
        let mut ws = connect_extension(&state(&mut ipc, 2).await).await;
        let throttle = Arc::new(AtomicBool::new(true));
        let data = Arc::new(make_payload(1024 * 1024));
        let (addr, cancel) = start_mock_http_server(
            data.clone(), false, Some(Duration::from_millis(100)), throttle.clone(),
        ).await;
        let reply = request(&mut ws, json!({
            "type": "create_task", "requestId": "slow", "draft": false,
            "payload": {"url": format!("http://{addr}/slow.bin"), "filename": "slow.bin"}
        }), "create_task_result").await;
        assert_eq!(reply["status"], "created");
        drop(ipc);
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(!daemon.is_finished(), "desktop stopped an active transfer");
        let released = std::time::Instant::now();
        throttle.store(false, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(6), daemon).await.unwrap().unwrap().unwrap();
        cancel.cancel();
        assert!(released.elapsed() >= Duration::from_millis(950));
        assert_eq!(std::fs::read(dl.join("slow.bin")).unwrap(), *data);
    }

    #[tokio::test]
    async fn draft_override_write_failures_and_manifest_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let dl_dir = tmp.path().join("downloads");
        let (pipe, shutdown, daemon) = start_test_daemon(data_dir.clone(), dl_dir.clone(), 1).await;
        let storage = Storage::open(data_dir.clone()).unwrap();
        let mut ipc = connect_ui(&pipe).await;
        let initial = state(&mut ipc, 2).await;
        assert!(initial.config.browser.should_draft_taken_download);
        let mut ws = connect_extension(&initial).await;

        let mut create = json!({
            "type": "create_task",
            "requestId": "default-draft",
            "title": "New Name",
            "payload": {
                "url": "https://example.invalid/file.ZIP?token=mock",
                "filename": "",
                "headers": {"X-Test": "kept", "Cookie": "test_session=dummy_secret_42"},
                "size": 120,
                "supportsRange": true
            }
        });
        let reply = request(&mut ws, create.clone(), "create_task_result").await;
        assert_eq!(reply["status"], "drafted");
        let [draft]: [DraftSummary; 1] = storage.load_drafts().try_into().unwrap();
        assert_eq!(reply["taskId"], draft.task_id.as_str());
        assert_eq!(draft.source, "resource");
        assert_eq!(draft.suggested_name, "New Name.ZIP");
        assert_eq!(draft.headers.get("X-Test").unwrap(), "kept");
        let raw = std::fs::read_to_string(storage.draft_path(&draft.draft_id)).unwrap();
        assert!(raw.contains("protectedRequestV1"));
        assert!(!raw.contains("dummy_secret_42") && !raw.contains("?token=mock"));
        assert_eq!(
            draft.headers.get("Cookie").unwrap(),
            "test_session=dummy_secret_42"
        );
        assert_eq!(draft.file_size, Some(120));
        assert!(draft.supports_range);

        let confirm = IpcClientMsg::ConfirmDraft {
            draft_id: draft.draft_id.clone(),
            filename: draft.suggested_name.clone(),
            folder: dl_dir.clone(),
            workers: draft.workers,
            auto_start: false,
            conflict_policy: Some(ConflictPolicy::Rename),
            headers: None,
            category_id: None,
            torrent_files: None,
        };
        let tasks_dir = storage.tasks_dir();
        std::fs::remove_dir(&tasks_dir).unwrap();
        std::fs::write(&tasks_dir, b"block task writes").unwrap();
        ipc_send(&mut ipc, 3, confirm.clone()).await;
        assert!(matches!(
            ipc_recv_reply(&mut ipc, 3).await.message,
            IpcServerMsg::Error(err) if err.code == "storage_error"
        ));
        let after_failure = state(&mut ipc, 4).await;
        assert!(after_failure.tasks.is_empty());
        assert_eq!(after_failure.drafts.len(), 1);
        assert!(storage.draft_path(&draft.draft_id).is_file());

        std::fs::remove_file(&tasks_dir).unwrap();
        ipc_send(&mut ipc, 5, confirm.clone()).await;
        assert!(matches!(
            ipc_recv_reply(&mut ipc, 5).await.message,
            IpcServerMsg::Created { task_id, drafted: false, .. } if task_id == draft.task_id
        ));
        assert!(!storage.draft_path(&draft.draft_id).exists());
        ipc_send(&mut ipc, 6, confirm).await;
        assert!(matches!(
            ipc_recv_reply(&mut ipc, 6).await.message,
            IpcServerMsg::Error(err) if err.code == "draft_not_found"
        ));
        let [saved]: [TaskRecord; 1] = storage.load_and_recover_tasks().try_into().unwrap();
        assert_eq!(saved.task_id, draft.task_id);
        assert_eq!(saved.status, TaskStatus::Paused);
        assert_eq!(saved.headers, draft.headers);
        let raw = std::fs::read_to_string(storage.task_path(&saved.task_id)).unwrap();
        assert!(raw.contains("protectedRequestV1"));
        assert!(!raw.contains("dummy_secret_42") && !raw.contains("?token=mock"));

        let drafts_dir = storage.drafts_dir();
        std::fs::remove_dir(&drafts_dir).unwrap();
        std::fs::write(&drafts_dir, b"block draft writes").unwrap();
        create["requestId"] = json!("draft-write-failure");
        let reply = request(&mut ws, create, "create_task_result").await;
        assert_eq!(reply["status"], "rejected");
        assert!(reply["taskId"].is_null());
        assert!(
            reply["message"]
                .as_str()
                .unwrap()
                .contains("无法保存下载草稿")
        );
        let after_failure = state(&mut ipc, 7).await;
        assert!(after_failure.drafts.is_empty());
        assert!(after_failure.pending_routes.is_empty());
        assert_eq!(after_failure.tasks.len(), 1);
        std::fs::remove_file(&drafts_dir).unwrap();

        let mut manifest_drafts = Vec::new();
        for (id, url, filename, expected_name) in [
            (
                "hls",
                "https://example.invalid/list%2EM3U8?ticket=mock",
                "",
                "Clip.M3U8",
            ),
            (
                "dash",
                "https://example.invalid/live",
                "index.mpd",
                "Clip.mpd",
            ),
        ] {
            let reply = request(
                &mut ws,
                json!({
                    "type": "create_task",
                    "requestId": id,
                    "source": "resource",
                    "draft": false,
                    "title": "Clip",
                    "payload": {"url": url, "filename": filename}
                }),
                "create_task_result",
            )
            .await;
            assert_eq!(reply["status"], "drafted");
            let reason = reply["message"].as_str().unwrap();
            assert!(reason.contains("仅保存清单文件"));
            let draft = storage
                .load_drafts()
                .into_iter()
                .find(|draft| draft.url == url)
                .unwrap();
            assert_eq!(reply["taskId"], draft.task_id.as_str());
            assert_eq!(draft.suggested_name, expected_name);
            assert_eq!(draft.reason.as_deref(), Some(reason));
            manifest_drafts.push(draft.draft_id);
        }

        shutdown.cancel();
        daemon.await.unwrap().unwrap();
        let mut config = storage.load_or_init_config().unwrap();
        config.browser.should_draft_taken_download = false;
        storage.save_config(&config).unwrap();
        let (pipe, shutdown, daemon) = start_test_daemon(data_dir, dl_dir, 1).await;
        let mut ipc = connect_ui(&pipe).await;
        let recovered = state(&mut ipc, 2).await;
        assert!(!recovered.config.browser.should_draft_taken_download);
        assert_eq!(recovered.tasks.len(), 1);
        assert_eq!(recovered.tasks[0].task_id, saved.task_id);
        assert_eq!(recovered.drafts.len(), 2);
        for draft_id in manifest_drafts {
            assert!(
                recovered
                    .pending_routes
                    .iter()
                    .any(|route| route.route == UiRoute::Draft(draft_id.clone()))
            );
        }
        let mut ws = connect_extension(&recovered).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/configured-direct.bin", listener.local_addr().unwrap());
        let reply = request(
            &mut ws,
            json!({"type": "create_task", "requestId": "configured-direct", "payload": {"url": url}}),
            "create_task_result",
        )
        .await;
        assert_eq!(reply["status"], "created");
        shutdown.cancel();
        daemon.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn context_menu_peer_links_are_validated_and_only_create_clean_drafts() {
        let tmp = tempfile::tempdir().unwrap();
        let (pipe, shutdown, daemon) =
            start_test_daemon(tmp.path().join("data"), tmp.path().join("dl"), 1).await;
        let mut ipc = connect_ui(&pipe).await;
        let mut ws = connect_extension(&state(&mut ipc, 2).await).await;
        let magnet = format!("magnet:?xt=urn:btih:{}", "c".repeat(40));
        let ed2k = format!("ed2k://|file|demo.iso|1234|{}|/", "A".repeat(32));
        let forbidden = tmp.path().join("untrusted");
        for payload in [
            json!({"url":"magnet:?xt=invalid"}),
            json!({"url":"file:///C:/private.torrent"}),
            json!({"url":"ed2k://|server|invalid|/"}),
            json!({"url":magnet, "path":forbidden}),
        ] {
            let reply = request(&mut ws, json!({
                "type":"create_task", "source":"resource", "requestId":"reject", "payload":payload
            }), "create_task_result").await;
            assert_eq!(reply["status"], "rejected");
        }
        assert!(!forbidden.exists());
        for (id, url) in [("magnet", &magnet), ("ed2k", &ed2k)] {
            let reply = request(&mut ws, json!({
                "type":"create_task", "source":"resource", "requestId":id, "draft":false,
                "payload":{"url":url, "headers":{"Referer":"https://example.invalid/source"}}
            }), "create_task_result").await;
            assert_eq!(reply["status"], "drafted");
            assert!(reply["taskId"].is_string());
        }
        let current = state(&mut ipc, 3).await;
        assert!(current.tasks.is_empty() && current.waiting_order.is_empty());
        assert_eq!(current.active_count, 0);
        assert_eq!(current.drafts.len(), 2);
        assert!(current.drafts.iter().all(|d| d.headers.is_empty() && d.source == "resource"));
        assert!(current.drafts.iter().any(|d| d.url == magnet && d.provider == ProviderKind::Torrent));
        assert!(current.drafts.iter().any(|d| d.url == ed2k && d.suggested_name == "demo.iso"));
        shutdown.cancel();
        daemon.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn handoff_has_no_network_io_until_browser_confirms() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let (pipe, shutdown, daemon) =
            start_test_daemon(data.clone(), tmp.path().join("downloads"), 1).await;
        let mut ipc = connect_ui(&pipe).await;
        let mut ws = connect_extension(&state(&mut ipc, 2).await).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/download.zip?sig=private", listener.local_addr().unwrap());
        let reply = request(&mut ws, json!({
            "type": "create_task", "requestId":"reserve", "source":"handoff", "draft":false,
            "payload": { "url": url, "filename":"download.zip" }
        }), "create_task_result").await;
        assert_eq!(reply["status"], "created");
        let tid = reply["taskId"].as_str().unwrap();
        let storage = Storage::open(data).unwrap();
        let saved = std::fs::read_to_string(storage.task_path(tid)).unwrap();
        assert!(!saved.contains("sig=private"));
        assert!(saved.contains("protectedRequestV1"));
        let before = state(&mut ipc, 3).await;
        assert_eq!(before.tasks[0].status, TaskStatus::Paused);
        assert_eq!(before.active_count, 0);
        assert!(before.waiting_order.is_empty());
        assert!(tokio::time::timeout(Duration::from_millis(90), listener.accept()).await.is_err());
        for id in ["commit", "confirm-again"] {
            let reply = request(&mut ws, json!({
                "type":"task_action", "action":"resume","requestId":id,"taskId":tid
            }), "task_action_result").await;
            assert_eq!(reply["ok"], true);
        }
        let _probe = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await.unwrap().unwrap();
        assert_eq!(state(&mut ipc, 4).await.active_count, 1);
        shutdown.cancel();
        daemon.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn extension_toggle_keeps_waiting_tasks_queued_and_desktop_can_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let (pipe, shutdown, daemon) =
            start_test_daemon(tmp.path().join("data"), tmp.path().join("downloads"), 1).await;
        let mut ipc = connect_ui(&pipe).await;
        let mut ws = connect_extension(&state(&mut ipc, 2).await).await;

        // Keeping the listener open without answering holds the first task in Probing.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut task_ids = Vec::new();
        for name in ["probe", "queued"] {
            let reply = request(
                &mut ws,
                json!({
                    "type": "create_task",
                    "requestId": name,
                    "source": "resource",
                    "draft": false,
                    "payload": {"url": format!("http://{addr}/{name}.bin")}
                }),
                "create_task_result",
            )
            .await;
            assert_eq!(reply["status"], "created");
            task_ids.push(reply["taskId"].as_str().unwrap().to_owned());
        }

        for task_id in &task_ids {
            let reply = request(
                &mut ws,
                json!({"type": "task_action", "requestId": task_id, "taskId": task_id, "action": "toggle_pause"}),
                "task_action_result",
            )
            .await;
            assert_eq!(reply["ok"], true);
        }
        let current = state(&mut ipc, 3).await;
        let status = |task_id: &str| {
            current
                .tasks
                .iter()
                .find(|task| task.task_id == task_id)
                .unwrap()
                .status
        };
        assert_eq!(status(&task_ids[0]), TaskStatus::Probing);
        assert_eq!(status(&task_ids[1]), TaskStatus::Waiting);
        assert_eq!(current.waiting_order, task_ids[1..]);

        let queued = &task_ids[1];
        ipc_send(
            &mut ipc,
            4,
            IpcClientMsg::TaskAction {
                task_id: queued.clone(),
                action: TaskAction::Pause,
            },
        )
        .await;
        assert!(matches!(
            ipc_recv_reply(&mut ipc, 4).await.message,
            IpcServerMsg::Ack
        ));
        let current = state(&mut ipc, 5).await;
        assert!(current.waiting_order.is_empty());
        assert!(
            current
                .tasks
                .iter()
                .any(|task| task.task_id == *queued && task.status == TaskStatus::Paused)
        );

        let reply = request(
            &mut ws,
            json!({"type": "task_action", "requestId": "resume-paused", "taskId": queued, "action": "toggle_pause"}),
            "task_action_result",
        )
        .await;
        assert_eq!(reply["ok"], true);
        assert_eq!(state(&mut ipc, 6).await.waiting_order, task_ids[1..]);
        shutdown.cancel();
        daemon.await.unwrap().unwrap();
    }
}
