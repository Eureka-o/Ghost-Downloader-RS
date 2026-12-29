// SPDX-License-Identifier: GPL-3.0-only
//! Optional aria2-compatible loopback endpoint. No listener or queue exists by default.
use super::*;
use crate::aria_rpc::*;
use serde::{Serialize,Deserialize};

#[derive(Clone,Serialize,Deserialize)]
struct Settings{enabled:bool,port:u16,secret:String}
impl Default for Settings{
    fn default()->Self{Self{enabled:false,port:DEFAULT_PORT,secret:String::new()}}
}

pub(super) struct Service{
    path:PathBuf,
    settings:Settings,
    handle:Option<(RpcServer,mpsc::Receiver<RpcCall>)>
}
fn fail(message:&str)->IpcServerMsg{
    IpcServerMsg::Error(TaskError::permanent("rpc_setup",message,None))
}
impl Service{
    pub(super) fn load(root:&Path, allow_listener:bool)->Self{
        let path=root.join("aria2.dpapi");
        if !allow_listener {
            return Self { path, settings: Settings::default(), handle: None };
        }
        let settings=std::fs::read(&path).ok().filter(|b|b.len()<16384)
            .and_then(|b|win32::dpapi_unprotect(&b).ok())
            .and_then(|b|serde_json::from_slice::<Settings>(&b).ok())
            .filter(|v|v.port>=1024).unwrap_or_default();
        let mut s=Self{path,settings,handle:None};
        let _=s.start();
        s
    }
    fn start(&mut self)->std::io::Result<()>{
        if self.settings.enabled&&self.handle.is_none(){
            let (tx,rx)=mpsc::channel(QUEUE_CAPACITY);
            let server=bind(self.settings.port,&self.settings.secret,tx)?;
            self.settings.port=server.local_addr().port();
            self.handle=Some((server,rx));
        }
        Ok(())
    }
    pub(super) async fn stop(&mut self){
        if let Some((server,rx))=self.handle.take(){drop(rx);server.stop().await;}
    }
    pub(super) async fn recv(&mut self)->Option<RpcCall>{
        if let Some((_,rx))=&mut self.handle{
            let next=rx.recv().await;
            if next.is_none(){self.handle.take();}
            next
        }else{std::future::pending().await}
    }
    pub(super) fn is_running(&self)->bool{self.handle.is_some()}
    pub(super) fn status(&self)->IpcServerMsg{
        IpcServerMsg::RpcStatus{enabled:self.settings.enabled,port:self.settings.port,running:self.handle.is_some()}
    }
    pub(super) async fn configure(&mut self,enabled:bool,port:u16,secret:Option<String>)->IpcServerMsg{
        let secret=secret.unwrap_or_else(||self.settings.secret.clone());
        if port<1024{return fail("RPC 端口须在 1024 至 65535 之间。");}
        if enabled&&(!(16..=128).contains(&secret.len())||!secret.bytes().all(|ch|ch.is_ascii_graphic())){
            return fail("首次启用请设置 16 到 128 个无空格的可见 ASCII 字符作为令牌。");
        }
        let next=Settings{enabled,port,secret};
        let Ok(plain)=serde_json::to_vec(&next)else{return fail("RPC 设置编码失败。");};
        let Ok(cipher)=win32::dpapi_protect(&plain)else{return fail("Windows 账户保护不可用。");};
        self.stop().await;
        let old=std::mem::replace(&mut self.settings,next);
        let failed=if self.start().is_err(){Some("无法绑定本机 RPC 端口，建议更换一个端口。")}
        else if crate::storage::atomic_write_bytes(&self.path,&cipher).is_err(){Some("无法保存 RPC 设置。")}
        else{None};
        if let Some(error)=failed{
            self.stop().await;
            self.settings=old;
            let _=self.start();
            return fail(error);
        }
        self.status()
    }
}

impl DaemonCoordinator{
    fn rpc_id(&self,gid:&str)->Result<String,RpcFailure>{
        let mut ids=self.tasks.keys().filter(|id|task_gid(id)==gid);
        let id=ids.next().ok_or(RpcFailure::UnknownTask)?.clone();
        if ids.next().is_some(){return Err(RpcFailure::InvalidState);}
        Ok(id)
    }
    pub(super) fn rpc_call(&mut self,call:RpcCall){
        if call.reply.is_closed(){return;}
        let result=self.apply_rpc(call.request);
        let _=call.reply.send(result);
    }
    fn apply_rpc(&mut self,request:RpcRequest)->Result<RpcReply,RpcFailure>{
        if self.shutdown_token.is_cancelled(){return Err(RpcFailure::Busy);}
        match request{
            RpcRequest::Add(mut spec)=>{
                if let Some(folder)=spec.folder.as_mut()&&folder.is_relative(){*folder=self.config.download_folder.join(&folder);}
                // Remote clients cannot silently confirm replacement, show a dialog or execute files.
                spec.conflict_policy=Some(ConflictPolicy::Rename);
                match self.handle_ipc_create_task(spec){
                    IpcServerMsg::Created{task_id,drafted:false,..}=>Ok(RpcReply::Added(task_id)),
                    IpcServerMsg::Error(err) if err.code=="storage_error"=>Err(RpcFailure::Internal),
                    _=>Err(RpcFailure::InvalidInput)
                }
            }
            RpcRequest::GlobalOptions=>Ok(RpcReply::GlobalOptions(RpcGlobalOptions{
                dir:self.config.download_folder.clone(),max_concurrent_downloads:self.config.max_active_tasks,
                max_overall_download_limit:self.config.effective_speed_limit_bps(),
            })),
            RpcRequest::GlobalStat=>{
                let mut s=RpcGlobalStat{download_speed:0,num_active:0,num_waiting:0,num_stopped:0};
                for t in self.tasks.values(){
                    s.download_speed=s.download_speed.saturating_add(t.speed_bps);
                    match RpcGroup::for_status(t.record.status){
                        RpcGroup::Active=>s.num_active+=1,RpcGroup::Stopped=>s.num_stopped+=1,RpcGroup::Waiting=>s.num_waiting+=1
                    }
                }
                Ok(RpcReply::GlobalStat(s))
            }
            RpcRequest::Task{gid}=>{
                let id=self.rpc_id(&gid)?;
                Ok(RpcReply::Task(RpcTask::from(&self.tasks[&id].to_summary())))
            }
            RpcRequest::List{group,offset,limit}=>{
                let entries=self.build_sorted_summaries();
                let mut items=entries.iter().filter(|t|RpcGroup::for_status(t.status)==group).collect::<Vec<_>>();
                if group==RpcGroup::Waiting{
                    let rank=self.pending_queue.iter().enumerate().map(|(i,id)|(id,i)).collect::<BTreeMap<_,_>>();
                    items.sort_by_key(|t|rank.get(&t.task_id).copied().unwrap_or(usize::MAX));
                }
                let skip=if offset<0{items.reverse();offset.unsigned_abs()as usize-1}else{offset as usize};
                Ok(RpcReply::List(items.into_iter().skip(skip).take(limit).map(RpcTask::from).collect()))
            }
            RpcRequest::ControlAll{action}=>{
                match action{RpcAllAction::Pause=>self.pause_all(),RpcAllAction::Unpause=>self.resume_all()}
                Ok(RpcReply::Ok)
            }
            RpcRequest::Control{gid,action}=>{
                let id=self.rpc_id(&gid)?;
                let task=&self.tasks[&id];
                if task.handoff_at.is_some(){return Err(RpcFailure::Busy);}
                let status=task.record.status;
                let cmd=match action{
                    RpcAction::Pause if task.can_pause()=>WsTaskAction::Pause,
                    RpcAction::Unpause if matches!(status,TaskStatus::Paused|TaskStatus::Failed)=>WsTaskAction::Resume,
                    RpcAction::Remove if RpcGroup::for_status(status)!=RpcGroup::Stopped=>WsTaskAction::Remove,
                    RpcAction::RemoveResult if RpcGroup::for_status(status)==RpcGroup::Stopped=>WsTaskAction::Remove,
                    _=>return Err(RpcFailure::InvalidState)
                };
                self.execute_task_action(&id,cmd,false).map_err(|_|RpcFailure::Internal)?;
                Ok(RpcReply::Ok)
            }
        }
    }
}
