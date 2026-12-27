use super::{Part, backend, gateway, invalid_path, open_gateway, policy, process, site};
use crate::engine::commit_final_file_with_retry;
use ghostdl_core::config::ConflictPolicy;
use ghostdl_core::filename::sanitize_windows_filename;
use ghostdl_core::site::SubtitleSelection;
use ghostdl_core::task::{MediaOptions, TaskError};
use serde::Deserialize;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

enum Export {
    Tool {
        gateway: gateway::Gateway,
        map: String,
    },
    Text(String),
}

/// Export one subtitle to a destination chosen in the desktop app.
pub async fn export_subtitle(
    raw: &str,
    options: &MediaOptions,
    selection: SubtitleSelection,
    destination: &Path,
    cancel: CancellationToken,
) -> Result<(), TaskError> {
    let cancel = cancel.child_token();
    let _stop_on_drop = cancel.clone().drop_guard();
    let folder = destination
        .parent()
        .filter(|folder| process::no_reparse(folder))
        .ok_or_else(invalid_path)?;
    if !process::ordinary_local_path(destination) {
        return Err(invalid_path());
    }
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(invalid_path)?;
    if sanitize_windows_filename(name, "subtitle") != name {
        return Err(invalid_path());
    }
    if destination.exists() {
        return Err(policy::permanent("file_exists", "目标文件已存在"));
    }
    let (ext, format) = match destination
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("srt") => ("srt", "srt"),
        Some("vtt") => ("vtt", "webvtt"),
        _ => {
            return Err(policy::permanent(
                "media_subtitle_format",
                "字幕输出须采用 SRT 或 WebVTT",
            ));
        }
    };
    let request = if options.local_manifest {
        policy::Request::parse_local(raw, options)?
    } else {
        policy::Request::parse(raw, options)?
    };
    let export = match selection {
        SubtitleSelection::Stream { index } => {
            let gateway = open_gateway(&request, None, cancel.clone()).await?;
            let probe =
                backend::inspect(process::Tool::Ffprobe.path()?, &gateway, 0, cancel.clone())
                    .await?;
            if probe.is_live {
                return Err(policy::permanent(
                    "media_subtitle_live",
                    "直播结束后才能导出可用的字幕",
                ));
            }
            let track = probe
                .tracks
                .iter()
                .find(|track| track.index == index && track.codec_type == "subtitle")
                .ok_or_else(unavailable)?;
            if !matches!(
                track.codec_name.as_deref(),
                Some("subrip" | "ass" | "ssa" | "webvtt" | "mov_text")
            ) {
                return Err(unavailable());
            }
            gateway.clear_probe_errors();
            Export::Tool {
                gateway,
                map: format!("0:{index}"),
            }
        }
        SubtitleSelection::Page {
            language,
            automatic,
        } => {
            let (policy::Source::Remote(url), Some(page)) = (&request.source, request.page) else {
                return Err(unavailable());
            };
            let source =
                site::subtitle(url, page, &language, automatic, ext, cancel.clone()).await?;
            match source {
                site::CaptionSource::Text(url) => Export::Tool {
                    gateway: gateway::Gateway::open(vec![url], None, cancel.clone()).await?,
                    map: "0:s:0".into(),
                },
                site::CaptionSource::BilibiliJson(url) => {
                    let document = gateway::public_metadata(url, cancel.clone()).await?;
                    Export::Text(render_cues(document, &request, ext == "vtt")?)
                }
            }
        }
    };
    let path = folder.join(format!(".subtitle-{}.ghostdl.part", process::nonce()?));
    let mut part = Part::create(&path)?;
    match export {
        Export::Tool { gateway, map } => {
            let args = backend::subtitle_args(&request, &gateway, &map, format, &path);
            let result = process::execute(
                process::Tool::Ffmpeg.path()?,
                args,
                Some(gateway.proxy.clone()),
                false,
                Duration::from_secs(300),
                cancel.clone(),
            )
            .await;
            if let Some(error) = gateway.error() {
                return Err(error);
            }
            result?;
        }
        Export::Text(text) => {
            part.file
                .as_mut()
                .ok_or_else(invalid_path)?
                .write_all(text.as_bytes())
                .map_err(|_| invalid_path())?;
        }
    }
    if cancel.is_cancelled() {
        return Err(process::cancelled());
    }
    if part.length()? == 0 {
        return Err(unavailable());
    }
    let file = part.file.take().ok_or_else(invalid_path)?;
    file.sync_all().map_err(|_| invalid_path())?;
    drop(file);
    commit_final_file_with_retry(
        Some(path),
        folder.to_owned(),
        name.to_owned(),
        ConflictPolicy::Skip,
    )
    .await?;
    part.keep();
    Ok(())
}

fn unavailable() -> TaskError {
    policy::permanent("media_subtitle_unavailable", "没有可导出的文本字幕")
}

#[derive(Deserialize)]
struct CaptionDocument {
    body: Vec<Cue>,
}

#[derive(Deserialize)]
struct Cue {
    from: f64,
    to: f64,
    content: String,
}

pub(super) fn render_cues(
    document: serde_json::Value,
    request: &policy::Request,
    webvtt: bool,
) -> Result<String, TaskError> {
    let CaptionDocument { mut body } =
        serde_json::from_value(document).map_err(|_| unavailable())?;
    if body.len() > 16_384 {
        return Err(unavailable());
    }
    body.sort_by(|left, right| left.from.total_cmp(&right.from));
    let start = request.start as f64;
    let end = request
        .length
        .map_or(f64::INFINITY, |length| start + length as f64);
    let separator = if webvtt { '.' } else { ',' };
    let mut output = if webvtt {
        "WEBVTT\n\n".to_owned()
    } else {
        String::new()
    };
    let mut cue_number = 0;
    for cue in body {
        if !cue.from.is_finite()
            || !cue.to.is_finite()
            || cue.from < 0.0
            || cue.to <= cue.from
            || cue.to > 86_400.0
        {
            return Err(unavailable());
        }
        let from = ((cue.from.max(start) - start) * 1000.0).round() as u64;
        let to = ((cue.to.min(end) - start) * 1000.0).round() as u64;
        if to <= from {
            continue;
        }
        let text = cue
            .content
            .lines()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .map(|line| {
                line.chars()
                    .filter(|ch| !ch.is_control())
                    .collect::<String>()
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            })
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            continue;
        }
        cue_number += 1;
        if !webvtt {
            writeln!(output, "{cue_number}").map_err(|_| unavailable())?;
        }
        writeln!(
            output,
            "{} --> {}\n{text}\n",
            timestamp(from, separator),
            timestamp(to, separator)
        )
        .map_err(|_| unavailable())?;
        if output.len() > 2 * super::manifest::MAX_MANIFEST {
            return Err(unavailable());
        }
    }
    if cue_number == 0 {
        return Err(unavailable());
    }
    Ok(output)
}

fn timestamp(millis: u64, separator: char) -> String {
    let seconds = millis / 1000;
    format!(
        "{:02}:{:02}:{:02}{separator}{:03}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        millis % 1000
    )
}
