use super::super::{error, target};
use ghostdl_core::task::TaskError;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, GetFileInformationByHandle,
};

const DRIVE_FIXED: u32 = 3;
const FILE_LIMIT: u64 = 1024 * 1024;

pub(super) struct Document {
    pub filename: String,
    pub text: String,
}

pub(super) fn read_document(path: &Path) -> Result<Document, TaskError> {
    target::validate_path(path)?;
    let mut parents: Vec<_> = path
        .ancestors()
        .skip(1)
        .filter(|path| path.is_absolute())
        .collect();
    let root = parents.pop().ok_or_else(invalid)?;
    let root_name: Vec<_> = root
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    if unsafe { GetDriveTypeW(root_name.as_ptr()) } != DRIVE_FIXED {
        return Err(invalid());
    }
    let mut pins = vec![pin_directory(root)?];
    for parent in parents.into_iter().rev() {
        pins.push(pin_directory(parent)?);
    }
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| invalid())?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
        || info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0
        || info.nNumberOfLinks != 1
        || ((u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow)) > FILE_LIMIT
    {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(FILE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    if bytes.len() as u64 > FILE_LIMIT {
        return Err(invalid());
    }
    let text = decode(&bytes)?;
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(invalid)?
        .to_owned();
    Ok(Document { filename, text })
}

fn pin_directory(path: &Path) -> Result<File, TaskError> {
    // A pinned ancestor excludes FILE_SHARE_DELETE, closing the junction swap
    // window while its children are opened.
    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| invalid())?;
    let attrs = handle.metadata().map_err(|_| invalid())?.file_attributes();
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 || attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(invalid());
    }
    Ok(handle)
}

fn decode(bytes: &[u8]) -> Result<String, TaskError> {
    let text = if bytes.starts_with(b"\xff\xfe") || bytes.starts_with(b"\xfe\xff") {
        let mut chunks = bytes[2..].chunks_exact(2);
        let little_endian = bytes[0] == 0xff;
        let units: Vec<_> = chunks
            .by_ref()
            .map(|pair| {
                let pair = [pair[0], pair[1]];
                if little_endian {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            })
            .collect();
        if !chunks.remainder().is_empty() {
            return Err(invalid());
        }
        String::from_utf16(&units).map_err(|_| invalid())?
    } else {
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
        std::str::from_utf8(bytes)
            .map_err(|_| invalid())?
            .to_owned()
    };
    if text
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\t' | '\r' | '\n'))
    {
        return Err(invalid());
    }
    // The native edit control expects CRLF line breaks.
    Ok(text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n"))
}

fn invalid() -> TaskError {
    error(
        "schedule_file",
        "The file is unavailable or cannot be safely displayed as plain text.",
    )
}
