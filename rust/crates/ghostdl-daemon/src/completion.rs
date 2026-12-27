// SPDX-License-Identifier: GPL-3.0-only
//! A plan only lives for the current session. A visible, approved prompt and
//! a fresh queue check are both required at the due time.
use super::*;
use crate::after_queue::{QueuePlan,NativePrompt,PromptLanguage};
use ghostdl_core::ipc::ToastLevel;

pub(super) struct Completion {
    plan:QueuePlan,
    prompt:Option<NativePrompt>,
    closed:mpsc::UnboundedSender<u64>,
}

impl Completion{
    pub(super) fn new(closed:mpsc::UnboundedSender<u64>)->Self {
        Self{plan:QueuePlan::default(),prompt:None,closed}
    }
    pub(super) fn due(&self)->Option<(u64,Instant)>{
        self.plan.countdown().map(|c|(c.generation(),c.deadline()))
    }
    pub(super) fn state(&self)->IpcServerMsg{
        if let Some(s)=self.plan.status(Instant::now()){
            IpcServerMsg::ScheduleStatus{action:s.action.into(),path:s.path,remaining:s.remaining}
        }else{
            IpcServerMsg::ScheduleStatus{action:String::new(),path:None,remaining:None}
        }
    }
}

impl DaemonCoordinator{
    fn announce_completion(&self){
        if self.ui_clients.has_ui(){
            self.ui_clients.broadcast_event(self.next_state_rev(),self.completion.state());
        }
    }
    pub(super) fn cancel_completion(&mut self,generation:Option<u64>){
        let changed=match generation{
            Some(g)=>self.completion.plan.cancel_countdown(g),
            None=>self.completion.plan.cancel(),
        };
        if changed{
            self.completion.prompt=None;
            self.announce_completion();
        }
    }
    pub(super) fn set_completion(&mut self,action:&str,path:Option<PathBuf>,seconds:u16)->IpcServerMsg{
        if !self.enable_ui_launch && !cfg!(test) {
            return IpcServerMsg::Error(TaskError::permanent("desktop_only",ghostdl_core::language::ui("完成操作仅在桌面端可用。"),None));
        }
        let queue=self.tasks.iter().map(|(id,e)|(id.as_str(),e.record.status));
        if let Err(e)=self.completion.plan.arm(action,path,seconds,queue,Instant::now()){
            return IpcServerMsg::Error(e)
        }
        self.completion.prompt=None;
        self.announce_completion();
        self.completion.state()
    }
    fn completion_error(&self,error:TaskError){
        if let Some(tray)=&self.tray_handle{tray.notify_error(&error.message);}
        self.ui_clients.broadcast_event(self.next_state_rev(),IpcServerMsg::Toast{level:ToastLevel::Error,message:error.message});
    }
    pub(super) fn observe_completion(&mut self){
        let queue=self.tasks.iter().map(|(id,e)|(id.as_str(),e.record.status));
        if !self.completion.plan.observe(queue,Instant::now()){return;}
        self.completion.prompt=None;
        if let Some(countdown)=self.completion.plan.countdown(){
            let language=if ghostdl_core::language::chinese(){PromptLanguage::SimplifiedChinese}else{PromptLanguage::English};
            match NativePrompt::show(countdown,language,self.completion.closed.clone()){
                Ok(prompt)=>self.completion.prompt=Some(prompt),
                Err(error)=>{
                    self.completion.plan.cancel();
                    self.completion_error(error);
                }
            }
        }
        self.announce_completion();
    }
    pub(super) fn finish_completion(&mut self,generation:u64){
        self.observe_completion();
        if self.shutdown_token.is_cancelled() || self.completion.due().is_none_or(|(g,at)|g!=generation||at>Instant::now()){return;}
        if let Some(allowed)=self.completion.plan.finish(generation,Instant::now(),&mut self.completion.prompt){
            if let Err(e)=allowed.execute(&self.shutdown_token){self.completion_error(e);}
        }
        self.announce_completion();
    }
}
