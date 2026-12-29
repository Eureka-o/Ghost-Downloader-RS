// SPDX-License-Identifier: GPL-3.0-only
//! An output name is not proof of ownership. Bind deletion and automatic opening
//! to a particular regular file, including its last modification and length.
use std::path::{Path,PathBuf};
use std::os::windows::{fs::{MetadataExt,OpenOptionsExt},io::AsRawHandle};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION,FILE_ATTRIBUTE_REPARSE_POINT,FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES,GetFileInformationByHandle,
};

pub fn identity(path:&Path)->Option<String>{
    if !path.is_absolute() || !path.ancestors().all(|p|std::fs::symlink_metadata(p)
        .is_ok_and(|m|m.file_attributes()&FILE_ATTRIBUTE_REPARSE_POINT==0)){return None;}
    let file=std::fs::OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path).ok()?;
    let meta=file.metadata().ok()?;
    if !meta.is_file()||meta.file_attributes()&FILE_ATTRIBUTE_REPARSE_POINT!=0{return None;}
    let mut info=BY_HANDLE_FILE_INFORMATION::default();
    if unsafe{GetFileInformationByHandle(file.as_raw_handle(),&mut info)}==0{return None;}
    let number=(u64::from(info.nFileIndexHigh)<<32)|u64::from(info.nFileIndexLow);
    if number==0{return None;}
    Some(format!("{:08x}:{number:016x}:{}:{}:{}",info.dwVolumeSerialNumber,meta.creation_time(),meta.last_write_time(),meta.len()))
}

pub fn still_owned(path:&Path,stamp:Option<&str>)->bool{
    stamp.is_some()&&identity(path).as_deref()==stamp
}

pub fn safe_preview(path:&Path)->bool{
    path.extension().and_then(|ext|ext.to_str()).is_some_and(|s|matches!(
        s.to_ascii_lowercase().as_str(),
        "jpg"|"jpeg"|"png"|"bmp"|"gif"|"avif"|"webp"|"heic"|"tif"|"tiff"|
        "mp4"|"m4v"|"webm"|"mov"|"mkv"|"wav"|"mp3"|"flac"|"m4a"|"opus"|"ogg"|"aac"|
        "pdf"|"txt"|"log"
    ))
}

pub fn is_partial(path:&Path,folder:&Path,id:&str,suffix:&str)->bool {
    if path.parent()!=Some(folder)||id.is_empty()||!id.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'_'|b'-')){
        return false;
    }
    path.file_name().and_then(|v|v.to_str()).is_some_and(|s|s.ends_with(&format!(".{id}.ghostdl.{suffix}")))
}

pub fn forget_partial(path:&Path,folder:&Path,id:&str,suffix:&str){
    if is_partial(path,folder,id,suffix) && identity(path).is_some(){let _=std::fs::remove_file(path);}
}

pub fn delete_owned(path:PathBuf,stamp:String,recycle:bool)->Result<(),String>{
    if matches!(path.try_exists(),Ok(true)) && still_owned(&path,Some(&stamp)){
        if recycle{
            recycle_one(&path).map_err(|()|"无法移到回收站，请到下载目录检查原文件。".to_string())?;
        }else{
            std::fs::remove_file(path).map_err(|_|"文件仍被占用，请到下载目录检查。".to_string())?;
        }
        Ok(())
    }else if matches!(path.try_exists(),Ok(false)){
        Ok(())
    }else{
        Err("文件已变更，未删除同名文件。".into())
    }
}

fn recycle_one(path:&Path)->Result<(),()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE,FOF_ALLOWUNDO,FOF_NOCONFIRMATION,FOF_NOERRORUI,FOF_SILENT,
        SHFILEOPSTRUCTW,SHFileOperationW,
    };
    let mut from:Vec<u16>=path.as_os_str().encode_wide().collect();
    if from.contains(&0){return Err(());}
    // SHFileOperationW requires a double-NUL terminated path list.
    from.extend_from_slice(&[0,0]);
    let mut op=SHFILEOPSTRUCTW{
        wFunc:FO_DELETE,
        pFrom:from.as_ptr(),
        fFlags:(FOF_ALLOWUNDO|FOF_NOCONFIRMATION|FOF_SILENT|FOF_NOERRORUI) as u16,
        ..Default::default()
    };
    let rc=unsafe{SHFileOperationW(&mut op)};
    if rc==0 && op.fAnyOperationsAborted==0{Ok(())}else{Err(())}
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacement_at_same_path_is_unowned(){
        let tmp=tempfile::tempdir().unwrap();
        let path=tmp.path().join("test.pdf");
        std::fs::write(&path,b"original").unwrap();
        let stamp=identity(&path).unwrap();
        std::fs::rename(&path,tmp.path().join("old.pdf")).unwrap();
        std::fs::write(&path,b"replaced").unwrap();
        assert!(delete_owned(path.clone(),stamp,false).is_err());
        assert_eq!(std::fs::read(&path).unwrap(),b"replaced");
        assert!(safe_preview(&path));
        for name in ["file.pdf.exe","file.lnk","script.bat","file.ps1","setup.msi","readme.html","info.url"]{
            assert!(!safe_preview(Path::new(name)));
        }
    }
    #[test]
    fn only_own_temporary_file_is_retired(){
        let tmp=tempfile::tempdir().unwrap();
        let path=tmp.path().join("payload.tsk123.ghostdl.part");
        std::fs::write(&path,b"partial").unwrap();
        forget_partial(&path,tmp.path(),"tsk456","part");
        assert!(path.exists());
        forget_partial(&path,tmp.path(),"tsk123","part");
        assert!(!path.exists());
    }
}
