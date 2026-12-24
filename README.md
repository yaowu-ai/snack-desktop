# Snack Desktop

**Snack Desktop 是企业增长团队 AI 工作台 [Snack](https://snack.mechlabs.cn/) 的桌面客户端，支持 macOS（Apple 芯片和 Intel）和 Windows x64。**

适合已经在用 Snack 的增长、运营和经营团队。Snack Desktop 在本地窗口里打开 Snack 工作台，并在本机多做几件事：

- **录会议**：同时录麦克风和电脑播放的会议声音。macOS 用 ScreenCaptureKit，Windows 用 WASAPI loopback。
- **本地转写**：用内置的 Python 运行时跑 FunASR 中文语音模型（识别、断句、标点、区分说话人），转写在本机生成。模型有几 GB，只在你点了安装后才下载。
- **桌面集成**：系统通知、全局快捷键、`snack://` 深链接、自动更新。

<!-- TODO: demo GIF（开始录会议 → 录音卡片 → 本地转写结果） -->

### 现在就能试

1. 到 [Releases](https://github.com/yaowu-ai/snack-desktop/releases/latest) 下载安装包：macOS（通用版，同时支持 Apple 芯片和 Intel）选 `Snack_<版本>_macos_universal.dmg`，Windows 选 `Snack_<版本>_windows_x64.exe`。
2. 安装后打开。第一次录会议时，macOS 会请求麦克风、系统录音和录屏权限，按提示允许。
3. 想从源码跑：装好 Node.js 22 和 Rust（Snack Desktop 基于 Tauri 2），`npm install`，在 `.env` 里填 `SNACK_HOST`，再 `npm run dev`。细节见下方「本地开发及打包」。

工作台本身的功能和账号，见 [Snack 官网](https://snack.mechlabs.cn/)。想收到新版本，可以点右上角的 Star。

## Snack 是什么

Snack Desktop 是 [Snack](https://snack.mechlabs.cn/) 的桌面客户端。Snack 是面向企业增长团队的 AI 工作台，连接业务数据、团队协作和待办任务，让信息整理、分析、执行与复盘形成持续运转的闭环。

## Snack 能做什么

Snack 将企业知识、会议文档、IM 沟通、业务数据、流程权限和既有工具系统连接到同一工作流中。它不仅回答问题，也能结合上下文识别风险、生成建议、推进任务，并将过程经验沉淀为团队可复用的资产。

- **统一经营视角**：汇总客户、项目、渠道和反馈等过程数据，帮助团队发现机会与风险，并围绕同一份事实协同决策。
- **团队记忆系统**：将资料、会议、聊天与业务过程沉淀为可检索、可复用的上下文，减少重复梳理与信息断层。
- **长任务执行**：通过 Agent、Skill 和任务记忆拆解复杂工作，持续跟进执行进度，并沉淀下一次交付可用的经验。
- **安全可控的 AI 底座**：结合本地数据安全、本地算力与多级模型路由，在安全要求和成本之间选择合适的模型能力。

适用于出海增长、经营管理、伙伴运营等需要跨数据源、跨角色协作的真实业务场景。无论是投放复盘与线索承接，还是服务反馈归类和行动跟进，Snack 都帮助团队把零散动作组织成可持续优化的增长节奏。

## 界面预览

Snack 将企业增长工作流呈现在同一界面中：

![Snack 企业增长工作流](https://snack.mechlabs.cn/home/growth-flow.png)

从多市场、多语种、多品类的增长运营，到提醒、任务与复盘，Snack 帮助小团队连接过程信息并持续推进关键动作：

![Snack 增长运营场景](https://snack.mechlabs.cn/home/case-growth-hd.png)

在经营管理中，Snack 汇集客户、项目、反馈与过程数据，为团队建立统一的经营认知：

![Snack 经营管理场景](https://snack.mechlabs.cn/home/case-command-hd.png)

更多产品能力、应用场景与使用方式，请访问 **[snack.mechlabs.cn](https://snack.mechlabs.cn/)**。

## 本地开发及打包

聊天视频转换使用随包的 `ffmpeg` 和 `ffprobe`，不调用用户 PATH 中的版本。首次打包或更新工具版本时，先在目标平台执行：

```bash
# macOS 先安装编译依赖（Windows 使用 release.yml 中的 MSYS2 MINGW64 环境）
brew install autoconf automake libtool pkg-config  # 仅 macOS
bash scripts/build-chat-video-runtime.sh
```

生成物位于 `src-tauri/resources/chat-video/`，不提交 Git。工具缺失时 `dev` 会提醒，`build` 与 `build:local` 会停止，避免生成无法转换 MOV 的安装包。

```bash
npm run dev # 热开发，并关闭桌面自动更新检查
npm run build:local # macOS：生成使用稳定本地签名的 Debug Snack.app
npm run dev -- prod
npm run dev -- qa
npm run build -- prod
npm run build -- qa
```

内置 WebView 加载 `SNACK_HOST` 指定的地址；它可以是域名，也可以是完整的 `http://` 或
`https://` URL。本地 `.env` 只需配置 `SNACK_HOST`，启动命令显式传入的同名环境变量优先。
所有 `dev` 启动都会关闭桌面自动更新检查，并在
Tauri 代码改动后自动重编译。涉及麦克风或录屏权限时，优先使用 `npm run build:local`，再打开
`src-tauri/target/debug/bundle/macos/Snack.app`；该命令只生成 Debug `.app`，不会生成本地正式安装包。
它会复用并静默解锁已有的受管本地签名钥匙串；若稳定签名身份不存在则直接失败，不会回退到
容易导致 macOS 重复请求权限的临时签名。

发布工作流从 GitHub Actions Variables 读取 `SNACK_HOST` 和 `SNACK_QA_HOST`，并根据 release
channel 将选中的地址统一作为 `SNACK_HOST` 写入桌面构建配置。对应变量未配置时构建直接失败。

## URL Scheme 与深链接

项目已配置系统级自定义 URL Scheme **`snack://`**（这里指 URL Scheme，而不是 JSON Schema）。
注册配置位于 `src-tauri/tauri.conf.json` 的 `plugins.deep-link.desktop.schemes`，
由 Tauri deep-link 插件在打包、安装时集成到系统。应用同时处理冷启动链接和运行期间收到的链接；
单实例插件用于将 Windows 再次启动时收到的深链接转交给已运行的实例。


## 远端打包与发布

GitHub Actions 在推送符合条件的 tag 时触发构建。tag 支持 `v*` 或 `*.*.*` 形式，但版本最终必须是 `x.y.z` 或 `vX.Y.Z`，例如 `1.2.3`、`v1.2.3`。

工作流会检查 tag 指向的提交属于哪个远端分支历史：

| Tag 所在提交 | 构建环境 | GitHub Release |
| --- | --- | --- |
| `prod` 分支历史 | `prod` | 正式发布并标记为 latest |
| `test` 分支历史 | `qa` | 预发布（prerelease） |
| 不属于两者 | 不构建 | 工作流失败 |

每次发布会在 GitHub Release 上传以下签名产物：

```text
Snack_{version}_windows_x64.exe
Snack_{version}_windows_x64.exe.sig
Snack_{version}_macos_universal.dmg
Snack_{version}_macos_universal.app.tar.gz
Snack_{version}_macos_universal.app.tar.gz.sig
```

远端构建使用 Node.js 22。Windows 构建需要 `TAURI_UPDATER_PUBKEY` 和 `TAURI_SIGNING_PRIVATE_KEY`；macOS 构建还需要 Apple 签名与公证相关的 GitHub Secrets。工作流会为 updater 安装包生成并上传 `.sig` 签名文件。

最后发布的时候，要在 平台后台的 桌面端 版本管理中 填入对应的版本号进行发布。使用桌面端的同学会收到更新提醒。

## Desktop Bridge 契约与发布顺序

远程 Web 的新业务原生调用统一通过 `bridge_call`，并携带 `method`、
`requiredContractRevision`、`apiVersion` 和 `payload`。Web 只声明桥协议修订，不比较 Desktop
应用版本。新增方法或不兼容的协议变化必须提升 `BRIDGE_CONTRACT_REVISION`；修改请求或响应结构时
必须增加 `apiVersion`，不能原地改变已发布版本的语义。

桥协议发布必须遵循以下顺序：

1. 先发布包含新 contract revision 的 Desktop 安装包和 updater 签名。
2. 在平台后台为所有支持的平台和架构发布对应版本，并验证 updater manifest 可以返回该版本。
3. 最后发布要求新 contract revision 的 Web 代码。

Bridge Kernel 之前的客户端由 Web 的通用 command-not-found updater 兜底，不维护 Desktop
应用版本兼容表。窗口、通知、事件等与业务无关的底层 Tauri 能力可以继续使用独立权限和入口。

当前 contract revision 2 提供 `diagnostics.record`、`diagnostics.snapshot`、
`diagnostics.clear` 和 `diagnostics.info`。这些方法只负责当前账号 scope 的本地结构化日志
收集、读取和清理；日志上传、认证、压缩分包和重试均由 Web 调用 `/api/mobile/log-bundles`
完成，Desktop 不保存业务认证凭据，也不直接访问业务 API。

## 许可证

本项目采用 [MIT License](LICENSE)

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=yaowu-ai/snack-desktop&type=Date)](https://star-history.com/#yaowu-ai/snack-desktop&Date)
