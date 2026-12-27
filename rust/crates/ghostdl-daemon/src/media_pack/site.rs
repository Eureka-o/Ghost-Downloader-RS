use super::{backend, gateway, manifest, policy, process};
use ghostdl_core::site::{PageCatalog, PageEpisode, PageFormat, PageSubtitle};
use ghostdl_core::task::TaskError;
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::OsString;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_EPISODES: usize = 64;
const MAX_FORMATS: usize = 128;
const MAX_SUBTITLES: usize = 64;

struct Candidate {
    url: Url,
    format: PageFormat,
}

struct SubtitleCandidate {
    url: Url,
    ext: String,
    label: PageSubtitle,
}

pub(super) enum CaptionSource {
    Text(Url),
    BilibiliJson(Url),
}

pub(super) fn choose_episode() -> TaskError {
    policy::permanent("media_choose_episode", "请选择要下载的单集")
}

fn page_error() -> TaskError {
    policy::permanent(
        "media_page_unavailable",
        "页面没有可用的公开无保护媒体，或需要账号、签名或脚本运行时",
    )
}

fn missing_format() -> TaskError {
    policy::permanent(
        "media_format_unavailable",
        "指定的站点格式已不可用，请重新探测页面",
    )
}

pub(super) async fn catalog(
    raw: &str,
    cancel: CancellationToken,
) -> Result<PageCatalog, TaskError> {
    let url = policy::url(raw)?;
    if policy::youtube_playlist(&url) {
        let metadata = extract(&url, policy::Page::Youtube, true, cancel).await?;
        return episode_catalog(&metadata);
    }
    let site = policy::page(&url).ok_or_else(page_error)?;
    if site == policy::Page::Bilibili && url.query().is_none() {
        let metadata = bilibili_metadata(&url, cancel.clone()).await?;
        let catalog = bilibili_episodes(&metadata, &url)?;
        if catalog.episodes.len() > 1 || catalog.episodes_truncated {
            return Ok(catalog);
        }
    }
    let info = extract(&url, site, false, cancel).await?;
    let formats = formats(&info, site)?;
    Ok(PageCatalog {
        title: title(&info),
        duration_millis: duration(&info),
        episodes: Vec::new(),
        episodes_truncated: false,
        formats: formats
            .into_iter()
            .map(|candidate| candidate.format)
            .collect(),
        subtitles: subtitles(&info, site)
            .into_iter()
            .map(|candidate| candidate.label)
            .collect(),
    })
}

pub(super) async fn inputs(
    url: &Url,
    request: &policy::Request,
    site: policy::Page,
    cancel: CancellationToken,
) -> Result<(Url, Option<Url>), TaskError> {
    let info = extract(url, site, false, cancel).await?;
    let formats = formats(&info, site)?;
    select(
        &formats,
        request.quality,
        matches!(request.container, policy::Container::M4a),
        request.site_video_format.as_deref(),
        request.site_audio_format.as_deref(),
    )
}

pub(super) async fn subtitle(
    url: &Url,
    site: policy::Page,
    language: &str,
    automatic: bool,
    output_ext: &str,
    cancel: CancellationToken,
) -> Result<CaptionSource, TaskError> {
    if !valid_language(language) {
        return Err(policy::permanent(
            "media_subtitle_unavailable",
            "字幕语言无效",
        ));
    }
    let info = extract(url, site, false, cancel).await?;
    validate_item(&info)?;
    let candidates = subtitle_candidates(&info, site);
    candidates
        .into_iter()
        .filter(|item| item.label.language == language && item.label.automatic == automatic)
        .max_by_key(|item| item.ext == output_ext)
        .map(|item| {
            if item.ext == "json" {
                CaptionSource::BilibiliJson(item.url)
            } else {
                CaptionSource::Text(item.url)
            }
        })
        .ok_or_else(|| policy::permanent("media_subtitle_unavailable", "没有可用的公开文本字幕"))
}

async fn extract(
    url: &Url,
    site: policy::Page,
    playlist: bool,
    cancel: CancellationToken,
) -> Result<Value, TaskError> {
    let executable = process::Tool::YtDlp.path()?;
    let (proxy, tunnel) = gateway::page_proxy(site, cancel.clone()).await?;
    let extractor = match (site, playlist) {
        (policy::Page::Youtube, true) => "YoutubeTab",
        (policy::Page::Youtube, false) => "Youtube",
        (policy::Page::Bilibili, _) => "BiliBili",
    };
    let mut command = [
        "--ignore-config",
        "--no-plugin-dirs",
        "--no-cache-dir",
        "--no-cookies",
        "--no-cookies-from-browser",
        "--no-netrc",
        "--no-js-runtimes",
        "--no-remote-components",
        "--no-check-formats",
        "--skip-download",
        "--dump-single-json",
        "--no-warnings",
        "--retries",
        "0",
        "--socket-timeout",
        "12",
        "--use-extractors",
        extractor,
        "--proxy",
        &proxy,
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    if playlist {
        command.extend(
            ["--yes-playlist", "--flat-playlist", "--playlist-end"]
                .into_iter()
                .map(OsString::from),
        );
        command.push(OsString::from((MAX_EPISODES + 1).to_string()));
    } else {
        command.push(OsString::from("--no-playlist"));
    }
    command.extend([OsString::from("--"), OsString::from(url.as_str())]);
    let result = process::execute(
        executable,
        command,
        Some(proxy),
        true,
        Duration::from_secs(45),
        cancel,
    )
    .await;
    tunnel.abort();
    let bytes = result.map_err(|error| match error.code.as_str() {
        "media_cancelled" | "media_tool_timeout" | "media_tool_output_limit" => error,
        _ => page_error(),
    })?;
    serde_json::from_slice(&bytes).map_err(|_| page_error())
}

async fn bilibili_metadata(source: &Url, cancel: CancellationToken) -> Result<Value, TaskError> {
    let id = source
        .path()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .ok_or_else(page_error)?;
    let (field, value) = match id.strip_prefix("av") {
        Some(aid) if !aid.is_empty() && aid.bytes().all(|byte| byte.is_ascii_digit()) => {
            ("aid", aid)
        }
        None if id.starts_with("BV") => ("bvid", id),
        _ => return Err(page_error()),
    };
    let mut url =
        Url::parse("https://api.bilibili.com/x/web-interface/view").map_err(|_| page_error())?;
    url.query_pairs_mut().append_pair(field, value);
    let metadata = gateway::public_metadata(url, cancel).await?;
    if metadata.get("code").and_then(Value::as_i64) != Some(0) {
        return Err(page_error());
    }
    metadata.get("data").cloned().ok_or_else(page_error)
}

fn title(item: &Value) -> Option<String> {
    bounded_label(item.get("title").and_then(Value::as_str)?)
}

fn bounded_label(text: &str) -> Option<String> {
    let label = text
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(180)
        .collect::<String>();
    (!label.is_empty()).then_some(label)
}

fn duration(item: &Value) -> Option<u64> {
    let seconds = item.get("duration")?.as_f64()?;
    (seconds.is_finite() && (0.0..=8_640_000.0).contains(&seconds))
        .then(|| (seconds * 1000.0).round() as u64)
}

fn public(item: &Value) -> bool {
    item.get("availability").is_none_or(|state| {
        state.is_null()
            || state
                .as_str()
                .is_some_and(|state| matches!(state, "public" | "unlisted"))
    })
}

fn flagged(item: &Value) -> bool {
    item.get("has_drm")
        .is_some_and(|value| !value.is_null() && value != &Value::Bool(false))
}

fn validate_item(item: &Value) -> Result<(), TaskError> {
    if flagged(item) {
        return Err(manifest::protected());
    }
    if !public(item) {
        return Err(page_error());
    }
    if item.get("entries").is_some() {
        return Err(choose_episode());
    }
    if item.get("is_live").and_then(Value::as_bool) == Some(true)
        || item
            .get("live_status")
            .and_then(Value::as_str)
            .is_some_and(|state| matches!(state, "is_live" | "is_upcoming" | "post_live"))
    {
        return Err(policy::permanent(
            "media_page_live_unavailable",
            "请使用获准访问的公开直播清单地址",
        ));
    }
    Ok(())
}

fn episode_catalog(info: &Value) -> Result<PageCatalog, TaskError> {
    if flagged(info) || !public(info) {
        return Err(page_error());
    }
    let entries = info
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(page_error)?;
    let mut seen = HashSet::new();
    let episodes = entries
        .iter()
        .take(MAX_EPISODES)
        .filter_map(|entry| {
            if !public(entry) || flagged(entry) {
                return None;
            }
            let mut url = Url::parse("https://www.youtube.com/watch").ok()?;
            url.query_pairs_mut()
                .append_pair("v", entry.get("id")?.as_str()?);
            if policy::page(&url) != Some(policy::Page::Youtube) || !seen.insert(url.clone()) {
                return None;
            }
            Some(PageEpisode {
                url: url.into(),
                title: title(entry),
                duration_millis: duration(entry),
            })
        })
        .collect();
    episode_list(title(info), episodes, entries.len() > MAX_EPISODES)
}

fn bilibili_episodes(info: &Value, source: &Url) -> Result<PageCatalog, TaskError> {
    let mut episodes = Vec::new();
    let mut truncated = false;
    let mut seen = HashSet::new();
    let mut add = |id: &str, page: Option<u64>, title: Option<String>, duration_millis| {
        let Ok(mut url) = Url::parse("https://www.bilibili.com/video/") else {
            return;
        };
        let Ok(mut path) = url.path_segments_mut() else {
            return;
        };
        path.pop_if_empty().push(id);
        drop(path);
        if let Some(part) = page.filter(|&part| (1..=99_999).contains(&part)) {
            url.query_pairs_mut().append_pair("p", &part.to_string());
        }
        if policy::page(&url) != Some(policy::Page::Bilibili) || !seen.insert(url.clone()) {
            return;
        }
        if episodes.len() == MAX_EPISODES {
            truncated = true;
            return;
        }
        episodes.push(PageEpisode {
            url: url.into(),
            title,
            duration_millis,
        });
    };
    if let Some(sections) = info
        .pointer("/ugc_season/sections")
        .and_then(Value::as_array)
    {
        for entry in sections
            .iter()
            .filter_map(|section| section.get("episodes")?.as_array())
            .flatten()
        {
            let Some(id) = entry.get("bvid").and_then(Value::as_str) else {
                continue;
            };
            if public(entry) && !flagged(entry) {
                add(id, None, title(entry), entry.get("arc").and_then(duration));
            }
        }
    } else if let Some(parts) = info.get("pages").and_then(Value::as_array) {
        let id = source
            .path()
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .ok_or_else(page_error)?;
        for part in parts {
            let Some(index) = part
                .get("page")
                .and_then(Value::as_u64)
                .filter(|part| (1..=99_999).contains(part))
            else {
                continue;
            };
            let label = part
                .get("part")
                .and_then(Value::as_str)
                .and_then(bounded_label);
            add(id, Some(index), label, duration(part));
        }
    }
    episode_list(title(info), episodes, truncated)
}

fn episode_list(
    title: Option<String>,
    episodes: Vec<PageEpisode>,
    episodes_truncated: bool,
) -> Result<PageCatalog, TaskError> {
    if episodes.is_empty() {
        return Err(page_error());
    }
    Ok(PageCatalog {
        title,
        duration_millis: None,
        episodes,
        episodes_truncated,
        formats: Vec::new(),
        subtitles: Vec::new(),
    })
}

fn clean_headers(item: &Value) -> bool {
    item.get("http_headers").is_none_or(|headers| {
        headers.is_null()
            || headers.as_object().is_some_and(|headers| {
                headers.keys().all(|key| {
                    ["user-agent", "accept", "accept-language", "sec-fetch-mode"]
                        .iter()
                        .any(|allowed| key.eq_ignore_ascii_case(allowed))
                })
            })
    })
}

fn host_in(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn codec(value: &Value, field: &str) -> Option<String> {
    let value = value.get(field)?.as_str()?;
    (value != "none" && policy::format_id(value)).then(|| value.to_owned())
}

fn number(value: &Value, field: &str) -> Option<u32> {
    let number = value.get(field)?.as_f64()?;
    (number.is_finite() && (1.0..=100_000.0).contains(&number)).then(|| number.round() as u32)
}

fn formats(info: &Value, site: policy::Page) -> Result<Vec<Candidate>, TaskError> {
    validate_item(info)?;
    if !clean_headers(info) {
        return Err(page_error());
    }
    let formats = info
        .get("formats")
        .and_then(Value::as_array)
        .ok_or_else(page_error)?;
    let mut seen = HashSet::new();
    let usable = formats
        .iter()
        .filter_map(|item| {
            if flagged(item) || !clean_headers(item) {
                return None;
            }
            let url = policy::url(item.get("url")?.as_str()?).ok()?;
            let host = url.host_str()?;
            let cdn = match site {
                policy::Page::Youtube => host_in(host, "googlevideo.com"),
                policy::Page::Bilibili => {
                    host_in(host, "bilivideo.com") || host_in(host, "bilivideo.cn")
                }
            };
            if !cdn {
                return None;
            }
            let video_codec = codec(item, "vcodec");
            let audio_codec = codec(item, "acodec");
            let id = item.get("format_id")?.as_str()?;
            if !policy::format_id(id)
                || (video_codec.is_none() && audio_codec.is_none())
                || !seen.insert(id)
            {
                return None;
            }
            let language = item
                .get("language")
                .and_then(Value::as_str)
                .filter(|lang| valid_language(lang))
                .map(str::to_owned);
            Some(Candidate {
                url,
                format: PageFormat {
                    id: id.to_owned(),
                    container: codec(item, "ext"),
                    video_codec,
                    audio_codec,
                    width: number(item, "width"),
                    height: number(item, "height"),
                    audio_kbps: number(item, "abr"),
                    language,
                },
            })
        })
        .take(MAX_FORMATS)
        .collect::<Vec<_>>();
    if usable.is_empty() {
        if !formats.is_empty() && formats.iter().all(flagged) {
            return Err(manifest::protected());
        }
        return Err(page_error());
    }
    Ok(usable)
}

fn select(
    formats: &[Candidate],
    quality: policy::Quality,
    audio_only: bool,
    video_id: Option<&str>,
    audio_id: Option<&str>,
) -> Result<(Url, Option<Url>), TaskError> {
    let mut audio_formats = formats
        .iter()
        .filter(|item| item.format.audio_codec.is_some() && item.format.video_codec.is_none());
    let audio = match audio_id {
        Some(id) => Some(
            audio_formats
                .find(|item| item.format.id == id)
                .ok_or_else(missing_format)?,
        ),
        None => audio_formats.max_by_key(|item| item.format.audio_kbps),
    };
    if audio_only {
        let selected = audio
            .or_else(|| {
                formats
                    .iter()
                    .find(|item| item.format.audio_codec.is_some())
            })
            .ok_or_else(missing_format)?;
        return Ok((selected.url.clone(), None));
    }
    let mut video_formats = formats
        .iter()
        .filter(|item| item.format.video_codec.is_some());
    let video = match video_id {
        Some(id) => video_formats.find(|item| item.format.id == id),
        None => backend::pick_height(
            video_formats.filter_map(|item| {
                if item.format.height.is_none() && matches!(quality, policy::Quality::Height(_)) {
                    return None;
                }
                Some((item.format.height.unwrap_or(0), item))
            }),
            quality,
        ),
    }
    .ok_or_else(missing_format)?;
    let split = if video.format.audio_codec.is_none() || audio_id.is_some() {
        audio.map(|item| item.url.clone())
    } else {
        None
    };
    Ok((video.url.clone(), split))
}

fn valid_language(language: &str) -> bool {
    !language.is_empty()
        && language.len() <= 32
        && language
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn subtitle_candidates(info: &Value, site: policy::Page) -> Vec<SubtitleCandidate> {
    let mut candidates = Vec::new();
    if !clean_headers(info) {
        return candidates;
    }
    for (key, automatic) in [("subtitles", false), ("automatic_captions", true)] {
        let Some(languages) = info.get(key).and_then(Value::as_object) else {
            continue;
        };
        for (language, entries) in languages {
            if !valid_language(language) {
                continue;
            }
            let Some(entries) = entries.as_array() else {
                continue;
            };
            for item in entries {
                if flagged(item) || !clean_headers(item) {
                    continue;
                }
                let Some(ext @ ("srt" | "vtt" | "json")) = item.get("ext").and_then(Value::as_str)
                else {
                    continue;
                };
                let Some(url) = item
                    .get("url")
                    .and_then(Value::as_str)
                    .and_then(|raw| policy::url(raw).ok())
                else {
                    continue;
                };
                let Some(host) = url.host_str() else { continue };
                let allowed = match site {
                    policy::Page::Youtube => {
                        ext != "json"
                            && (host_in(host, "googlevideo.com")
                                || matches!(host, "youtube.com" | "www.youtube.com"))
                    }
                    policy::Page::Bilibili => {
                        host == "aisubtitle.hdslb.com"
                            || (ext != "json" && host_in(host, "bilivideo.com"))
                    }
                };
                if !allowed
                    || !url
                        .path()
                        .rsplit_once('.')
                        .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case(ext))
                {
                    continue;
                }
                candidates.push(SubtitleCandidate {
                    url,
                    ext: ext.into(),
                    label: PageSubtitle {
                        language: language.clone(),
                        automatic,
                    },
                });
                if candidates.len() == MAX_SUBTITLES {
                    return candidates;
                }
            }
        }
    }
    candidates
}

fn subtitles(info: &Value, site: policy::Page) -> Vec<SubtitleCandidate> {
    let mut languages = HashSet::new();
    subtitle_candidates(info, site)
        .into_iter()
        .filter(|item| languages.insert((item.label.language.clone(), item.label.automatic)))
        .collect()
}
