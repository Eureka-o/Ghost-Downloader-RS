// SPDX-License-Identifier: GPL-3.0-only
//! Desktop media requests. Site transport URLs and tool errors stay in the daemon.

use super::*;
use crate::{media_pack, runtimes};
use ghostdl_core::site::{PageCatalog, SiteReply, SiteRequest};
use std::path::Component;

impl DaemonCoordinator {
    pub(super) fn site_request(
        &mut self,
        request: SiteRequest,
        reply: oneshot::Sender<(u64, IpcServerMsg)>,
    ) {
        if let SiteRequest::FinishLive {
            task_id,
            generation,
        } = request
        {
            let active = self.tasks.get(&task_id).is_some_and(|entry| {
                let record = &entry.record;
                record.generation == generation
                    && record.provider == ProviderKind::Media
                    && record.status == TaskStatus::Running
                    && record
                        .options
                        .media
                        .as_ref()
                        .is_some_and(|media| media.live_secs.is_some())
            });
            let result = if active && media_pack::finish_live_recording(&task_id, generation) {
                SiteReply::LiveFinishAccepted {
                    task_id,
                    generation,
                }
            } else {
                SiteReply::Failed {
                    code: "media_live_not_running".into(),
                    retryable: false,
                }
            };
            let _ = reply.send((self.cur_state_rev(), IpcServerMsg::Site(result)));
            return;
        }

        let tools = self.tools().clone();
        let revision = self.state_revision.clone();
        let cancel = self.shutdown_token.child_token();
        tokio::spawn(async move {
            let mut reply = reply;
            tokio::select! {
                biased;
                _ = reply.closed() => {},
                _ = cancel.cancelled() => {},
                result = load_site_request(request, &tools, cancel.clone()) => {
                    let message = match result {
                        Ok(value) => value,
                        Err(error) => SiteReply::Failed { code: error.code, retryable: error.retryable },
                    };
                    let _ = reply.send((revision.load(Ordering::Relaxed), IpcServerMsg::Site(message)));
                }
            }
        });
    }
}

async fn load_site_request(
    request: SiteRequest,
    tools: &crate::tool_manager::ToolManager,
    cancel: CancellationToken,
) -> Result<SiteReply, TaskError> {
    match request {
        SiteRequest::Inspect { url } => {
            let _verified=runtimes::for_media(tools,false,true).await?;
            let mut catalog = media_pack::inspect_page(&url).await?;
            canonical_episode_links(&mut catalog);
            Ok(SiteReply::Catalog { catalog })
        }
        SiteRequest::ExportSubtitle {
            url,
            options,
            selection,
            folder,
            filename,
        } => {
            let destination = subtitle_destination(&folder, &filename)?;
            let page=media_pack::needs_extractor(&url,&options)?;
            let _verified=runtimes::for_media(tools,true,page).await?;
            media_pack::export_subtitle(&url, &options, selection, &destination, cancel).await?;
            Ok(SiteReply::SubtitleSaved { filename })
        }
        SiteRequest::FinishLive { .. } => unreachable!("live stops are handled by the coordinator"),
    }
}

fn canonical_episode_links(catalog: &mut PageCatalog) {
    for episode in &mut catalog.episodes {
        let Ok(mut url) = url::Url::parse(&episode.url) else {
            continue;
        };
        if url.host_str() == Some("www.bilibili.com") && url.query().is_none() {
            // A bare collection entry can reopen the collection when probed. Pin its first part.
            url.query_pairs_mut().append_pair("p", "1");
            episode.url = url.into();
        }
    }
}

fn subtitle_destination(folder: &Path, filename: &str) -> Result<PathBuf, TaskError> {
    let file = Path::new(filename);
    let mut components = file.components();
    if !folder.is_absolute()
        || !matches!(components.next(), Some(Component::Normal(name)) if name == filename)
        || components.next().is_some()
        || sanitize_windows_filename(filename, "subtitle") != filename
    {
        return Err(TaskError::permanent(
            "media_subtitle_path",
            "字幕保存路径无效",
            None,
        ));
    }
    Ok(folder.join(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitle_destination_accepts_only_a_basename_under_the_folder() {
        let folder = std::env::temp_dir();
        assert_eq!(
            subtitle_destination(&folder, "Silent clip.en.vtt").unwrap(),
            folder.join("Silent clip.en.vtt")
        );
        for filename in [
            "",
            "..",
            "../outside.srt",
            "nested/inside.srt",
            "CON.srt",
            "clip.srt:stream",
        ] {
            assert!(
                subtitle_destination(&folder, filename).is_err(),
                "{filename}"
            );
        }
    }

    #[test]
    fn collection_entries_open_single_parts_without_losing_explicit_choices() {
        let urls = [
            "https://www.bilibili.com/video/BV1xx411c7mD",
            "https://www.bilibili.com/video/BV1xx411c7mD?p=3",
            "https://www.youtube.com/watch?v=aBcDEfgHIj0",
        ];
        let mut catalog = PageCatalog {
            title: None,
            duration_millis: None,
            episodes: urls
                .into_iter()
                .map(|url| ghostdl_core::site::PageEpisode {
                    url: url.into(),
                    title: None,
                    duration_millis: None,
                })
                .collect(),
            episodes_truncated: false,
            formats: Vec::new(),
            subtitles: Vec::new(),
        };
        canonical_episode_links(&mut catalog);
        assert_eq!(
            catalog.episodes[0].url,
            "https://www.bilibili.com/video/BV1xx411c7mD?p=1"
        );
        assert_eq!(catalog.episodes[1].url, urls[1]);
        assert_eq!(catalog.episodes[2].url, urls[2]);
    }
}
