// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use crate::portable::{self,DataMode,LaunchProfile,PortableError,SwitchRequest};

impl DaemonCoordinator {
    pub(super) fn profile_idle(&self)->bool {
        !self.shutdown_token.is_cancelled() && !self.shutting_down_sent &&
        !self.tool_manager.get().is_some_and(|m|m.busy()) &&
        self.pending_queue.is_empty() && self.pending_pair.is_none() &&
        self.hash_slot.available_permits()!=0 && self.removals.is_empty() &&
        !matches!(self.completion.state(),IpcServerMsg::ScheduleStatus{action,..} if !action.is_empty()) &&
        self.tasks.values().all(|t| t.join.is_none() && t.cancel.is_none() && t.edit.is_none() &&
            !t.pending_redownload && !t.record.status.is_active() && t.record.status!=TaskStatus::Canceling)
    }

    // The caller awaits this on the coordinator loop. No scheduling, config changes,
    // queue commands or writes may occur between the snapshot and the restart.
    pub(super) async fn switch_profile(&mut self, profile:Option<LaunchProfile>, user_dir:PathBuf, to_portable:bool, migrate:bool)->IpcServerMsg {
        let error=|e:PortableError| IpcServerMsg::Error(TaskError::permanent(e.code(),e.to_string(),None));
        let Some(profile)=profile.filter(|_|self.enable_ui_launch) else {
            return IpcServerMsg::Error(TaskError::permanent("profile_isolated","隔离运行无法切换存储模式。",None));
        };
        if self.upgrade.busy() || !self.profile_idle() { return error(PortableError::Busy); }
        let mode=if to_portable{DataMode::Portable}else{DataMode::User};
        if mode==profile.mode {return error(PortableError::SameMode);}
        let request=if migrate{SwitchRequest::Migrate(mode)}else{SwitchRequest::Activate(mode)};
        let result=tokio::task::spawn_blocking(move||{
            portable::switch(&std::env::current_exe()?,&user_dir,&profile,request,true)
        }).await.unwrap_or(Err(PortableError::InvalidData));
        if let Err(e)=result{return error(e);}
        crate::RESTART_REQUESTED.store(true,Ordering::Release);
        self.send_shutting_down();
        self.shutdown_token.cancel();
        IpcServerMsg::Ack
    }
}
