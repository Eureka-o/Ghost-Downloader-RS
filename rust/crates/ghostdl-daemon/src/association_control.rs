// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use crate::associations::{self,AssociationConfig,AssociationStatus};
use ghostdl_core::ipc::Handler;

impl DaemonCoordinator{
    pub(super) fn associations(&self,change:Option<(Handler,bool)>,reply:oneshot::Sender<(u64,IpcServerMsg)>){
        if !self.enable_ui_launch{
            let _=reply.send((self.cur_state_rev(),state(AssociationStatus::default())));
            return;
        }
        let allow_registration=self.allow_registration;
        let rev=self.state_revision.clone();
        tokio::task::spawn_blocking(move||{
            if reply.is_closed(){return;}
            let result=(||{
                let mut status=match change{
                    Some((Handler::App,enabled))=>{
                        associations::apply_app_uri(enabled)?;
                        if allow_registration{associations::status()?}else{AssociationStatus::default()}
                    }
                    Some((key,enabled))=>{
                        if !allow_registration{
                            return Err(ghostdl_core::task::TaskError::permanent(
                                "association_install","仅可在可验证的已安装应用中更改关联声明",None,
                            ));
                        }
                        let current=associations::status()?;
                        let mut config:AssociationConfig=current.registered;
                        match key{
                            Handler::Magnet=>config.magnet=enabled,Handler::Ed2k=>config.ed2k=enabled,
                            Handler::Torrent=>config.torrent=enabled,Handler::App=>unreachable!(),
                        }
                        associations::apply(config)?
                    }
                    None=>if allow_registration{associations::status()?}else{AssociationStatus::default()},
                };
                status.available=true;
                status.registered.app_uri=associations::app_uri_status()?;
                Ok(status)
            })();
            let _=reply.send((rev.load(Ordering::Relaxed),result.map(state).unwrap_or_else(IpcServerMsg::Error)));
        });
    }
}
fn state(status:AssociationStatus)->IpcServerMsg{
    let c=status.registered;
    let selected=[(Handler::Torrent,c.torrent),(Handler::Magnet,c.magnet),(Handler::Ed2k,c.ed2k),(Handler::App,c.app_uri)]
        .into_iter().filter_map(|(key,enabled)|enabled.then_some(key)).collect();
    IpcServerMsg::Associations{available:status.available,conflicted:status.conflicted,selected}
}
