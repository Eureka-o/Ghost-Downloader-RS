// SPDX-License-Identifier: GPL-3.0-only

//! Translates known UI messages. Callers must supply messages from trusted application code.
//! Interpolated values are opaque and are copied without further translation.

use std::borrow::Cow;

pub(super) fn message(text: &str, chinese: bool) -> Cow<'_, str> {
    if let Some(translated) = exact(text, chinese) {
        return Cow::Borrowed(translated);
    }
    dynamic(text, chinese).map_or(Cow::Borrowed(text), Cow::Owned)
}

// Keep each pair in one place and compile both directions to exact match lookups.
// Aliases are older message spellings that also normalize to the current brand.
macro_rules! messages {
    ($($zh:literal => $en:literal $([$($alias:literal),+])?,)*) => {
        fn exact(text: &str, chinese: bool) -> Option<&'static str> {
            Some(if chinese {
                match text {
                    $($en $($( | $alias )+)? => $zh,)*
                    _ => return None,
                }
            } else {
                match text {
                    $($zh $($( | $alias )+)? => $en,)*
                    _ => return None,
                }
            })
        }
    };
}

messages! {

    // Browser bridge
    "浏览器协议版本不匹配" => "Browser protocol version mismatch",
    "浏览器握手消息无效" => "Invalid browser handshake message",
    "浏览器消息帧无效" => "Invalid browser message frame",
    "系统限制了后台启动，请先打开 Ghost Downloader RS 后重试" => "Windows blocked background startup. Open Ghost Downloader RS and try again.",
    "无法连接 Ghost Downloader RS，请先打开 Ghost Downloader RS 后重试" => "Could not connect to Ghost Downloader RS. Open Ghost Downloader RS and try again.",

    // Core validation
    "最多创建 128 个分类" => "You can create up to 128 categories.",
    "分类名称须为 1 到 40 个字符" => "Category names must contain 1 to 40 characters.",
    "分类标识为空或重复" => "The category ID is empty or already in use.",
    "请选择完整目录或填写下载目录中的子文件夹" => "Choose a full path or enter a subfolder of the downloads folder.",
    "每个分类最多设置 256 个扩展名" => "Each category can have up to 256 extensions.",
    "扩展名含有不允许的字符，或长度超过 48 字节" => "An extension contains invalid characters or exceeds 48 bytes.",
    "展开后超过 1000 个链接或文本过长，请缩小范围。" => "The template expands to more than 1,000 links or the text is too long. Narrow the range.",
    "列表中请至少填写一项。" => "Enter at least one item in the list.",
    "请先填写链接模板。" => "Enter a link template first.",

    // Completion confirmation and native menus
    "允许执行" => "Allow action",
    "取消计划" => "Cancel plan",
    "注销 Windows" => "Sign out of Windows",
    "关闭计算机" => "Shut down Windows",
    "重启 Windows" => "Restart Windows",
    "使 Windows 进入睡眠" => "Put Windows to sleep",
    "打开 Ghost Downloader RS" => "Open Ghost Downloader RS",
    "退出 Ghost Downloader RS" => "Quit Ghost Downloader RS" ["Exit Ghost Downloader RS"],

    // Browser protocol and collections
    "无法创建下载任务" => "Could not create the download task.",
    "无法执行任务操作" => "Could not perform the task action.",
    "浏览器请求无法完成" => "Could not complete the browser request.",
    "配对令牌已重置，请重新连接" => "The pairing token was reset. Reconnect to continue.",
    "所有候选端口均不可用" => "None of the candidate ports are available.",
    "仅支持 JSON 文本消息" => "Only JSON text messages are supported.",
    "消息体积超过限制" => "The message exceeds the size limit.",
    "请先完成握手认证" => "Complete the handshake before sending requests.",
    "缺少 requestId" => "Missing requestId",
    "协议版本不匹配" => "Protocol version mismatch",
    "配对令牌无效" => "Invalid pairing token",
    "缺少 taskId" => "Missing taskId",
    "不支持的任务操作" => "Unsupported task action",
    "此链接不支持展开下载集合" => "This link cannot be expanded into a download collection.",
    "集合服务返回了无效的元数据" => "The collection service returned invalid metadata.",
    "集合超过展开上限，请选择更小的目录或单个发行版本" => "The collection is too large. Choose a smaller folder or a single release.",
    "展开集合超时" => "Timed out while expanding the collection.",
    "集合包含无效的文件路径或相互冲突的文件名" => "The collection contains invalid paths or conflicting file names.",
    "此集合没有可下载的文件" => "This collection has no downloadable files.",
    "无法连接集合元数据服务" => "Could not reach the collection metadata service.",
    "集合元数据服务重定向了请求" => "The collection metadata service redirected the request.",
    "集合元数据接收中断" => "The collection metadata transfer was interrupted.",
    "集合不可访问，请检查该集合的访问权限" => "This collection is unavailable. Check your access permissions.",
    "找不到集合、版本或目录" => "The collection, release, or folder could not be found.",
    "集合元数据服务暂不可用" => "The collection metadata service is temporarily unavailable.",
    "集合元数据请求失败" => "The collection metadata request failed.",
    "Hugging Face 令牌格式无效" => "The Hugging Face token format is invalid.",

    // Download coordination
    "浏览器连接已停止，请重启 Ghost Downloader RS" => "The browser connection has stopped. Restart Ghost Downloader RS.",
    "清理临时文件时发生错误。" => "An error occurred while cleaning up temporary files.",
    "正在更新任务，请稍候。" => "Updating the task. Please wait.",
    "任务不存在" => "Task not found",
    "任务已完成" => "The task has already finished downloading.",
    "任务已结束" => "The task has ended.",
    "此类型需要在下载完成后手动打开。" => "Open this file type manually after the download finishes.",
    "任务尚未完成" => "The task has not finished.",
    "暂时无法获取稳定版本信息，请稍后再试" => "Stable release information is temporarily unavailable. Try again later.",
    "分类已更改，请重新选择。" => "The category changed. Select it again.",
    "已有同名文件，请更改名称或选择自动改名。" => "A file with this name already exists. Change the name or choose automatic renaming.",
    "目标目录已存在同名文件，请确认保存名称" => "The destination folder contains a file with the same name. Check the file name.",
    "草稿不存在或已处理" => "The draft no longer exists or has already been handled.",
    "种子任务不支持自定义请求头。" => "Torrent tasks do not support custom request headers.",
    "配对请求已失效或不存在" => "The pairing request expired or no longer exists.",
    "配对成功" => "Pairing succeeded.",
    "已拒绝配对请求" => "The pairing request was declined.",
    "配对请求已超时" => "The pairing request timed out.",
    "配置已被更新，请刷新后重试" => "The configuration changed. Refresh and try again.",
    "已有配对请求待处理" => "A pairing request is already pending.",
    "已被新的配对请求替换" => "A newer pairing request replaced this one.",
    "浏览器连接已关闭" => "The browser connection closed.",
    "暂不支持多资源合并下载 (resource_merge)" => "Multi-resource downloads are unavailable for resource_merge.",
    "暂不支持页面流媒体抓取下载 (page_media)" => "Page media downloads are unavailable for page_media.",
    "暂不支持加密流媒体解密下载" => "Encrypted streams cannot be decrypted for download.",
    "暂不支持多资源合并下载" => "Multi-resource downloads are currently unavailable.",
    "缺少有效的下载链接" => "A valid download link is required.",
    "扩展仅能配对同一来源的网络媒体。" => "The extension can only pair media from the same origin.",
    "媒体处理只接受手动选择的公开链接，请勿同时传入请求头或指定保存位置。" => "Use manually selected public media links without request headers or a custom save location.",
    "默认保存目录不可用，请重新选择" => "The default save location is unavailable. Choose another location.",
    "本次仅保存清单文件。若要导出媒体，请改用「媒体下载」。" => "Only the manifest will be saved. To export media, use Media download.",
    "请先检查默认保存位置和同名文件设置。" => "Check the default save location and the duplicate-file setting first.",
    "此下载需要确认，已交由浏览器继续" => "This download requires confirmation. The browser will continue downloading it.",
    "下载器正在退出" => "The downloader is shutting down.",

    // eD2k and Kelpie
    "不是有效的 eD2k 文件链接" => "Invalid eD2k file link",
    "请在 Ghost Downloader RS 私有数据目录的 tools 文件夹中手动放置受信任的 kelpie.exe" => "Place a trusted copy of kelpie.exe in the tools folder in Ghost Downloader RS’s private data directory.",
    "Kelpie 引导列表必须是本机磁盘上的普通文件" => "Kelpie bootstrap lists must be regular files on a local drive.",
    "已存在无法确认归属的 eD2k 临时文件，文件已保留" => "An unrecognized eD2k temporary file already exists and was kept.",
    "Kelpie 已结束，但临时文件缺失或大小不符" => "Kelpie exited, but the temporary file is missing or has the wrong size.",
    "无法验证 eD2k 恢复状态，临时文件已保留" => "Could not verify eD2k resume data. The temporary file was kept.",
    "eD2k 本地目标路径无效或被占用" => "The local eD2k destination is invalid or in use.",
    "Kelpie 未接收控制消息" => "Kelpie did not receive the control message.",
    "Kelpie 未及时退出，已停止该子进程" => "Kelpie did not exit in time and was stopped.",
    "无法启动或管理 Kelpie 子进程" => "Could not start or manage the Kelpie process.",
    "Kelpie 拒绝了 eD2k 文件链接" => "Kelpie rejected the eD2k file link.",
    "eD2k 临时文件已存在或被占用" => "The eD2k temporary file already exists or is in use.",
    "Kelpie 正在处理该传输" => "Kelpie is already handling this transfer.",
    "eD2k 下载目标的磁盘空间不足" => "There is not enough disk space at the eD2k destination.",
    "Kelpie 无法使用下载文件" => "Kelpie could not access the download file.",
    "Kelpie 版本低于 0.2.0" => "Kelpie 0.2.0 or later is required.",
    "Kelpie 初始化失败" => "Kelpie could not initialize.",
    "Kelpie 已意外退出" => "Kelpie exited unexpectedly.",
    "Kelpie 报告了传输错误" => "Kelpie reported a transfer error.",
    "Kelpie 返回了无效的控制消息" => "Kelpie returned an invalid control message.",
    "无法确定 Ghost Downloader RS 私有数据目录" => "Could not locate the Ghost Downloader RS private data directory.",
    "eD2k 下载默认关闭，请先在设置中启用" => "Enable eD2k downloads in Settings first.",
    "此 Kelpie 版本需要分别允许传输期间上传和监听入站连接，授权前不会启动" => "This version of Kelpie requires separate permission to upload during transfers and listen for incoming connections.",
    "Kelpie 上传限速超出范围" => "The Kelpie upload limit is out of range.",
    "Kelpie 未及时应答启动请求" => "Kelpie did not respond to the startup request in time.",
    "保存 eD2k 下载任务失败" => "Could not save the eD2k download task.",
    "SHA-256 校验异常" => "SHA-256 verification error",
    "eD2k 文件 SHA-256 校验失败" => "The eD2k file failed SHA-256 verification.",

    // Transfer editing and HTTP engine
    "请使用不含账户、路径或查询参数的 HTTP 或 HTTPS 代理地址。" => "Enter an HTTP or HTTPS proxy address without credentials, a path, or query parameters.",
    "任务已结束或正在写入成品，请刷新任务列表。" => "The task has ended or is finalizing the file. Refresh the task list.",
    "请填写单个有效链接。" => "Enter one valid link.",
    "FTP 可更新登录信息。更换服务器或文件请新建任务。" => "You can update the FTP login. Create a new task to change the server or file.",
    "请检查 FTP 登录信息。" => "This task type does not support HTTP request changes.",
    "该任务类型不支持更改 HTTP 请求。" => "After changing the ZIP source, select the archive entries again.",
    "更换 ZIP 来源后请重新选取归档中的文件。" => "Keep usernames and passwords out of the link.",
    "请勿在链接中填写账号密码。" => "Clear the headers before changing to another origin. Save the new URL before adding its headers.",
    "跨站更换地址时请先清空请求头。保存后再为新站点设置请求头。" => "The request includes invalid or downloader-managed headers.",
    "任务不存在。" => "The task does not exist.",
    "任务正在变更，请刷新后再试。" => "The task is changing. Refresh and try again.",
    "任务状态已改变。" => "The task state changed.",
    "任务已移除，无法更新。" => "The task was removed and can no longer be updated.",
    "文件内容与已下载的部分不一致，请重新下载" => "The file no longer matches the downloaded data. Download it again.",
    "任务已移除" => "Task removed",
    "请在设置的「工具」中启用 BitTorrent。" => "Enable BitTorrent under Tools in Settings.",
    "无法用新链接验证旧进度，已保留下载数据。请恢复原链接或手动重新下载。" => "The new link could not verify the existing download data. Restore the original link or download the file again.",
    "备用源与已下载内容不匹配，已保留原文件与进度。请检查下载来源后重试。" => "The alternate source does not match the downloaded data. The file and progress were kept. Check the source and try again.",
    "无法创建分类目录" => "Could not create the category folder.",
    "所有下载线路均失败" => "All download routes failed.",
    "服务器返回的范围、总长度或文件标识已变化，请重新连接" => "The server changed the range, total length, or file identifier. Reconnect to continue.",
    "下载数据超过服务器声明的区间" => "The received data exceeds the range declared by the server.",
    "连接提前中断，正在从断点重试" => "The connection ended early. Retrying from the last saved position.",
    "下载数据超过预期文件大小" => "The received data exceeds the expected file size.",
    "顺序下载的文件长度、标识或编码已变化，请重试" => "The file length, identifier, or encoding changed during the sequential download. Try again.",

    // FTP and FTPS
    "FTP 目录列出超时" => "Timed out while listing the FTP directory.",
    "FTP 目录条目路径无效或目标路径冲突" => "An FTP directory entry has an invalid path or conflicts with the destination.",
    "FTP 目录超出遍历深度或条目数限制" => "The FTP directory exceeds the depth or entry limit.",
    "FTP 链接不可包含用户名或密码" => "FTP links cannot include a username or password.",
    "FTP 登录信息格式无效" => "Invalid FTP login format",
    "请选择 FTP 目录中的文件" => "Select files from the FTP directory.",
    "无法清除旧 FTP 进度" => "Could not clear the previous FTP progress.",
    "FTP 下载路径无效" => "Invalid FTP download path",
    "目标文件已存在" => "The destination file already exists.",
    "目标目录已存在同名文件" => "The destination folder already contains a file with that name.",
    "无法使用 FTP 下载目录" => "Could not use the FTP download folder.",
    "保存 FTP 下载进度失败" => "Could not save FTP download progress.",
    "保存 FTP 下载任务失败" => "Could not save the FTP download task.",
    "FTP 文件 SHA-256 校验失败" => "The FTP file failed SHA-256 verification.",
    "FTP 或 FTPS 链接无效" => "Invalid FTP or FTPS URL",
    "FTP 临时文件路径无效" => "Invalid FTP partial file path",
    "Windows 系统 curl 不可用" => "Windows system curl is unavailable",
    "FTP 客户端运行失败" => "FTP client process failed",
    "FTP 登录失败" => "FTP login failed.",
    "FTP 路径不存在或无权访问" => "The FTP path does not exist or access was denied.",
    "FTPS 安全连接验证失败" => "FTPS connection verification failed.",
    "FTP 断点信息与远程文件不匹配，已保留临时文件" => "The FTP resume data does not match the remote file. The temporary file was kept.",
    "FTP 请求失败" => "The FTP request failed.",
    "FTP 请求已取消" => "FTP request cancelled",
    "FTP 响应无效或超出限制" => "Unexpected or oversized FTP response",
    "FTP 临时文件读写失败" => "FTP partial file I/O failed",

    // HTTP, IPC and wrapped links
    "无效的自定义代理地址" => "Invalid custom proxy address",
    "重定向次数过多" => "Too many redirects",
    "服务器返回重定向但缺少 Location 头" => "The redirect response is missing the Location header.",
    "拒绝从 HTTPS 降级重定向到 HTTP" => "The redirect from HTTPS to HTTP was blocked.",
    "请勿将登录凭据放在下载链接中" => "Keep login credentials out of download links.",
    "目标站点触发了 Cloudflare 人机验证，请先在浏览器中完成验证后再重试" => "The site requested Cloudflare verification. Complete it in your browser and try again.",
    "服务器要求身份验证 (HTTP 401)" => "The server requires authentication (HTTP 401).",
    "服务器拒绝访问 (HTTP 403)" => "The server denied access (HTTP 403).",
    "目标文件不存在 (HTTP 404)" => "The file was not found (HTTP 404).",
    "目标资源已失效 (HTTP 410)" => "The resource is no longer available (HTTP 410).",
    "目标资源因法律原因不可用 (HTTP 451)" => "The resource is unavailable for legal reasons (HTTP 451).",
    "首条 IPC 消息必须为 Hello" => "The first IPC message must be Hello.",
    "链接格式无效" => "Invalid link format",
    "无法解析包装链接" => "Could not parse the wrapped link.",
    "链接地址中不能包含用户名或密码" => "The URL must not contain a username or password.",
    "不支持多层包装链接" => "Nested wrapped links are unsupported.",
    "包装链接使用了不支持的协议" => "The wrapped link uses an unsupported scheme.",
    "链接过长" => "The link is too long.",
    "链接包含控制字符" => "The link contains control characters.",
    "链接包含编码后的控制字符" => "The link contains encoded control characters.",

    // Task history and file verification
    "清理未完成" => "Cleanup incomplete",
    "无法确认文件归属。请在文件夹中检查文件，或选择仅移除记录。" => "Could not verify that this file belongs to the task. Check the folder or remove only the history entry.",
    "未能完成任务清理。" => "Could not finish cleaning up the tasks.",
    "请选择 1 至 10000 个任务。" => "Select 1 to 10,000 tasks.",
    "有任务已移除或仍在等待浏览器交接，请刷新后再试。" => "Some tasks were removed or are waiting for browser handoff. Refresh and try again.",
    "任务列表已经变化，请刷新后重试。" => "The task list changed. Refresh and try again.",
    "分类已经不存在，请重新选择。" => "The category no longer exists. Select another one.",
    "请选择已完成的下载文件。" => "Select a completed download file.",
    "上一个文件仍在计算校验值，请稍后再试。" => "The previous file is still being verified. Try again later.",
    "无法读取文件，请检查文件位置和占用情况。" => "Could not read the file. Check its location and whether it is in use.",
    "请选择普通文件。" => "Select a regular file.",
    "校验已停止" => "Verification stopped",

    // Media backend
    "无法识别媒体轨道" => "Could not identify the media tracks.",
    "没有可用的音频或视频轨道" => "There are no usable audio or video tracks.",
    "直播清单需要明确指定录制时长" => "Specify a recording duration for a live manifest.",
    "当前地址没有可录制的直播清单" => "This address has no recordable live manifest.",
    "裁剪起点超出媒体时长" => "The trim start is beyond the media duration.",
    "指定的独立音轨没有可用音频" => "The selected external audio track contains no usable audio.",
    "指定画质没有可用视频轨道" => "There is no usable video track at the selected quality.",
    "没有可用的音轨" => "There is no usable audio track.",
    "没有可输出的音频或视频轨道" => "No audio or video tracks can be exported.",
    "指定轨道不可用，或该字幕格式无法写入所选容器" => "The selected track is unavailable or the subtitle format is unsupported by the output container.",
    "无法读取公开媒体源" => "Could not read the public media source.",
    "媒体地址或清单引用超出允许范围" => "The media URL or a manifest reference is outside the allowed scope.",
    "媒体来源需要访问权限或拒绝公开访问" => "The media source requires permission or denies public access.",
    "媒体来源不存在或已下线" => "The media source was not found or is offline.",
    "媒体来源限制了请求频率，请稍后重试" => "The media source rate-limited the request. Try again later.",
    "媒体工具断开了当前连接" => "The media tool disconnected.",
    "请选择本机普通清单文件，且素材须位于清单同一目录" => "Choose a regular local manifest file with its media files in the same folder.",
    "无法读取所选清单或同目录内的素材" => "Could not read the selected manifest or a media file in the same folder.",
    "本机清单须为已完成的点播清单" => "Local manifests must describe completed on-demand media.",
    "受保护或加密的媒体不可用" => "Protected or encrypted media is unavailable.",
    "清单必须使用同一来源的无凭据相对资源地址" => "The manifest must use same-origin relative URLs without credentials.",
    "仅支持无凭据的公开 HTTPS 媒体链接" => "Use a public HTTPS media link without credentials.",
    "仅支持公开的单条 YouTube 或哔哩哔哩视频页面" => "Select a single public video page on YouTube or Bilibili.",
    "请为普通媒体任务提供独立音轨链接" => "Provide a separate audio URL for a direct media task.",
    "封装格式须为 MP4、MKV 或 M4A" => "Choose MP4, MKV, or M4A as the container.",
    "指定的站点格式不可用" => "The selected site format is unavailable.",
    "画质须为 best、worst 或 144p 至 4320p" => "Choose best, worst, or a quality from 144p to 4320p.",
    "裁剪结束时间须大于开始时间，且不超过 24 小时" => "The trim end must be after the start and no more than 24 hours.",
    "直播限时录制须为 1 至 14400 秒，并使用单条直播清单地址" => "Use a single live manifest URL and record for 1 to 14,400 seconds.",
    "M4A 只支持音轨" => "M4A supports audio tracks only.",
    "请安装媒体工具或在设置中手动选择受信任的本机程序" => "Install the media tools or select trusted local executables in Settings.",
    "无法初始化媒体任务" => "Could not initialize the media task.",
    "无法创建隔离的媒体工具临时目录" => "Could not create an isolated temporary folder for the media tools.",
    "媒体工具执行失败，请检查工具版本或媒体是否可用" => "The media tool failed. Check its version and whether the media is available.",
    "等待直播完成写入超时" => "Timed out while waiting for the live recording to finish writing.",
    "媒体工具等待超时" => "Timed out while waiting for the media tool.",
    "媒体元数据过大" => "The media metadata is too large.",
    "媒体任务已暂停" => "The media task was paused.",
    "请选择要下载的单集" => "Select one episode to download.",
    "页面没有可用的公开无保护媒体，或需要账号、签名或脚本运行时" => "The page has no public unprotected media or requires an account, signature, or script runtime.",
    "指定的站点格式已不可用，请重新探测页面" => "The selected site format is no longer available. Check the page again.",
    "字幕语言无效" => "Invalid subtitle language",
    "没有可用的公开文本字幕" => "There are no available public text subtitles.",
    "请使用获准访问的公开直播清单地址" => "Use a public live manifest URL you are authorized to access.",
    "字幕输出须采用 SRT 或 WebVTT" => "Choose SRT or WebVTT for subtitle output.",
    "直播结束后才能导出可用的字幕" => "Subtitles can be exported after the live stream ends.",
    "没有可导出的文本字幕" => "There are no text subtitles to export.",
    "同一任务的直播录制正在运行" => "A live recording is already running for this task.",
    "媒体任务缺少下载选项" => "The media task is missing download options.",
    "媒体任务不接受自定义或登录请求头" => "Media tasks do not accept custom or login headers.",
    "媒体工具没有生成可用内容" => "The media tool produced no usable output.",
    "媒体任务的本机输出路径无效或已存在" => "The local media destination is invalid or already exists.",
    "无法保存媒体任务状态" => "Could not save the media task state.",
    "无法验证媒体文件" => "Could not verify the media file.",
    "媒体文件 SHA-256 校验失败" => "The media file failed SHA-256 verification.",

    // Native browser connection
    "浏览器连接不可用" => "The browser connection is unavailable.",
    "浏览器请求数量超过限制" => "Too many browser requests.",
    "浏览器请求 ID 已使用" => "The browser request ID is already in use.",
    "浏览器请求无效" => "Invalid browser request",
    "任务 ID 或操作无效" => "Invalid task ID or action",
    "无法打开 Ghost Downloader RS 窗口" => "Could not open the Ghost Downloader RS window.",

    // Storage, download routes and RPC
    "无法移到回收站，请到下载目录检查原文件。" => "Could not move the file to the Recycle Bin. Check the original file in the downloads folder.",
    "文件仍被占用，请到下载目录检查。" => "The file is still in use. Check the downloads folder.",
    "文件已变更，未删除同名文件。" => "The file changed. The file with the matching name was kept.",
    "请在下载与配置写入停止后切换存储模式" => "Stop downloads and wait for configuration writes to finish before switching storage modes.",
    "数据存储模式已更改，请重启后再试" => "The storage mode changed. Restart and try again.",
    "请选择另一个存储模式作为迁移目标" => "Choose a different storage mode as the migration target.",
    "数据目录或路径不安全，原数据已保留" => "The data directory or path is unsafe. The original data was kept.",
    "存储模式标记或档案无效，原数据已保留" => "The storage mode marker or archive is invalid. The original data was kept.",
    "数据档案格式无效，原数据已保留" => "The data archive format is invalid. The original data was kept.",
    "档案包含无法导出的受保护任务或草稿，原数据已保留" => "The archive contains protected tasks or drafts that cannot be exported. The original data was kept.",
    "数据档案超过可迁移的大小或数量限制" => "The data archive exceeds the migration size or item limit.",
    "数据存储操作失败，原数据已保留" => "The storage operation failed. The original data was kept.",
    "GitHub 直连" => "GitHub direct",
    "请在新建下载中选择「文件列表」，展开并勾选仓库文件" => "Open New download, choose Files, then expand and select the repository files.",
    "该 HuggingFace 仓库为受限或私有仓库，请在设置中配置有效的 HF Access Token 并确认已申请访问权限" => "This Hugging Face repository is private or restricted. Configure a valid HF access token in Settings and confirm you have requested access.",
    "HuggingFace 官方" => "Hugging Face official",
    "首选镜像响应过慢" => "The preferred mirror responded too slowly.",
    "镜像响应为网页，已改用原站" => "The mirror returned a web page. Switched to the original site.",
    "所有下载线路探测均失败" => "All download route checks failed.",
    "返回异常 HTML 页面" => "The server returned an unexpected HTML page.",
    "RPC 端口须在 1024 至 65535 之间。" => "Use an RPC port from 1024 to 65535.",
    "首次启用请设置 16 到 128 个无空格的可见 ASCII 字符作为令牌。" => "On first use, set a token of 16 to 128 printable ASCII characters without spaces.",
    "RPC 设置编码失败。" => "Could not encode the RPC settings.",
    "Windows 账户保护不可用。" => "Windows account protection is unavailable.",
    "无法绑定本机 RPC 端口，建议更换一个端口。" => "Could not bind the local RPC port. Try another port.",
    "无法保存 RPC 设置。" => "Could not save the RPC settings.",
    "无法创建可选组件目录，请检查数据位置。" => "Could not create the optional component directory. Check the data location.",
    "请先在 Ghost Downloader RS 设置的「工具」中添加 FFmpeg 和 ffprobe。" => "Add FFmpeg and ffprobe under Tools in Ghost Downloader RS settings.",
    "解析公开页面还需要 yt-dlp，请在桌面端的「工具」中添加。" => "Public page inspection also requires yt-dlp. Add it under Tools in the desktop app.",
    "配置文件格式无效，请检查 config.json，原文件已保留" => "The configuration format is invalid. Check config.json. The original file was kept.",

    // Optional components
    "组件内容在校验后发生变化" => "The component changed after verification.",
    "组件 ZIP 缺少预期的固定文件" => "The component ZIP is missing required files.",
    "官方发布缺少可验证的 SHA-256" => "The official release does not provide a verifiable SHA-256 digest.",
    "官方发布的 SHA-256 与固定摘要不符" => "The official release SHA-256 digest differs from the pinned digest.",
    "官方发布的标签或 Windows x64 资产不符合预期" => "The official release tag or Windows x64 artifact did not match expectations.",
    "组件文件未经管理或已被修改，现有文件已保留" => "The component files are unmanaged or modified. The existing files were kept.",
    "请提供每个固定组件文件的可信 SHA-256" => "Provide a trusted SHA-256 digest for every required component file.",
    "本地组件的 SHA-256 与提供的摘要不一致" => "The local component failed verification against the provided SHA-256 digest.",
    "组件文件须为 Windows x64 PE 可执行程序" => "Component files must be Windows x64 PE executables.",
    "组件文件超出大小限制" => "The component file exceeds the size limit.",
    "缺少组件所需的固定文件" => "One or more required component files are missing.",
    "无法验证组件的本地状态，已保留现有文件" => "Could not verify the local component state. The existing files were kept.",
    "无法安全恢复上次组件操作，已保留现场" => "Could not safely recover the previous component operation. Its files were kept.",
    "组件目录须使用本机磁盘上的绝对路径" => "Use an absolute path on a local drive for the component directory.",
    "组件文件正在使用或目录不可写，请先停止相关任务" => "The component is in use or its folder is read-only. Stop the related tasks first.",
    "组件文件或目录包含链接或其他不安全的项目" => "Component files or folders contain links or other unsafe entries.",
    "无法读取、保存或替换组件文件" => "Could not read, save, or replace the component files.",
    "无法创建组件下载连接" => "Could not connect to download the component.",
    "官方发布元数据超出大小限制" => "The official release metadata exceeds the size limit.",
    "下载文件的 SHA-256 与可信摘要不一致" => "The download failed verification against the trusted SHA-256 digest.",
    "组件服务器返回了不支持的编码或范围" => "The component server returned an unsupported encoding or range.",
    "组件下载大小与发布信息不符或超出限制" => "The component download size differs from the release metadata or exceeds the limit.",
    "拒绝组件发布源以外的重定向" => "The redirect to an address outside the component release source was blocked.",
    "工具缺失或无法验证其文件" => "The tool is missing or its files could not be verified.",
    "找不到组件操作" => "The component operation could not be found.",
    "组件已存在，请使用更新" => "The component is already installed. Use Update.",
    "组件尚未安装，请先下载或导入" => "The component is not installed. Download or import it first.",
    "拒绝降级或替换同版本的不同组件" => "Downgrades and replacements with different builds of the same version are blocked.",
    "组件正在使用或已有组件操作进行中" => "The component is in use or another component operation is running.",
    "组件操作未能正常启动或完成" => "The component operation did not start or finish successfully.",
    "组件操作已取消" => "The component operation was canceled.",
    "组件 ZIP 无效或已损坏" => "The component ZIP is invalid or damaged.",
    "组件 ZIP 超出允许的大小或数量" => "The component ZIP exceeds the size or entry limit.",
    "组件 ZIP 含有不安全的文件名、链接或冲突项" => "The component ZIP contains unsafe names, links, or conflicting entries.",

    // BitTorrent
    "磁力链接需要 BitTorrent v1 的 BTIH" => "The magnet link must contain a BitTorrent v1 BTIH.",
    "仅支持有效的 HTTP、HTTPS 或 UDP Tracker 地址" => "Use a valid HTTP, HTTPS, or UDP tracker URL.",
    "Tracker 数量超出限制" => "Too many trackers.",
    "此运行时需要包含 v1 分片散列的种子" => "This runtime requires a torrent containing v1 piece hashes.",
    "私有种子缺少原始 Tracker" => "The private torrent is missing its original tracker.",
    "种子文件选择无效" => "The torrent file selection is invalid.",
    "种子或磁力链接格式无效，或超出元数据限制" => "The torrent or magnet link is invalid or exceeds metadata limits.",
    "种子包含不安全或冲突的文件路径" => "The torrent contains unsafe or conflicting file paths.",
    "请在 Ghost Downloader RS 数据目录的 tools 子目录中提供 aria2c.exe" => "Place aria2c.exe in the tools folder in the Ghost Downloader RS data directory.",
    "BT 监听端口无效或与本地 RPC 冲突" => "The BitTorrent listening port is invalid or conflicts with the local RPC port.",
    "aria2 运行时缺少 BitTorrent 支持" => "The aria2 runtime was built without BitTorrent support.",
    "aria2 拒绝了 BT 请求" => "aria2 rejected the BitTorrent request.",
    "磁力元数据与 BTIH 不匹配" => "The magnet metadata does not match the BTIH.",
    "获取磁力元数据失败，请检查 Tracker 或 DHT 设置" => "Could not retrieve magnet metadata. Check the tracker or DHT settings.",
    "BT 操作已取消" => "The BitTorrent operation was canceled.",
    "aria2 运行时启动或通信失败" => "Could not start or communicate with aria2.",
    "BT 暂存目录已由另一任务或来源占用" => "Another task or source already owns the BitTorrent staging folder.",
    "BT 暂存目录正在使用" => "The BitTorrent staging folder is in use.",
    "种子或文件选择已变化，请使用新的下载任务" => "The torrent or file selection changed. Create a new download.",
    "BT 成品与暂存记录不匹配" => "The finished BitTorrent file differs from the staging record.",
    "BT 文件长度与种子不一致" => "The file length differs from the torrent metadata.",
    "BT 文件尚未完整写入" => "The BitTorrent file has not been fully written.",
    "BT 元数据超出大小限制" => "The BitTorrent metadata exceeds the size limit.",
    "BT 暂存文件读写失败" => "Could not read or write the BitTorrent staging file.",
    "BT 暂存路径无效或包含链接与未知文件" => "The staging path is invalid or contains links or unknown files.",
    "Ghost Downloader RS 数据目录无效" => "The Ghost Downloader RS data directory is invalid.",
    "无法读取 BT 元数据" => "Could not read the BitTorrent metadata.",
    "BT 成品名称与暂存目录冲突" => "The finished BitTorrent file name conflicts with the staging folder.",
    "无法读取本地种子文件" => "Could not read the local torrent file.",
    "无法获取远程种子文件" => "Could not retrieve the remote torrent file.",
    "远程种子服务器拒绝了请求" => "The remote torrent server denied the request.",
    "读取远程种子失败" => "Could not read the remote torrent file.",
    "获取远程种子超时" => "Timed out while retrieving the remote torrent file.",
    "磁力链接需要解析元数据" => "The magnet link requires metadata resolution.",
    "种子文件超过 4 MiB 限制" => "The torrent file exceeds 4 MiB.",
    "BT 做种、上传或连接参数无效" => "Invalid BitTorrent seeding, upload, or connection settings.",
    "BitTorrent · 做种" => "BitTorrent · Seeding",
    "BitTorrent · 校验" => "BitTorrent · Verifying",
    "aria2 未完成 BT 下载" => "aria2 did not finish the BitTorrent download.",
    "aria2 返回的 BT 状态无效" => "aria2 returned an invalid BitTorrent state.",
    "BT 成品不能覆盖现有目录或链接" => "The finished BitTorrent file cannot overwrite an existing directory or link.",
    "无法为 BT 成品预留唯一目标" => "Could not reserve a unique destination for the finished BitTorrent file.",
    "文件已完成，种子副本保存失败" => "The download finished, but the torrent copy could not be saved.",
    "保存 BT 下载任务失败" => "Could not save the BitTorrent download task.",
    "同一种子已有正在运行的下载任务" => "A download for the same torrent is already running.",

    // Transfer setup
    "请先在「设置 › 工具 › BitTorrent」中允许点对点连接与上传。" => "Allow peer connections and uploads in Settings › Tools › BitTorrent first.",
    "FTP 链接格式不正确" => "The FTP link format is incorrect.",
    "请把账户和密码填写在高级选项，链接中请勿包含密码。" => "Enter the username and password in Advanced options. Keep the password out of the link.",
    "所选的功能包或请求头与链接类型不匹配。" => "The selected feature or request headers do not match the link type.",
    "请从 ZIP 文件列表中选择安全的文件。" => "Select safe files from the ZIP file list.",
    "SHA-256 校验值应为 64 位十六进制字符。" => "Enter a 64-character hexadecimal SHA-256 digest.",
    "登录信息和下载协议不匹配。" => "The login details do not match the download protocol.",
    "请检查 FTP 用户名和密码。" => "Check the FTP username and password.",
    "请选择本地或远程种子文件，或输入磁力链接。" => "Choose a local or remote torrent file, or enter a magnet link.",
    "请输入 GitHub 发布或目录、Hugging Face 仓库、arXiv 论文或 FTP 目录链接。" => "Enter a link to a GitHub release or folder, a Hugging Face repository, an arXiv paper, or an FTP directory.",
    "这里没有可下载的文件。" => "There are no files to download here.",
    "文件列表太长，请输入一个子目录的链接。" => "The file list is too long. Enter a link to a subfolder.",

    // Application updates
    "请先确认此更新操作" => "Confirm this update first.",
    "安装包未签名，请确认发布者身份风险后继续" => "The installer is unsigned. Confirm that you trust the publisher before continuing.",
    "请在下载和其他后台操作停止后应用更新" => "Stop downloads and other background operations before applying the update.",
    "更新已取消" => "The update was canceled.",
    "更新下载超时" => "The update download timed out.",
    "无法连接官方发布服务" => "Could not reach the official release service.",
    "更新链接指向未获允许的地址" => "The update link points to a disallowed address.",
    "官方发布信息不完整或格式无效" => "The official release information is incomplete or invalid.",
    "官方校验清单格式无效" => "The official checksum manifest is invalid.",
    "更新文件大小超限或与发布信息不符" => "The update file size exceeds the limit or differs from the release information.",
    "更新文件与官方 SHA-256 校验值不符" => "The update file does not match the official SHA-256 digest.",
    "Windows 无法信任安装包的签名" => "Windows could not verify trust in the installer signature.",
    "此实例仅支持从官方发布页手动更新" => "Update this instance manually from the official releases page.",
    "当前安装已更改，需重新检查更新" => "The current installation changed. Check for updates again.",
    "更新文件或安装路径不安全" => "The update file or installation path is unsafe.",
    "无法读写更新暂存文件" => "Could not read or write the staged update file.",

    // Remote ZIP
    "ZIP 中不存在选中的文件条目" => "The selected file entry is missing from the ZIP archive.",
    "无法安全读写 ZIP 条目的临时文件或进度" => "Could not safely read or write the ZIP entry’s temporary file or progress data.",
    "ZIP 条目的 CRC 校验失败" => "The ZIP entry failed CRC verification.",
    "ZIP 条目的 SHA-256 校验失败" => "The ZIP entry failed SHA-256 verification.",
    "不支持加密 ZIP 条目" => "Encrypted ZIP entries are unsupported.",
    "ZIP 条目使用了不支持的压缩方法或标记" => "The ZIP entry uses an unsupported compression method or flag.",
    "ZIP 下载地址无效" => "Invalid ZIP download address",
    "ZIP 分段入口发生了重定向，请使用原文件的直接地址" => "The ZIP range endpoint redirected the request. Use the direct URL of the original file.",
    "ZIP 分段请求暂不可用" => "ZIP range requests are temporarily unavailable.",
    "服务器未提供可验证的 ZIP 字节区间" => "The server did not supply verifiable ZIP byte ranges.",
    "ZIP 分段读取中断或超时" => "The ZIP range read was interrupted or timed out.",
    "读取 ZIP 文件列表超时" => "Timed out while reading the ZIP file list.",
    "ZIP 目录、文件头或数据区间无效" => "The ZIP directory, file header, or byte range is invalid.",
    "ZIP 目录、文件大小或压缩比超过安全上限" => "The ZIP directory, file size, or compression ratio exceeds safety limits.",
    "ZIP 包含不安全的文件路径、冲突条目或特殊文件" => "The ZIP contains unsafe paths, conflicting entries, or special files.",
    "ZIP 已改变或已保存的条目数据不一致，请重新下载" => "The ZIP changed or the saved entry data is inconsistent. Download it again.",
    "ZIP 下载已暂停" => "The ZIP download was paused.",

    // Desktop shell, file pickers, and clipboard
    "无法读取系统文件选择器中的来源。" => "Could not read the source selected in the system file picker.",
    "仅支持本机磁盘上的普通文件，不支持网络路径、设备或重解析点。" => "Select a regular file on a local drive. Network paths, devices, and reparse points are unsupported.",
    "请选择种子、媒体清单、链接列表（.txt）或 Internet 快捷方式（.url）。" => "Choose a torrent, media manifest, link list (.txt), or Internet shortcut (.url).",
    "链接文件无效，或文本超过 256 KB。" => "The link file is invalid or exceeds 256 KB.",
    "选择下载来源" => "Choose a download source",
    "所有支持的下载来源" => "All supported download sources",
    "种子文件" => "Torrent files",
    "链接列表和快捷方式" => "Link lists and shortcuts",
    "媒体清单" => "Media manifests",
    "请单独导入种子文件或媒体清单。" => "Import the torrent or media manifest separately.",
    "无法启动后台通信线程。" => "Could not start the background communication thread.",
    "请求超过 IPC 消息大小限制。" => "The request exceeds the IPC message size limit.",
    "界面请求过多，请稍后重试。" => "Too many desktop requests. Try again later.",
    "后台服务连接已关闭。" => "The background service connection closed.",
    "无法连接 Ghost Downloader RS 后台服务。" => "Could not connect to the Ghost Downloader RS background service.",
    "无法建立后台会话。" => "Could not establish a background service session.",
    "后台服务握手超时。" => "The background service handshake timed out.",
    "Ghost Downloader RS 后台服务拒绝了界面连接。" => "The Ghost Downloader RS background service rejected the desktop connection.",
    "后台服务连接已断开。" => "The background service disconnected.",
    "后台服务消息大小无效。" => "The background service message size is invalid.",
    "无法读取后台服务消息。" => "Could not read the message from the background service.",
    "Ghost Downloader RS 界面与后台服务的协议版本不同。" => "The Ghost Downloader RS desktop app and background service use different protocol versions.",
    "无法打开系统目录选择器。" => "Could not open the system folder picker.",
    "选择下载目录" => "Choose a download folder",
    "无法读取所选目录。" => "Could not read the selected folder.",
    "请为下载设置一个本地磁盘目录。" => "Choose a local download folder.",
    "下载目录不存在。" => "The download folder does not exist.",
    "目录不存在。" => "The folder does not exist.",
    "无法打开目录。" => "Could not open the folder.",
    "无法在默认浏览器中打开链接。" => "Could not open the link in the default browser.",
    "请在 Microsoft Edge 的地址栏手动输入 edge://extensions/。" => "Enter edge://extensions/ in the Microsoft Edge address bar.",
    "请在 Google Chrome 的地址栏手动输入 chrome://extensions/。" => "Enter chrome://extensions/ in the Google Chrome address bar.",
    "剪贴板文本超过 131 KB。" => "Clipboard text exceeds 131 KB.",
    "剪贴板正忙，请重试。" => "The clipboard is busy. Try again.",
    "无法读取剪贴板文本。" => "Could not read the clipboard text.",
    "剪贴板文本编码无效。" => "The clipboard text encoding is invalid.",
    "剪贴板文本包含无法复制的空字符。" => "The text contains a null character that cannot be copied.",
    "无法将文本复制到剪贴板。" => "Could not copy text to the clipboard.",
    "请通过 Ghost Downloader RS 启动界面。所需参数为 --pipe 和 --data-dir。" => "Start the desktop app through Ghost Downloader RS. The --pipe and --data-dir options are required.",
    "正在添加下载任务，请稍候再关闭窗口。" => "Downloads are being added. Wait before closing the window.",
    "请拖放本地种子或媒体清单，或使用文件选择器重新选择。" => "Drop a local torrent or media manifest, or choose one using the file picker.",
    "已复制到剪贴板" => "Copied to clipboard",
    "剪贴板中没有可用的下载链接。" => "There are no usable download links in the clipboard.",
    "已复制扩展目录，选择加载解压缩的扩展" => "Extension folder copied. Choose Load unpacked in your browser.",
    "已复制扩展目录" => "Extension folder copied",
    "请先完成当前下载表单，再导入来源。" => "Finish the current download form before importing another source.",
    "图形设备初始化失败。请检查 Windows 图形设置后重试。" => "Could not initialize the graphics device. Check Windows graphics settings and try again.",
    "无法定位 Ghost Downloader RS 安装目录。" => "Could not locate the Ghost Downloader RS installation folder.",
    "未能连接后台，请重启 Ghost Downloader RS。" => "Could not connect to the background service. Restart Ghost Downloader RS.",

    // Completion action errors
    "Windows 拒绝了计划睡眠请求。" => "Windows declined the scheduled sleep request.",
    "Windows 拒绝了计划的会话操作。" => "Windows declined the scheduled session action.",
    "Windows 未授予当前会话执行电源操作的权限。" => "Windows did not grant the current session power-action permission.",
    "文件不可用，或无法安全地以纯文本显示。" => "The file is unavailable or cannot be safely displayed as plain text.",
    "请选择本地磁盘上的纯文本文件。" => "Choose a plain-text file on a local drive.",
    "无法显示 Ghost Downloader RS 操作窗口。" => "Could not show the Ghost Downloader RS action window.",
    "下载完成后的操作或文件无效。" => "Invalid after-download action or file.",
    "请使用 60 至 3600 秒的倒计时。" => "Use a countdown from 60 to 3600 seconds.",
    "确认窗口已不可见，或操作已失去授权。" => "The confirmation window is no longer visible or approved.",

    // aria2 RPC and browser transport
    "解析错误" => "Parse error",
    "无效的请求" => "Invalid Request",
    "找不到方法" => "Method not found",
    "参数无效或不受支持" => "Invalid or unsupported parameters",
    "内部错误" => "Internal error",
    "找不到 GID" => "GID not found",
    "当前任务状态下无法执行此操作" => "Operation unavailable in the current task state",
    "RPC 服务繁忙" => "RPC service busy",
    "任务服务未确认此操作" => "Task service did not confirm the operation",
    "结果超出 RPC 响应大小限制" => "Result exceeds RPC response limit",
    "RPC 响应超时" => "RPC response timed out",
    "此来源不被允许" => "Forbidden origin",

    // Command-line and background service
    "无法启动后台服务。" => "Could not start the background service.",
    "后台服务尚未运行。" => "The background service is not running.",
    "使用 --data-dir 启动独立的后台服务。" => "Provide --data-dir to start an isolated background service.",
    "无法打开本地 IPC 管道。" => "Could not open the local IPC pipe.",
    "后台服务未及时响应。" => "The background service did not respond in time.",
    "后台服务未及时完成此请求。" => "The background service did not finish this request in time.",
    "无法预留本地后台服务的启动资格。" => "Could not reserve the local background service startup.",
    "后台服务返回了意外的 IPC 响应。" => "The background service sent an unexpected IPC reply.",
    "本地 IPC 连接已关闭。" => "The local IPC connection closed.",
    "传输来源无效或不受支持。" => "The transfer source is invalid or unsupported.",
    "请单独提供凭据，勿写入链接。" => "Supply credentials separately from the URL.",
    "HTTP 请求头仅适用于网页直链或 ZIP 请求。" => "HTTP headers apply only to direct Web or ZIP requests.",
    "共用 HTTP 请求头的链接必须同源。" => "URLs sharing HTTP headers must have the same origin.",
    "无法读取任务列表。" => "Could not read the task list.",
    "任务未能在超时前停止。" => "The tasks did not stop before the timeout.",
    "无法读取 aria2 RPC 服务状态。" => "Could not read the aria2 RPC service state.",
    "输出文件已存在。" => "The output file already exists.",
    "输出目录不可用。" => "The output directory is unavailable.",
    "传输失败。请在 Ghost Downloader RS 中查看任务详情。" => "The transfer failed. See the task in Ghost Downloader RS for details.",
    "找不到任务 ID。请运行 Ghost-Downloader-RS.exe tasks。" => "A task ID was not found. Run Ghost-Downloader-RS.exe tasks.",
    "目前无法暂停选中的某个任务。" => "A selected task cannot currently be paused.",
    "无法完成该任务操作。" => "The task action could not be completed.",
    "任务已移除。" => "The task was removed.",
    "选择文件时，仅 ZIP 来源支持 HTTP 请求头。" => "HTTP headers for file selection are supported with ZIP sources.",
    "BitTorrent 已在 Ghost Downloader RS 设置中禁用。" => "BitTorrent is disabled in Ghost Downloader RS settings.",
    "无法读取所请求的文件集合。" => "Could not inspect the requested file collection.",
    "请选择 ZIP、FTP、BitTorrent 或受支持的网页集合中的文件。" => "File selection requires a ZIP, FTP, BitTorrent, or supported Web collection.",
    "无法检查传输来源。" => "Could not inspect the transfer source.",
    "文件集合包含不安全的路径。" => "The file collection contains an unsafe path.",
    "选中的某个索引在文件列表中不存在。" => "A selected index does not exist in the file list.",
    "请使用 --select 选择最多 256 个文件。" => "Use --select to choose up to 256 files.",
    "每次调用最多提交 256 个任务。" => "Submit at most 256 tasks per invocation.",
    "每次调用最多创建 256 个任务。" => "Create at most 256 tasks per invocation.",
    "某个 FTP 文件来自不同的来源。" => "An FTP file belongs to a different origin.",
    "网页集合指向了不受支持的文件来源。" => "A Web collection pointed to an unsupported file source.",
    "无法创建输出目录。" => "The output directory could not be created.",
    "已有同名输出文件。" => "An output file with this name already exists.",
    "无法创建任务。" => "Could not create the task.",
    "请通过标准输入重定向传入 JSON 格式的 FTP 登录信息。" => "Redirect a JSON FTP login into stdin.",
    "无法从标准输入读取 FTP 登录信息。" => "Could not read an FTP login from stdin.",
    "请通过标准输入提供包含 FTP 用户名和密码的 JSON 对象。" => "Expected an FTP username and password as a JSON object on stdin.",
    "未知的帮助主题。请运行 Ghost-Downloader-RS.exe help。" => "Unknown help topic. Run Ghost-Downloader-RS.exe help.",
    "请使用 Ghost-Downloader-RS.exe help [COMMAND]。" => "Use Ghost-Downloader-RS.exe help [COMMAND].",
    "请使用 Ghost-Downloader-RS.exe version。" => "Use Ghost-Downloader-RS.exe version.",
    "命令行参数超出限制。" => "The command line exceeds the argument limits.",
    "同一选项出现了多次。" => "An option was specified more than once.",
    "有选项缺少值。" => "An option is missing its value.",
    "请为 --name 提供不含路径的文件名。" => "Use a plain file name with --name.",
    "--conflict 仅接受 keep 或 overwrite。" => "Use keep or overwrite with --conflict.",
    "未知的任务状态。请运行 Ghost-Downloader-RS.exe tasks --help。" => "Unknown task status. Run Ghost-Downloader-RS.exe tasks --help.",
    "请填写 1 至 604800 秒的超时时间。" => "Provide a timeout in seconds from 1 to 604800.",
    "此命令包含未知选项。请运行 Ghost-Downloader-RS.exe help。" => "Unknown option for this command. Run Ghost-Downloader-RS.exe help.",
    "参数数量不正确。请运行 Ghost-Downloader-RS.exe help。" => "Incorrect number of arguments. Run Ghost-Downloader-RS.exe help.",
    "请在 --archive 和 --files 中选择一个。" => "Choose either --archive or --files.",
    "请提供 Ghost Downloader RS 返回的任务 ID。" => "Provide task IDs returned by Ghost Downloader RS.",
    "无法解析绝对路径。" => "Could not resolve an absolute path.",
    "路径包含无效字符。" => "The path contains invalid characters.",
    "请为 --pipe 指定本地 Windows 命名管道。" => "Use a local Windows named pipe with --pipe.",
    "请为 -H 提供 NAME: VALUE 格式的有效 HTTP 请求头。" => "Use -H with a valid HTTP header in NAME: VALUE form.",
    "此 HTTP 请求头由 Ghost Downloader RS 管理。" => "This HTTP header is managed by Ghost Downloader RS.",
    "请求头超出大小限制。" => "The request headers exceed the size limit.",
    "请为 --select 提供由逗号分隔、从 0 开始的 probe 结果索引。" => "Use comma-separated zero-based indexes from probe with --select.",
    "每条命令最多选择 256 个文件。" => "Select at most 256 files per command.",
    "无法初始化命令行。" => "Could not initialize the CLI.",

    // Local download panel
    "请以下载面板身份连接。" => "Connect as a panel.",
    "下载面板无法完成此请求。" => "The download panel could not complete this request.",
    "当前远程元数据与 FTP 临时文件不匹配，无法继续下载。" => "FTP partial file cannot be resumed with the current remote metadata",
    "下载面板无法使用此操作。" => "Unavailable to download panels.",

    // Windows diagnostics
    "GetTokenInformation 返回的大小为 0" => "GetTokenInformation returned size 0",
    "Ghost Downloader RS 桌面界面需要在 Windows 上运行。" => "Ghost Downloader RS Desktop requires Windows.",

    // Additional diagnostics and media-site controls
    "零字节文件的 .ghd 进度不为空" => "non-empty .ghd for zero-byte file",
    "RPC 端口无效" => "invalid RPC port",
    "RPC 密钥无效" => "invalid RPC secret",
    "RPC 套接字地址无效" => "invalid RPC socket address",
    "未知错误" => "unknown error",
    "字幕保存路径无效" => "Invalid subtitle save path",
    "已选择站点格式" => "Site format selected",
    "字幕已导出" => "Subtitle exported",
    "正在保存录制文件" => "Saving the recording",
    "正在处理媒体请求，请稍候。" => "A media request is in progress.",
    "仅显示部分分集" => "Only the first episodes are listed",
    "自动选择音频格式" => "Automatic audio format",
    "自动选择视频格式" => "Automatic video format",
    "刷新站点列表" => "Refresh site list",
    "请先探测媒体轨道，或选择提供公开文本字幕的视频。" => "Inspect the tracks or choose a video with public text subtitles.",
}

// Colon-delimited diagnostics share an exact lookup for the stable part. The
// entire detail is copied as-is, including any punctuation, paths, or URLs.
macro_rules! diagnostics {
    ($($zh:literal => $en:literal,)* ; $($wide_zh:literal => $wide_en:literal,)*) => {
        fn diagnostic(text: &str, chinese: bool) -> Option<String> {
            let offset = text.find([':', '：'])?;
            let (head, rest) = text.split_at(offset);
            let (translated, separator, detail) = if chinese {
                match head {
                    $($en => ($zh, ": ", rest.strip_prefix(": ")?),)*
                    $($wide_en => ($wide_zh, "：", rest.strip_prefix(": ")?),)*
                    _ => return None,
                }
            } else if let Some(detail) = rest.strip_prefix(": ") {
                let translated = match head {
                    $($zh => $en,)*
                    _ => return None,
                };
                (translated, ": ", detail)
            } else {
                let translated = match head {
                    $($wide_zh => $wide_en,)*
                    _ => return None,
                };
                (translated, ": ", rest.strip_prefix('：')?)
            };
            (!detail.is_empty()).then(|| format!("{translated}{separator}{detail}"))
        }
    };
}

diagnostics! {
    "配置 JSON 解析失败" => "parse config json failed",
    "配置反序列化失败" => "deserialize config failed",
    "IPC 序列化错误" => "ipc serialize error",
    "无效的分段边界" => "invalid segment bounds",
    "消息格式错误" => "Invalid message format",
    "无效的任务载荷" => "Invalid task payload",
    "无法读取本地监听地址" => "local_addr failed",
    "无法保存下载草稿" => "Could not save the download draft",
    "目标文件已存在" => "The destination file already exists",
    "无效或无法创建的保存目录" => "Invalid save folder or unable to create it",
    "无效的保存目录" => "Invalid save folder",
    "目标目录已存在同名文件" => "The destination folder already contains a file with that name",
    "未知的任务来源" => "Unknown task source",
    "浏览器指定的保存目录无效" => "Invalid save folder specified by the browser",
    "打开文件线程失败" => "The file open worker failed",
    "无法创建临时文件" => "Could not create the temporary file",
    "磁盘写入已中断" => "Disk write interrupted",
    "写入磁盘失败" => "Could not write to disk",
    "校验线程失败" => "The verification worker failed",
    "读取已下载的数据失败" => "Could not read the downloaded data",
    "磁盘同步已中断" => "Disk sync interrupted",
    "同步磁盘失败" => "Could not sync the disk",
    "清除失效的下载进度失败" => "Could not clear stale download progress",
    "保存下载任务状态失败" => "Could not save the download task state",
    "检查点写入异常" => "Checkpoint write failed",
    "保存 .ghd 进度失败" => "Could not save .ghd progress",
    "SHA-256 校验异常" => "SHA-256 verification error",
    "无法为文件分配唯一名称" => "Could not assign a unique file name",
    "重命名线程失败" => "The rename worker failed",
    "完成重命名失败（可能被安全软件占用）" => "Could not finish renaming the file (it may be in use by security software)",
    "无法读取文件校验 SHA-256" => "Could not read the file for SHA-256 verification",
    "读取文件校验失败" => "Could not read the file for verification",
    "无效的重定向目标" => "Invalid redirect target",
    "无效的下载链接" => "Invalid download URL",
    "网络请求超时" => "Network request timed out",
    "TLS 证书校验失败" => "TLS certificate verification failed",
    "网络连接失败" => "Network connection failed",
    "网络错误" => "Network error",
    "读取帧长度失败" => "read frame len",
    "读取帧内容失败" => "read frame body",
    "解析帧 JSON 失败" => "decode frame json",
    "IPC 协议版本不匹配" => "IPC protocol version mismatch",
    "Tokio 运行时初始化失败" => "init tokio runtime failed",
    "创建浏览器管道失败" => "create browser pipe",
    "创建任务目录失败" => "create tasks dir failed",
    "创建草稿目录失败" => "create drafts dir failed",
    "等待顺序序列化失败" => "serialize waiting order failed",
    "无法读取配置文件，原文件已保留" => "Could not read the configuration file. The original file was kept",
    "配置序列化失败" => "serialize config failed",
    "凭据存储序列化失败" => "serialize secret store failed",
    "路径没有上级目录" => "path has no parent",
    "CreateMutexW 调用失败" => "CreateMutexW failed",
    "BCryptGenRandom 调用失败" => "BCryptGenRandom failed",
    "CryptProtectData 调用失败" => "CryptProtectData failed",
    "CryptUnprotectData 调用失败" => "CryptUnprotectData failed",
    "ConvertStringSecurityDescriptorToSecurityDescriptorW 调用失败" => "ConvertStringSecurityDescriptorToSecurityDescriptorW failed",
    "OpenProcessToken 调用失败" => "OpenProcessToken failed",
    "GetTokenInformation 调用失败" => "GetTokenInformation failed",
    "ConvertSidToStringSidW 调用失败" => "ConvertSidToStringSidW failed",
    "CreateWindowExW 调用失败" => "CreateWindowExW failed",
    ;
    "创建网络连接失败" => "Could not create the network connection",
    "创建直连失败" => "Could not create the direct connection",
}

// These messages use version, count, or countdown fields. ASCII-only checks
// keep prose that merely shares the beginning of a message out of the lookup.
fn unsigned(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn signed(value: &str) -> bool {
    unsigned(value.strip_prefix('-').unwrap_or(value))
}

fn decimal(value: &str) -> bool {
    let value = value.strip_prefix('-').unwrap_or(value);
    value.split_once('.').map_or_else(
        || unsigned(value),
        |(whole, fraction)| unsigned(whole) && unsigned(fraction),
    )
}

fn checksum_name(value: &str) -> bool {
    matches!(
        value,
        "MD5" | "SHA-1" | "SHA-224" | "SHA-256" | "SHA-384" | "SHA-512" | "CRC32"
    )
}

fn version(value: &str) -> bool {
    let mut parts = value.split('.');
    matches!((parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(major), Some(minor), Some(patch), None)
            if unsigned(major) && unsigned(minor) && unsigned(patch))
}

// Use only the relevant, small list of formats for each locale. The captured
// text is never sent back through message(), even when it is another UI label.
macro_rules! wrapped {
    ($text:expr, $chinese:expr; $($zh:literal, $zh_end:literal => $en:literal, $en_end:literal; $valid:expr,)*) => {{
        let text = $text;
        $(
            let (start, end, output_start, output_end) = if $chinese {
                ($en, $en_end, $zh, $zh_end)
            } else {
                ($zh, $zh_end, $en, $en_end)
            };
            if let Some(detail) = text.strip_prefix(start).and_then(|rest| rest.strip_suffix(end)) {
                if !detail.is_empty() && ($valid)(detail) {
                    return Some(format!("{output_start}{detail}{output_end}"));
                }
            }
        )*
    }};
}

fn any_detail(_: &str) -> bool {
    true
}

fn scheme(value: &str) -> bool {
    value.starts_with(|ch: char| ch.is_ascii_alphabetic())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+.-".contains(&byte))
}

fn route_host(value: &str) -> bool {
    !value.is_empty()
        && !value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || "/\\()?#@".contains(ch))
}

fn local_drive_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    matches!(bytes, [drive, b':', b'\\' | b'/', _, ..] if drive.is_ascii_alphabetic())
        && !value.chars().any(char::is_control)
}

fn dynamic(text: &str, chinese: bool) -> Option<String> {
    if let Some(translated) = diagnostic(text, chinese) {
        return Some(translated);
    }
    if let Some(translated) = connection_diagnostic(text, chinese) {
        return Some(translated);
    }
    if let Some(translated) = completion_prompt(text, chinese) {
        return Some(translated);
    }
    if let Some(translated) = storage_diagnostic(text, chinese) {
        return Some(translated);
    }
    if let Some(translated) = paired_values(text, chinese) {
        return Some(translated);
    }

    wrapped!(text, chinese;
        "无法打开文件 (错误码 ", ")" => "Could not open the file (error ", ")."; signed,
        "无法打开所在文件夹 (错误码 ", ")" => "Could not show the file (error ", ")."; signed,
        "无法打开文件夹 (错误码 ", ")" => "Could not open the folder (error ", ")."; signed,
        "启动界面失败：", "" => "Could not start the desktop app. ", ""; any_detail,
        "无法获取程序路径: ", "" => "Could not locate the executable. ", ""; any_detail,
        "更改开机自启动失败: ", "" => "Could not change the startup setting. ", ""; any_detail,
        "界面进程提前退出 (", ")" => "The desktop app exited early (", ")."; any_detail,
        "下载失败 · ", "，请在任务列表中查看详情" => "Failed · ", ". See the task list for details."; any_detail,
        "下载完成 · ", "" => "Finished · ", ""; any_detail,
        "预览 ", "" => "Preview ", ""; local_drive_path,
    );

    wrapped!(text, chinese;
        "无效的 IPC 帧大小: ", "" => "invalid ipc frame size: ", ""; unsigned,
        "无效的 IPC 帧长度: ", "" => "invalid ipc frame length: ", ""; unsigned,
        ".ghd 长度无效: ", " 字节" => "invalid .ghd length: ", " bytes"; unsigned,
        "首个分段起始位置为 ", "，预期为 0" => "first segment starts at ", ", expected 0"; unsigned,
        "等待确认 · ", " 秒" => "Awaiting confirmation · ", "s"; unsigned,
        "已确认 · ", " 秒" => "Confirmed · ", "s"; unsigned,
        "连接数应在 1 到 ", " 之间。" => "Use between 1 and ", " connections."; unsigned,
        "连接数应在 1 到 ", " 之间" => "Choose between 1 and ", " connections."; unsigned,
        "FTP 客户端失败 (curl 退出码 ", ")" => "FTP client failed (curl exit ", ")"; signed,
        "HTTP 请求错误 (", ")" => "HTTP request error (", ")"; unsigned,
        "服务器暂时不可用 (HTTP ", ")" => "Server temporarily unavailable (HTTP ", ")"; unsigned,
        "服务器内部错误 (HTTP ", ")" => "Internal server error (HTTP ", ")"; unsigned,
        "HTTP 请求失败 (", ")" => "HTTP request failed (", ")"; unsigned,
        "仅支持 HTTP/HTTPS 链接，不支持 ", "://" => "Only HTTP/HTTPS links are supported, not ", "://"; scheme,
        "包装链接使用了不支持的协议 (", ")" => "The wrapped link uses an unsupported scheme (", ")"; scheme,
        "", " 个任务的分类未能保存，请检查磁盘。" => "Could not save the category for ", " tasks. Check the disk."; unsigned,
        "GitHub 加速 (", ")" => "GitHub mirror (", ")"; route_host,
        "GitHub 自定义加速 (", ")" => "Custom GitHub mirror (", ")"; route_host,
        "HF 镜像 (", ")" => "HF mirror (", ")"; route_host,
        "可更新到 ", "" => "Version ", " available"; version,
        "发现新版本 ", "" => "Version ", " is available"; version,
        "已添加 ", " 项任务" => "Downloads added · ", ""; unsigned,
        "", " 项任务" => "Downloads · ", ""; unsigned,
        "预览     ", " 个链接" => "Preview     ", " links"; unsigned,
        "正在读取本地文件   ", "%" => "Reading file   ", "%"; unsigned,
        "请输入不大于 ", " 的非负整数。" => "Enter a whole number from 0 to ", "."; unsigned,
        "排队 · ", "" => "Queued · ", ""; unsigned,
        "已选 ", " 项" => "", " selected"; unsigned,
        "第 ", " 集" => "Episode ", ""; unsigned,
        "复制 ", "" => "Copy ", ""; checksum_name,
        "", " 一致" => "", " matches"; checksum_name,
    );
    None
}

fn completion_prompt(text: &str, chinese: bool) -> Option<String> {
    const EN: &str = "\r\nDownloads completed. Confirm this action before the countdown ends.";
    const ZH: &str = "\r\n下载已完成。请在倒计时结束前确认此操作。";
    let (input, output, preview, translated_preview) = if chinese {
        (EN, ZH, "Preview ", "预览 ")
    } else {
        (ZH, EN, "预览 ", "Preview ")
    };
    let action = text.strip_suffix(input)?;
    if let Some(path) = action
        .strip_prefix(preview)
        .filter(|path| local_drive_path(path))
    {
        return Some(format!("{translated_preview}{path}{output}"));
    }
    if !chinese && action == "退出 Ghost Downloader RS" {
        return Some(format!("Exit Ghost Downloader RS{output}"));
    }
    if matches!(
        action,
        "Exit Ghost Downloader RS"
            | "退出 Ghost Downloader RS"
            | "Sign out of Windows"
            | "注销 Windows"
            | "Shut down Windows"
            | "关闭计算机"
            | "Restart Windows"
            | "重启 Windows"
            | "Put Windows to sleep"
            | "使 Windows 进入睡眠"
    ) {
        return Some(format!("{}{output}", exact(action, chinese)?));
    }
    None
}

fn connection_diagnostic(text: &str, chinese: bool) -> Option<String> {
    let (input, output) = if chinese {
        ("bind 127.0.0.1:", "绑定 127.0.0.1:")
    } else {
        ("绑定 127.0.0.1:", "bind 127.0.0.1:")
    };
    if let Some(rest) = text.strip_prefix(input) {
        let (port, detail) = rest.split_once(if chinese { " failed: " } else { " 失败: " })?;
        let label = if chinese { " 失败: " } else { " failed: " };
        return (unsigned(port) && !detail.is_empty())
            .then(|| format!("{output}{port}{label}{detail}"));
    }

    let (prefix, rest) = if let Some(rest) = text.strip_prefix("127.0.0.1:") {
        ("127.0.0.1:", rest)
    } else {
        ("[::1]:", text.strip_prefix("[::1]:")?)
    };

    let (zh, en) = if prefix == "127.0.0.1:" {
        (" 绑定失败: ", " could not bind: ")
    } else {
        (" 已被占用: ", " is already in use: ")
    };
    let (port, detail) = rest.split_once(if chinese { en } else { zh })?;
    (unsigned(port) && !detail.is_empty()).then(|| {
        let label = if chinese { zh } else { en };
        format!("{prefix}{port}{label}{detail}")
    })
}

fn storage_diagnostic(text: &str, chinese: bool) -> Option<String> {
    let (start, rest) = text.split_once(' ')?;
    let (start, rest, is_path) = if chinese {
        match start {
            "serialize" => {
                let (kind, detail) = rest.split_once(' ')?;
                let label = match kind {
                    "task" => "序列化任务",
                    "draft" => "序列化草稿",
                    _ => return None,
                };
                (label, detail, false)
            }
            "create" => match rest.strip_prefix("dir ") {
                Some(path) => ("创建文件夹", path, true),
                None => ("创建文件", rest, true),
            },
            "write" => ("写入文件", rest, true),
            "sync" => ("同步文件", rest, true),
            "replace" => ("替换文件", rest, true),
            _ => return None,
        }
    } else {
        match start {
            "序列化任务" => ("serialize task", rest, false),
            "序列化草稿" => ("serialize draft", rest, false),
            "创建文件夹" => ("create dir", rest, true),
            "创建文件" => ("create", rest, true),
            "写入文件" => ("write", rest, true),
            "同步文件" => ("sync", rest, true),
            "替换文件" => ("replace", rest, true),
            _ => return None,
        }
    };
    let (input, output) = if chinese {
        (" failed: ", " 失败: ")
    } else {
        (" 失败: ", " failed: ")
    };
    let (target, detail) = rest.split_once(input)?;
    let valid_target = if is_path {
        local_drive_path(target) || target.starts_with(r"\\")
    } else {
        !target.is_empty()
            && target
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    };
    (valid_target && !detail.is_empty()).then(|| format!("{start} {target}{output}{detail}"))
}

fn two_values<'a>(
    text: &'a str,
    start: &str,
    between: &str,
    end: &str,
    valid: impl Fn(&str) -> bool,
) -> Option<(&'a str, &'a str)> {
    let (first, second) = text
        .strip_prefix(start)?
        .strip_suffix(end)?
        .split_once(between)?;
    (!first.is_empty() && !second.is_empty() && valid(first) && valid(second))
        .then_some((first, second))
}

fn paired_values(text: &str, chinese: bool) -> Option<String> {
    macro_rules! pair {
        ($zh:literal, $zh_middle:literal, $zh_end:literal => $en:literal, $en_middle:literal, $en_end:literal; $valid:expr) => {
            let (start, middle, end, out_start, out_middle, out_end) = if chinese {
                ($en, $en_middle, $en_end, $zh, $zh_middle, $zh_end)
            } else {
                ($zh, $zh_middle, $zh_end, $en, $en_middle, $en_end)
            };
            if let Some((left, right)) = two_values(text, start, middle, end, $valid) {
                return Some(format!("{out_start}{left}{out_middle}{right}{out_end}"));
            }
        };
    }

    pair!("下载内容不完整: 预期 ", " 字节，实际 ", " 字节"
        => "Incomplete download: expected ", " bytes, received ", " bytes"; unsigned);
    pair!("文件 SHA-256 校验不匹配 (预期 ", ", 实际 ", ")"
    => "File SHA-256 mismatch (expected ", ", got ", ")"; |value: &str| {
        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
    });
    pair!("已添加 ", " 项，", " 项未添加"
        => "Added ", " · Skipped ", ""; unsigned);
    pair!("请输入 ", " 到 ", " 之间的整数"
        => "Enter an integer from ", " to ", "."; signed);
    pair!("请输入 ", " 到 ", " 之间的数字"
        => "Enter a number from ", " to ", "."; decimal);
    pair!(".ghd 分段过多: ", " > ", "" => "too many .ghd segments: ", " > ", ""; unsigned);
    pair!("末尾分段结束位置为 ", "，预期为 ", ""
        => "last segment ends at ", ", expected ", ""; unsigned);
    pair!("分段不连续: ", " != ", "" => "non-contiguous segments: ", " != ", ""; unsigned);
    pair!("创建命名管道 ", " 失败: ", "" => "create named pipe ", " failed: ", ""; any_detail);
    None
}
