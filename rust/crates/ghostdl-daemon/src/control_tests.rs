// SPDX-License-Identifier: GPL-3.0-only
//! End-to-end tests on fresh data directories, ephemeral ports and loopback fixtures.
use super::*;
use ghostdl_core::task::{FtpLogin,TransferOptions};
use serde_json::{Value,json};

async fn send(pipe:&mut NamedPipeClient,id:u64,command:IpcClientMsg)->IpcServerMsg {
    ipc_send(pipe,id,command).await;
    ipc_recv_reply(pipe,id).await.message
}

async fn connect(name:&str)->NamedPipeClient {
    let mut pipe=ipc_connect(name).await;
    assert!(matches!(send(&mut pipe,1,IpcClientMsg::Hello{client_id:"control-test".into(),role:ClientRole::Ui}).await,IpcServerMsg::HelloAck{..}));
    pipe
}

fn spec(url:String)->CreateTaskSpec{
    CreateTaskSpec{url,filename:None,folder:None,headers:BTreeMap::new(),workers:Some(1),
        conflict_policy:None,draft_id:None,auto_start:true}
}

async fn wait_status(pipe:&mut NamedPipeClient,task:&str,status:TaskStatus)->ghostdl_core::task::TaskSummary{
    for n in 0..120 {
        let IpcServerMsg::State(state)=send(pipe,1000+n,IpcClientMsg::GetState).await else {panic!("missing state")};
        let entry=state.tasks.into_iter().find(|t|t.task_id==task).expect("missing task");
        if status==entry.status{return entry}
        assert_ne!(entry.status,TaskStatus::Failed,"{:?}",entry.last_error);
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    panic!("task never reached the expected state")
}

#[tokio::test]
async fn content_disposition_reclassifies_only_automatic_folders(){
    let tmp=tempfile::tempdir().unwrap();
    let dir=tmp.path().join("downloads");
    let data=tmp.path().join("profile");
    let store=Storage::open(data.clone()).unwrap();
    let mut config=store.load_or_init_config().unwrap();
    config.categories.enabled=true;
    config.preserve_modified=true;
    store.save_config(&config).unwrap();
    let (name,quit,worker)=start_test_daemon(data,dir.clone(),1).await;
    let mut pipe=connect(&name).await;
    let bytes=Arc::new(make_payload(93459));
    let (addr,stop)=start_mock_http_server(bytes.clone(),true,None,Arc::new(AtomicBool::new(false))).await;
    for (i,target) in [Some(dir.clone()),None].into_iter().enumerate(){
        let mut spec=spec(format!("http://{addr}/disposition"));
        spec.folder=target.clone();
        let reply=send(&mut pipe,10+i as u64,IpcClientMsg::CreateTask(spec)).await;
        let IpcServerMsg::Created{task_id,drafted:false,..}=reply else{panic!("unexpected {reply:?}")};
        let result=wait_status(&mut pipe,&task_id,TaskStatus::Completed).await;
        let expected=target.unwrap_or_else(||dir.join("Documents")).join("paper.pdf");
        assert_eq!(result.output_path,expected);
        assert_eq!(&std::fs::read(&expected).unwrap(),bytes.as_ref());
        assert_eq!(std::fs::metadata(&expected).unwrap().modified().unwrap(),httpdate::parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT").unwrap());
    }
    stop.cancel();quit.cancel();worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn login_survives_a_redacted_ftp_checkpoint_and_daemon_restart(){
    let tmp=tempfile::tempdir().unwrap();
    let dir=tmp.path().join("downloads");
    let data=tmp.path().join("profile");
    let (name,quit,worker)=start_test_daemon(data.clone(),dir.clone(),1).await;
    let mut pipe=connect(&name).await;
    // A closed loopback port produces a failed worker event without talking to any real server.
    let reserved=format!("127.0.0.1:{}",test_port().await);
    let mut spec=spec(format!("ftp://{reserved}/payload.bin"));
    spec.auto_start=true;
    let login=FtpLogin{username:"ftp-user-test".into(),password:win32::generate_url_safe_token(18)};
    let options=TransferOptions{ftp_login:Some(login.clone()),..Default::default()};
    let reply=send(&mut pipe,2,IpcClientMsg::CreateTransfer{spec,options}).await;
    let IpcServerMsg::Created{task_id,..}=reply else{panic!("unexpected {reply:?}")};
    wait_status(&mut pipe,&task_id,TaskStatus::Failed).await;
    let state=send(&mut pipe,3,IpcClientMsg::GetState).await;
    assert!(!serde_json::to_string(&state).unwrap().contains(&login.password));
    quit.cancel();worker.await.unwrap().unwrap();
    let store=Storage::open(data).unwrap();
    let raw=std::fs::read_to_string(store.task_path(&task_id)).unwrap();
    assert!(raw.contains("protectedRequestV1"));
    assert!(!raw.contains(&login.password));
    assert_eq!(store.load_and_recover_tasks().pop().unwrap().options.ftp_login.as_ref(),Some(&login));
}

async fn test_port()->u16 {
    TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port()
}

async fn rpc(port:u16,secret:&str,name:&str,args:Vec<Value>)->Value {
    let mut params=vec![json!(format!("token:{secret}"))];
    params.extend(args);
    let payload=json!({"jsonrpc":"2.0","id":"control","method":format!("aria2.{name}"),"params":params}).to_string();
    let mut stream=TcpStream::connect(("127.0.0.1",port)).await.unwrap();
    let request=format!("POST /jsonrpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{payload}",payload.len());
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw=String::new();
    tokio::time::timeout(Duration::from_secs(4),stream.read_to_string(&mut raw)).await.unwrap().unwrap();
    let (_,body)=raw.split_once("\r\n\r\n").expect("RPC response");
    serde_json::from_str(body).unwrap()
}

#[tokio::test]
async fn rpc_controls_the_same_queue_and_rotates_the_local_secret(){
    let tmp=tempfile::tempdir().unwrap();
    let dir=tmp.path().join("downloads");
    let data=tmp.path().join("profile");
    let (name,quit,worker)=start_test_daemon(data.clone(),dir.clone(),1).await;
    let mut pipe=connect(&name).await;
    assert!(matches!(send(&mut pipe,2,IpcClientMsg::RpcStatus).await,IpcServerMsg::RpcStatus{enabled:false,running:false,..}));
    let port=test_port().await;
    let secret=&*win32::generate_url_safe_token(22);
    let setup=IpcClientMsg::ConfigureRpc{enabled:true,port,secret:Some(secret.into())};
    assert!(matches!(send(&mut pipe,3,setup).await,IpcServerMsg::RpcStatus{running:true,..}));
    let saved=std::fs::read(data.join("aria2.dpapi")).unwrap();
    assert!(!saved.windows(secret.len()).any(|w|w==secret.as_bytes()));
    let payload=Arc::new(make_payload(640*1024));
    let delayed=Arc::new(AtomicBool::new(true));
    let (addr,stop)=start_mock_http_server(payload.clone(),true,Some(Duration::from_millis(70)),delayed.clone()).await;
    let args=vec![json!([format!("http://{addr}/data")]),json!({"out":"rpc-example.bin","pause":"true"})];
    assert!(rpc(port,"no-access","addUri",args.clone()).await.get("error").is_some());
    let response=rpc(port,secret,"addUri",args).await;
    let gid=response["result"].as_str().expect("GID").to_owned();
    let IpcServerMsg::State(state)=send(&mut pipe,4,IpcClientMsg::GetState).await else {panic!()};
    assert_eq!(state.tasks.len(),1);
    let task=&state.tasks[0];
    assert_eq!(task.name,"rpc-example.bin");
    assert_eq!(task.status,TaskStatus::Paused);
    assert_eq!(rpc(port,secret,"tellStatus",vec![json!(gid)]).await["result"]["status"],"paused");
    assert_eq!(rpc(port,secret,"unpause",vec![json!(gid)]).await["result"],gid);
    wait_status(&mut pipe,&task.task_id,TaskStatus::Running).await;
    assert_eq!(rpc(port,secret,"pause",vec![json!(gid)]).await["result"],gid);
    wait_status(&mut pipe,&task.task_id,TaskStatus::Paused).await;
    let new_port=test_port().await;
    let rotated=&*win32::generate_url_safe_token(22);
    let setup=IpcClientMsg::ConfigureRpc{enabled:true,port:new_port,secret:Some(rotated.into())};
    assert!(matches!(send(&mut pipe,5,setup).await,IpcServerMsg::RpcStatus{running:true,..}));
    assert!(rpc(new_port,secret,"getVersion",vec![]).await.get("error").is_some());
    delayed.store(false,Ordering::Relaxed);
    assert_eq!(rpc(new_port,rotated,"unpause",vec![json!(gid)]).await["result"],gid);
    wait_status(&mut pipe,&task.task_id,TaskStatus::Completed).await;
    assert_eq!(&std::fs::read(dir.join("rpc-example.bin")).unwrap(),payload.as_ref());
    let setup=IpcClientMsg::ConfigureRpc{enabled:false,port:new_port,secret:None};
    assert!(matches!(send(&mut pipe,6,setup).await,IpcServerMsg::RpcStatus{enabled:false,running:false,..}));
    assert!(std::net::TcpListener::bind(("127.0.0.1",new_port)).is_ok());
    stop.cancel();quit.cancel();worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn edited_url_rechecks_existing_bytes_even_if_two_servers_share_an_etag(){
    use ghostdl_core::task::TransferEdit;
    let tmp=tempfile::tempdir().unwrap();
    let dir=tmp.path().join("downloads");
    let data=tmp.path().join("profile");
    let (name,quit,worker)=start_test_daemon(data.clone(),dir.clone(),1).await;
    let mut pipe=connect(&name).await;
    let bytes=Arc::new(make_payload(5_000_101));
    let wrong=Arc::new(bytes.iter().map(|b|b^0x55).collect());
    let slow=Arc::new(AtomicBool::new(true));
    let (first,stop)=start_mock_http_server(bytes.clone(),true,Some(Duration::from_millis(6)),slow.clone()).await;
    let (another,stop2)=start_mock_http_server(wrong,true,None,Arc::new(AtomicBool::new(false))).await;
    let url=format!("http://{first}/first.pdf");
    let IpcServerMsg::Created{task_id,..}=send(&mut pipe,2,IpcClientMsg::CreateTask(spec(url.clone()))).await else{panic!()};
    let running=wait_status(&mut pipe,&task_id,TaskStatus::Running).await;
    let toggle=|enabled|IpcClientMsg::OpenWhenDone{task_id:task_id.clone(),enabled};
    assert!(matches!(send(&mut pipe,3,toggle(true)).await,IpcServerMsg::Ack));
    let IpcServerMsg::State(state)=send(&mut pipe,4,IpcClientMsg::GetState).await else{panic!()};
    assert!(state.tasks[0].open_when_done);
    assert!(matches!(send(&mut pipe,5,toggle(false)).await,IpcServerMsg::Ack));
    tokio::time::sleep(Duration::from_millis(345)).await;
    let change=|url:String,generation,headers|IpcClientMsg::EditTransfer{
        task_id:task_id.clone(),expected_generation:generation,
        edit:TransferEdit{url,workers:2,resume:true,headers,ftp_login:None,clear_login:false,proxy:Some(ProxyConfig::default())}
    };
    let distinct=format!("http://{another}/second.pdf");
    let old_header=[("X-Client".to_string(),"must-stay-local".to_string())].into_iter().collect();
    assert!(matches!(send(&mut pipe,6,change(distinct.clone(),running.generation,old_header)).await,IpcServerMsg::Error(_)));
    let applied=send(&mut pipe,7,change(distinct.clone(),running.generation,BTreeMap::new())).await;
    assert!(matches!(applied,IpcServerMsg::Ack),"{applied:?}");
    let bad=wait_status(&mut pipe,&task_id,TaskStatus::Failed).await;
    assert_eq!(bad.last_error.as_ref().unwrap().code,"saved_bytes_changed");
    assert!(bad.received_bytes>0 && !bad.output_path.exists());
    let store=Storage::open(data.clone()).unwrap();
    let checkpoint=store.load_and_recover_tasks().into_iter().find(|t|t.task_id==task_id).unwrap();
    let original=std::fs::read(checkpoint.partial_path).unwrap();
    assert_eq!(&original[..32768],&bytes[..32768]);
    slow.store(false,Ordering::Relaxed);
    assert!(matches!(send(&mut pipe,8,change(url.clone(),running.generation,BTreeMap::new())).await,IpcServerMsg::Error(_)));
    assert!(matches!(send(&mut pipe,9,change(url,bad.generation,BTreeMap::new())).await,IpcServerMsg::Ack));
    let finished=wait_status(&mut pipe,&task_id,TaskStatus::Completed).await;
    assert_eq!(&std::fs::read(&finished.output_path).unwrap(),bytes.as_ref());
    assert_eq!(finished.requested_workers,2);
    assert!(finished.proxy.is_some());
    stop.cancel();stop2.cancel();quit.cancel();worker.await.unwrap().unwrap();

    // The identity persisted across a restart must not be reassigned to a new file.
    std::fs::rename(&finished.output_path,tmp.path().join("old.pdf")).unwrap();
    std::fs::write(&finished.output_path,b"replacement").unwrap();
    let (name,quit,worker)=start_test_daemon(data,dir,1).await;
    let mut pipe=connect(&name).await;
    let delete=IpcClientMsg::TaskAction{task_id:task_id.clone(),action:TaskAction::Cancel};
    assert!(matches!(send(&mut pipe,10,delete).await,IpcServerMsg::Error(_)));
    assert_eq!(std::fs::read(&finished.output_path).unwrap(),b"replacement");
    quit.cancel();worker.await.unwrap().unwrap();
}
