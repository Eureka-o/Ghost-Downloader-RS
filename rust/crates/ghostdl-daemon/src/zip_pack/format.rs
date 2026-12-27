use super::{invalid, limit, unsafe_path};
use ghostdl_core::filename::sanitize_windows_filename;
use ghostdl_core::task::TaskError;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const END_BYTES: usize = 22;
pub(super) const LOCATOR_BYTES: usize = 20;
pub(super) const ZIP64_END_BYTES: usize = 56;
pub(super) const LOCAL_BYTES: usize = 30;
pub(super) const MAX_CENTRAL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ENTRIES: u64 = 8192;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_ALL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_OUTPUT_RATIO: u64 = 1000;
const RATIO_GRACE: u64 = 1024 * 1024;
const MAX_NAME_BYTES: usize = 1024;
const MAX_DEPTH: usize = 24;

const END_SIG: &[u8] = b"PK\x05\x06";
const LOCATOR_SIG: &[u8] = b"PK\x06\x07";
const ZIP64_END_SIG: &[u8] = b"PK\x06\x06";
const CENTRAL_SIG: &[u8] = b"PK\x01\x02";
const LOCAL_SIG: &[u8] = b"PK\x03\x04";
const DESCRIPTOR_SIG: &[u8] = b"PK\x07\x08";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Method {
    Store,
    Deflate,
}

#[derive(Clone, Debug)]
pub(super) struct Entry {
    pub name: String,
    pub size: u64,
    pub compressed: u64,
    pub crc: u32,
    pub offset: u64,
    pub bound: u64,
    pub method: Method,
    raw_name: Vec<u8>,
    flags: u16,
    zip64_sizes: bool,
    directory: bool,
}

#[derive(Debug)]
pub(super) struct End {
    pub offset: u64,
    pub zip64_offset: Option<u64>,
    count: u16,
    bytes: u32,
    start: u32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Central {
    pub start: u64,
    pub bytes: usize,
    pub entries: usize,
}

pub(super) fn end_record(tail: &[u8], tail_start: u64) -> Result<Option<End>, TaskError> {
    let Some(index) = (0..=tail.len().saturating_sub(END_BYTES))
        .rev()
        .find(|&index| {
            tail.get(index..index + 4) == Some(END_SIG)
                && u16_at(tail, index + 20)
                    .is_ok_and(|n| index + END_BYTES + n as usize == tail.len())
        })
    else {
        return Ok(None);
    };
    if index < LOCATOR_BYTES && tail_start != 0 {
        return Ok(None);
    }
    let end = &tail[index..];
    let disk = u16_at(end, 4)?;
    let start_disk = u16_at(end, 6)?;
    let disk_count = u16_at(end, 8)?;
    let count = u16_at(end, 10)?;
    let bytes = u32_at(end, 12)?;
    let start = u32_at(end, 16)?;
    if disk != 0 || start_disk != 0 || disk_count != count {
        return Err(invalid());
    }
    let offset = tail_start.checked_add(index as u64).ok_or_else(invalid)?;
    let zip64_offset = if index >= LOCATOR_BYTES
        && &tail[index - LOCATOR_BYTES..index - LOCATOR_BYTES + 4] == LOCATOR_SIG
    {
        let loc = &tail[index - LOCATOR_BYTES..index];
        if u32_at(loc, 4)? != 0 || u32_at(loc, 16)? != 1 {
            return Err(invalid());
        }
        let position = u64_at(loc, 8)?;
        if position
            .checked_add(ZIP64_END_BYTES as u64)
            .is_none_or(|end| end > offset - LOCATOR_BYTES as u64)
        {
            return Err(invalid());
        }
        Some(position)
    } else {
        None
    };
    if zip64_offset.is_none() && (count == u16::MAX || bytes == u32::MAX || start == u32::MAX) {
        return Err(invalid());
    }
    Ok(Some(End {
        offset,
        zip64_offset,
        count,
        bytes,
        start,
    }))
}

impl End {
    pub fn central(&self, zip64: Option<&[u8]>) -> Result<Central, TaskError> {
        let (start, bytes, count, end) = if let Some(position) = self.zip64_offset {
            let record = zip64
                .filter(|rec| rec.starts_with(ZIP64_END_SIG))
                .ok_or_else(invalid)?;
            let record_size = u64_at(record, 4)?;
            let locator = self
                .offset
                .checked_sub(LOCATOR_BYTES as u64)
                .ok_or_else(invalid)?;
            if !(44..=1024 * 1024).contains(&record_size)
                || position.checked_add(12 + record_size) != Some(locator)
                || u32_at(record, 16)? != 0
                || u32_at(record, 20)? != 0
            {
                return Err(invalid());
            }
            let count = u64_at(record, 32)?;
            let bytes = u64_at(record, 40)?;
            let start = u64_at(record, 48)?;
            if u64_at(record, 24)? != count
                || (self.count != u16::MAX && u64::from(self.count) != count)
                || (self.bytes != u32::MAX && u64::from(self.bytes) != bytes)
                || (self.start != u32::MAX && u64::from(self.start) != start)
            {
                return Err(invalid());
            }
            (start, bytes, count, position)
        } else {
            (
                self.start as u64,
                self.bytes as u64,
                self.count as u64,
                self.offset,
            )
        };
        if bytes > MAX_CENTRAL_BYTES || count > MAX_ENTRIES {
            return Err(limit());
        }
        if start.checked_add(bytes) != Some(end) || (count == 0 && bytes != 0) || count * 46 > bytes
        {
            return Err(invalid());
        }
        Ok(Central {
            start,
            bytes: bytes as usize,
            entries: count as usize,
        })
    }
}

pub(super) fn entries(mut central: &[u8], layout: Central) -> Result<Vec<Entry>, TaskError> {
    let mut entries = Vec::with_capacity(layout.entries);
    let mut names = BTreeMap::new();
    let mut total = 0u64;
    for _ in 0..layout.entries {
        if !central.starts_with(CENTRAL_SIG) {
            return Err(invalid());
        }
        let name_bytes = u16_at(central, 28)? as usize;
        let extra_bytes = u16_at(central, 30)? as usize;
        let comment_bytes = u16_at(central, 32)? as usize;
        let name_end = 46 + name_bytes;
        let extra_end = name_end + extra_bytes;
        let end = extra_end + comment_bytes;
        let record = central.get(..end).ok_or_else(invalid)?;
        let raw_name = &record[46..name_end];
        let extras = Extras::parse(&record[name_end..extra_end])?;
        let flags = u16_at(record, 8)?;
        let method = compression(u16_at(record, 10)?, flags)?;
        let size32 = u32_at(record, 24)?;
        let compressed32 = u32_at(record, 20)?;
        let offset32 = u32_at(record, 42)?;
        let disk16 = u16_at(record, 34)?;
        let mut zip64 = extras.zip64.unwrap_or_default();
        let size = large(size32, &mut zip64)?;
        let compressed = large(compressed32, &mut zip64)?;
        let offset = large(offset32, &mut zip64)?;
        let disk = if disk16 == u16::MAX {
            u32_at(zip64, 0)?
        } else {
            disk16 as u32
        };
        if disk != 0 {
            return Err(invalid());
        }

        let name = decode_name(raw_name, flags, extras.unicode)?;
        let attrs = u32_at(record, 38)?;
        let mode = (attrs >> 16) & 0o170000;
        if !matches!(mode, 0 | 0o100000 | 0o040000) || attrs & (0x0008 | 0x0400) != 0 {
            return Err(unsafe_path());
        }
        let directory = name.ends_with('/');
        if (directory && (size != 0 || mode == 0o100000))
            || (!directory && (mode == 0o040000 || attrs & 0x10 != 0))
        {
            return Err(unsafe_path());
        }
        let name = name.strip_suffix('/').unwrap_or(&name);
        validate_name(name)?;
        if names.insert(name.to_uppercase(), directory).is_some() {
            return Err(unsafe_path());
        }
        check_sizes(method, size, compressed)?;
        total = total
            .checked_add(size)
            .filter(|&total| total <= MAX_ALL_BYTES)
            .ok_or_else(limit)?;
        let zip64_sizes = size32 == u32::MAX || compressed32 == u32::MAX;
        entries.push(Entry {
            name: name.to_owned(),
            size,
            compressed,
            crc: u32_at(record, 16)?,
            offset,
            bound: 0,
            method,
            raw_name: raw_name.to_vec(),
            flags,
            zip64_sizes,
            directory,
        });
        central = &central[end..];
    }
    if !central.is_empty() {
        return Err(invalid());
    }
    for key in names.keys() {
        if key
            .match_indices('/')
            .any(|(i, _)| names.get(&key[..i]) == Some(&false))
        {
            return Err(unsafe_path());
        }
    }
    let mut offsets = BTreeSet::new();
    for entry in &entries {
        if entry.offset >= layout.start || !offsets.insert(entry.offset) {
            return Err(invalid());
        }
    }
    for entry in &mut entries {
        let next = offsets
            .range((
                std::ops::Bound::Excluded(entry.offset),
                std::ops::Bound::Unbounded,
            ))
            .next()
            .copied()
            .unwrap_or(layout.start);
        entry.bound = next;
        let min = LOCAL_BYTES as u64
            + entry.raw_name.len() as u64
            + entry.descriptor_min(entry.zip64_sizes);
        let end = entry
            .offset
            .checked_add(min)
            .and_then(|offset| offset.checked_add(entry.compressed));
        if end.is_none_or(|end| end > next) {
            return Err(invalid());
        }
    }
    entries.retain(|entry| !entry.directory);
    Ok(entries)
}

fn compression(method: u16, flags: u16) -> Result<Method, TaskError> {
    if flags & (0x0001 | 0x0040 | 0x2000) != 0 || method == 99 {
        return Err(TaskError::permanent(
            "zip_encrypted",
            "不支持加密 ZIP 条目",
            None,
        ));
    }
    match method {
        0 if flags & !0x0808 == 0 => Ok(Method::Store),
        8 if flags & !0x080e == 0 => Ok(Method::Deflate),
        _ => Err(TaskError::permanent(
            "zip_method",
            "ZIP 条目使用了不支持的压缩方法或标记",
            None,
        )),
    }
}

fn check_sizes(method: Method, size: u64, compressed: u64) -> Result<(), TaskError> {
    if (method == Method::Store && size != compressed)
        || (method == Method::Deflate && compressed == 0)
    {
        return Err(invalid());
    }
    if size > MAX_FILE_BYTES
        || compressed > MAX_FILE_BYTES
        || size > compressed.saturating_mul(MAX_OUTPUT_RATIO).max(RATIO_GRACE)
    {
        return Err(limit());
    }
    Ok(())
}

pub(super) fn validate_name(name: &str) -> Result<(), TaskError> {
    if name.len() > MAX_NAME_BYTES
        || name.split('/').count() > MAX_DEPTH
        || !name.split('/').all(safe_component)
    {
        return Err(unsafe_path());
    }
    Ok(())
}

pub(super) fn safe_component(name: &str) -> bool {
    if name.is_empty() || sanitize_windows_filename(name, "zip") != name {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

#[derive(Default)]
struct Extras<'a> {
    zip64: Option<&'a [u8]>,
    unicode: Option<&'a [u8]>,
}

impl<'a> Extras<'a> {
    fn parse(mut bytes: &'a [u8]) -> Result<Self, TaskError> {
        let mut extras = Self::default();
        while !bytes.is_empty() {
            let kind = u16_at(bytes, 0)?;
            let end = 4 + u16_at(bytes, 2)? as usize;
            let payload = bytes.get(4..end).ok_or_else(invalid)?;
            let slot = match kind {
                1 => Some(&mut extras.zip64),
                0x7075 => Some(&mut extras.unicode),
                _ => None,
            };
            if let Some(slot) = slot
                && slot.replace(payload).is_some()
            {
                return Err(invalid());
            }
            bytes = &bytes[end..];
        }
        Ok(extras)
    }
}

fn decode_name(raw: &[u8], flags: u16, unicode: Option<&[u8]>) -> Result<String, TaskError> {
    if raw.is_empty() || raw.len() > MAX_NAME_BYTES {
        return Err(unsafe_path());
    }
    if flags & 0x0800 != 0 {
        return std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| unsafe_path());
    }
    if let Some(extra) = unicode
        && extra.first() == Some(&1)
        && u32_at(extra, 1).ok() == Some(crc32fast::hash(raw))
    {
        return std::str::from_utf8(&extra[5..])
            .map(str::to_owned)
            .map_err(|_| unsafe_path());
    }
    if let Ok(name) = std::str::from_utf8(raw) {
        return Ok(name.to_owned());
    }
    decode_gb18030(raw).ok_or_else(unsafe_path)
}

fn decode_gb18030(bytes: &[u8]) -> Option<String> {
    const GB18030_CODE_PAGE: u32 = 54936;
    const MB_ERR_INVALID_CHARS: u32 = 0x0000_0008;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            input: *const u8,
            input_len: i32,
            output: *mut u16,
            output_len: i32,
        ) -> i32;
    }

    let len = i32::try_from(bytes.len()).ok()?;
    if len == 0 {
        return Some(String::new());
    }
    let needed = unsafe {
        MultiByteToWideChar(
            GB18030_CODE_PAGE,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            len,
            std::ptr::null_mut(),
            0,
        )
    };
    if needed <= 0 {
        return None;
    }
    let mut wide = vec![0u16; usize::try_from(needed).ok()?];
    let written = unsafe {
        MultiByteToWideChar(
            GB18030_CODE_PAGE,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            len,
            wide.as_mut_ptr(),
            needed,
        )
    };
    if written != needed {
        return None;
    }
    String::from_utf16(&wide).ok()
}

fn large(value: u32, extra: &mut &[u8]) -> Result<u64, TaskError> {
    if value != u32::MAX {
        return Ok(value as u64);
    }
    let result = u64_at(extra, 0)?;
    *extra = &extra[8..];
    Ok(result)
}

impl Entry {
    pub fn local_tail_length(&self, head: &[u8]) -> Result<usize, TaskError> {
        if !head.starts_with(LOCAL_SIG)
            || u16_at(head, 6)? != self.flags
            || compression(u16_at(head, 8)?, self.flags)? != self.method
            || u16_at(head, 26)? as usize != self.raw_name.len()
        {
            return Err(invalid());
        }
        Ok(self.raw_name.len() + u16_at(head, 28)? as usize)
    }

    pub fn local(&self, head: &[u8], tail: &[u8]) -> Result<Local, TaskError> {
        if self.local_tail_length(head)? != tail.len() || !tail.starts_with(&self.raw_name) {
            return Err(invalid());
        }
        let extras = Extras::parse(&tail[self.raw_name.len()..])?;
        if extras.unicode.is_some()
            && decode_name(&self.raw_name, self.flags, extras.unicode)? != self.name
        {
            return Err(invalid());
        }
        let crc = u32_at(head, 14)?;
        let compressed32 = u32_at(head, 18)?;
        let size32 = u32_at(head, 22)?;
        let zip64 = self.zip64_sizes || size32 == u32::MAX || compressed32 == u32::MAX;
        let descriptor = self.flags & 8 != 0;
        let mut extra = extras.zip64.unwrap_or_default();
        let size = large(size32, &mut extra)?;
        let compressed = large(compressed32, &mut extra)?;
        if !known_value(crc as u64, self.crc as u64, descriptor)
            || !known_value(size, self.size, descriptor)
            || !known_value(compressed, self.compressed, descriptor)
        {
            return Err(invalid());
        }
        let start = self
            .offset
            .checked_add(LOCAL_BYTES as u64 + tail.len() as u64)
            .ok_or_else(invalid)?;
        let end = start.checked_add(self.compressed).ok_or_else(invalid)?;
        if end
            .checked_add(self.descriptor_min(zip64))
            .is_none_or(|end| end > self.bound)
        {
            return Err(invalid());
        }
        Ok(Local {
            start,
            end,
            descriptor,
            zip64,
        })
    }

    fn descriptor_min(&self, zip64: bool) -> u64 {
        if self.flags & 8 == 0 {
            0
        } else if zip64 {
            20
        } else {
            12
        }
    }

    pub fn verify_descriptor(&self, data: &[u8], zip64: bool) -> Result<(), TaskError> {
        let agrees = |bytes: &[u8]| {
            let sizes = if zip64 {
                (u64_at(bytes, 4), u64_at(bytes, 12))
            } else {
                (
                    u32_at(bytes, 4).map(u64::from),
                    u32_at(bytes, 8).map(u64::from),
                )
            };
            u32_at(bytes, 0).is_ok_and(|value| value == self.crc)
                && sizes.0.is_ok_and(|value| value == self.compressed)
                && sizes.1.is_ok_and(|value| value == self.size)
        };
        if agrees(data) || (data.starts_with(DESCRIPTOR_SIG) && agrees(&data[4..])) {
            Ok(())
        } else {
            Err(invalid())
        }
    }
}

fn known_value(actual: u64, expected: u64, descriptor: bool) -> bool {
    actual == expected || (descriptor && actual == 0)
}

#[derive(Debug)]
pub(super) struct Local {
    pub start: u64,
    pub end: u64,
    pub descriptor: bool,
    pub zip64: bool,
}

fn bytes_at<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], TaskError> {
    bytes
        .get(offset..offset + N)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(invalid)
}

fn u16_at(bytes: &[u8], offset: usize) -> Result<u16, TaskError> {
    Ok(u16::from_le_bytes(bytes_at(bytes, offset)?))
}
fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, TaskError> {
    Ok(u32::from_le_bytes(bytes_at(bytes, offset)?))
}
fn u64_at(bytes: &[u8], offset: usize) -> Result<u64, TaskError> {
    Ok(u64::from_le_bytes(bytes_at(bytes, offset)?))
}
