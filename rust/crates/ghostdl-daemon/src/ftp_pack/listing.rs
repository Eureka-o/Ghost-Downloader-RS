use std::collections::HashSet;

use super::{FtpEntry, FtpError, FtpSource};

pub(super) fn parse(
    source: &FtpSource,
    data: &[u8],
    mlsd: bool,
) -> Result<Vec<FtpEntry>, FtpError> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut recognized = false;
    let mut nonempty = false;
    for row in data.split(|&b| b == b'\n') {
        let row = row.strip_suffix(b"\r").unwrap_or(row);
        if row.is_empty() {
            continue;
        }
        nonempty = true;
        let Ok(row) = std::str::from_utf8(row) else {
            continue;
        };
        let row = if mlsd {
            parse_mlsd(row)
        } else {
            parse_list(row)
        };
        let Some(row) = row else {
            continue;
        };
        recognized = true;
        let Some((name, size, directory)) = row else {
            continue;
        };
        let Some(child) = source.child(name, directory) else {
            continue;
        };
        if seen.insert(child.url.clone()) {
            entries.push(FtpEntry {
                source: child,
                size,
            });
            if entries.len() > 20_000 {
                return Err(FtpError::UnexpectedData);
            }
        }
    }
    if nonempty && !recognized {
        return Err(FtpError::UnexpectedData);
    }
    Ok(entries)
}

// Outer None is an unrecognized row, inner None is a recognized non-selectable entry.
type Row<'a> = Option<Option<(&'a str, Option<u64>, bool)>>;

fn parse_mlsd(row: &str) -> Row<'_> {
    let (facts, name) = row.split_once(' ')?;
    let mut kind = None;
    let mut size = None;
    for fact in facts.split_terminator(';') {
        let (key, value) = fact.split_once('=')?;
        if key.eq_ignore_ascii_case("type") {
            if kind.replace(value).is_some() {
                return Some(None);
            }
        } else if key.eq_ignore_ascii_case("unix.slink")
            || key.eq_ignore_ascii_case("unix.symlink")
            || (key.eq_ignore_ascii_case("unix.mode")
                && u32::from_str_radix(value, 8).is_ok_and(|mode| mode & 0o170000 == 0o120000))
        {
            return Some(None);
        } else if key.eq_ignore_ascii_case("size") {
            size = value.parse().ok();
        }
    }
    let kind = kind?;
    if kind.eq_ignore_ascii_case("file") {
        return Some(Some((name, size, false)));
    }
    if kind.eq_ignore_ascii_case("dir") {
        return Some(Some((name, None, true)));
    }
    Some(None)
}

fn parse_list(row: &str) -> Row<'_> {
    let (first, rest) = field(row)?;
    if first == "total" {
        return Some(None);
    }
    if first.len() >= 10
        && matches!(
            first.as_bytes()[0],
            b'-' | b'd' | b'l' | b'b' | b'c' | b'p' | b's'
        )
    {
        let directory = first.starts_with('d');
        if !directory && !first.starts_with('-') {
            return Some(None);
        }
        let (_, rest) = field(rest)?; // link count
        let (_, rest) = field(rest)?; // owner
        let (_, rest) = field(rest)?; // group
        let (size, rest) = field(rest)?;
        let (_, rest) = field(rest)?; // month
        let (_, rest) = field(rest)?; // day
        let (_, name) = field(rest)?; // time or year
        let size = size.parse().ok()?;
        return Some(Some((name, (!directory).then_some(size), directory)));
    }
    if first.bytes().filter(|&b| b == b'-' || b == b'/').count() != 2 {
        return None;
    }
    let (time, rest) = field(rest)?;
    if !time.contains(':') {
        return None;
    }
    let (size, name) = field(rest)?;
    if size.eq_ignore_ascii_case("<DIR>") {
        return Some(Some((name, None, true)));
    }
    Some(Some((name, Some(size.parse().ok()?), false)))
}

fn field(row: &str) -> Option<(&str, &str)> {
    let row = row.trim_start_matches([' ', '\t']);
    let end = row.find([' ', '\t'])?;
    Some((&row[..end], row[end..].trim_start_matches([' ', '\t'])))
}
