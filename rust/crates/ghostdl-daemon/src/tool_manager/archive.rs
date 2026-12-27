// SPDX-License-Identifier: GPL-3.0-only

use super::{
    Job, MAX_EXE, ToolId, ToolPhase, catalog, disk, error, invalid, limit, zip_format as zip,
};
use flate2::read::DeflateDecoder;
use ghostdl_core::task::TaskError;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
};

pub(super) fn prepare(
    stage: &disk::Stage,
    tool: ToolId,
    asset: catalog::Asset,
    mut payload: File,
    job: &Job,
) -> Result<disk::Receipt, TaskError> {
    job.check()?;
    let files = match asset.format {
        catalog::Format::Exe => {
            let [filename] = tool.files() else {
                return Err(invalid());
            };
            let bytes = disk::pe_x64(&mut payload)?;
            let mut output = stage.create(filename)?;
            let digest = disk::copy_hash(payload, &mut output, job, None)?;
            if digest != asset.sha256 {
                return Err(error("tool_sha256", "组件内容在校验后发生变化"));
            }
            job.progress(bytes);
            BTreeMap::from([(filename.to_string(), digest)])
        }
        catalog::Format::Zip => extract(stage, tool, &asset.members, payload, job)?,
    };
    Ok(disk::Receipt::official(tool, &asset, files))
}

fn extract(
    stage: &disk::Stage,
    tool: ToolId,
    members: &[String],
    mut file: File,
    job: &Job,
) -> Result<BTreeMap<String, String>, TaskError> {
    let len = file.metadata().map_err(disk::io_error)?.len();
    let size = (len.min((65_535 + zip::END_BYTES + zip::LOCATOR_BYTES) as u64)) as usize;
    let tail_start = len - size as u64;
    let tail = read_at(&mut file, tail_start, size)?;
    let end = zip::end_record(&tail, tail_start)?.ok_or_else(invalid)?;
    let zip64 = end
        .zip64_offset
        .map(|position| read_at(&mut file, position, zip::ZIP64_END_BYTES))
        .transpose()?;
    let central = end.central(zip64.as_deref())?;
    let central_bytes = read_at(&mut file, central.start, central.bytes)?;
    let entries = zip::entries(&central_bytes, central)?;
    if members.len() != tool.files().len() {
        return Err(invalid());
    }
    let entries: Vec<_> = members
        .iter()
        .map(|name| {
            entries
                .iter()
                .find(|entry| &entry.name == name)
                .ok_or_else(|| error("tool_zip_members", "组件 ZIP 缺少预期的固定文件"))
        })
        .collect::<Result<_, _>>()?;
    if entries
        .iter()
        .any(|entry| entry.size == 0 || entry.size > MAX_EXE)
    {
        return Err(limit());
    }
    job.phase(
        ToolPhase::Extracting,
        Some(entries.iter().map(|entry| entry.size).sum()),
    );
    let mut files = BTreeMap::new();
    let mut done = 0;
    for (&filename, entry) in tool.files().iter().zip(entries) {
        job.check()?;
        let head = read_at(&mut file, entry.offset, zip::LOCAL_BYTES)?;
        let start = entry.offset + zip::LOCAL_BYTES as u64;
        let length = entry.local_tail_length(&head)?;
        if start + length as u64 > entry.bound {
            return Err(invalid());
        }
        let tail = read_at(&mut file, start, length)?;
        let local = entry.local(&head, &tail)?;
        if local.descriptor {
            let maximum = if local.zip64 { 24 } else { 16 };
            let length = (entry.bound - local.end).min(maximum);
            let bytes = read_at(&mut file, local.end, length as usize)?;
            entry.verify_descriptor(&bytes, local.zip64)?;
        }
        let mut output = stage.create(filename)?;
        file.seek(SeekFrom::Start(local.start))
            .map_err(|_| invalid())?;
        let input = (&mut file).take(entry.compressed);
        let digest = match entry.method {
            zip::Method::Store => {
                let mut input = input;
                let digest = unpack(&mut input, &mut output, entry, job, done)?;
                if input.limit() != 0 {
                    return Err(invalid());
                }
                digest
            }
            zip::Method::Deflate => {
                let mut decoder = DeflateDecoder::new(input);
                let digest = unpack(&mut decoder, &mut output, entry, job, done)?;
                if decoder.total_in() != entry.compressed || decoder.total_out() != entry.size {
                    return Err(invalid());
                }
                digest
            }
        };
        disk::pe_x64(&mut output)?;
        output.sync_all().map_err(disk::io_error)?;
        files.insert(filename.into(), digest);
        done += entry.size;
    }
    Ok(files)
}

fn read_at(file: &mut File, offset: u64, length: usize) -> Result<Vec<u8>, TaskError> {
    file.seek(SeekFrom::Start(offset)).map_err(|_| invalid())?;
    let mut buf = vec![0; length];
    file.read_exact(&mut buf).map_err(|_| invalid())?;
    Ok(buf)
}

fn unpack(
    reader: &mut impl Read,
    output: &mut File,
    entry: &zip::Entry,
    job: &Job,
    offset: u64,
) -> Result<String, TaskError> {
    let mut crc = crc32fast::Hasher::new();
    let mut sha = Sha256::new();
    let mut bytes = vec![0u8; 64 * 1024];
    let mut count = 0u64;
    loop {
        job.check()?;
        let n = reader.read(&mut bytes).map_err(|_| invalid())?;
        if n == 0 {
            break;
        }
        count += n as u64;
        if count > entry.size {
            return Err(limit());
        }
        let chunk = &bytes[..n];
        crc.update(chunk);
        sha.update(chunk);
        output.write_all(chunk).map_err(disk::io_error)?;
        job.progress(offset + count);
    }
    if count != entry.size || crc.finalize() != entry.crc {
        return Err(invalid());
    }
    Ok(catalog::hex(&sha.finalize()))
}
