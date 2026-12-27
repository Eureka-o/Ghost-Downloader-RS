use super::{manifest, policy, process};
use ghostdl_core::task::TaskError;
use regex_lite::Regex;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
};

pub(super) fn invalid_path() -> TaskError {
    policy::permanent(
        "media_local_invalid",
        "请选择本机普通清单文件，且素材须位于清单同一目录",
    )
}

fn unreadable() -> TaskError {
    policy::transient("media_local_read", "无法读取所选清单或同目录内的素材")
}

pub(super) fn validate_path(path: &Path) -> Result<(), TaskError> {
    if !process::ordinary_local_path(path)
        || !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(valid_name)
        || !matches!(extension(path), Some(ext) if matches!(ext.as_str(), "m3u8" | "m3u" | "mpd" | "ismc"))
    {
        return Err(invalid_path());
    }
    Ok(())
}

pub(super) struct Directory {
    folder: PathBuf,
    root: String,
    references: Mutex<HashMap<String, AssetReference>>,
    _pinned: Vec<File>,
}

pub(super) struct Asset {
    pub(super) file: File,
    pub(super) size: u64,
    pub(super) content_type: &'static str,
}

impl Directory {
    pub(super) fn open(path: &Path) -> Result<Self, TaskError> {
        validate_path(path)?;
        let folder = path.parent().ok_or_else(invalid_path)?.to_owned();
        let mut ancestors: Vec<_> = folder.ancestors().collect();
        ancestors.reverse();
        let mut pinned = Vec::with_capacity(ancestors.len());
        for ancestor in ancestors {
            let handle = OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(ancestor)
                .map_err(|_| unreadable())?;
            let attributes = info(&handle)?.dwFileAttributes;
            if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || attributes & FILE_ATTRIBUTE_DIRECTORY == 0
            {
                return Err(invalid_path());
            }
            pinned.push(handle);
        }
        let root = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(invalid_path)?
            .to_owned();
        let input = Self {
            folder,
            root,
            references: Mutex::new(HashMap::new()),
            _pinned: pinned,
        };
        let mut asset = input.asset(&input.root)?;
        input.document(&input.root, &mut asset)?;
        Ok(input)
    }

    pub(super) fn root(&self) -> &str {
        &self.root
    }

    pub(super) fn asset(&self, name: &str) -> Result<Asset, TaskError> {
        if !valid_name(name) {
            return Err(invalid_path());
        }
        if name != self.root
            && !self
                .references
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .values()
                .any(|allowed| allowed.matches(name))
        {
            return Err(invalid_path());
        }
        let content_type = media_type(Path::new(name)).ok_or_else(invalid_path)?;
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.folder.join(name))
            .map_err(|_| unreadable())?;
        let info = info(&file)?;
        if info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || info.nNumberOfLinks != 1
        {
            return Err(invalid_path());
        }
        let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
        Ok(Asset {
            file,
            size,
            content_type,
        })
    }

    pub(super) fn document(
        &self,
        name: &str,
        asset: &mut Asset,
    ) -> Result<Option<Vec<u8>>, TaskError> {
        let Some(kind) = manifest::kind(name, asset.content_type, &[]) else {
            return Ok(None);
        };
        if asset.size > manifest::MAX_MANIFEST as u64 {
            return Err(manifest::invalid());
        }
        let mut bytes = Vec::with_capacity(asset.size as usize);
        (&mut asset.file)
            .take((manifest::MAX_MANIFEST + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| unreadable())?;
        let mut allowed = HashMap::new();
        manifest::validate_with(kind, &bytes, |raw| {
            if raw == "./" && kind == manifest::Manifest::Xml {
                return true;
            }
            if allowed.contains_key(raw) {
                return true;
            }
            let Some(reference) = AssetReference::parse(raw) else {
                return false;
            };
            allowed.insert(raw.to_owned(), reference);
            allowed.len() <= 16_384
        })?;
        if manifest::is_live(kind, &bytes) {
            return Err(policy::permanent(
                "media_local_live",
                "本机清单须为已完成的点播清单",
            ));
        }
        let mut references = self
            .references
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if references.len()
            + allowed
                .keys()
                .filter(|raw| !references.contains_key(*raw))
                .count()
            > 65_536
        {
            return Err(manifest::invalid());
        }
        references.extend(allowed);
        Ok(Some(bytes))
    }
}

impl Asset {
    pub(super) fn verify_header(&mut self) -> Result<(), TaskError> {
        let mut bytes = Vec::with_capacity(512);
        (&mut self.file)
            .take(512)
            .read_to_end(&mut bytes)
            .map_err(|_| unreadable())?;
        let valid = match self.content_type {
            "video/mp4" => {
                if manifest::encrypted_iso_box(&bytes) {
                    return Err(manifest::protected());
                }
                bytes.get(4..8).is_some_and(|tag| {
                    matches!(
                        tag,
                        b"ftyp" | b"styp" | b"moof" | b"moov" | b"sidx" | b"free" | b"uuid"
                    )
                })
            }
            "video/mp2t" => [(0, 188), (4, 192), (0, 204)].iter().any(|&(first, step)| {
                bytes.get(first) == Some(&0x47) && bytes.get(first + step) == Some(&0x47)
            }),
            "audio/aac" => {
                bytes.starts_with(b"ID3")
                    || bytes
                        .get(..2)
                        .is_some_and(|sync| sync[0] == 0xff && sync[1] & 0xf6 == 0xf0)
            }
            "video/webm" => {
                bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3])
                    || bytes.starts_with(&[0x1f, 0x43, 0xb6, 0x75])
            }
            "text/vtt" => bytes
                .strip_prefix(b"\xef\xbb\xbf")
                .unwrap_or(&bytes)
                .starts_with(b"WEBVTT"),
            _ => false,
        };
        if !valid {
            return Err(invalid_path());
        }
        Ok(())
    }

    pub(super) fn seek(&mut self, offset: u64) -> Result<(), TaskError> {
        self.file
            .seek(SeekFrom::Start(offset))
            .map(|_| ())
            .map_err(|_| unreadable())
    }

    pub(super) fn read(&mut self, buffer: &mut [u8]) -> Result<usize, TaskError> {
        self.file.read(buffer).map_err(|_| unreadable())
    }
}

fn info(file: &File) -> Result<BY_HANDLE_FILE_INFORMATION, TaskError> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(unreadable());
    }
    Ok(info)
}

fn valid_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    !name.is_empty()
        && !device
        && !name.ends_with(['.', ' '])
        && !name.contains(['/', '\\', ':', '?', '#', '*', '"', '<', '>', '|', '%'])
        && !name.chars().any(char::is_control)
}

fn decode(path: &str) -> Option<String> {
    let mut bytes = path.bytes();
    let mut name = Vec::with_capacity(path.len());
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            name.push((high * 16 + low) as u8);
        } else {
            name.push(byte);
        }
    }
    String::from_utf8(name).ok()
}

pub(super) fn decode_name(path: &str) -> Option<String> {
    decode(path).filter(|name| valid_name(name))
}

enum AssetReference {
    Name(String),
    Template(Regex),
}

impl AssetReference {
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.strip_prefix("./").unwrap_or(raw);
        if raw.len() > 2048 {
            return None;
        }
        if !raw.contains('$') {
            let name = decode_name(raw)?;
            media_type(Path::new(&name))?;
            return Some(Self::Name(name));
        }
        let mut sample = String::with_capacity(raw.len());
        let mut pattern = String::from(r"\A");
        let pieces: Vec<_> = raw.split('$').collect();
        if pieces.len() % 2 == 0 {
            return None;
        }
        for (index, piece) in pieces.into_iter().enumerate() {
            if index % 2 == 0 {
                let literal = decode(piece)?;
                pattern.push_str(&regex_lite::escape(&literal));
                sample.push_str(&literal);
            } else {
                let (field, format) = piece.split_once('%').unwrap_or((piece, ""));
                if !format.is_empty()
                    && !format.strip_suffix('d').is_some_and(|width| {
                        !width.is_empty()
                            && width.len() <= 2
                            && width.bytes().all(|ch| ch.is_ascii_digit())
                    })
                {
                    return None;
                }
                pattern.push_str(match field {
                    "RepresentationID" => "[a-zA-Z0-9_-]+",
                    "Number" | "Bandwidth" | "Time" => "[0-9]+",
                    _ => return None,
                });
                sample.push('0');
            }
        }
        if !valid_name(&sample) {
            return None;
        }
        let ty = media_type(Path::new(&sample))?;
        if ty.starts_with("application/") {
            return None;
        }
        pattern.push_str(r"\z");
        Regex::new(&pattern).ok().map(Self::Template)
    }

    fn matches(&self, name: &str) -> bool {
        match self {
            Self::Name(allowed) => name == allowed,
            Self::Template(pattern) => pattern.is_match(name),
        }
    }
}

fn extension(path: &Path) -> Option<String> {
    Some(path.extension()?.to_str()?.to_ascii_lowercase())
}

fn media_type(path: &Path) -> Option<&'static str> {
    Some(match extension(path)?.as_str() {
        "m3u8" | "m3u" => "application/vnd.apple.mpegurl",
        "mpd" => "application/dash+xml",
        "ismc" => "application/vnd.ms-sstr+xml",
        "ts" | "m2ts" => "video/mp2t",
        "m4s" | "mp4" | "m4a" | "mov" | "ismv" | "isma" => "video/mp4",
        "aac" => "audio/aac",
        "webm" => "video/webm",
        "vtt" => "text/vtt",
        _ => return None,
    })
}
