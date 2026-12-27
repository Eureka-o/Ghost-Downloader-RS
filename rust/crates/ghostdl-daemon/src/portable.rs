// SPDX-License-Identifier: GPL-3.0-only

#[path = "portable/files.rs"]
mod files;
#[path = "portable/snapshot.rs"]
mod snapshot;

use self::files::{NewProfile, SwitchLock, directory, read_json, replace_marker};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(test)]
#[allow(unused_imports)]
pub use self::files::{decode_path, encode_path};
pub use self::snapshot::{
    decode_config_paths, decode_draft_paths, decode_task_paths, encode_config_paths,
    encode_draft_paths, encode_task_paths,
};

const MARKER: &str = ".ghostdl-storage.json";
const OWNER: &str = ".ghostdl-profile.json";
const FORMAT: &str = "ghostdl-data-profile-v1";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DataMode {
    User,
    Portable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchRequest {
    /// Reopen the most recent profile in this mode. Create a portable profile on first use.
    Activate(DataMode),
    /// Copy a quiescent snapshot to a fresh profile in the other mode.
    Migrate(DataMode),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchProfile {
    pub mode: DataMode,
    pub data_dir: PathBuf,
    /// Stable when a profile is moved. The default user profile uses the original instance.
    pub instance_id: Option<String>,
}

#[derive(Debug)]
pub enum PortableError {
    Busy,
    StaleProfile,
    SameMode,
    UnsafePath,
    InvalidMarker,
    InvalidData,
    ProtectedRecords,
    Limit,
    Io(io::ErrorKind),
}

impl PortableError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Busy => "profile_busy",
            Self::StaleProfile => "profile_stale",
            Self::SameMode => "profile_same_mode",
            Self::UnsafePath => "profile_unsafe_path",
            Self::InvalidMarker => "profile_invalid_marker",
            Self::InvalidData => "profile_invalid_data",
            Self::ProtectedRecords => "profile_protected_records",
            Self::Limit => "profile_limit",
            Self::Io(_) => "profile_io",
        }
    }
}

impl fmt::Display for PortableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Busy => "请在下载与配置写入停止后切换存储模式",
            Self::StaleProfile => "数据存储模式已更改，请重启后再试",
            Self::SameMode => "请选择另一个存储模式作为迁移目标",
            Self::UnsafePath => "数据目录或路径不安全，原数据已保留",
            Self::InvalidMarker => "存储模式标记或档案无效，原数据已保留",
            Self::InvalidData => "数据档案格式无效，原数据已保留",
            Self::ProtectedRecords => "档案包含无法导出的受保护任务或草稿，原数据已保留",
            Self::Limit => "数据档案超过可迁移的大小或数量限制",
            Self::Io(_) => "数据存储操作失败，原数据已保留",
        })
    }
}

impl std::error::Error for PortableError {}

impl From<io::Error> for PortableError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    format: String,
    mode: DataMode,
    user: Option<String>,
    portable: Option<String>,
}

impl Default for Marker {
    fn default() -> Self {
        Self {
            format: FORMAT.into(),
            mode: DataMode::User,
            user: None,
            portable: None,
        }
    }
}

impl Marker {
    fn id(&self, mode: DataMode) -> Option<&str> {
        match mode {
            DataMode::User => self.user.as_deref(),
            DataMode::Portable => self.portable.as_deref(),
        }
    }

    fn set_id(&mut self, mode: DataMode, id: String) {
        match mode {
            DataMode::User => self.user = Some(id),
            DataMode::Portable => self.portable = Some(id),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProfileOwner {
    format: String,
    mode: DataMode,
    id: String,
}

struct Roots {
    exe_dir: PathBuf,
    user_dir: PathBuf,
}

impl Roots {
    fn new(exe: &Path, user_dir: &Path) -> Result<Self, PortableError> {
        let exe = std::path::absolute(exe)?;
        let exe_dir = exe.parent().ok_or(PortableError::UnsafePath)?.to_owned();
        directory(&exe_dir, false)?;
        Ok(Self {
            exe_dir,
            user_dir: std::path::absolute(user_dir)?,
        })
    }

    fn marker(&self) -> PathBuf {
        self.exe_dir.join(MARKER)
    }

    fn load_marker(&self) -> Result<Option<Marker>, PortableError> {
        let _guard = files::hold_directory(&self.exe_dir)?;
        let Some(marker) =
            read_json::<Marker>(&self.marker(), files::MARKER_LIMIT).map_err(marker_error)?
        else {
            return Ok(None);
        };
        if marker.format != FORMAT
            || marker.user.as_deref().is_some_and(|id| !valid_id(id))
            || marker.portable.as_deref().is_some_and(|id| !valid_id(id))
            || (marker.mode == DataMode::Portable && marker.portable.is_none())
        {
            return Err(PortableError::InvalidMarker);
        }
        Ok(Some(marker))
    }

    fn profile_dir(&self, mode: DataMode, id: &str) -> PathBuf {
        let base = match mode {
            DataMode::User => self.user_dir.clone(),
            DataMode::Portable => self.exe_dir.join("GhostDownloaderRS"),
        };
        base.join(format!(".ghostdl-profile-{id}"))
    }

    fn profile(&self, marker: &Marker, mode: DataMode) -> Result<LaunchProfile, PortableError> {
        let Some(id) = marker.id(mode) else {
            return if mode == DataMode::User {
                Ok(LaunchProfile {
                    mode,
                    data_dir: self.user_dir.clone(),
                    instance_id: None,
                })
            } else {
                Err(PortableError::InvalidMarker)
            };
        };
        let data_dir = self.profile_dir(mode, id);
        let _guard = files::hold_directory(&data_dir).map_err(marker_error)?;
        let owner: ProfileOwner = read_json(&data_dir.join(OWNER), files::MARKER_LIMIT)
            .map_err(marker_error)?
            .ok_or(PortableError::InvalidMarker)?;
        if owner.format != FORMAT || owner.mode != mode || owner.id != id {
            return Err(PortableError::InvalidMarker);
        }
        Ok(LaunchProfile {
            mode,
            data_dir,
            instance_id: Some(id.to_owned()),
        })
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 24
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn marker_error(error: PortableError) -> PortableError {
    match error {
        PortableError::InvalidData
        | PortableError::Limit
        | PortableError::Io(io::ErrorKind::NotFound) => PortableError::InvalidMarker,
        other => other,
    }
}

/// Read the activation marker before opening Storage. An absent marker is the original user mode.
pub fn resolve(exe: &Path, user_dir: &Path) -> Result<LaunchProfile, PortableError> {
    let roots = Roots::new(exe, user_dir)?;
    let marker = roots.load_marker()?.unwrap_or_default();
    roots.profile(&marker, marker.mode)
}

/// Freeze scheduling and all profile writes before calling this function. Keep them frozen until
/// restart on success. The marker lock serializes competing mode changes for this executable.
pub fn switch(
    exe: &Path,
    user_dir: &Path,
    current: &LaunchProfile,
    request: SwitchRequest,
    idle: bool,
) -> Result<LaunchProfile, PortableError> {
    if !idle {
        return Err(PortableError::Busy);
    }
    let roots = Roots::new(exe, user_dir)?;
    let _lock = SwitchLock::acquire(&roots.exe_dir)?;
    let previous = roots.load_marker()?;
    let mut marker = previous.clone().unwrap_or_default();
    if roots.profile(&marker, marker.mode)? != *current {
        return Err(PortableError::StaleProfile);
    }

    let (mode, migrate) = match request {
        SwitchRequest::Activate(mode) => (mode, false),
        SwitchRequest::Migrate(mode) if mode != marker.mode => (mode, true),
        SwitchRequest::Migrate(_) => return Err(PortableError::SameMode),
    };
    if !migrate && mode == marker.mode {
        return Ok(current.clone());
    }

    let mut pending = None;
    if migrate || (mode == DataMode::Portable && marker.portable.is_none()) {
        let base = if mode == DataMode::User {
            roots.user_dir.clone()
        } else {
            roots.exe_dir.join("GhostDownloaderRS")
        };
        files::ensure_profile_base(&base)?;
        let id = crate::win32::generate_url_safe_token(18);
        if !valid_id(&id) {
            return Err(PortableError::InvalidMarker);
        }
        let mut profile = NewProfile::create(roots.profile_dir(mode, &id))?;
        if migrate {
            snapshot::copy(&current.data_dir, mode, &mut profile)?;
        } else {
            snapshot::initialize(mode, &mut profile)?;
        }
        profile.write(
            Path::new(OWNER),
            &ProfileOwner {
                format: FORMAT.into(),
                mode,
                id: id.clone(),
            },
        )?;
        marker.set_id(mode, id);
        pending = Some(profile);
    }
    let next = roots.profile(&marker, mode)?;
    marker.mode = mode;
    if roots.load_marker()? != previous {
        return Err(PortableError::StaleProfile);
    }
    replace_marker(&roots.exe_dir, &roots.marker(), &marker, previous.is_some())?;
    if let Some(profile) = pending {
        profile.commit();
    }
    Ok(next)
}
