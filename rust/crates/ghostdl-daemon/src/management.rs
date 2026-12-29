// SPDX-License-Identifier: GPL-3.0-only
//! Desktop actions on existing tasks. Batches are serialized by the coordinator.
use super::*;
use std::io::Read;
use sha2::{Digest,Sha256,Sha512,Sha224,Sha384};
use sha1::Sha1;
use md5::Md5;
use std::fs::OpenOptions;
use std::os::windows::fs::{MetadataExt,OpenOptionsExt};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT,FILE_FLAG_OPEN_REPARSE_POINT,FILE_SHARE_READ};

type Reply=oneshot::Sender<(u64,IpcServerMsg)>;

fn invalid(detail:impl Into<String>)->IpcServerMsg {
    IpcServerMsg::Error(TaskError::permanent("task_action_failed",detail,None))
}

impl From<TaskAction> for WsTaskAction{
    fn from(value:TaskAction)->Self{
        match value{
            TaskAction::TogglePause=>Self::TogglePause,
            TaskAction::Pause=>Self::Pause,TaskAction::Resume=>Self::Resume,
            TaskAction::Remove=>Self::Remove,TaskAction::Cancel=>Self::Cancel,
            TaskAction::Redownload=>Self::Redownload,TaskAction::OpenFile=>Self::OpenFile,
            TaskAction::OpenFolder=>Self::OpenFolder
        }
    }
}

pub(super) fn missing(record:&TaskRecord)->bool{
    // A sleeping removable drive or unavailable network share must not erase history.
    record.status==TaskStatus::Completed && record.output_folder.is_dir()
        && matches!(record.output_path().try_exists(),Ok(false))
}

impl DaemonCoordinator{
    pub(super) fn retire_task(&mut self,task_id:&str,delete:bool)->Result<(),String>{
        let Some(current)=self.tasks.get(task_id)else{return Err("任务不存在".into());};
        let record=&current.record;
        if delete&&record.output_owned&&!matches!(record.output_path().try_exists(),Ok(false))
            && !crate::outputs::still_owned(&record.output_path(),record.options.output_identity.as_deref()){
                return Err("无法确认文件归属。请在文件夹中检查文件，或选择仅移除记录。".into());
        }
        let before=self.pending_queue.len();
        self.pending_queue.retain(|id|id!=task_id);
        if before!=self.pending_queue.len(){self.persist_waiting_order();}
        self.reject_edit(task_id);
        let mut entry=self.tasks.remove(task_id).unwrap();
        if let Some(cancel)=entry.cancel.take(){cancel.cancel();}
        entry.files.retire();
        self.storage.delete_task(task_id);
        if entry.join.is_some()||entry.record.status!=TaskStatus::Completed||delete{
            let recycle=self.config.recycle_deleted;
            let storage=self.storage.clone();
            self.removals.spawn(async move{
                if let Some(join)=entry.join.take(){let _=join.await;}
                tokio::task::spawn_blocking(move||{
                    let r=entry.record;
                    if r.provider==ProviderKind::Ed2k{crate::ed2k_pack::discard_state(&storage,&r).map_err(|e|e.message)?;}
                    crate::outputs::forget_partial(&r.partial_path,&r.output_folder,&r.task_id,"part");
                    crate::outputs::forget_partial(&r.progress_path,&r.output_folder,&r.task_id,"ghd");
                    if delete && let Some((path,stamp))=entry.files.take_output(){
                        crate::outputs::delete_owned(path,stamp,recycle)?;
                    }
                    Ok::<(),String>(())
                }).await.map_err(|_|"未能完成任务清理。".to_string())?
            });
        }
        if !self.batching{
            self.schedule_tasks();
            self.update_idle_state();
            self.broadcast_snapshots_now();
        }
        Ok(())
    }

    /// One bounded message keeps large selections from filling the pipe or
    /// starting the next waiting task midway through a batch of pauses.
    pub(super) fn batch_action(&mut self,ids:Vec<String>,action:TaskAction,conn_id:u64)->IpcServerMsg{
        if ids.is_empty()||ids.len()>10000||matches!(action,TaskAction::OpenFile|TaskAction::OpenFolder){
            return invalid("请选择 1 至 10000 个任务。")
        }
        let mut seen=BTreeSet::new();
        let jobs=ids.iter().filter(|id|seen.insert(id.as_str())).collect::<Vec<_>>();
        if jobs.iter().any(|id|self.tasks.get(*id).is_none_or(|t|t.handoff_at.is_some_and(|v|v.elapsed()<Duration::from_secs(30)))){
            return invalid("有任务已移除或仍在等待浏览器交接，请刷新后再试。")
        }
        self.batching=true;
        let mut resumed = 0;
        let result = jobs.iter().try_for_each(|id| {
            let was_stopped = action == TaskAction::Resume && self.agent_lifetimes.is_some()
                && matches!(self.tasks[*id].record.status, TaskStatus::Paused | TaskStatus::Failed);
            self.execute_task_action(id, action.into(), false)?;
            if was_stopped && self.tasks[*id].record.status == TaskStatus::Waiting {
                resumed += 1;
            }
            Ok::<_, String>(())
        });
        if resumed > 0 && let Some(agent) = &mut self.agent_lifetimes {
            agent.accept(conn_id, resumed, Instant::now());
        }
        self.batching=false;
        self.persist_waiting_order();
        self.schedule_tasks();
        self.update_idle_state();
        self.broadcast_snapshots_now();
        match result{Ok(())=>IpcServerMsg::Ack,Err(e)=>invalid(e)}
    }

    pub(super) fn assign_category(&mut self,ids:Vec<String>,category:Option<String>)->IpcServerMsg{
        if ids.is_empty()||ids.len()>10000||ids.iter().any(|id|!self.tasks.contains_key(id)){
            return invalid("任务列表已经变化，请刷新后重试。")
        }
        if category.as_ref().is_some_and(|id|!self.config.categories.rules.iter().any(|c|&c.category_id==id)){
            return invalid("分类已经不存在，请重新选择。")
        }
        let mut failures=0;
        for id in ids.into_iter().collect::<BTreeSet<_>>(){
            if let Some(entry)=self.tasks.get_mut(&id){
                let mut rec=entry.record.clone();
                rec.options.category_id=category.clone();
                if entry.files.save_category(&self.storage,&rec).is_ok(){
                    entry.record.options.category_id=category.clone();
                }else{failures+=1;}
            }
        }
        self.broadcast_snapshots_now();
        if failures>0{invalid(format!("{failures} 个任务的分类未能保存，请检查磁盘。"))}
        else{IpcServerMsg::Ack}
    }

    pub(super) fn checksums(&mut self,task_id:String,all:bool,reply:Reply){
        let Some(task)=self.tasks.get(&task_id).filter(|entry|
            entry.record.status==TaskStatus::Completed && entry.record.output_owned)else{
            let _=reply.send((self.cur_state_rev(),invalid("请选择已完成的下载文件。")));
            return;
        };
        let Ok(permit)=self.hash_slot.clone().try_acquire_owned()else{
            let _=reply.send((self.cur_state_rev(),IpcServerMsg::Error(
                TaskError::retryable("hash_busy","上一个文件仍在计算校验值，请稍后再试。",None))));
            return;
        };
        let path=task.record.output_path();
        let cancel=self.shutdown_token.child_token();
        self.hash_job=Some((task_id.clone(),cancel.clone()));
        let clients=self.ui_clients.clone();
        let rev=self.state_revision.clone();
        tokio::task::spawn_blocking(move||{
            let result=if all{
                digest_file(&path,&cancel,|percent|{
                    clients.broadcast_event(rev.load(Ordering::Relaxed),
                        IpcServerMsg::HashProgress{task_id:task_id.clone(),percent});
                }).map(|values|IpcServerMsg::Checksums{task_id,values})
            }else{
                crate::engine::file_sha256(&path,&cancel).map(|value|match value{
                    Some(sha256)=>IpcServerMsg::FileHash{task_id,sha256},
                    None=>IpcServerMsg::Ack,
                })
            };
            drop(permit);
            let _=reply.send((rev.load(Ordering::Relaxed),result.unwrap_or_else(IpcServerMsg::Error)));
        });
    }
}

// Read one stream for all selected algorithms. MD5/SHA-1 here are legacy file
// comparisons. Executable update verification never uses these values.
fn digest_file(path:&Path,cancel:&CancellationToken,mut report:impl FnMut(u8))->Result<BTreeMap<String,String>,TaskError>{
    let io=|_:std::io::Error|TaskError::permanent("hash_io","无法读取文件，请检查文件位置和占用情况。",None);
    let mut file=OpenOptions::new().read(true).share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path).map_err(io)?;
    let meta=file.metadata().map_err(io)?;
    if !meta.is_file()||meta.file_attributes()&FILE_ATTRIBUTE_REPARSE_POINT!=0{
        return Err(TaskError::permanent("hash_type","请选择普通文件。",None))
    }
    let mut md5=Md5::new();
    let mut sha1=Sha1::new();
    let mut sha224=Sha224::new();
    let mut sha256=Sha256::new();
    let mut sha384=Sha384::new();
    let mut sha512=Sha512::new();
    let mut crc=crc32fast::Hasher::new();
    let mut read=0u64;
    let mut last=Instant::now();
    let mut buffer=vec![0u8;256*1024];
    loop{
        if cancel.is_cancelled(){return Err(TaskError::permanent("hash_cancelled","校验已停止",None))}
        let size=file.read(&mut buffer).map_err(io)?;
        if size==0{break;}
        let b=&buffer[..size];
        md5.update(b);sha1.update(b);sha224.update(b);sha256.update(b);
        sha384.update(b);sha512.update(b);crc.update(b);
        read+=size as u64;
        if last.elapsed()>=Duration::from_millis(220){
            last=Instant::now();
            report((read.saturating_mul(100)/meta.len().max(1)).min(99)as u8);
        }
    }
    report(100);
    Ok(BTreeMap::from([
        ("MD5".into(),format!("{:x}",md5.finalize())),
        ("SHA-1".into(),format!("{:x}",sha1.finalize())),
        ("SHA-224".into(),format!("{:x}",sha224.finalize())),
        ("SHA-256".into(),format!("{:x}",sha256.finalize())),
        ("SHA-384".into(),format!("{:x}",sha384.finalize())),
        ("SHA-512".into(),format!("{:x}",sha512.finalize())),
        ("CRC32".into(),format!("{:08x}",crc.finalize())),
    ]))
}

#[test]
fn checksum_vectors_and_cancellation(){
    let temp=tempfile::tempdir().unwrap();
    let path=temp.path().join("input");
    std::fs::write(&path,b"abc").unwrap();
    let token=CancellationToken::new();
    let sums=digest_file(&path,&token,|_|{}).unwrap();
    assert_eq!(sums["SHA-256"],"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!(sums["MD5"],"900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(sums["SHA-1"],"a9993e364706816aba3e25717850c26c9cd0d89d");
    assert_eq!(sums["CRC32"],"352441c2");
    assert_eq!(sums["SHA-512"].len(),128);
    token.cancel();
    assert_eq!(digest_file(&path,&token,|_|{}).unwrap_err().code,"hash_cancelled");
}
