use ghostdl_core::task::{MediaOptions, TaskError};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use url::{Host, Url};

pub(super) const ROUTE: &str = "媒体";
pub(super) const MAX_CLIP_SECS: u64 = 86_400;
const MAX_LIVE_SECS: u64 = 14_400;

pub(super) fn permanent(code: &str, message: &str) -> TaskError {
    TaskError::permanent(code, message, None)
}

pub(super) fn transient(code: &str, message: &str) -> TaskError {
    TaskError::retryable(code, message, None)
}

fn invalid_url() -> TaskError {
    permanent("media_invalid_url", "仅支持无凭据的公开 HTTPS 媒体链接")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Page {
    Youtube,
    Bilibili,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Quality {
    Best,
    Worst,
    Height(u32),
}

#[derive(Clone, Copy)]
pub(super) enum Container {
    Mp4,
    Mkv,
    M4a,
}

impl Container {
    pub(super) fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
            Self::M4a => "m4a",
        }
    }

    pub(super) fn muxer(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "matroska",
            Self::M4a => "ipod",
        }
    }
}

pub(super) enum Source {
    Remote(Url),
    Local(PathBuf),
}

impl Source {
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Remote(url) => url.as_str(),
            Self::Local(path) => path.to_str().unwrap_or_default(),
        }
    }

    pub(super) fn filename(&self) -> Option<&str> {
        match self {
            Self::Remote(url) => url.path_segments().and_then(|mut parts| parts.next_back()),
            Self::Local(path) => path.file_name().and_then(|name| name.to_str()),
        }
    }
}

pub(super) struct Request {
    pub(super) source: Source,
    pub(super) audio: Option<Url>,
    pub(super) page: Option<Page>,
    pub(super) container: Container,
    pub(super) quality: Quality,
    pub(super) start: u64,
    pub(super) length: Option<u64>,
    pub(super) video_track: Option<u32>,
    pub(super) audio_track: Option<u32>,
    pub(super) subtitle_track: Option<u32>,
    pub(super) live_secs: Option<u64>,
    pub(super) site_video_format: Option<String>,
    pub(super) site_audio_format: Option<String>,
}

pub(super) fn qa_loopback(url: &Url) -> bool {
    cfg!(any(test, feature = "media-local-qa"))
        && url.scheme() == "http"
        && url.host() == Some(Host::Ipv4(Ipv4Addr::LOCALHOST))
        && url.port().is_some_and(|port| port >= 1024)
}

pub(super) fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !matches!(
                (a, b, c),
                (0 | 10 | 127 | 224..=255, _, _)
                    | (100, 64..=127, _)
                    | (169, 254, _)
                    | (172, 16..=31, _)
                    | (192, 0, 0 | 2)
                    | (192, 88, 99)
                    | (192, 168, _)
                    | (198, 18 | 19, _)
                    | (198, 51, 100)
                    | (203, 0, 113)
            )
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&a)
                && a != 0x2002
                && !(a == 0x2001 && (b < 0x200 || b == 0x0db8))
                && !(a == 0x3fff && b < 0x1000)
        }
    }
}

pub(super) fn url(raw: &str) -> Result<Url, TaskError> {
    if raw.is_empty()
        || raw.len() > 4096
        || raw.contains('\\')
        || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(invalid_url());
    }
    let parsed = Url::parse(raw).map_err(|_| invalid_url())?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || parsed.host().is_none()
        || (!qa_loopback(&parsed)
            && (parsed.scheme() != "https" || parsed.port_or_known_default() != Some(443)))
    {
        return Err(invalid_url());
    }
    let authority = raw
        .split_once("://")
        .map(|(_, tail)| tail.split(['/', '?', '#']).next());
    if authority.flatten().is_none_or(|part| part.contains('@')) {
        return Err(invalid_url());
    }
    match parsed.host() {
        Some(Host::Ipv4(ip)) if !qa_loopback(&parsed) && !public_ip(IpAddr::V4(ip)) => {
            return Err(invalid_url());
        }
        Some(Host::Ipv6(ip)) if !public_ip(IpAddr::V6(ip)) => return Err(invalid_url()),
        Some(Host::Domain(domain))
            if !domain.contains('.')
                || domain.ends_with('.')
                || domain.ends_with(".local")
                || domain.ends_with(".localhost")
                || domain.ends_with(".internal") =>
        {
            return Err(invalid_url());
        }
        _ => {}
    }
    // Public, bounded switches only. Unrecognized query values can be bearer credentials.
    if parsed.query_pairs().any(|(key, value)| {
        let plain = |max| {
            !value.is_empty()
                && value.len() <= max
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        };
        match key.as_ref() {
            "v" if matches!(
                parsed.host_str(),
                Some("youtube.com" | "www.youtube.com" | "m.youtube.com")
            ) =>
            {
                !plain(11)
            }
            "p" if matches!(parsed.host_str(), Some("bilibili.com" | "www.bilibili.com")) => {
                value.is_empty()
                    || value.len() > 5
                    || !value.bytes().all(|b| b.is_ascii_digit())
                    || value.parse::<u32>().is_ok_and(|part| part == 0)
            }
            "list"
                if matches!(
                    parsed.host_str(),
                    Some("youtube.com" | "www.youtube.com" | "m.youtube.com")
                ) && parsed.path() == "/playlist" =>
            {
                !plain(128)
            }
            "download" | "raw" => !matches!(value.as_ref(), "true" | "false" | "0" | "1"),
            "format" => !matches!(value.as_ref(), "hls" | "m3u8" | "dash" | "mpd"),
            "quality" => !matches!(value.as_ref(), "auto" | "low" | "medium" | "high"),
            _ => true,
        }
    }) {
        return Err(invalid_url());
    }
    Ok(parsed)
}

pub(super) fn page(url: &Url) -> Option<Page> {
    let mut pieces = url.path().trim_end_matches('/').split('/').skip(1);
    let first = pieces.next().unwrap_or("");
    let second = pieces.next();
    let bare_id = |id: &str| {
        id.len() == 11
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    };
    let query = url.query_pairs().collect::<Vec<_>>();
    match url.host_str()? {
        "youtube.com" | "www.youtube.com" | "m.youtube.com" => match (first, second, pieces.next())
        {
            ("watch", None, None)
                if query.len() == 1 && query[0].0 == "v" && bare_id(&query[0].1) =>
            {
                Some(Page::Youtube)
            }
            ("shorts" | "live", Some(id), None) if query.is_empty() && bare_id(id) => {
                Some(Page::Youtube)
            }
            _ => None,
        },
        "youtu.be" if second.is_none() && query.is_empty() && bare_id(first) => Some(Page::Youtube),
        "bilibili.com" | "www.bilibili.com"
            if first == "video"
                && pieces.next().is_none()
                && query.len() <= 1
                && query.iter().all(|(name, _)| name == "p") =>
        {
            let id = second?;
            (id.len() <= 20
                && (id.starts_with("BV") || id.starts_with("av"))
                && id.bytes().all(|b| b.is_ascii_alphanumeric()))
            .then_some(Page::Bilibili)
        }
        _ => None,
    }
}

pub(super) fn youtube_playlist(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("youtube.com" | "www.youtube.com" | "m.youtube.com")
    ) && url.path() == "/playlist"
        && url.query_pairs().count() == 1
        && url
            .query_pairs()
            .next()
            .is_some_and(|(name, id)| name == "list" && id.starts_with("PL") && id.len() >= 10)
}

pub(super) fn format_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

impl Request {
    pub(super) fn parse(raw: &str, options: &MediaOptions) -> Result<Self, TaskError> {
        if options.local_manifest {
            return Err(super::local::invalid_path());
        }
        let source = url(raw)?;
        if youtube_playlist(&source) {
            return Err(super::site::choose_episode());
        }
        let known_page = page(&source);
        let page = if options.page {
            Some(known_page.ok_or_else(|| {
                permanent(
                    "media_page_unsupported",
                    "仅支持公开的单条 YouTube 或哔哩哔哩视频页面",
                )
            })?)
        } else {
            known_page
        };
        let audio = options.audio_url.as_deref().map(url).transpose()?;
        if audio
            .as_ref()
            .is_some_and(|source| self::page(source).is_some())
            || (page.is_some() && audio.is_some())
        {
            return Err(permanent(
                "media_invalid_audio",
                "请为普通媒体任务提供独立音轨链接",
            ));
        }
        Self::with_source(Source::Remote(source), page, audio, options)
    }

    pub(super) fn parse_local(raw: &str, options: &MediaOptions) -> Result<Self, TaskError> {
        if !options.local_manifest
            || options.page
            || options.audio_url.is_some()
            || options.live_secs.is_some()
        {
            return Err(super::local::invalid_path());
        }
        let path = Path::new(raw);
        super::local::validate_path(path)?;
        Self::with_source(Source::Local(path.to_owned()), None, None, options)
    }

    fn with_source(
        source: Source,
        page: Option<Page>,
        audio: Option<Url>,
        options: &MediaOptions,
    ) -> Result<Self, TaskError> {
        let container = match options.format.as_str() {
            "" | "mp4" => Container::Mp4,
            "mkv" => Container::Mkv,
            "m4a" => Container::M4a,
            _ => {
                return Err(permanent(
                    "media_invalid_format",
                    "封装格式须为 MP4、MKV 或 M4A",
                ));
            }
        };
        if [
            options.site_video_format.as_deref(),
            options.site_audio_format.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|id| page.is_none() || !format_id(id))
            || (matches!(container, Container::M4a) && options.site_video_format.is_some())
        {
            return Err(permanent(
                "media_format_unavailable",
                "指定的站点格式不可用",
            ));
        }
        let quality = match options.quality.as_deref() {
            None | Some("" | "auto" | "best") => Quality::Best,
            Some("worst") => Quality::Worst,
            Some(value) => {
                let height = value.strip_suffix('p').unwrap_or(value).parse::<u32>().ok();
                Quality::Height(
                    height
                        .filter(|height| (144..=4320).contains(height))
                        .ok_or_else(|| {
                            permanent(
                                "media_invalid_quality",
                                "画质须为 best、worst 或 144p 至 4320p",
                            )
                        })?,
                )
            }
        };
        let start = options.start_secs.unwrap_or(0);
        let length = options
            .end_secs
            .map(|end| end.checked_sub(start).filter(|length| *length > 0));
        if start > MAX_CLIP_SECS
            || options.end_secs.is_some_and(|end| end > MAX_CLIP_SECS)
            || length == Some(None)
        {
            return Err(permanent(
                "media_invalid_clip",
                "裁剪结束时间须大于开始时间，且不超过 24 小时",
            ));
        }
        if options
            .live_secs
            .is_some_and(|seconds| !(1..=MAX_LIVE_SECS).contains(&seconds))
            || (options.live_secs.is_some()
                && (start != 0 || length.is_some() || audio.is_some() || page.is_some()))
        {
            return Err(permanent(
                "media_invalid_live",
                "直播限时录制须为 1 至 14400 秒，并使用单条直播清单地址",
            ));
        }
        if options.subtitle_track.is_some() && matches!(container, Container::M4a)
            || options.video_track.is_some() && matches!(container, Container::M4a)
        {
            return Err(permanent("media_invalid_track", "M4A 只支持音轨"));
        }
        Ok(Self {
            source,
            audio,
            page,
            container,
            quality,
            start,
            length: length.flatten(),
            video_track: options.video_track,
            audio_track: options.audio_track,
            subtitle_track: options.subtitle_track,
            live_secs: options.live_secs,
            site_video_format: options.site_video_format.clone(),
            site_audio_format: options.site_audio_format.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_public_links_without_routing_private_addresses() {
        for bad in [
            "file:///C:/test",
            "https://token@media.example.com/a.mp4",
            "https://@media.example.com/a.mp4",
            "https://10.0.0.1/a.mp4",
            "https://[::ffff:10.0.0.1]/a.mp4",
            "https://media.local/a.mp4",
            "https://media.example.com/a.mp4?signature=fixture",
            "https://media.example.com/master?format=hls&quality=opaque",
            "https://media.example.com/master?format=m3u8&token=fixture",
            "https://media.example.com/a.mp4#secret",
        ] {
            assert!(url(bad).is_err(), "{bad}");
        }
        assert!(url("https://media.example.com/a.mp4?download=1").is_ok());
        assert!(url("https://media.example.com/master?format=hls&quality=high").is_ok());
        assert!(qa_loopback(
            &url("http://127.0.0.1:8100/fixture.m3u8").unwrap()
        ));
        assert_eq!(
            page(&url("https://www.youtube.com/watch?v=aBcDEfgHIj0").unwrap()),
            Some(Page::Youtube)
        );
        assert_eq!(
            page(&url("https://www.bilibili.com/video/BV1xx411c7mD?p=2").unwrap()),
            Some(Page::Bilibili)
        );
    }
}
