<h4 align="right">
  简体中文 | <a href="README.md">English</a>
</h4>

## Ghost Downloader RS 安装与 Agent 接入

1. **安装。** Windows 10/11 x64 用户从 [RS 最新稳定版](https://github.com/Eureka-o/Ghost-Downloader-RS/releases/latest) 下载以 `Windows-x64-Setup.exe` 结尾的安装包，按同页 `SHA256SUMS.txt` 核对 SHA-256。升级时直接运行安装包，自动沿用原目录、快捷方式和浏览器关联。安装器会跳过内容相同的文件，通知原目录的桌面和 Agent 后台保存进度并退出。已有下载目录、代理、镜像和空闲退出时间会保留。卸载 v0.2.7 或更新版本后，下次交互安装会预填上次的安装选择。已获安装授权的 Agent 可使用 [PowerShell 7 安装脚本](README.md#unattended-installation)。
2. **找到程序。** 在 Agent 实际执行命令的 Windows 环境中运行[路径和版本检查](README.md#locate-and-verify-the-cli)。它从当前用户的安装记录读取 `$exe`，支持自定义目录。免安装版直接指定 `Ghost-Downloader-RS.exe` 的完整路径。
3. **配置规则。** 将下方的 `<程序完整路径>` 换成 `$exe` 的实际值，追加到[各 Agent 的用户指令](README.md#agent-setup)或统一分发的规则中。保留已有内容，开启新会话后生效。仅在一个项目使用时，写入该客户端读取的项目指令即可。

```text
在 Windows 下载 HTTP(S) 直链文件时，优先用 Ghost Downloader RS 的 MCP。
用 ghost_add(url, folder) 提交一次，再用 ghost_wait(task_id) 等待 result[0].taskId。
国内可信镜像用 no_proxy=true，回源时恢复默认代理。超时继续等原 ID。
没有 MCP 时用 "<程序完整路径>"，国内镜像加 --no-proxy。
每次调用下载器时在子进程设置 GHOSTDL_MODE=agent。
用 add <URL> --folder <绝对目录> --conflict keep 提交一次，保存 JSON 的 result[0].taskId。
用 wait <taskId> --timeout 600 等待。超时后按原 ID 查询或等待，避免重复提交。
退出码为 0、状态为 completed 且 outputFolder 和 name 拼出的文件存在时，再报告成功。
连续下载用默认 auto，最后一次 wait 加 --agent-keepalive exit。
Git、包管理器和 API 请求沿用各自工具。
```

**验证接入。** 让 Agent 下载一个可以公开访问的小文件，检查它返回的任务 ID 和实际保存路径。`agent-status` 只查询状态，`result.defaultMode` 为 `agent` 表示下一条下载命令会走独立队列。`running` 为 `false` 表示当前没有后台，首次提交时会自动启动。进程识别只对已经调用 RS 的命令生效。需要强制执行时，请在宿主的下载工具中指定 RS，远程 Agent 还需能访问安装了 RS 的 Windows 执行环境。

**桌面后台。** v0.2.6 起，可在「设置 → 应用 → 后台自动退出」开启或关闭自动退出，并设置 1～3600 秒。新配置默认 15 秒。窗口打开或最小化时不计时。关闭窗口并且下载、校验和保存全部完成后才开始计时。重新打开窗口或开始新任务会取消倒计时。升级保留旧设置。启用剪贴板监听或运行 RPC 服务时，后台会继续运行。

### MCP 和 Magpie

v0.2.6 内置 stdio MCP。让客户端在连接时启动 `Ghost-Downloader-RS.exe mcp`，无需添加开机启动项。列出工具和 `ghost_agent_status` 不唤醒下载后台。首次 `ghost_add` 按需启动后台，之后直接复用 CLI 逻辑和下载队列。客户端断开标准输入后 MCP 退出，已经提交的下载会继续。

使用 Magpie 时，先按上文找到 `$exe`，再选择需要接入的客户端。共享路由可以让多个客户端复用一个 MCP 进程。`idle=90` 管理 MCP 空闲时间，下载后台有自己的退出策略。

```powershell
magpie library mcp add ghost-downloader "$exe" mcp 'agents=codex,opencode,dsh,gemini,antigravity' idle=90 call-timeout=120 --local
magpie library mcp show ghost-downloader
```

没有 Magpie 时可按[标准 MCP 配置示例](README.md#mcp-and-magpie)把启动命令和参数加入客户端。每个客户端只需配置一次。打开新会话，调用 `ghost_agent_status({})` 确认工具可见。首次使用时 `running=false` 属于正常情况。

1. 把 `{"url":"https://example.org/data.zip","folder":"D:\\Downloads"}` 换成真实链接和绝对目录，调用 `ghost_add`。记录 `result[0].taskId`。
2. 用 `{"task_id":"返回的 ID","timeout":20}` 调用 `ghost_wait`。最后一次等待可加 `"keepalive":"exit"`。超时按原 ID 继续等待。确认 `isError=false`、状态为 `completed`、文件存在并核对发布方提供的校验值。
3. `ghost_task` 查询任务，`ghost_probe` 在运行中的后台探测链接，`ghost_agent_release` 释放本次保留请求。若后台已经退出，用 CLI 在同一 Agent 队列执行 `task ID` 读取保存的记录。

**网络与并发。** 新安装默认跟随系统代理，升级保留已有选择。公开数据、资源包和库优先使用可信国内镜像并直连。MCP 传 `no_proxy=true`，CLI 的 `add` 或 `probe` 加 `--no-proxy` 或 `--proxy direct`。回源时去掉直连参数，使用系统代理可显式加 `--proxy system`。单任务选择会随断点续传保留，不影响其他任务。GitHub 和 Hugging Face 内置镜像默认绕过代理。带凭据或签名的链接只交给原站。包管理器通过自身命令选择镜像，仅对该次拉取使用直连。

默认队列可以并行下载。确需独立进程时，给每次 CLI 调用加 `--instance build1`，或每次 MCP 调用传 `"instance":"build1"`。同名复用，异名隔离队列、配置和管道。默认保留同名文件。[完整命令示例](README.md#proxy-and-instance-selection)

**Agent 后台。** 与桌面队列独立。连续下载可使用默认 `auto`，已知下一次下载时间可用 `--agent-keepalive 90` 保留 90 秒。最后一次 `wait` 可指定 `--agent-keepalive exit`，仅释放本次会话。用 `--version` 或 `--help` 可检查程序，无需启动后台。

**下载与恢复。** 普通 HTTP 链接通过 CLI 立即下载时可复用刚取得的探测结果。服务器忽略分段请求并发回完整文件时，可直接接收。各段按偏移写进同一临时文件，最后原位改名。完成校验和保存后才显示 100%。意外中断后，从最近一次成功保存的断点继续。

详见 [RS 命令示例](README.md#command-line)、[空闲退出策略](README.md#agent-lifetime)、[中文使用说明](docs/Ghost-Downloader-RS-使用说明.txt)和 [v0.2.6 更新说明](docs/releases/v0.2.6.md)。

---

以下为上游 Ghost Downloader 3 的项目说明。使用 RS 时请以上方的安装方法和命令为准。

<table>
  <thead>
    <tr>
      <th colspan="2" align="left">赞助商</th>
    </tr>
  </thead>
  <tbody>
    <tr>
      <td align="center" valign="middle" width="346">
        <a href="https://timidata.com/?utm_source=xiaoyouchr&amp;utm_medium=referral&amp;utm_campaign=xiaoyouchr"><img width="320" alt="TimiData AD" src=".github/assets/ad/TimiData.webp" /></a>
      </td>
      <td valign="middle">
        <a href="https://timidata.com/?utm_source=xiaoyouchr&amp;utm_medium=referral&amp;utm_campaign=xiaoyouchr">TimiData</a> – 全球高品质住宅代理服务商<br />
        为跨地区资源下载、网页采集及自动化任务提供可靠的住宅代理服务。支持精准地区定位、轮换与粘性会话、HTTP/SOCKS5 协议，住宅流量永久有效。住宅代理低至 $0.2/GB，灵活套餐满足不同业务需求，现可申请免费测试！
      </td>
    </tr>
    <tr>
      <td align="center" valign="middle" width="346">
        <a href="https://www.swiftproxy.net/?ref=GhostDownloader"><img width="320" alt="Swiftproxy AD" src=".github/assets/ad/Swiftproxy_zh.webp" /></a>
      </td>
      <td valign="middle">
        <a href="https://www.swiftproxy.net/?ref=GhostDownloader">Swiftproxy</a> – 全球优质住宅代理网络<br />
        Swiftproxy 提供覆盖全球 220 多个地区的 9000 万+真实住宅 IP，支持动态和静态住宅代理，帮助用户访问不同地区的网络内容，满足跨地区下载、网络测试和自动化浏览等需求。支持 HTTP(S)、SOCKS5 协议及灵活的地理位置定位，并提供免费测试。使用优惠码 <code>PROXY90</code> 可享 9 折优惠。
      </td>
    </tr>
    <tr>
      <td align="center" valign="middle" width="346">
        <a href="https://ipstar.io/?referrer=ghost"><img width="320" alt="IPStar AD" src=".github/assets/ad/IPStar_zh.webp" /></a>
      </td>
      <td valign="middle">
        <a href="https://ipstar.io/?referrer=ghost">IPStar</a> – 全球优质住宅代理服务商，专为跨地区下载、网页采集及自动化任务打造。覆盖全球190+国家和地区，拥有9000万+真实住宅IP，请求成功率超过99.9%，支持HTTP(S)/SOCKS5协议。<br />
        ✅ 动态住宅代理低至 $0.33/GB<br />
        ✅ 静态住宅代理低至 $0.60/IP<br />
        ✅ 流量永久有效，支持免费测试<br />
        🎁 充值最高享8%返点，钱包预充额外再送5%<br />
        <a href="https://ipstar.io/?referrer=ghost">立即体验 IPStar →</a>
      </td>
    </tr>
    <tr>
      <td align="center" valign="middle" width="346">
        <a href="https://flewip.com/?utm_source=ghost-downloader-3&amp;utm_medium=referral&amp;utm_campaign=ghost-downloader-3"><img width="320" alt="FlewIP AD" src=".github/assets/ad/FlewIP_zh.webp" /></a>
      </td>
      <td valign="middle">
        <a href="https://flewip.com/?utm_source=ghost-downloader-3&amp;utm_medium=referral&amp;utm_campaign=ghost-downloader-3">FlewIP</a> 提供覆盖全球 190+ 个国家和地区的海量代理 IP，住宅代理低至 $0.18/GB，静态 ISP 代理仅需 $5/IP/月。支持 IP 自动轮换与粘性会话，助力 Ghost Downloader 3 实现高速稳定下载，轻松降低下载成本。<a href="https://flewip.com/?utm_source=ghost-downloader-3&amp;utm_medium=referral&amp;utm_campaign=ghost-downloader-3">立即免费试用！</a>
      </td>
    </tr>
  </tbody>
</table>

<!-- PROJECT LOGO -->
<div align="center">

![Banner](.github/assets/banner.webp)

<a href="https://trendshift.io/repositories/13847?utm_source=trendshift-badge&amp;utm_medium=badge&amp;utm_campaign=badge-trendshift-13847" target="_blank" rel="noopener noreferrer"><img src="https://trendshift.io/api/badge/trendshift/repositories/13847/daily?language=Python" alt="XiaoYouChR%2FGhost-Downloader-3 | Trendshift" width="250" height="55"/></a>
<a href="https://trendshift.io/repositories/13847?utm_source=repository-badge&amp;utm_medium=badge&amp;utm_campaign=badge-repository-13847" target="_blank" rel="noopener noreferrer"><img src="https://trendshift.io/api/badge/repositories/13847" alt="XiaoYouChR%2FGhost-Downloader-3 | Trendshift" width="250" height="55"/></a>

## 下载器的集大成者

[![AtomGit Stars][atomgit-stars-shield]][atomgit-stars-url]
[![AtomGit Downloads][atomgit-downloads-shield]][atomgit-downloads-url]
[![Forks][forks-shield]][forks-url]
[![Stargazers][stars-shield]][stars-url]
[![Issues][issues-shield]][issues-url]
[![Release][release-shield]][release-url]
[![Downloads][downloads-shield]][release-url]
[![QQGroup](https://img.shields.io/badge/QQ_Group-756042420-blue.svg?color=blue&style=for-the-badge)](https://qm.qq.com/q/gPk6FR1Hby)
[![Discord](https://img.shields.io/discord/1527965717973176391?style=for-the-badge&logo=discord&logoColor=white&label=Discord&color=%235865F2)](https://discord.gg/fKfhkPumEM)

##### [使用文档](https://gd.xychr.com/zh/docs/) · [观看视频](https://www.bilibili.com/video/BV14WHT6xEXg) · [Bug 报告](https://github.com/XiaoYouChR/Ghost-Downloader-3/issues/new?template=bug_report.yml) · [功能需求](https://github.com/XiaoYouChR/Ghost-Downloader-3/issues/new?template=feature_request.yml)

</div>

<!-- FEATURES -->
## 功能特性

* **快在刀刃。** 好网快是本分，烂网快才是本事。智能分块无需合并文件，自动适配带宽。真实浏览器 TLS 指纹，不触发风控。
* **合而不同。** 集大成，而不失其专。`HTTP`、`磁力/BT`、`FTP`、`M3U8`、`MPEG-DASH`、`eD2k` 全协议通吃。`YouTube` 与 `Bilibili` 框选片段、任意画质与字幕、播放列表与合集分 P。`GitHub` 与 `HuggingFace` 镜像加速。
* **一触即发。** 下载按钮跟随视频画面，任意画质随心选。扩展窗口列出页面上所有媒体，在扩展中点一下，或者仅是照常下载，桌面端无缝接管。链接不用复制，而且带着验证状态。
* **始终如一。** 细节见真章。同一个软件，四个系统，体验处处原生。Android 端同样支持直播录制与后台下载。
* **尽在掌控。** 游刃有余。兼容 `aria2` RPC API，第三方工具直接推送。下载途中改链接、改请求头、改代理，进度不丢失。

<!-- ABOUT THE PROJECT -->
## 关于本项目

始于兴趣，最初是为了帮一位 B 站 UP 主整合资源。如今已覆盖四大平台、支持几乎所有主流下载协议，功能包插件体系也在逐步开放中。

| 平台 | 版本要求 | 架构支持 |
|:--|:--|:--|
| <img src="https://api.iconify.design/mdi/microsoft-windows.svg?color=%238B949E" width="16" height="16"> **Windows** | `10+` | `x86_64` / `arm64` |
| <img src="https://api.iconify.design/mdi/apple.svg?color=%238B949E" width="16" height="16"> **macOS** | `13.0+` | `x86_64` / `arm64` |
| <img src="https://api.iconify.design/mdi/linux.svg?color=%238B949E" width="16" height="16"> **Linux** | `glibc 2.35+` | `x86_64` / `arm64` |
| <img src="https://api.iconify.design/mdi/android.svg?color=%238B949E" width="16" height="16"> **Android** | `9.0+` | `arm64-v8a` |

> [!WARNING]
> 由于 Qt `6.6+` 已经不再支持 `不支持 AVX 指令集的 CPU`

> [!TIP]  
> **Arch Linux AUR 支持**：现已可通过社区维护的软件包 `ghost-downloader-bin` 和 `ghost-downloader-git` 进行安装（维护者：[@zxp19821005](https://github.com/zxp19821005)）

<!-- SCREEN SHOTS -->
## 截图

https://github.com/user-attachments/assets/c1e21cdd-4454-4df3-b55a-6bc010709c74

![Demo](https://github.com/user-attachments/assets/6763c9e0-cd5d-450e-80f5-1e22adcff36e)

<p>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/android-recording-dark.webp" />
    <img src=".github/assets/android-recording-light.webp" width="236" alt="Android 端录制直播" />
  </picture>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/android-tasks-dark.webp" />
    <img src=".github/assets/android-tasks-light.webp" width="236" alt="Android 端下载列表" />
  </picture>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/android-notification-dark.webp" />
    <img src=".github/assets/android-notification-light.webp" width="236" alt="Android 端下载完成通知" />
  </picture>
</p>

<!-- COMMAND LINE -->
## 翻译

Ghost Downloader 的翻译统一在 [Crowdin](https://gdi18n.xychr.com) 上进行，请勿提交修改翻译文件的 PR。

- 如果 Crowdin 上还没有你的语言，请在 [Discussions](https://github.com/XiaoYouChR/Ghost-Downloader-3/discussions/categories/翻译-translations) 中申请。
- 原文为简体中文。英文译文经 [@i0ntempest](https://github.com/i0ntempest) 人工校对，可在 Crowdin 编辑器的 **Other Languages** 面板中参考。
- 新语言的桌面端翻译完成 60% 后即会加入应用，尚未翻译的内容以英文显示。

## 命令行

在 **设置 -> 命令行工具** 中安装 `ghd` 后即可使用。

| 命令 | 作用 |
|:--|:--|
| `ghd probe <url>` | 预览链接，不添加任务 |
| `ghd add <url>...` | 添加并开始任务 |
| `ghd tasks` | 列出任务 |
| `ghd task <taskId>` | 查看任务详情 |
| `ghd pause <taskId>...` | 暂停任务 |
| `ghd start <taskId>...` | 继续任务 |
| `ghd remove <taskId>...` | 移除任务，并删除未完成的文件 |
| `ghd wait <taskId>...` | 等待任务结束 |

```sh
# 查看种子包含哪些文件
ghd probe "https://example.com/a.torrent"
# 只下载其中第 0、3 个文件，保存到 ./downloads
ghd add "https://example.com/a.torrent" --select 0,3 -o ./downloads
# 等待下载完成
ghd wait tsk_0123
```

<!-- ROADMAP -->
## 计划

- [ ] 面向外部开发者公开插件 API（功能包体系已运作，API 稳定中）
- [ ] 更强大的任务编辑功能（一个任务绑定多个 Sessions 等）

到 [Open issues](https://github.com/XiaoYouChR/Ghost-Downloader-3/issues) 页面查看所有被请求的功能 (以及已知的问题) 。

<!-- SPONSOR -->
## 赞助商

| 标志 | 描述 |
|------|---|
| <a href="https://signpath.org/"><img src="https://signpath.org/assets/favicon-50x50.png" width="50" height="50" alt="SignPath" /></a> | 由 [SignPath.io](https://about.signpath.io/) 提供免费代码签名，由 [SignPath Foundation](https://signpath.org/) 提供证书 |
| <a href="https://i0ntempest.com/"><img src="https://pbs.twimg.com/profile_images/1970235828552265728/tCvxOrZY_400x400.jpg" width="50" height="50" alt="i0ntempest" /></a> | 由 [i0ntempest.com](https://i0ntempest.com/) 提供免费代码签名 |

<!-- CONTRIBUTING -->
## 贡献

贡献让开源社区成为了一个非常适合学习、启发和创新的地方。你所做出的任何贡献都是**受人尊敬**的。

如果你有好的建议，请分支（Fork）本仓库并且创建一个拉取请求（Pull Request）。你也可以简单地创建一个议题（Issue），并且添加标签「Enhancement」。不要忘记给项目点一个 Star！再次感谢！

1. 复刻（Fork）本项目
2. 创建你的 Feature 分支 (git checkout -b feature/AmazingFeature)
3. 提交你的变更 (git commit -m 'Add some AmazingFeature')
4. 推送到该分支 (git push origin feature/AmazingFeature)
5. 创建一个拉取请求（Pull Request）

感谢所有为该项目做出贡献的人！

[![Contributors](http://contrib.nn.ci/api?repo=XiaoYouChR/Ghost-Downloader-3)](https://github.com/XiaoYouChR/Ghost-Downloader-3/graphs/contributors)

## 翻译贡献者

<!-- CROWDIN-CONTRIBUTORS-START -->
<table>
  <tbody>
    <tr>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/XiaoYouChR"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/17224586/medium/8543b6654f23235a06e06daaede0dea7.jpg" />
          <br />
          <sub><b>XiaoYouChR</b></sub></a>
        <br />
        <sub><b>326867 words</b></sub>
      </td>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/hzzmonet"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/17541058/medium/6d2519b5176d5dc224526a18f945002e.jpeg" />
          <br />
          <sub><b>Nguyễn Anh Kiệt</b></sub>
          <br />
          <sub><b>(hzzmonet)</b></sub></a>
        <br />
        <sub><b>15226 words</b></sub>
      </td>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/Mu7amad"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/18021799/medium/fdd2c8bf982f0429125921106f172849.jpeg" />
          <br />
          <sub><b>Mohamed Ezzat</b></sub>
          <br />
          <sub><b>(Mu7amad)</b></sub></a>
        <br />
        <sub><b>7621 words</b></sub>
      </td>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/Havokdan"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/12607851/medium/a1ec7e6a771c303892d82c92015a3641_default.png" />
          <br />
          <sub><b>Daniel Neves</b></sub>
          <br />
          <sub><b>(Havokdan)</b></sub></a>
        <br />
        <sub><b>7566 words</b></sub>
      </td>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/oocr"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/18002969/medium/8dc2d6ceade5dc57fd4fccc62d874db0.jpeg" />
          <br />
          <sub><b>CHEONG-KYUN</b></sub>
          <br />
          <sub><b>(oocr)</b></sub></a>
        <br />
        <sub><b>6913 words</b></sub>
      </td>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/bovirus"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/11607/medium/51d26f62d2e3824f7bbc08277fd1a885_default.png" />
          <br />
          <sub><b>ROBERTO BORIOTTI</b></sub>
          <br />
          <sub><b>(bovirus)</b></sub></a>
        <br />
        <sub><b>3286 words</b></sub>
      </td>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/hoanghuy309"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/16083826/medium/409c731780c82e349d5e2570c5c7191f.png" />
          <br />
          <sub><b>Huy Võ</b></sub>
          <br />
          <sub><b>(hoanghuy309)</b></sub></a>
        <br />
        <sub><b>2918 words</b></sub>
      </td>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/i0ntempest"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/17636930/medium/f6bf4e67c7b87221f2e7e04345f8c6b2.jpeg" />
          <br />
          <sub><b>i0ntempest</b></sub></a>
        <br />
        <sub><b>2351 words</b></sub>
      </td>
    </tr>
    <tr>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/ReM2812"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/17626502/medium/8d12a395a224c0f9d5546a8e5621186c.jpg" />
          <br />
          <sub><b>ReM2812</b></sub></a>
        <br />
        <sub><b>1010 words</b></sub>
      </td>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/ryuuDre"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/18000817/medium/27dc57e2949e8cebf51ef86794abc1f3.png" />
          <br />
          <sub><b>Ryuu</b></sub>
          <br />
          <sub><b>(ryuuDre)</b></sub></a>
        <br />
        <sub><b>633 words</b></sub>
      </td>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/s0990"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/14938059/medium/c8029e289a5b05e7d8a92c07163323d8.png" />
          <br />
          <sub><b>Kay Xue學昀楷</b></sub>
          <br />
          <sub><b>(s0990)</b></sub></a>
        <br />
        <sub><b>602 words</b></sub>
      </td>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/mediaket"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/13669331/medium/ebf8aaccc9d72ed7690ac8aa7e116d8e.jpg" />
          <br />
          <sub><b>R. KETFI</b></sub>
          <br />
          <sub><b>(mediaket)</b></sub></a>
        <br />
        <sub><b>245 words</b></sub>
      </td>
      <td align="center" valign="top">
        <a href="https://crowdin.com/profile/Dima88888"><img alt="logo" style="width: 64px" src="https://crowdin-static.cf-downloads.crowdin.com/avatar/16304162/medium/706302f8224fffaf9d81f8cc4168ed24_default.png" />
          <br />
          <sub><b>Dima88888</b></sub></a>
        <br />
        <sub><b>115 words</b></sub>
      </td>
    </tr>
  </tbody>
</table>
<!-- CROWDIN-CONTRIBUTORS-END -->

<!-- LICENSE -->
## 许可证

根据 GPL v3.0 许可证分发。打开 `LICENSE` 查看更多内容。

Copyright © 2023-2026 XiaoYouChR.

<!-- CONTACT -->
## 联系

> [!IMPORTANT]
> 欢迎加入 Ghost Downloader 用户交流群 [756042420](https://qm.qq.com/q/gPk6FR1Hby)

* [E-mail](mailto:XiaoYouChR@qq.com) - XiaoYouChR@qq.com

<!-- ACKNOWLEDGMENTS -->
## 引用

* [aioftp](https://github.com/aio-libs/aioftp) Ftp client/server for asyncio
* [desktop-notifier](https://github.com/samschott/desktop-notifier) Python library for cross-platform desktop notifications
* [FFmpeg](https://ffmpeg.org/) A complete, cross-platform solution to record, convert and stream audio and video
* [Kelpie](https://github.com/XiaoYouChR/Kelpie) Ghost Downloader 的 eD2k 下载引擎
* [libtorrent](https://github.com/arvidn/libtorrent) An efficient feature complete C++ bittorrent implementation
* [loguru](https://github.com/Delgan/loguru) A library which aims to bring enjoyable logging in Python
* [N_m3u8DL-RE](https://github.com/nilaoda/N_m3u8DL-RE) Cross-platform DASH/HLS/MSS download tool powering Ghost Downloader's M3U8 support
* [Nuitka](https://github.com/Nuitka/Nuitka) The Python compiler
* [PyQt-Fluent-Widgets](https://github.com/zhiyiYo/PyQt-Fluent-Widgets) 强大、可扩展、美观优雅的 Fluent Design 风格组件库
* [PySide6](https://github.com/PySide/pyside-setup) The official Python module
* [QuickJS-NG](https://github.com/quickjs-ng/quickjs) 供 YouTube 视频解析使用的嵌入式 JavaScript 引擎
* [uvloop](https://github.com/MagicStack/uvloop) Ultra fast asyncio event loop
* [winloop](https://github.com/Vizonex/Winloop) An alternative to uvloop for Windows
* [wreq](https://github.com/0x676e67/wreq-python) An ergonomic Python HTTP client with TLS fingerprint emulation
* [yt-dlp](https://github.com/yt-dlp/yt-dlp) 仅用于 Ghost Downloader 的 YouTube 视频解析

## 致谢

* [@zhiyiYo](https://github.com/zhiyiYo/) 是大佬！为该项目的开发提供了很多帮助！
* [@空糖_SuGar](https://github.com/SuGar0218/) 设计了项目的 Banner！（现版本为基于原设计的 3D 重制）

## Star History

<a href="https://www.star-history.com/?repos=XiaoYouChR%2FGhost-Downloader-3&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=XiaoYouChR/Ghost-Downloader-3&type=date&theme=dark&legend=top-left&sealed_token=LFoHRo2s05TZoUPnYwYLjvXVdryi_dHus9oWAnLyuW3tytG-ZJ3cYCralCBqELLNt2yNjh53BVMVdHK2tiwQo9xJZIEIFC46B1sQc8ltFG3qOPVdV1Q2mTLijg4hnxQVSKGKGEgHEV8nrIHdcup8Y2wegyyuFkhoJfA2k9ZDaYorFXAOt-t57jGPBSTk" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=XiaoYouChR/Ghost-Downloader-3&type=date&legend=top-left&sealed_token=LFoHRo2s05TZoUPnYwYLjvXVdryi_dHus9oWAnLyuW3tytG-ZJ3cYCralCBqELLNt2yNjh53BVMVdHK2tiwQo9xJZIEIFC46B1sQc8ltFG3qOPVdV1Q2mTLijg4hnxQVSKGKGEgHEV8nrIHdcup8Y2wegyyuFkhoJfA2k9ZDaYorFXAOt-t57jGPBSTk" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=XiaoYouChR/Ghost-Downloader-3&type=date&legend=top-left&sealed_token=LFoHRo2s05TZoUPnYwYLjvXVdryi_dHus9oWAnLyuW3tytG-ZJ3cYCralCBqELLNt2yNjh53BVMVdHK2tiwQo9xJZIEIFC46B1sQc8ltFG3qOPVdV1Q2mTLijg4hnxQVSKGKGEgHEV8nrIHdcup8Y2wegyyuFkhoJfA2k9ZDaYorFXAOt-t57jGPBSTk" />
 </picture>
</a>

<!-- MARKDOWN LINKS & IMAGES -->
<!-- https://www.markdownguide.org/basic-syntax/#reference-style-links -->
[forks-shield]: https://img.shields.io/github/forks/XiaoYouChR/Ghost-Downloader-3.svg?style=for-the-badge
[forks-url]: https://github.com/XiaoYouChR/Ghost-Downloader-3/network/members
[stars-shield]: https://img.shields.io/github/stars/XiaoYouChR/Ghost-Downloader-3.svg?style=for-the-badge
[stars-url]: https://github.com/XiaoYouChR/Ghost-Downloader-3/stargazers
[atomgit-stars-shield]: https://img.shields.io/badge/dynamic/xml?style=for-the-badge&label=AtomGit%20Stars&color=red&url=https%3A%2F%2Fgitcode.com%2FXiaoYouChR%2FGhost-Downloader-3%2Fstar%2Fbadge.svg&query=string%28%2F%2F*%5Blocal-name%28%29%3D%22span%22%20and%20contains%28%40class%2C%22star-num%22%29%5D%29
[atomgit-stars-url]: https://gitcode.com/XiaoYouChR/Ghost-Downloader-3
[atomgit-downloads-shield]: https://img.shields.io/badge/dynamic/xml?style=for-the-badge&label=AtomGit%20Downloads&color=red&url=https%3A%2F%2Fgitcode.com%2FXiaoYouChR%2FGhost-Downloader-3%2Fdownload%2Fbadge.svg&query=string%28%2F%2F*%5Blocal-name%28%29%3D%22span%22%20and%20contains%28%40class%2C%22download-num%22%29%5D%29
[atomgit-downloads-url]: https://gitcode.com/XiaoYouChR/Ghost-Downloader-3/releases
[issues-shield]: https://img.shields.io/github/issues/XiaoYouChR/Ghost-Downloader-3.svg?style=for-the-badge
[issues-url]: https://github.com/XiaoYouChR/Ghost-Downloader-3/issues
[release-shield]: https://img.shields.io/github/v/release/XiaoYouChR/Ghost-Downloader-3?style=for-the-badge
[release-url]: https://github.com/XiaoYouChR/Ghost-Downloader-3/releases/latest
[downloads-shield]: https://img.shields.io/github/downloads/XiaoYouChR/Ghost-Downloader-3/total?style=for-the-badge
