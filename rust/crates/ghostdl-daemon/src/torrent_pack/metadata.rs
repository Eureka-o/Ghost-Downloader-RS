use ghostdl_core::task::TaskError;
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf, Prefix};
use url::Url;

use super::error;

pub(super) const MAX_METADATA: usize = 4 * 1024 * 1024;
const MAX_FILES: usize = 2_048;
const MAX_TRACKERS: usize = 64;

pub(super) enum Source {
    Local(PathBuf),
    Remote(Url),
    Magnet {
        hash: [u8; 20],
        trackers: Vec<String>,
    },
}

impl Source {
    pub(super) fn parse(raw: &str) -> Result<Self, TaskError> {
        let raw = raw.trim();
        if raw.len() > 16_384 || raw.chars().any(char::is_control) {
            return Err(invalid());
        }
        if let Some(hash) = parse_hash(raw) {
            return Ok(Self::Magnet {
                hash,
                trackers: Vec::new(),
            });
        }
        if let Some(path) = local_torrent(Path::new(raw)) {
            return Ok(Self::Local(path));
        }
        let url = Url::parse(raw).map_err(|_| invalid())?;
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return Err(invalid());
        }
        match url.scheme() {
            "file" => {
                if url.host().is_some() || url.query().is_some() {
                    return Err(invalid());
                }
                let path = url.to_file_path().map_err(|_| invalid())?;
                local_torrent(&path).map(Self::Local).ok_or_else(invalid)
            }
            "http" | "https" if url.path().to_ascii_lowercase().ends_with(".torrent") => {
                Ok(Self::Remote(url))
            }
            "magnet" if url.path().is_empty() && url.host().is_none() => parse_magnet(&url),
            _ => Err(invalid()),
        }
    }
}

fn local_torrent(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || !path.extension()?.eq_ignore_ascii_case("torrent") {
        return None;
    }
    match path.components().next()? {
        Component::Prefix(prefix)
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
        {
            ()
        }
        _ => return None,
    }
    Some(path.to_owned())
}

fn parse_magnet(url: &Url) -> Result<Source, TaskError> {
    let mut hash = None;
    let mut trackers = Vec::new();
    for (key, value) in url.query_pairs() {
        if key.eq_ignore_ascii_case("xt") {
            let prefix = value.get(..9).unwrap_or("");
            if prefix.eq_ignore_ascii_case("urn:btih:") {
                let found = parse_hash(&value[9..]).ok_or_else(invalid)?;
                if hash.replace(found).is_some_and(|old| old != found) {
                    return Err(invalid());
                }
            }
        } else if key.eq_ignore_ascii_case("tr") {
            push_tracker(&mut trackers, &value)?;
        }
    }
    let hash = hash.ok_or_else(|| {
        error(
            "torrent_v1_required",
            "磁力链接需要 BitTorrent v1 的 BTIH",
            false,
        )
    })?;
    Ok(Source::Magnet { hash, trackers })
}

fn parse_hash(raw: &str) -> Option<[u8; 20]> {
    let mut output = [0; 20];
    match raw.len() {
        40 => {
            for (index, pair) in raw.as_bytes().chunks_exact(2).enumerate() {
                let hi = char::from(pair[0]).to_digit(16)?;
                let lo = char::from(pair[1]).to_digit(16)?;
                output[index] = ((hi << 4) | lo) as u8;
            }
        }
        32 => {
            let mut bits = 0;
            let mut pending = 0_u16;
            let mut index = 0;
            for byte in raw.bytes() {
                let slot = match byte.to_ascii_uppercase() {
                    byte @ b'A'..=b'Z' => byte - b'A',
                    byte @ b'2'..=b'7' => byte - b'2' + 26,
                    _ => return None,
                };
                pending = (pending << 5) | u16::from(slot);
                bits += 5;
                if bits >= 8 {
                    bits -= 8;
                    output[index] = (pending >> bits) as u8;
                    index += 1;
                }
            }
        }
        _ => return None,
    }
    Some(output)
}

pub(super) fn hex(hash: &[u8; 20]) -> String {
    format!("{hash:02x?}").replace([',', ' ', '[', ']'], "")
}

pub(super) fn magnet_url(hash: &[u8; 20], trackers: &[String]) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("xt", &format!("urn:btih:{}", hex(hash)));
    for tracker in trackers {
        query.append_pair("tr", tracker);
    }
    format!("magnet:?{}", query.finish())
}

pub(super) fn push_tracker(trackers: &mut Vec<String>, raw: &str) -> Result<(), TaskError> {
    let bad_tracker = || {
        error(
            "torrent_tracker",
            "仅支持有效的 HTTP、HTTPS 或 UDP Tracker 地址",
            false,
        )
    };
    if raw.len() > 2_048
        || raw.chars().any(char::is_whitespace)
        || raw.chars().any(char::is_control)
    {
        return Err(bad_tracker());
    }
    let url = Url::parse(raw).map_err(|_| bad_tracker())?;
    if !matches!(url.scheme(), "http" | "https" | "udp")
        || url.host().is_none()
        || (url.scheme() == "udp" && url.port().filter(|port| *port != 0).is_none())
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(bad_tracker());
    }
    if !trackers.iter().any(|tracker| tracker == url.as_str()) {
        if trackers.len() >= MAX_TRACKERS {
            return Err(error(
                "torrent_tracker_limit",
                "Tracker 数量超出限制",
                false,
            ));
        }
        trackers.push(url.into());
    }
    Ok(())
}

pub(super) struct FileSpec {
    pub path: Vec<String>,
    pub length: u64,
    pub padding: bool,
}

pub(super) struct Metainfo<'a> {
    pub hash: [u8; 20],
    pub name: String,
    pub files: Vec<FileSpec>,
    pub multi: bool,
    pub private: bool,
    trackers: Vec<Vec<String>>,
    info: &'a [u8],
}

impl<'a> Metainfo<'a> {
    pub(super) fn parse(bytes: &'a [u8]) -> Result<Self, TaskError> {
        if bytes.len() > MAX_METADATA {
            return Err(invalid());
        }
        let mut parser = Parser {
            bytes,
            offset: 0,
            nodes: 0,
        };
        let root = parser.node(0)?;
        if parser.offset != bytes.len() {
            return Err(invalid());
        }
        let info = root.get(b"info").ok_or_else(invalid)?;
        let raw_info = &bytes[info.start..info.end];
        let hash: [u8; 20] = Sha1::digest(raw_info).into();
        let name = component(preferred(info, b"name", b"name.utf-8")?.bytes()?)?;
        let private = match info.get(b"private").map(Node::integer).transpose()? {
            None | Some(0) => false,
            Some(1) => true,
            _ => return Err(invalid()),
        };
        let attrs = reject_link(info)?;
        let multi = info.get(b"files").is_some();
        let files = if let Some(list) = info.get(b"files") {
            if info.get(b"length").is_some() {
                return Err(invalid());
            }
            parse_files(list.list()?)?
        } else {
            vec![FileSpec {
                path: vec![name.clone()],
                length: required_int(info, b"length")?,
                padding: attrs.contains(&b'p'),
            }]
        };
        let sum = files
            .iter()
            .try_fold(0_u64, |sum, file| sum.checked_add(file.length))
            .ok_or_else(invalid)?;
        let piece_length = required_int(info, b"piece length")?;
        let pieces = info
            .get(b"pieces")
            .ok_or_else(|| {
                error(
                    "torrent_v1_required",
                    "此运行时需要包含 v1 分片散列的种子",
                    false,
                )
            })?
            .bytes()?;
        if !(1..=64 * 1024 * 1024).contains(&piece_length)
            || sum.div_ceil(piece_length).checked_mul(20) != Some(pieces.len() as u64)
        {
            return Err(invalid());
        }
        let trackers = parse_trackers(&root)?;
        Ok(Self {
            hash,
            name,
            files,
            multi,
            private,
            trackers,
            info: raw_info,
        })
    }

    /// Rebuild only the outer dictionary. The exact info bytes keep the info hash.
    pub(super) fn encoded(&self, extra: &[String]) -> Result<Vec<u8>, TaskError> {
        let mut tiers = self.trackers.clone();
        if self.private && tiers.is_empty() {
            return Err(error(
                "torrent_private_tracker",
                "私有种子缺少原始 Tracker",
                false,
            ));
        }
        if !self.private {
            let mut all: Vec<String> = tiers.iter().flatten().cloned().collect();
            for tracker in extra {
                let before = all.len();
                push_tracker(&mut all, tracker)?;
                if all.len() > before {
                    tiers.push(vec![all.last().ok_or_else(invalid)?.clone()]);
                }
            }
        }
        let mut output = vec![b'd'];
        if let Some(first) = tiers.first().and_then(|tier| tier.first()) {
            output.extend_from_slice(b"8:announce");
            encode_bytes(&mut output, first.as_bytes());
            output.extend_from_slice(b"13:announce-listl");
            for tier in tiers {
                output.push(b'l');
                for tracker in tier {
                    encode_bytes(&mut output, tracker.as_bytes());
                }
                output.push(b'e');
            }
            output.push(b'e');
        }
        output.extend_from_slice(b"4:info");
        output.extend_from_slice(self.info);
        output.push(b'e');
        if output.len() > MAX_METADATA {
            return Err(invalid());
        }
        Ok(output)
    }

    pub(super) fn selection(&self, files: &[u32]) -> Result<BTreeSet<usize>, TaskError> {
        let selected = if files.is_empty() {
            self.files
                .iter()
                .enumerate()
                .filter_map(|(index, file)| (!file.padding).then_some(index + 1))
                .collect()
        } else {
            files.iter().map(|&index| index as usize).collect()
        };
        let selected: BTreeSet<usize> = selected;
        if selected.is_empty()
            || selected.iter().any(|&index| {
                index == 0 || index > self.files.len() || self.files[index - 1].padding
            })
        {
            return Err(error("torrent_selection", "种子文件选择无效", false));
        }
        Ok(selected)
    }
}

fn required_int(node: &Node<'_>, key: &[u8]) -> Result<u64, TaskError> {
    node.get(key).ok_or_else(invalid)?.integer()
}

fn parse_files(list: &[Node<'_>]) -> Result<Vec<FileSpec>, TaskError> {
    if list.is_empty() || list.len() > MAX_FILES {
        return Err(invalid());
    }
    let mut files = Vec::with_capacity(list.len());
    let mut seen = BTreeMap::<String, (String, bool)>::new();
    for node in list {
        let attrs = reject_link(node)?;
        let parts = preferred(node, b"path", b"path.utf-8")?.list()?;
        if parts.is_empty() || parts.len() > 16 {
            return Err(invalid());
        }
        let mut path = Vec::with_capacity(parts.len());
        let mut full = String::new();
        for (index, part) in parts.iter().enumerate() {
            let part = component(part.bytes()?)?;
            if !full.is_empty() {
                full.push('/');
            }
            full.push_str(&part);
            let key = full.to_uppercase();
            let leaf = index + 1 == parts.len();
            if let Some((original, other_leaf)) = seen.get(&key) {
                if *other_leaf || leaf || original != &full {
                    return Err(unsafe_path());
                }
            } else {
                seen.insert(key, (full.clone(), leaf));
            }
            path.push(part);
        }
        if full.encode_utf16().count() > 230 {
            return Err(unsafe_path());
        }
        files.push(FileSpec {
            path,
            length: required_int(node, b"length")?,
            padding: attrs.contains(&b'p'),
        });
    }
    Ok(files)
}

fn reject_link<'a>(node: &Node<'a>) -> Result<&'a [u8], TaskError> {
    let attrs = node
        .get(b"attr")
        .map(Node::bytes)
        .transpose()?
        .unwrap_or(&[]);
    if node.get(b"symlink path").is_some() || attrs.contains(&b'l') {
        return Err(unsafe_path());
    }
    Ok(attrs)
}

fn preferred<'a, 'b>(
    node: &'b Node<'a>,
    key: &[u8],
    utf: &[u8],
) -> Result<&'b Node<'a>, TaskError> {
    let standard = node.get(key).ok_or_else(invalid)?;
    if let Some(alternate) = node.get(utf)
        && standard.value != alternate.value
    {
        return Err(unsafe_path());
    }
    Ok(standard)
}

pub(super) fn component(raw: &[u8]) -> Result<String, TaskError> {
    let value = std::str::from_utf8(raw).map_err(|_| unsafe_path())?;
    let base = value
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let reserved = matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"))
        .is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n));
    if value.is_empty()
        || value.ends_with([' ', '.'])
        || value.encode_utf16().count() > 128
        || reserved
        || value.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        || value.chars().any(char::is_control)
    {
        return Err(unsafe_path());
    }
    Ok(value.to_owned())
}

fn parse_trackers(root: &Node<'_>) -> Result<Vec<Vec<String>>, TaskError> {
    let mut tiers = Vec::new();
    let mut all = Vec::new();
    if let Some(list) = root.get(b"announce-list") {
        for tier in list.list()? {
            let mut group = Vec::new();
            for node in tier.list()? {
                let url = std::str::from_utf8(node.bytes()?).map_err(|_| invalid())?;
                let before = all.len();
                push_tracker(&mut all, url)?;
                if all.len() > before {
                    group.push(all.last().ok_or_else(invalid)?.clone());
                }
            }
            if !group.is_empty() {
                tiers.push(group);
            }
        }
    }
    if tiers.is_empty()
        && let Some(node) = root.get(b"announce")
    {
        let url = std::str::from_utf8(node.bytes()?).map_err(|_| invalid())?;
        if !url.is_empty() {
            push_tracker(&mut all, url)?;
            tiers.push(all);
        }
    }
    Ok(tiers)
}

fn encode_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(bytes.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(bytes);
}

struct Parser<'a> {
    bytes: &'a [u8],
    offset: usize,
    nodes: usize,
}

#[derive(PartialEq)]
enum Value<'a> {
    Integer(i64),
    Bytes(&'a [u8]),
    List(Vec<Node<'a>>),
    Dict(Vec<(&'a [u8], Node<'a>)>),
}

struct Node<'a> {
    value: Value<'a>,
    start: usize,
    end: usize,
}

impl PartialEq for Node<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<'a> Node<'a> {
    fn get(&self, key: &[u8]) -> Option<&Node<'a>> {
        let Value::Dict(entries) = &self.value else {
            return None;
        };
        entries
            .binary_search_by(|(name, _)| name.cmp(&key))
            .ok()
            .map(|index| &entries[index].1)
    }

    fn integer(&self) -> Result<u64, TaskError> {
        let Value::Integer(value) = self.value else {
            return Err(invalid());
        };
        value.try_into().map_err(|_| invalid())
    }

    fn bytes(&self) -> Result<&'a [u8], TaskError> {
        let Value::Bytes(bytes) = self.value else {
            return Err(invalid());
        };
        Ok(bytes)
    }

    fn list(&self) -> Result<&[Node<'a>], TaskError> {
        let Value::List(nodes) = &self.value else {
            return Err(invalid());
        };
        Ok(nodes)
    }
}

impl<'a> Parser<'a> {
    fn node(&mut self, depth: usize) -> Result<Node<'a>, TaskError> {
        self.nodes += 1;
        if depth > 20 || self.nodes > 80_000 {
            return Err(invalid());
        }
        let start = self.offset;
        let value = match self.peek()? {
            b'0'..=b'9' => Value::Bytes(self.string()?),
            b'i' => {
                self.offset += 1;
                let raw = self.until(b'e')?;
                let digits = raw.strip_prefix(b"-").unwrap_or(raw);
                if digits.is_empty()
                    || !digits.iter().all(u8::is_ascii_digit)
                    || (digits.starts_with(b"0") && (digits.len() > 1 || raw.starts_with(b"-")))
                {
                    return Err(invalid());
                }
                let number = std::str::from_utf8(raw)
                    .map_err(|_| invalid())?
                    .parse()
                    .map_err(|_| invalid())?;
                Value::Integer(number)
            }
            b'l' => {
                self.offset += 1;
                let mut items = Vec::new();
                while self.peek()? != b'e' {
                    items.push(self.node(depth + 1)?);
                }
                self.offset += 1;
                Value::List(items)
            }
            b'd' => {
                self.offset += 1;
                let mut entries = Vec::new();
                let mut previous = None;
                while self.peek()? != b'e' {
                    let key = self.string()?;
                    if previous.is_some_and(|previous: &[u8]| previous >= key) {
                        return Err(invalid());
                    }
                    previous = Some(key);
                    entries.push((key, self.node(depth + 1)?));
                }
                self.offset += 1;
                Value::Dict(entries)
            }
            _ => return Err(invalid()),
        };
        Ok(Node {
            value,
            start,
            end: self.offset,
        })
    }

    fn string(&mut self) -> Result<&'a [u8], TaskError> {
        let digits = self.until(b':')?;
        if digits.is_empty()
            || digits.len() > 8
            || !digits.iter().all(u8::is_ascii_digit)
            || (digits.len() > 1 && digits.starts_with(b"0"))
        {
            return Err(invalid());
        }
        let size: usize = std::str::from_utf8(digits)
            .map_err(|_| invalid())?
            .parse()
            .map_err(|_| invalid())?;
        let end = self.offset.checked_add(size).ok_or_else(invalid)?;
        let value = self.bytes.get(self.offset..end).ok_or_else(invalid)?;
        self.offset = end;
        Ok(value)
    }

    fn peek(&self) -> Result<u8, TaskError> {
        self.bytes.get(self.offset).copied().ok_or_else(invalid)
    }

    fn until(&mut self, delimiter: u8) -> Result<&'a [u8], TaskError> {
        let start = self.offset;
        let distance = self.bytes[start..]
            .iter()
            .position(|&byte| byte == delimiter)
            .ok_or_else(invalid)?;
        self.offset += distance + 1;
        Ok(&self.bytes[start..start + distance])
    }
}

fn invalid() -> TaskError {
    error(
        "torrent_metadata",
        "种子或磁力链接格式无效，或超出元数据限制",
        false,
    )
}

fn unsafe_path() -> TaskError {
    error("torrent_path", "种子包含不安全或冲突的文件路径", false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_checks_the_runtime_for_both_magnets_and_bare_hashes() {
        use crate::torrent_pack::needs_runtime_for_preview;
        let hex = "f".repeat(40);
        assert!(needs_runtime_for_preview(&hex));
        assert!(needs_runtime_for_preview(&"A".repeat(32)));
        assert!(needs_runtime_for_preview(&format!("magnet:?xt=urn:btih:{hex}")));
        assert!(!needs_runtime_for_preview("file:///C:/Downloads/test.torrent"));
        assert!(!needs_runtime_for_preview("https://example.org/test.torrent"));
    }

    #[test]
    fn selection_preserves_indices_around_padding() {
        let bytes = b"d4:infod5:filesl\
            d6:lengthi1e4:pathl5:a.binee\
            d4:attr1:p6:lengthi2e4:pathl4:.padee\
            d6:lengthi3e4:pathl5:b.bineee\
            4:name4:root12:piece lengthi8e6:pieces20:00000000000000000000ee";
        let mut info = Metainfo::parse(bytes).unwrap();

        assert_eq!(info.selection(&[]).unwrap(), BTreeSet::from([1, 3]));
        assert_eq!(info.selection(&[1, 3]).unwrap(), BTreeSet::from([1, 3]));
        assert_eq!(info.selection(&[3]).unwrap(), BTreeSet::from([3]));
        assert!(info.selection(&[1, 2]).is_err());

        info.files.retain(|file| file.padding);
        assert!(info.selection(&[]).is_err());
    }
}
