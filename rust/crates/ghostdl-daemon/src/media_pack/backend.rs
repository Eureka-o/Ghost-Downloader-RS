use super::{gateway, manifest, policy, process};
use ghostdl_core::task::TaskError;
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const DEMUXERS: &str =
    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,mpegts,hls,dash,ism,aac,mp3,wav,ogg,flac,webvtt,srt";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct MediaTrack {
    #[serde(skip_deserializing)]
    pub input_index: usize,
    #[serde(default)]
    pub index: u32,
    #[serde(default)]
    pub codec_type: String,
    pub codec_name: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub language: Option<String>,
    #[serde(default, skip_serializing)]
    tags: TrackTags,
    #[serde(default, skip_serializing)]
    disposition: TrackDisposition,
    #[serde(skip_serializing)]
    codec_tag_string: Option<String>,
    #[serde(default, skip_serializing)]
    side_data_list: Vec<SideData>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct TrackTags {
    language: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct TrackDisposition {
    #[serde(default)]
    attached_pic: u8,
}

#[derive(Clone, Debug, Deserialize)]
struct SideData {
    side_data_type: String,
}

#[derive(Deserialize)]
struct ProbeDocument {
    #[serde(default)]
    streams: Vec<MediaTrack>,
    format: Option<DurationField>,
}

#[derive(Deserialize)]
struct DurationField {
    duration: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct MediaInspection {
    pub duration_millis: Option<u64>,
    pub is_live: bool,
    pub tracks: Vec<MediaTrack>,
}

fn args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

fn input(args: &mut Vec<OsString>, gateway: &gateway::Gateway, index: usize) {
    args.extend(self::args(&[
        "-protocol_whitelist",
        "http,tcp,httpproxy",
        "-format_whitelist",
        DEMUXERS,
        "-http_proxy",
        &gateway.proxy,
        "-rw_timeout",
        "20000000",
        "-i",
        &gateway.inputs[index],
    ]));
}

pub(super) async fn inspect(
    exe: PathBuf,
    gateway: &gateway::Gateway,
    index: usize,
    cancel: CancellationToken,
) -> Result<MediaInspection, TaskError> {
    let mut command = args(&[
        "-v",
        "error",
        "-analyzeduration",
        "3000000",
        "-probesize",
        "4194304",
        "-show_streams",
        "-show_format",
        "-of",
        "json",
        "-show_entries",
        "stream=index,codec_type,codec_name,width,height,codec_tag_string:stream_tags=language:stream_disposition=attached_pic:stream_side_data=side_data_type:format=duration",
    ]);
    input(&mut command, gateway, index);
    let output = process::execute(
        exe,
        command,
        Some(gateway.proxy.clone()),
        true,
        Duration::from_secs(45),
        cancel,
    )
    .await;
    if let Some(error) = gateway.policy_error() {
        return Err(error);
    }
    let output = output.map_err(|error| gateway.error().unwrap_or(error))?;
    let mut parsed: ProbeDocument = serde_json::from_slice(&output)
        .map_err(|_| policy::permanent("media_probe_invalid", "无法识别媒体轨道"))?;
    if parsed.streams.len() > 128 {
        return Err(policy::permanent(
            "media_no_tracks",
            "没有可用的音频或视频轨道",
        ));
    }
    for track in &mut parsed.streams {
        if track
            .codec_tag_string
            .as_deref()
            .is_some_and(|tag| matches!(tag, "encv" | "enca"))
            || track
                .side_data_list
                .iter()
                .any(|data| data.side_data_type.to_ascii_lowercase().contains("encrypt"))
        {
            return Err(manifest::protected());
        }
        track.input_index = index;
        track.language = track.tags.language.take().filter(|lang| {
            !lang.is_empty()
                && lang.len() <= 32
                && lang
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-')
        });
    }
    parsed.streams.retain(|track| {
        track.disposition.attached_pic == 0
            && matches!(track.codec_type.as_str(), "video" | "audio" | "subtitle")
    });
    if !parsed
        .streams
        .iter()
        .any(|track| matches!(track.codec_type.as_str(), "video" | "audio"))
    {
        return Err(policy::permanent(
            "media_no_tracks",
            "没有可用的音频或视频轨道",
        ));
    }
    let is_live = gateway.is_live(index);
    let duration_millis = parsed
        .format
        .filter(|_| !is_live)
        .and_then(|format| format.duration)
        .and_then(|duration| duration.parse::<f64>().ok())
        .filter(|duration| duration.is_finite() && *duration > 0.0 && *duration < 8_640_000.0)
        .map(|duration| (duration * 1000.0).round() as u64);
    Ok(MediaInspection {
        duration_millis,
        is_live,
        tracks: parsed.streams,
    })
}

pub(super) fn pick_height<T>(
    items: impl Iterator<Item = (u32, T)>,
    quality: policy::Quality,
) -> Option<T> {
    match quality {
        policy::Quality::Best => items
            .max_by_key(|(height, _)| *height)
            .map(|(_, value)| value),
        policy::Quality::Worst => items
            .min_by_key(|(height, _)| *height)
            .map(|(_, value)| value),
        policy::Quality::Height(cap) => items
            .filter(|(height, _)| *height <= cap)
            .max_by_key(|(height, _)| *height)
            .map(|(_, value)| value),
    }
}

pub(super) fn output_args(
    request: &policy::Request,
    gateway: &gateway::Gateway,
    primary: &MediaInspection,
    separate_audio: Option<&MediaInspection>,
    output: &Path,
) -> Result<Vec<OsString>, TaskError> {
    if primary.is_live || separate_audio.is_some_and(|audio| audio.is_live) {
        if request.live_secs.is_none() {
            return Err(policy::permanent(
                "media_live_duration_required",
                "直播清单需要明确指定录制时长",
            ));
        }
    } else if request.live_secs.is_some() {
        return Err(policy::permanent(
            "media_live_required",
            "当前地址没有可录制的直播清单",
        ));
    }
    if primary.duration_millis.is_some_and(|duration| {
        request.start != 0 && request.start.saturating_mul(1000) >= duration
    }) {
        return Err(policy::permanent(
            "media_invalid_clip",
            "裁剪起点超出媒体时长",
        ));
    }
    // The caller holds an exclusively created output file open until the child exits.
    let mut command = args(&[
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-y",
        "-xerror",
    ]);
    input(&mut command, gateway, 0);
    if separate_audio.is_some() {
        input(&mut command, gateway, 1);
    }
    if request.start != 0 {
        command.extend(args(&["-ss", &request.start.to_string()]));
    }
    if let Some(length) = request.live_secs.or(request.length) {
        command.extend(args(&["-t", &length.to_string()]));
    }
    let videos = primary
        .tracks
        .iter()
        .filter(|track| track.codec_type == "video");
    let selected = match request.video_track {
        Some(index) => Some(
            videos
                .clone()
                .find(|track| track.index == index)
                .ok_or_else(invalid_track)?,
        ),
        None => pick_height(
            videos.filter_map(|track| {
                if matches!(request.quality, policy::Quality::Height(_)) && track.height.is_none() {
                    return None;
                }
                Some((track.height.unwrap_or(0), track))
            }),
            request.quality,
        ),
    };
    let mut audio_tracks = separate_audio
        .unwrap_or(primary)
        .tracks
        .iter()
        .filter(|track| track.codec_type == "audio");
    let audio = match request.audio_track {
        Some(index) => Some(
            audio_tracks
                .find(|track| track.index == index)
                .ok_or_else(invalid_track)?,
        ),
        None => audio_tracks.next(),
    };
    if separate_audio.is_some() && audio.is_none() {
        return Err(policy::permanent(
            "media_no_audio",
            "指定的独立音轨没有可用音频",
        ));
    }
    let audio_only = matches!(request.container, policy::Container::M4a);
    if !audio_only {
        if let Some(track) = selected {
            command.extend(args(&["-map", &format!("0:{}", track.index)]));
        } else if primary
            .tracks
            .iter()
            .any(|track| track.codec_type == "video")
        {
            return Err(policy::permanent(
                "media_quality_unavailable",
                "指定画质没有可用视频轨道",
            ));
        }
    }
    if let Some(track) = audio {
        command.extend(args(&[
            "-map",
            &format!("{}:{}", u8::from(separate_audio.is_some()), track.index),
        ]));
    } else if audio_only {
        return Err(policy::permanent("media_no_audio", "没有可用的音轨"));
    }
    let subtitle_codec = if let Some(index) = request.subtitle_track {
        let track = primary
            .tracks
            .iter()
            .find(|track| track.codec_type == "subtitle" && track.index == index)
            .ok_or_else(invalid_track)?;
        let codec = match request.container {
            policy::Container::Mkv => match track.codec_name.as_deref() {
                Some(
                    "subrip" | "ass" | "ssa" | "webvtt" | "hdmv_pgs_subtitle" | "dvd_subtitle"
                    | "dvb_subtitle",
                ) => "copy",
                Some("mov_text") => "srt",
                _ => return Err(invalid_track()),
            },
            policy::Container::Mp4 => match track.codec_name.as_deref() {
                Some("subrip" | "ass" | "ssa" | "webvtt" | "mov_text") => "mov_text",
                _ => return Err(invalid_track()),
            },
            policy::Container::M4a => return Err(invalid_track()),
        };
        command.extend(args(&["-map", &format!("0:{index}")]));
        Some(codec)
    } else {
        None
    };
    if selected.is_none_or(|_| audio_only) && audio.is_none() {
        return Err(policy::permanent(
            "media_no_tracks",
            "没有可输出的音频或视频轨道",
        ));
    }
    command.extend(args(&["-map_metadata", "-1", "-map_chapters", "-1", "-dn"]));
    if request.start != 0 || request.length.is_some() {
        command.extend(args(&["-c:v", "mpeg4", "-q:v", "3", "-c:a", "aac"]));
    } else {
        command.extend(args(&["-c", "copy"]));
    }
    if let Some(codec) = subtitle_codec {
        command.extend(args(&["-c:s", codec]));
    }
    if separate_audio.is_some() && !audio_only {
        command.push(OsString::from("-shortest"));
    }
    command.extend(args(&["-f", request.container.muxer()]));
    command.push(OsStr::new(output).to_owned());
    Ok(command)
}

fn invalid_track() -> TaskError {
    policy::permanent(
        "media_invalid_track",
        "指定轨道不可用，或该字幕格式无法写入所选容器",
    )
}

pub(super) fn subtitle_args(
    request: &policy::Request,
    gateway: &gateway::Gateway,
    map: &str,
    format: &str,
    output: &Path,
) -> Vec<OsString> {
    let stdin = if request.live_secs.is_some() {
        "-stdin"
    } else {
        "-nostdin"
    };
    let mut command = args(&["-hide_banner", "-loglevel", "error", stdin, "-y", "-xerror"]);
    input(&mut command, gateway, 0);
    if request.start != 0 {
        command.extend(args(&["-ss", &request.start.to_string()]));
    }
    if let Some(length) = request.length {
        command.extend(args(&["-t", &length.to_string()]));
    }
    command.extend(args(&[
        "-map",
        map,
        "-vn",
        "-an",
        "-dn",
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
        "-c:s",
        format,
        "-f",
        format,
    ]));
    command.push(output.as_os_str().into());
    command
}
