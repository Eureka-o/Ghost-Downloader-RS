// SPDX-License-Identifier: GPL-3.0-only
//! Optional tools are initialized by a tool request or an affected transfer only.
use super::*;
use ghostdl_core::tools::{ToolId,ToolAction};
use crate::tool_manager::ToolManager;
type Reply=oneshot::Sender<(u64,IpcServerMsg)>;

impl DaemonCoordinator {
    pub(super) fn tools(&self)->&ToolManager{
        self.tool_manager.get_or_init(||ToolManager::new(&self.storage))
    }

    pub(super) fn tools_status(&self,reply:Reply) {
        let tools=self.tools().clone();
        let revision=self.state_revision.clone();
        tokio::spawn(async move{
            let result=match tools.status().await{
                Ok(status)=>IpcServerMsg::ToolsStatus{status,latest:tools.latest()},
                Err(err)=>IpcServerMsg::Error(err)
            };
            let _=reply.send((revision.load(Ordering::Relaxed),result));
        });
    }

    pub(super) fn install_tool(&self,tool:ToolId,action:ToolAction)->IpcServerMsg{
        let manager=self.tools().clone();
        let first=match manager.start(tool,action,self.config.proxy.clone()){
            Ok(op)=>op,Err(err)=>return IpcServerMsg::Error(err),
        };
        let id=first.operation_id;
        let clients=self.ui_clients.clone();
        let revision=self.state_revision.clone();
        let shutdown=self.shutdown_token.clone();
        tokio::spawn(async move{
            let mut previous=None;
            loop{
                tokio::select!{
                    biased;
                    _=shutdown.cancelled()=>{let _=manager.cancel(id);return;},
                    _=tokio::time::sleep(Duration::from_millis(200))=>{}
                }
                let Ok(op)=manager.operation(id) else{break};
                let done=op.phase.finished();
                if previous.as_ref()!=Some(&op) && clients.has_ui(){
                    previous=Some(op.clone());
                    clients.broadcast_event(revision.fetch_add(1,Ordering::Relaxed).saturating_add(1),IpcServerMsg::ToolOperation(op));
                }
                if done {break;}
            }
        });
        IpcServerMsg::ToolOperation(first)
    }

    pub(super) async fn stop_tools(&self) {
        let Some(manager)=self.tool_manager.get() else{return;};
        if let Some(op)=manager.latest().filter(|o|!o.phase.finished()){
            let _=manager.cancel(op.operation_id);
            let _=tokio::time::timeout(Duration::from_secs(5),async{
                while manager.busy(){tokio::time::sleep(Duration::from_millis(50)).await;}
            }).await;
        }
    }
}
