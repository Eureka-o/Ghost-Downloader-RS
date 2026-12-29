// SPDX-License-Identifier: GPL-3.0-only
//! Desktop-only collection lookup and per-transfer preferences.
use super::*;
use ghostdl_core::task::{FtpLogin,TransferOptions};

pub(super) fn is_ftp(raw:&str)->bool{
    raw.trim().split_once("://").is_some_and(|(scheme,_)|
        scheme.eq_ignore_ascii_case("ftp")||scheme.eq_ignore_ascii_case("ftps"))
}

pub(super) fn is_ed2k(raw:&str)->bool{raw.trim().get(..7).is_some_and(|s|s.eq_ignore_ascii_case("ed2k://"))}
/// HTTP .torrent links are ordinary files until the user asks for the contents.
pub(super) fn implicit_torrent(raw:&str)->bool{
    !raw.get(..4).is_some_and(|s|s.eq_ignore_ascii_case("http")) && crate::torrent_pack::accepts(raw)
}
pub(super) fn bt_consent()->TaskError{
    TaskError::permanent("torrent_disabled","请先在「设置 › 点对点下载」中允许 BitTorrent 连接和上传。",None)
}
pub(super) fn validate_source(raw:&str)->Result<(),TaskError>{
    if implicit_torrent(raw){return Ok(());}
    if is_ed2k(raw){return crate::ed2k_pack::preview(raw).map(|_|());}
    if is_ftp(raw){
        let target=crate::ftp_pack::FtpSource::parse(raw)
            .map_err(|_|TaskError::permanent("invalid_ftp","FTP 链接格式不正确",None))?;
        if target.has_credentials(){return Err(TaskError::permanent("embedded_ftp_login","请把账户和密码填写在高级选项，链接中请勿包含密码。",None));}
        Ok(())
    }else{parse_http_url(raw).map(|_|())}
}
pub(super) fn validate_options(spec:&CreateTaskSpec,options:&TransferOptions)->Result<(),TaskError>{
    let protocol_msg=||TaskError::permanent("invalid_transfer","所选的功能包或请求头与链接类型不匹配。",None);
    let http=parse_http_url(&spec.url).is_ok();
    if (!http&&!spec.headers.is_empty())||
        (options.media.is_some() as u8+options.zip_entry.is_some() as u8+options.torrent.is_some() as u8>1)
        || (options.zip_entry.is_some()&&!http){return Err(protocol_msg());}
    if options.torrent.is_some()&&(!crate::torrent_pack::accepts(&spec.url)||!spec.headers.is_empty()||options.sha256.is_some()){
        return Err(protocol_msg());
    }
    if let Some(media)=&options.media{
        if !spec.headers.is_empty(){return Err(protocol_msg());}
        if media.local_manifest{
            crate::media_pack::validate_local_request(&spec.url,media)?;
        }else{crate::media_pack::validate_request(&spec.url,media)?;}
    }
    if let Some(entry)=&options.zip_entry{
        if entry.is_empty()||entry.len()>4096||entry.split('/').any(|s|
            s.is_empty()||s=="."||s==".."||s.contains(['\\',':'])||s.chars().any(char::is_control))
            {return Err(TaskError::permanent("invalid_zip_item","请从 ZIP 文件列表中选择安全的文件。",None));}
    }
    if let Some(hash)=&options.sha256 && (hash.len()!=64|| !hash.bytes().all(|ch|ch.is_ascii_hexdigit())){
        return Err(TaskError::permanent("invalid_hash","SHA-256 校验值应为 64 位十六进制字符。",None));
    }
    if (is_ftp(&spec.url)&& !spec.headers.is_empty()) || (!is_ftp(&spec.url)&&options.ftp_login.is_some()){
        return Err(TaskError::permanent("invalid_credentials","登录信息和下载协议不匹配。",None));
    }
    if let Some(login)=&options.ftp_login && (login.username.trim().is_empty() || login.username.len()+login.password.len()>2048
        || login.username.chars().chain(login.password.chars()).any(char::is_control)){
        return Err(TaskError::permanent("invalid_credentials","请检查 FTP 用户名和密码。",None))
    }
    Ok(())
}
impl DaemonCoordinator{
    pub(super) fn inspection_network(&mut self, conn_id: u64) -> Result<(AppConfig, HttpClients), TaskError> {
        let mut cfg = self.config.clone();
        if let Some(proxy) = self.launchers.get(&conn_id).and_then(|s| s.proxy.as_ref()) {
            cfg.proxy = proxy.clone();
        }
        let clients = HttpClients::for_route(
            &mut self.clients, &mut self.alternate_clients, &self.config.proxy,
            &cfg.proxy, &cfg.network.connection,
        )?;
        Ok((cfg, clients))
    }

    pub(super) fn inspect_transfer(&mut self,conn_id:u64,url:String,login:Option<FtpLogin>,probe:bool,archive:Option<BTreeMap<String,String>>,torrent:bool,
        reply:oneshot::Sender<(u64,IpcServerMsg)>){
        let ftp=is_ftp(&url);
        if torrent && !self.config.torrent_enabled{
            let _=reply.send((self.cur_state_rev(),IpcServerMsg::Error(bt_consent())));return;
        }
        if torrent && !crate::torrent_pack::accepts(&url){
            let _=reply.send((self.cur_state_rev(),IpcServerMsg::Error(TaskError::permanent(
                "invalid_torrent","请选择本地或远程种子文件，或输入磁力链接。",None))));
            return;
        }
        if !torrent&&!ftp&&(probe||login.is_some()||(archive.is_none()&&!crate::catalog::supports(&url,&self.config))){
            let _=reply.send((self.cur_state_rev(),IpcServerMsg::Error(TaskError::permanent(
                "unsupported_collection","请输入 GitHub 发布或目录、Hugging Face 仓库、arXiv 论文或 FTP 目录链接。",None))));
            return;
        }
        if ftp&&let Err(e)=validate_source(&url){let _=reply.send((self.cur_state_rev(),IpcServerMsg::Error(e)));return;}
        let (cfg,clients)=if ftp{(self.config.clone(),None)}else{match self.inspection_network(conn_id){
            Ok((cfg,v))=>(cfg,Some(v)),Err(err)=>{let _=reply.send((self.cur_state_rev(),IpcServerMsg::Error(err)));return;}
        }};
        let token=self.hf_token.clone();
        let tools = if torrent && crate::torrent_pack::needs_runtime_for_preview(&url) {
            Some(self.tools().clone())
        } else {
            None
        };
        let directory=self.storage.config_path().parent().map(Path::to_path_buf).unwrap_or_default();
        let rev=self.state_revision.clone();
        let cancel=self.shutdown_token.child_token();
        tokio::spawn(async move{
            let inspect=async{
                if let Some(clients)=clients{
                    if torrent{
                        let _runtime=match tools{
                            Some(m)=>Some(m.verified_runtime(ghostdl_core::tools::ToolId::Aria2c).await?),
                            None=>None,
                        };
                        crate::torrent_pack::list_in(&clients,&url,&directory,&cfg.torrent).await.map(IpcServerMsg::FileCatalog)
                    }else if let Some(headers)=archive{
                        crate::zip_pack::list(&clients,&url,&headers).await.map(IpcServerMsg::FileCatalog)
                    }else{
                        crate::catalog::list(&clients,&url,&cfg,token.as_deref()).await.map(IpcServerMsg::FileCatalog)
                    }
                }else if probe{
                    crate::ftp_engine::preview(&url,login).await.map(IpcServerMsg::ProbeResult)
                }else{
                    crate::ftp_engine::list(&url,login).await.map(IpcServerMsg::FileCatalog)
                }
            };
            let mut reply=reply;
            let message=tokio::select!{
                _=cancel.cancelled()=>return,
                _=reply.closed()=>return,
                res=inspect=>res.unwrap_or_else(IpcServerMsg::Error)
            };
            let message=if matches!(&message,IpcServerMsg::FileCatalog(list) if list.is_empty()){
                IpcServerMsg::Error(TaskError::permanent("empty_collection","这里没有可下载的文件。",None))
            }else if serde_json::to_vec(&message).map_or(true,|b|b.len()>ghostdl_core::MAX_IPC_FRAME_BYTES-2048){
                IpcServerMsg::Error(TaskError::permanent("collection_size","文件列表太长，请输入一个子目录的链接。",None))
            }else{message};
            let _=reply.send((rev.load(Ordering::Relaxed),message));
        });
    }
}
