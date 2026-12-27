// SPDX-License-Identifier: GPL-3.0-only
//! Optional, same-user download panel. No access to raw URLs, headers, paths,
//! alternate executables, settings, deletion or management commands.
use super::*;
use crate::ipc_server::IpcOutbox;
use ghostdl_core::ipc::{PanelTask,PanelAction,ServerFrame};
use ghostdl_core::IPC_PROTOCOL_VERSION;

const MAX_PANEL_CONNECTIONS:usize=8;
const MAX_LINKS:usize=100;
const RECENT_LIMIT:usize=1500;

fn error(code:&str)->IpcServerMsg{
    IpcServerMsg::Error(TaskError::permanent(code,"The download panel could not complete this request.",None))
}

fn valid_add(links:&[String])->bool{
    !links.is_empty() && links.len()<=MAX_LINKS &&
        links.iter().all(|s|s.len()<=8192 && !s.chars().any(|c|c.is_whitespace()||c.is_control()||c=='\\') &&
        parse_http_url(s).is_ok_and(|u|u.username().is_empty() && u.password().is_none() && u.host().is_some()))
}

impl TaskEntry{
    fn panel_item(&self)->PanelTask{
        let r=&self.record;
        PanelTask{
            id:r.task_id.clone(),name:r.name.chars().take(256).collect(),
            status:r.status,received_bytes:r.received_bytes,file_size:r.file_size,speed_bps:self.speed_bps,
            active_workers:self.active_workers,
            eta_secs:r.file_size.and_then(|total|total.saturating_sub(r.received_bytes).checked_div(self.speed_bps)),
            provider:r.provider.label().to_string(),can_open_folder:r.output_folder.is_absolute(),
            can_pause:self.can_pause() && self.edit.is_none(),
        }
    }
}

impl DaemonCoordinator{
    fn panel_state(&self)->IpcServerMsg{
        let mut items=self.tasks.values().collect::<Vec<_>>();
        items.sort_unstable_by_key(|e|(e.record.status==TaskStatus::Completed,std::cmp::Reverse(e.record.created_at),&e.record.task_id));
        let total_speed_bps=items.iter().fold(0u64,|total,e|total.saturating_add(e.speed_bps));
        let active_count=items.iter().filter(|e|e.record.status.is_transferring()).count();
        IpcServerMsg::PanelState{tasks:items.into_iter().take(RECENT_LIMIT).map(TaskEntry::panel_item).collect(),total_speed_bps,active_count}
    }
    pub(super) fn panel_connect(&mut self,id:u64,outbox:IpcOutbox){
        let allowed=self.config.download_panel && self.panels.count()<MAX_PANEL_CONNECTIONS;
        outbox.send_frame(&ServerFrame{version:IPC_PROTOCOL_VERSION,revision:self.cur_state_rev(),request_id:None,
            message:if allowed{self.panel_state()}else{error("panel_denied")}});
        if allowed{self.panels.insert(id,outbox);}else{outbox.close();}
    }
    pub(super) fn publish_panel(&self,revision:u64){
        if self.config.download_panel && self.panels.has_ui(){self.panels.broadcast_snapshot(revision,self.panel_state());}
    }
    pub(super) fn revoke_panels(&mut self){
        let rev=self.next_state_rev();
        self.panels.revoke(rev,error("panel_denied"));
    }
    pub(super) fn panel_action(&mut self,id:u64,request_id:u64,action:PanelAction){
        let Some(outbox)=self.panels.get(id).cloned() else{return;};
        let result=if self.config.download_panel{self.execute_panel(action)}else{error("panel_denied")};
        outbox.send_frame(&ServerFrame{version:IPC_PROTOCOL_VERSION,revision:self.cur_state_rev(),request_id:Some(request_id),message:result});
    }
    fn execute_panel(&mut self,action:PanelAction)->IpcServerMsg{
        use PanelAction::*;
        let single=match action{
            Add(links)=>{
                if !valid_add(&links){return error("invalid_links");}
                let requested=links.len();
                let mut accepted=0;
                let mut seen=BTreeSet::new();
                self.batching=true;
                for url in links {
                    if !seen.insert(url.clone()){continue;}
                    let spec=CreateTaskSpec{url,filename:None,folder:None,headers:BTreeMap::new(),workers:None,
                        conflict_policy:Some(ConflictPolicy::Rename),draft_id:None,auto_start:true};
                    if matches!(self.handle_ipc_create_task(spec),IpcServerMsg::Created{drafted:false,..}){accepted+=1;}
                }
                self.batching=false;
                self.persist_waiting_order();
                self.schedule_tasks();
                self.update_idle_state();
                self.broadcast_snapshots_now();
                return IpcServerMsg::PanelAdded{accepted,requested};
            }
            Pause(id)=>Some((id,WsTaskAction::Pause)),
            Resume(id)=>Some((id,WsTaskAction::Resume)),
            ShowFolder(id)=>Some((id,WsTaskAction::OpenFolder)),
            PauseAll=>{self.pause_all();None}
            ResumeAll=>{self.resume_all();None}
            OpenManager=>{self.ensure_ui(UiRoute::Main);None}
        };
        if let Some((id,act))=single{
            if id.len()>128||self.execute_task_action(&id,act,false).is_err(){return error("task_unavailable");}
        }
        IpcServerMsg::Ack
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn restricted_entry_points(){
        assert!(valid_add(&["https://example.org/a?q=1".into()]));
        for bad in ["","file:///C:/a","https://a:b@example.org/x","magnet:?a","https://example.org/a\nb","ftp://example.org/file"]{
            assert!(!valid_add(&[bad.into()]),"{bad:?}");
        }
        assert!(!valid_add(&vec!["http://localhost/a".to_string();101]));
        for k in ["shutdown","save_config","remove","delete","open_file"]{
            assert!(serde_json::from_value::<PanelAction>(serde_json::json!({"kind":k})).is_err());
        }
    }
    #[test]
    fn description_omits_sensitive_values(){
        let tmp=tempfile::tempdir().unwrap();
        let mut rec=crate::tests::make_test_record(tmp.path(),"https://example.org/private?access=secret".into(),"demo.bin",4);
        rec.headers.insert("Cookie".to_owned(),"secret".into());
        let task=TaskEntry::from_record(rec).panel_item();
        let json=serde_json::to_string(&task).unwrap();
        for k in ["secret","example.org","Cookie","outputFolder","headers","sourceUrl","options"]{assert!(!json.contains(k));}
    }
}
