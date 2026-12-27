// SPDX-License-Identifier: GPL-3.0-only
//! The engine commits its last checkpoint before we edit the durable record.
//! The request only succeeds after the new request is on disk.
use super::*;
use ghostdl_core::{config::ProxyMode,task::TransferEdit};

type Reply=oneshot::Sender<(u64,IpcServerMsg)>;
pub(super) struct Pending {
    edit:TransferEdit,
    generation:u64,
    reply:Reply,
}
fn error(message:impl Into<String>)->IpcServerMsg{
    IpcServerMsg::Error(TaskError::permanent("edit_failed",message,None))
}
pub(super) fn proxy_valid(proxy:&ghostdl_core::config::ProxyConfig)->Result<(),String>{
    if proxy.mode==ProxyMode::Custom{
        let url=proxy.custom_url.as_deref().and_then(|s|url::Url::parse(s).ok())
            .filter(|v|matches!(v.scheme(),"https"|"http")&&v.host().is_some()&&v.username().is_empty()&&v.password().is_none()
                &&v.query().is_none()&&v.fragment().is_none()&&v.path()=="/");
        if url.is_none(){return Err("请使用不含账户、路径或查询参数的 HTTP 或 HTTPS 代理地址。".into());}
    }
    HttpClients::validate(proxy)
}
fn validate(record:&TaskRecord,edit:&TransferEdit,maximum:u16)->Result<(),String>{
    if !(1..=maximum).contains(&edit.workers){return Err(format!("连接数应在 1 到 {maximum} 之间。"));}
    if let Some(proxy)=&edit.proxy{proxy_valid(proxy)?;}
    if matches!(record.status,TaskStatus::Completed|TaskStatus::Canceling|TaskStatus::Finalizing)||record.output_owned{
        return Err("任务已结束或正在写入成品，请刷新任务列表。".into());
    }
    if edit.url.is_empty()||edit.url.len()>32*1024||edit.url.chars().any(char::is_control){
        return Err("请填写单个有效链接。".into());
    }
    if record.provider==ProviderKind::Ftp{
        if !edit.headers.is_empty()||edit.proxy.is_some()||record.source_url!=edit.url{
            return Err("FTP 可更新登录信息。更换服务器或文件请新建任务。".into());
        }
        if let Some(login)=&edit.ftp_login && (edit.clear_login ||login.username.trim().is_empty()||
            login.username.len()+login.password.len()>2048||login.username.chars().chain(login.password.chars()).any(char::is_control)){
            return Err("请检查 FTP 登录信息。".into());
        }
        return Ok(());
    }
    if !matches!(record.provider,ProviderKind::Direct|ProviderKind::Github|ProviderKind::HuggingFace|ProviderKind::Zip)
        ||edit.ftp_login.is_some()||edit.clear_login{
        return Err("该任务类型不支持更改 HTTP 请求。".into());
    }
    if record.provider==ProviderKind::Zip&&record.source_url!=edit.url{
        return Err("更换 ZIP 来源后请重新选取归档中的文件。".into());
    }
    let next=parse_http_url(&edit.url).map_err(|e|e.message)?;
    if next.password().is_some()||!next.username().is_empty(){return Err("请勿在链接中填写账号密码。".into());}
    let cross_origin=parse_http_url(&record.source_url).map_or(true,|old|old.origin()!=next.origin());
    if cross_origin&&!edit.headers.is_empty(){return Err("跨站更换地址时请先清空请求头。保存后再为新站点设置请求头。".into());}
    if edit.headers.len()>100||edit.headers.iter().any(|(k,v)|
        reqwest::header::HeaderName::from_bytes(k.as_bytes()).is_err()||reqwest::header::HeaderValue::from_str(v).is_err()||
        matches!(k.to_ascii_lowercase().as_str(),"host"|"content-length"|"transfer-encoding"|"connection"|"range"|"if-range"|"accept-encoding"|"proxy-authorization")){
        return Err("含有无效或由下载引擎管理的请求头。".into());
    }
    Ok(())
}

impl DaemonCoordinator{
    pub(super) fn edit_transfer(&mut self,id:String,generation:u64,mut edit:TransferEdit,reply:Reply){
        let Some(entry)=self.tasks.get_mut(&id)else{
            let _=reply.send((self.cur_state_rev(),error("任务不存在。")));return
        };
        if entry.record.generation!=generation||entry.pending_redownload||entry.edit.is_some()||entry.handoff_at.is_some(){
            let _=reply.send((self.cur_state_rev(),error("任务正在变更，请刷新后再试。")));return
        }
        edit.url=edit.url.trim().to_string();
        if let Err(msg)=validate(&entry.record,&edit,self.config.max_workers){
            let _=reply.send((self.cur_state_rev(),error(msg)));return
        }
        entry.edit=Some(Pending{edit,generation,reply});
        let busy=entry.join.is_some();
        self.pause_task(&id);
        if !busy{self.finish_edit(&id,generation);}
        self.broadcast_snapshots_now();
    }

    pub(super) fn finish_edit(&mut self,id:&str,generation:u64){
        let Some(entry)=self.tasks.get_mut(id)else{return;};
        if entry.record.generation!=generation{return;}
        let Some(Pending{edit,reply,generation:request_gen})=entry.edit.take()else{return;};
        if request_gen!=generation||entry.join.is_some(){
            let _=reply.send((self.cur_state_rev(),error("任务状态已改变。")));return;
        }
        if let Err(msg)=validate(&entry.record,&edit,self.config.max_workers){
            let _=reply.send((self.cur_state_rev(),error(msg)));return;
        }
        let mut updated=entry.record.clone();
        let replaced=updated.source_url!=edit.url||updated.headers!=edit.headers;
        if replaced && updated.provider!=ProviderKind::Zip{
            updated.provider=detect_provider(&edit.url,&self.config.huggingface);
            updated.source_url=edit.url;
            updated.resolved_url=None;
            updated.pinned_revision=None;
            updated.active_route.clear();
            updated.has_explicit_name=true;
            // An ETag is scoped to the original representation. Never transplant
            // it to another URL, including a URL with the same content length.
            updated.validator=Default::default();
            updated.options.verify_existing=updated.received_bytes!=0||updated.progress_path.is_file();
        }
        updated.headers=edit.headers;
        updated.options.proxy=edit.proxy;
        if edit.clear_login||edit.ftp_login.is_some(){updated.options.ftp_login=edit.ftp_login;}
        updated.requested_workers=edit.workers;
        updated.generation=updated.generation.saturating_add(1);
        updated.last_error=None;
        updated.updated_at=now_unix_secs();
        updated.status=if edit.resume{TaskStatus::Waiting}else{TaskStatus::Paused};
        if let Err(e)=self.storage.save_task(&updated){
            let _=reply.send((self.cur_state_rev(),error(e)));return;
        }
        entry.record=updated;
        entry.open_when_done=false;
        if edit.resume{
            self.pending_queue.push_back(id.to_string());
            self.persist_waiting_order();
            self.schedule_tasks();
        }
        let _=reply.send((self.cur_state_rev(),IpcServerMsg::Ack));
    }

    pub(super) fn reject_edit(&mut self,id:&str){
        if let Some(p)=self.tasks.get_mut(id).and_then(|e|e.edit.take()){
            let _=p.reply.send((self.cur_state_rev(),error("任务已移除，无法更新。")));
        }
    }
}
