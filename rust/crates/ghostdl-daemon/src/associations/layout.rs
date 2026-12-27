// SPDX-License-Identifier: GPL-3.0-only

use super::{AssociationConfig, AssociationKind, AssociationStatus, conflict, error};
use ghostdl_core::task::TaskError;
use std::collections::BTreeMap;

pub(super) const INSTALLER: &str = r"Software\GhostDownloaderRS\Installer";
const ROOT: &str = r"Software\GhostDownloaderRS\Associations";
const CAP: &str = r"Software\GhostDownloaderRS\Associations\Capabilities";
const FILES: &str = r"Software\GhostDownloaderRS\Associations\Capabilities\FileAssociations";
const URLS: &str = r"Software\GhostDownloaderRS\Associations\Capabilities\URLAssociations";
const OPEN_WITH: &str = r"Software\Classes\.torrent\OpenWithProgids";
const REGISTERED: &str = r"Software\RegisteredApplications";
const FORMAT: &str = "GhostDownloaderRS associations v1";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Value {
    pub ty: u32,
    pub bytes: Vec<u8>,
}

impl Value {
    pub fn text(value: &str) -> Self {
        Self { ty: 1, bytes: value.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes).collect() }
    }

    pub fn dword(value: u32) -> Self {
        Self { ty: 4, bytes: value.to_le_bytes().to_vec() }
    }

    pub fn as_text(&self) -> Option<String> {
        if self.ty != 1 || self.bytes.len() % 2 != 0 { return None; }
        let mut words = self.bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect::<Vec<_>>();
        if words.pop() != Some(0) || words.contains(&0) { return None; }
        String::from_utf16(&words).ok()
    }

    fn as_dword(&self) -> Option<u32> {
        (self.ty == 4).then_some(())?;
        self.bytes.as_slice().try_into().ok().map(u32::from_le_bytes)
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Slot(pub String, pub String);

impl Slot {
    pub fn new(path: &str, name: &str) -> Self {
        Self(path.into(), name.into())
    }
}

pub(super) trait Registry {
    fn read(&self, slot: &Slot) -> Result<Option<Value>, TaskError>;
    fn shape(&self, path: &str) -> Result<Option<(u32, u32)>, TaskError>;
    fn change(&self, slot: &Slot, before: Option<&Value>, after: Option<&Value>) -> Result<(), TaskError>;
}

impl AssociationConfig {
    fn mask(self) -> u32 {
        u32::from(self.torrent) | (u32::from(self.magnet) << 1)
            | (u32::from(self.ed2k) << 2) | (u32::from(self.app_uri) << 3)
    }

    fn from_mask(mask: u32) -> Self {
        Self { torrent: mask & 1 != 0, magnet: mask & 2 != 0, ed2k: mask & 4 != 0, app_uri: mask & 8 != 0 }
    }
}

impl AssociationKind {
    const ALL: [Self; 4] = [Self::Torrent, Self::Magnet, Self::Ed2k, Self::AppUri];

    fn bit(self) -> u32 {
        match self { Self::Torrent => 1, Self::Magnet => 2, Self::Ed2k => 4, Self::AppUri => 8 }
    }

    pub(super) fn argument(self) -> &'static str {
        match self { Self::Torrent => "torrent", Self::Magnet => "magnet", Self::Ed2k => "ed2k", Self::AppUri => "app-uri" }
    }

    pub(super) fn from_argument(arg: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.argument() == arg)
    }

    fn details(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Torrent => ("GhostDownloaderRS.Assoc.Torrent", ".torrent", "Ghost Downloader RS BitTorrent file"),
            Self::Magnet => ("GhostDownloaderRS.Assoc.Magnet", "magnet", "Ghost Downloader RS magnet link"),
            Self::Ed2k => ("GhostDownloaderRS.Assoc.Ed2k", "ed2k", "Ghost Downloader RS eD2k link"),
            Self::AppUri => ("ghostdownloader", "ghostdownloader", "URL:Ghost Downloader RS"),
        }
    }

    fn program(self) -> String {
        format!(r"Software\Classes\{}", self.details().0)
    }

    fn namespace(self) -> Vec<String> {
        let program = self.program();
        ["", r"\DefaultIcon", r"\shell", r"\shell\open", r"\shell\open\command"]
            .into_iter().map(|suffix| format!("{program}{suffix}")).collect()
    }

    fn values(self, exe: &str) -> Vec<(Slot, Value)> {
        let (id, association, title) = self.details();
        let program = self.program();
        let command = format!("\"{exe}\" --open-associated {} \"%1\"", self.argument());
        let mut entries = vec![
            (Slot::new(&format!(r"{program}\shell\open\command"), ""), Value::text(&command)),
            (Slot::new(&program, ""), Value::text(title)),
            (Slot::new(&format!(r"{program}\DefaultIcon"), ""), Value::text(&format!("\"{exe}\",0"))),
        ];
        if self == Self::Torrent {
            entries.push((Slot::new(FILES, association), Value::text(id)));
            entries.push((Slot::new(OPEN_WITH, id), Value { ty: 0, bytes: Vec::new() }));
        } else {
            entries.push((Slot::new(&program, "URL Protocol"), Value::text("")));
            entries.push((Slot::new(URLS, association), Value::text(id)));
        }
        entries
    }
}

fn receipt(exe: &str, mask: u32) -> [(Slot, Value); 3] {
    [
        (Slot::new(ROOT, "Format"), Value::text(FORMAT)),
        (Slot::new(ROOT, "Executable"), Value::text(exe)),
        (Slot::new(ROOT, "Selection"), Value::dword(mask)),
    ]
}

fn shared(exe: &str) -> [(Slot, Value); 4] {
    [
        (Slot::new(CAP, "ApplicationName"), Value::text("Ghost Downloader RS")),
        (Slot::new(CAP, "ApplicationDescription"), Value::text("Ghost Downloader RS file and link associations")),
        (Slot::new(CAP, "ApplicationIcon"), Value::text(&format!("\"{exe}\",0"))),
        (Slot::new(REGISTERED, "GhostDownloaderRS"), Value::text(CAP)),
    ]
}

fn entries(exe: &str, mask: u32) -> Vec<(Slot, Value)> {
    if mask == 0 { return Vec::new(); }
    let mut result = Vec::new();
    for kind in AssociationKind::ALL {
        if mask & kind.bit() != 0 { result.extend(kind.values(exe)); }
    }
    result.extend(shared(exe));
    result.extend(receipt(exe, mask));
    result
}

fn recorded(reg: &impl Registry, exe: &str) -> Result<u32, TaskError> {
    let [format, owner, selected] = receipt(exe, 0);
    match (reg.read(&format.0)?, reg.read(&owner.0)?, reg.read(&selected.0)?) {
        (None, None, None) => Ok(0),
        (Some(found_format), Some(found_exe), Some(found_selection)) if found_format == format.1
            && found_exe == owner.1 => {
            found_selection.as_dword().filter(|mask| (1..=15).contains(mask)).ok_or_else(conflict)
        }
        _ => Err(conflict()),
    }
}

fn complete(reg: &impl Registry, entries: &[(Slot, Value)]) -> Result<bool, TaskError> {
    for (slot, value) in entries {
        if reg.read(slot)?.as_ref() != Some(value) { return Ok(false); }
    }
    Ok(true)
}

pub(super) fn status(reg: &impl Registry, exe: &str) -> Result<AssociationStatus, TaskError> {
    let mask = match recorded(reg, exe) {
        Ok(mask) => mask,
        Err(error) if error.code == "association_conflict" => return Ok(AssociationStatus {
            available: true, conflicted: true, ..AssociationStatus::default()
        }),
        Err(error) => return Err(error),
    };
    let mut detected = 0;
    let mut conflicted = false;
    if mask != 0 && complete(reg, &shared(exe))? {
        for kind in AssociationKind::ALL {
            if mask & kind.bit() != 0 && complete(reg, &kind.values(exe))? { detected |= kind.bit(); }
        }
        conflicted = detected != mask;
    } else if mask != 0 {
        conflicted = true;
    }
    Ok(AssociationStatus { available: true, registered: AssociationConfig::from_mask(detected), conflicted })
}

fn empty_namespace(reg: &impl Registry, paths: &[String]) -> Result<(), TaskError> {
    let shapes = paths.iter().map(|path| reg.shape(path)).collect::<Result<Vec<_>, _>>()?;
    for (path, shape) in paths.iter().zip(&shapes) {
        if let Some((values, children)) = shape {
            let expected_children = paths.iter().zip(&shapes).filter(|(child, shape)| {
                shape.is_some() && child.rsplit_once('\\').is_some_and(|(parent, _)| parent == path)
            }).count() as u32;
            if *values != 0 || *children != expected_children { return Err(conflict()); }
        }
    }
    Ok(())
}

pub(super) fn check_machine(reg: &impl Registry, config: AssociationConfig) -> Result<(), TaskError> {
    let mask = config.mask();
    if mask == 0 { return Ok(()); }
    if reg.read(&Slot::new(REGISTERED, "Ghost Downloader RS"))?.is_some() { return Err(conflict()); }
    for kind in AssociationKind::ALL {
        if mask & kind.bit() != 0 && reg.shape(&kind.program())?.is_some() { return Err(conflict()); }
    }
    Ok(())
}

pub(super) fn apply(reg: &impl Registry, exe: &str, config: AssociationConfig) -> Result<bool, TaskError> {
    let old_mask = recorded(reg, exe)?;
    let new_mask = config.mask();
    if old_mask == 0 && new_mask != 0 {
        empty_namespace(reg, &[ROOT.into(), CAP.into(), FILES.into(), URLS.into()])?;
    }
    for kind in AssociationKind::ALL {
        if old_mask & kind.bit() == 0 && new_mask & kind.bit() != 0 {
            empty_namespace(reg, &kind.namespace())?;
        }
    }

    let old = entries(exe, old_mask).into_iter().collect::<BTreeMap<_, _>>();
    let new = entries(exe, new_mask).into_iter().collect::<BTreeMap<_, _>>();
    for (slot, value) in &old {
        if reg.read(slot)?.as_ref() != Some(value) { return Err(conflict()); }
    }
    for slot in new.keys().filter(|slot| !old.contains_key(*slot)) {
        if reg.read(slot)?.is_some() { return Err(conflict()); }
    }
    if old_mask == new_mask { return Ok(false); }

    // Record both old and new kinds until the public values have been changed.
    // The uninstaller can still identify a published command after interruption.
    let union = old_mask | new_mask;
    let mut changes = Vec::new();
    if old_mask == 0 {
        changes.extend(receipt(exe, union).into_iter().map(|(slot, value)| (slot, None, Some(value))));
    } else if union != old_mask {
        changes.push((Slot::new(ROOT, "Selection"), Some(Value::dword(old_mask)), Some(Value::dword(union))));
    }
    changes.extend(entries(exe, old_mask).into_iter().rev()
        .filter(|(slot, _)| slot.0 != ROOT && !new.contains_key(slot))
        .map(|(slot, value)| (slot, Some(value), None)));
    changes.extend(entries(exe, new_mask).into_iter().filter_map(|(slot, value)| {
        let previous = old.get(&slot);
        (slot.0 != ROOT && previous != Some(&value)).then(|| (slot, previous.cloned(), Some(value)))
    }));
    if new_mask == 0 {
        changes.extend(receipt(exe, union).into_iter().rev().map(|(slot, value)| (slot, Some(value), None)));
    } else if new_mask != union {
        changes.push((Slot::new(ROOT, "Selection"), Some(Value::dword(union)), Some(Value::dword(new_mask))));
    }
    let mut undo = Vec::new();
    for (slot, before, after) in &changes {
        if let Err(failure) = reg.change(slot, before.as_ref(), after.as_ref()) {
            let mut rollback_failed = false;
            for (slot, before, after) in undo.into_iter().rev() {
                if reg.change(slot, after, before).is_err() { rollback_failed = true; }
            }
            return Err(if rollback_failed {
                error("association_rollback", "无法完整还原关联声明，已保留变化后的注册值")
            } else { failure });
        }
        undo.push((slot, before.as_ref(), after.as_ref()));
    }
    Ok(!undo.is_empty())
}
