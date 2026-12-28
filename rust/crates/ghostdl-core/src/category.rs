// SPDX-License-Identifier: GPL-3.0-only
// Preset IDs and extension groups follow Ghost Downloader 4.7.1, app/services/category_service.py.
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Category {
    pub category_id: String,
    pub name: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub extensions: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Categories {
    /// Grouping is always available. Moving new files into folders is optional.
    pub enabled: bool,
    pub rules: Vec<Category>,
}

impl Category {
    /// Only preset names are translated. Custom text is always preserved.
    pub fn display_name(&self) -> &str {
        match (self.category_id.as_str(),self.name.as_str()) {
            ("cat_video","视频")=>crate::language::ui("视频"),
            ("cat_audio","音频")=>crate::language::ui("音频"),
            ("cat_image","图片")=>crate::language::ui("图片"),
            ("cat_subtitle","字幕")=>crate::language::ui("字幕"),
            ("cat_document","文档")=>crate::language::ui("文档"),
            ("cat_archive","压缩包")=>crate::language::ui("压缩包"),
            ("cat_program","程序")=>crate::language::ui("程序"),
            ("cat_other","其他")=>crate::language::ui("其他"),
            _=>&self.name,
        }
    }
}

impl Default for Categories {
    fn default() -> Self {
        const GROUPS: &[(&str,&str,&str,&str,&str)] = &[
            ("video","视频","VIDEO","Video","mp4 mkv avi mov wmv flv webm m4v rmvb rm mpg mpeg mpe mpa 3gp ts m2ts ogv asf qt"),
            ("audio","音频","MUSIC","Audio","mp3 flac wav aac ogg m4a wma ape opus mid ra aif"),
            ("image","图片","PHOTO","Images","jpg jpeg png gif bmp webp avif svg tif tiff ico heic heif"),
            ("subtitle","字幕","CHAT","Subtitles","srt ass ssa sub sup idx vtt lrc smi psb"),
            ("document","文档","DOCUMENT","Documents","pdf doc docx xls xlsx ppt pptx txt epub mobi azw3 rtf odt ods odp md csv nfo chm"),
            ("archive","压缩包","ZIP_FOLDER","Archives","zip rar 7z tar gz gzip bz2 xz tgz tbz2 zst ace arj cab lzh sea sit sitx z 001 tar.gz tar.bz2 tar.xz tar.zst"),
            ("program","程序","APPLICATION","Programs","exe msi msu msp apk apks apkm dmg pkg deb rpm appimage iso img esd wim bin jar bat sh com"),
            ("other","其他","HELP","",""),
        ];
        let rules=GROUPS.iter().map(|&(id,name,icon,folder,exts)| Category {
            category_id:format!("cat_{id}"), name:name.into(), icon:icon.into(),
            folder:(!folder.is_empty()).then(||format!("{{default}}/{folder}")),
            extensions:exts.split_whitespace().map(String::from).collect()
        }).collect();
        Self { enabled:false,rules }
    }
}

impl Category {
    pub fn directory(&self, root: &Path) -> Option<PathBuf> {
        let raw = self.folder.as_deref()?.trim();
        if raw.is_empty() || raw.contains('\0') { return None; }
        let relative = raw.strip_prefix("{default}/").or_else(||raw.strip_prefix("{default}\\"));
        let path=Path::new(relative.unwrap_or(raw));
        if path.components().any(|part| matches!(part,Component::ParentDir)) {return None;}
        if path.is_absolute() {
            if relative.is_some() || raw.starts_with(r"\\.\") || raw.starts_with(r"\\?\") {return None;}
            return Some(path.to_owned())
        }
        if path.components().any(|part| !matches!(part,Component::Normal(_))) || raw.contains(':') {return None;}
        Some(root.join(path))
    }
}

impl Categories {
    pub fn validate(&mut self) -> Result<(), &'static str> {
        if self.rules.len() > 128 {return Err("最多创建 128 个分类");}
        let mut ids=std::collections::HashSet::new();
        for rule in &mut self.rules {
            rule.name=rule.name.trim().into();
            if rule.name.is_empty() || rule.name.chars().count()>40 || rule.name.chars().any(char::is_control) {
                return Err("分类名称须为 1 到 40 个字符");
            }
            if rule.category_id.is_empty() ||rule.category_id.len()>100 || !ids.insert(rule.category_id.clone()) {
                return Err("分类标识为空或重复");
            }
            if rule.folder.as_deref().is_some_and(|s|!s.trim().is_empty()) && rule.directory(Path::new(".")).is_none(){
                return Err("请选择完整目录或填写下载目录中的子文件夹");
            }
            if rule.extensions.len()>256 {return Err("每个分类最多设置 256 个扩展名");}
            let mut used=std::collections::HashSet::new();
            for suffix in &mut rule.extensions {
                *suffix=suffix.trim().trim_start_matches('.').to_lowercase();
                if suffix.len()>48 || suffix.chars().any(|c|c.is_control() || c.is_whitespace() || r#"<>:"/\|?*"#.contains(c)) {
                    return Err("扩展名含有不允许的字符，或长度超过 48 字节");
                }
            }
            rule.extensions.retain(|s| !s.is_empty() && used.insert(s.clone()));
        }
        Ok(())
    }

    pub fn match_extension(&self, filename:&str)->Option<&Category> {
        let name=filename.trim_start_matches('.').to_lowercase();
        // Prefer compound suffixes such as tar.gz. For ties the first rule wins.
        for (i,_) in name.match_indices('.').rev().take(3).collect::<Vec<_>>().into_iter().rev() {
            if let Some(c)=self.rules.iter().find(|c| c.extensions.iter().any(|ext|ext==&name[i+1..])) {return Some(c);}
        }
        None
    }

    pub fn classify(&self, filename:&str)->Option<&Category> {
        self.match_extension(filename)
            .or_else(|| self.rules.iter().find(|c| c.category_id=="cat_other"))
    }

    pub fn output(&self,root:&Path,filename:&str)->PathBuf {
        if self.enabled && let Some(path)=self.classify(filename).and_then(|c|c.directory(root)){
            return path
        }
        root.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routing_is_opt_in_and_compound_suffix_takes_priority(){
        let mut c=Categories::default();
        let root=Path::new("root");
        assert_eq!(c.output(root,"Report.Pdf"),root);
        c.enabled=true;
        assert_eq!(c.output(root,"Report.Pdf"),root.join("Documents"));
        c.rules[0].extensions.push("gz".into());
        assert_eq!(c.output(root,"a.1.taR.GZ"),root.join("Archives"));
        assert_eq!(c.match_extension("a.1.taR.GZ").map(|v|v.category_id.as_str()),Some("cat_archive"));
        assert!(c.match_extension(".env").is_none());
        assert!(c.match_extension("unknown").is_none());
        assert_eq!(c.output(root,".env"),root);
        assert_eq!(c.output(root,"unknown"),root);
        c.rules[0].extensions.push(".GZ".into());
        c.validate().unwrap();
        assert_eq!(c.rules[0].extensions.iter().filter(|v|*v=="gz").count(),1);
    }
    #[test]
    fn invalid_destination_cannot_escape_relative_base() {
        let mut c=Categories::default();
        for dir in ["{default}/../file","../elsewhere","{default}//not-under-root","{default}/C:/temp"] {
            c.rules[0].folder=Some(dir.into());
            assert!(c.validate().is_err(),"{dir}");
        }
    }
}
