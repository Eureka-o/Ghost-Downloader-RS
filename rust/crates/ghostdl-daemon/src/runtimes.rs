// SPDX-License-Identifier: GPL-3.0-only
//! Managed optional tools. Nothing here is polled or spawned during tray startup.
use crate::{media_pack,storage::Storage,tool_manager::{ToolManager,ToolRuntime},engine::{TaskRunContext,fail_task}};
use ghostdl_core::{task::ProviderKind,tools::ToolId};
use ghostdl_core::{ipc::IpcServerMsg,task::TaskError};
use std::path::{Path,PathBuf};
use std::os::windows::fs::MetadataExt;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

const TOOLS:&[&str]=&["ffmpeg.exe","ffprobe.exe","yt-dlp.exe","aria2c.exe","kelpie.exe"];
pub fn directory(storage:&Storage)->PathBuf{
    storage.config_path().with_file_name("tools")
}

fn locate(dir:&Path,tool:&str)->Option<PathBuf>{
    let path=dir.join(tool);
    if !path.is_absolute()|| !path.is_file()||!path.ancestors().all(|p|
        std::fs::symlink_metadata(p).is_ok_and(|meta|meta.file_attributes()&FILE_ATTRIBUTE_REPARSE_POINT==0)){
        return None
    }
    Some(path)
}

pub fn status(storage:&Storage)->IpcServerMsg{
    let directory=directory(storage);
    if std::fs::create_dir_all(&directory).is_err(){
        return IpcServerMsg::Error(TaskError::permanent("tools_dir","无法创建可选组件目录，请检查数据位置。",None))
    }
    let tools=TOOLS.iter().map(|name|(name.to_string(),locate(&directory,name).is_some())).collect();
    IpcServerMsg::RuntimeStatus{directory,tools}
}

pub fn check_media(storage:&Storage,raw:&str,options:&ghostdl_core::task::MediaOptions)->Result<(),TaskError>{
    let dir=directory(storage);
    let page=media_pack::needs_extractor(raw,options)?;
    if locate(&dir,"ffmpeg.exe").is_none()||locate(&dir,"ffprobe.exe").is_none(){
        return Err(TaskError::permanent("missing_media_tools","请先在 Ghost Downloader RS 设置的「工具」中添加 FFmpeg 和 ffprobe。",None));
    }
    if page&&locate(&dir,"yt-dlp.exe").is_none(){
        return Err(TaskError::permanent("missing_extractor","解析公开页面还需要 yt-dlp，请在桌面端的「工具」中添加。",None));
    }
    Ok(())
}

pub async fn for_media(manager:&ToolManager,ffmpeg:bool,page:bool)->Result<Vec<ToolRuntime>,TaskError>{
    let mut guards=Vec::with_capacity(2);
    if ffmpeg{guards.push(manager.verified_runtime(ToolId::Ffmpeg).await?);}
    if page{guards.push(manager.verified_runtime(ToolId::YtDlp).await?);}
    // A daemon has exactly one fixed tool directory. Do not clear paths
    // needed by an unrelated transfer when inspecting a page concurrently.
    let dir=manager.directory();
    media_pack::configure_tools(media_pack::MediaToolPaths{
        ffmpeg:Some(dir.join("ffmpeg.exe")),ffprobe:Some(dir.join("ffprobe.exe")),yt_dlp:Some(dir.join("yt-dlp.exe"))
    })?;
    Ok(guards)
}

async fn acquire(ctx:&TaskRunContext, manager:&ToolManager)->Result<Vec<ToolRuntime>,TaskError>{
    let tool=match ctx.record.provider{
        ProviderKind::Media=>{
            let options=ctx.record.options.media.clone().unwrap_or_default();
            let page=media_pack::needs_extractor(&ctx.record.source_url,&options)?;
            return for_media(manager,true,page).await;
        }
        ProviderKind::Torrent if ctx.config.torrent_enabled=>ToolId::Aria2c,
        ProviderKind::Ed2k if ctx.config.ed2k.enabled && ctx.config.ed2k.allow_upload=>ToolId::Kelpie,
        _=>return Err(TaskError::permanent("pack_disabled","请先在工具设置中启用此功能。",None)),
    };
    Ok(vec![manager.verified_runtime(tool).await?])
}

pub async fn run_verified(ctx:TaskRunContext,manager:ToolManager){
    let _verified=match acquire(&ctx,&manager).await{
        Ok(v)=>v, Err(e)=>{fail_task(&ctx,e);return;}
    };
    match ctx.record.provider{
        ProviderKind::Media=>crate::media_pack::run(ctx).await,
        ProviderKind::Torrent=>crate::torrent_pack::run(ctx).await,
        ProviderKind::Ed2k=>crate::ed2k_pack::run(ctx).await,
        _=>unreachable!(),
    }
}

pub async fn inspect(manager:&ToolManager,raw:&str,options:&ghostdl_core::task::MediaOptions)->Result<IpcServerMsg,TaskError>{
    let page=media_pack::needs_extractor(raw,options)?;
    let _verified=for_media(manager,true,page).await?;
    let result=if options.local_manifest{media_pack::inspect_local(raw,options).await?}else{media_pack::inspect(raw,options).await?};
    let tracks=result.tracks.into_iter().take(128).map(|track:media_pack::MediaTrack|{
        let kind=match track.codec_type.as_str(){"audio"=>"音频","video"=>"视频","subtitle"=>"字幕",_=>"其他"};
        let codec=track.codec_name.unwrap_or_default();
        let size=track.height.map(|h|format!("    {h}p")).unwrap_or_default();
        format!("#{}    {kind}    {codec}{size}",track.index)
    }).collect();
    Ok(IpcServerMsg::MediaInfo{duration_millis:result.duration_millis,tracks})
}
