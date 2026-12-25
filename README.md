# C-Disk Cleaner

> 一款面向普通用户与开发者的 Windows C 盘安全清理工具：**先扫描诊断、按风险分级、用户自主选择、执行可追溯**。
> 把「会清理」变成「敢清理、看得见、能回滚」。

**每一个删除决定都有依据，每一次清理都能追溯。**

当前版本：**v0.6.0**（[更新日志](CHANGELOG.md)）· 平台：Windows 10 / 11 x64 / ARM64 · 许可证：MIT

---

## 为什么还要再造一个清理工具

| 对比 | 常见做法 | 本项目的做法 |
|---|---|---|
| 大众清理工具（CCleaner / 360 / 火绒） | 一键全清、默认激进、夹带推广 | 默认保守、**可回滚**、无推广、无遥测 |
| 专业工具（Dism++ / SpaceSniffer / TreeSize） | 功能强但门槛高，每步要自己判断 | 每项**有解释、有影响说明、有审计日志** |

核心差异是四件事：**保险箱（删了能拿回来）、dry-run 预演（删之前先看清单）、审计日志（删了什么、什么时候删的）、还原点与备份（不可逆操作前留退路）**。

## 功能

八个页签：**仪表盘 / 清理 / 大文件 / 残留 / 注册表 / 保险箱 / 历史 / 设置**。

### 核心清理

- **扫描**：一键全量扫描为只读操作，自动覆盖应用缓存（浏览器 / 开发工具 / 软件缓存）、系统临时与日志（含预读取、Windows 更新残留）、已卸载残留、系统级大文件、注册表健康五个维度；WinSxS 组件存储因需 DISM 与管理员权限，仍由仪表盘「Windows 组件存储」卡片手动分析（不自动执行、不自动清理）。按模块分阶段推进，实时进度与计数；**中途取消**在模块间及目录 / 条目遍历内部生效，已扫到的结果保留可用；成功完成后自动进入清理结果页并展示全量扫描摘要，取消 / 失败时停留在仪表盘并提供查看已保留结果入口。**支持多盘**：可指定扫哪几个固定磁盘，也可只扫某一个。**增量扫描**：按模块 / 扫描根 mtime 签名复用未变化目录的结果，二次扫描更快（浏览器缓存 / 软件缓存保持实时）。
- **清理**：按风险分级（L0 仅提示 / L1 可直接清 / L2 需逐项确认 / L3 硬编码禁止），列表每行带**四色风险徽标**与悬停说明；执行前可 **dry-run 预览**，看到「将被删除的文件数 / 大小 / 路径清单」以及会被拦下的项与原因；「**全选 L1（安全）**」一键只勾本页安全项，L2/L3 不勾；支持**按磁盘筛选**。删除路径为**符号链接 / junction** 时直接拒绝（错误码 2009）；8.3 短名先解析为长名再过 L3 红线。
- **自定义规则**：可以自己加「哪个目录算可清理」，模式支持 `*`（单层）、`**`（跨层）、`?`（单字符）；可随时启停、编辑、删除。**只允许 L1 / L2**——L3 是红线等级，不允许被自定义规则覆盖；命中内置模块已覆盖的目录时会自动抑制，不重复计入。支持 **UNC 网络盘路径**（强制 L2，需逐项确认；内置规则不扫描网络盘）。
- **清理报告**：完成后可导出 **HTML 单文件**（含清理前后空间对比，双击即看）或 **CSV 明细**（UTF-8 BOM，Excel 打开中文不乱码），保存位置自选。
- **保险箱**：所有删除**先移入保险箱**（默认 7 天可恢复，过期条目自动清理并写审计日志）。支持按时间区间、多 session 组合筛选；每条记录显示「来源」批次；可批量恢复（父目录缺失自动创建；**跨盘恢复自动 copy + remove**）或永久删除。
- **占用进程处置**：文件被程序占用导致删不掉时，列出占用进程并可「关闭占用进程并重试」；可选**清理后自动重启被关闭的进程**（默认关闭，支持进程名白名单）。
- **审计日志**：每次扫描 / 清理 / 恢复 / 永久删除 / 自动过期清理都有记录，历史页可按条件查看，统计卡片显示累计释放空间与清理轮次。

### 系统深度清理

- **WinSxS 组件存储**：走 DISM 分析组件存储里可回收的旧版本组件，显示可清理空间 / 可回收包数 / 上次清理时间；清理前**自动创建系统还原点**，执行过程实时显示 DISM 输出。**不提供 `/ResetBase`**——该开关会让已安装更新无法卸载，本项目从结构上就没有这个参数入口。
- **大文件地图**：列出休眠文件（`hiberfil.sys`）、旧系统备份（`Windows.old`）、回收站占用与系统盘上最大的文件。**整页只读**——这四类的正规处理方式各不相同（`powercfg /h off`、磁盘清理、清空回收站、用户自判），统一代删必然出事。
- **残留扫描**：把注册表卸载列表与安装目录交叉比对，给出**注册表残留**（记录的目录已不存在）与**文件残留**（目录还在但注册表找不到归属）。文件残留可移入保险箱；注册表残留只提示、不代删（改错一个键可能让程序甚至系统起不来）。
- **注册表健康中心**：Run 启动项 / 卸载残留 / 计划任务三分类体检。**只有启动项可删**，且删前自动导出 `.reg` 备份（双击即可还原）；命令位于 `C:\Windows` 下或命中安全软件关键词的启动项判为 L3，界面不给勾选框，后端再独立复核一次。

### 软件感知与大文件深化

- **软件感知**：读取注册表 Uninstall 键识别本机已装软件，只扫**确实装了**的软件缓存（VSCode / Slack / Discord / Teams / WeChat / QQ 等），未安装的软件直接跳过，不浪费扫描也不误报；清理列表新增「软件」列，同软件的多个缓存项可折叠查看。支持 Chrome / Edge / Firefox 的**多 Profile**（Default / Profile 1 / Profile 2 …）。
- **大文件地图深化**：支持**目标空间**模式（Downloads / Documents / Desktop / Temp + 期望释放容量 + **自动推荐 L1/L2 组合 + 达成度与差额提示**）；**重复文件**按 SHA-256 检测并给出保留一份建议；**文件夹占用分布** Top20 可下钻，并提供**矩形树图（treemap）**；残留页支持**一键定位**（关联最近卸载记录，直达所在文件夹）。
- **自动清理**：可对 L1 安全项设置自动清理（默认关闭，阈值与预估释放门槛可配，**一律走保险箱**，L2 触发即跳过），完成后发系统通知。
- **规则导入 / 导出**：自定义规则可导出为 JSON、在另一台机器导入（重名可选跳过或覆盖）。
- **多用户 Profile**：可识别同一台机器上多个 Windows 用户目录的缓存（默认只读，避免误删他人数据）。
- **草稿暂存**：清理页的勾选状态可暂存为草稿，下次打开「继续上次」。
- **ARM64 产物**：Release 同时提供 x64 与 ARM64（Windows on ARM）安装包。

### 体验与集成

- **提权与还原点**：需要管理员权限的操作交给**独立提权程序**执行，按需 UAC、完成即退出，无常驻提权进程；该程序只认白名单内的固定命令，参数全部硬编码。
- **系统托盘**：关闭窗口隐藏到托盘继续后台工作；右键菜单「立即扫描 / 打开主窗口 / 退出」；支持开机自启。
- **仪表盘**：**每个固定盘一个环形图**（已用百分比 + 可用容量）、最近 30 天释放量**趋势图**、WinSxS 分析卡片。
- **自动扫描**：频率可选每 30 分钟 / 每小时 / 每天 / 每周 / 每月，在后台静默扫描（**只扫描、不删除**）；自动清理仅在预估释放达到阈值（默认 5GB）时执行，完成后发系统通知。
- **深浅色主题**：跟随系统 / 浅色 / 深色三态，切换即时生效。
- **多语言**：中文 / English 双语，设置页即时切换。
- **右键菜单**：资源管理器右键任意文件夹 →「用 C-Disk Cleaner 清理此文件夹」，自动打开应用并针对该目录建立扫描会话。
- **通知中心**：清理 / 自动扫描结果写入应用内通知历史（保留最近 200 条，支持全部已读 / 清空）。
- **自动更新**：应用启动自动检查与规则库自动检查可分别在设置中关闭，默认关闭；手动检查始终可用。应用更新检查非阻塞，发现更新时顶部 banner 提示；离线或检查失败静默，不弹窗。关闭后可能错过应用或规则安全更新。
- **网络边界**：运行时出站网络仅用于 GitHub Releases 应用更新检查与 GitHub Raw 规则库更新，不存在其他运行时外联。自动检查默认关闭且可分别关闭；手动检查仍会按用户操作请求对应端点。
- **规则库热更新**：规则从 GitHub 拉取并校验 checksum，支持回滚到上一版；离线时自动降级使用本地规则库。

### 命令行与便携版

- **CLI 入口**（`c-clean-cli`）：四个子命令 `scan` / `dry-run` / `clean` / `list-rules`，全部支持 `--format json`，便于写脚本或接到别的工具里。**不依赖 Tauri**——扫描、分级、白名单、保险箱、审计复用同一套引擎，不存在「CLI 和 GUI 结果不一样」。安全默认与 GUI 一致：**默认只预览不动文件**、**默认只清 L1**、**删除一律先移入保险箱**。详见 [`docs/CLI.md`](docs/CLI.md)。
- **便携版**：zip 解压即用，**数据跟着 exe 走**（`portable_data/`），不写 `%APPDATA%`，可与安装版共存。

## 安装

从 [GitHub Releases](https://github.com/An0114/C-clean/releases) 下载最新版本：

| 包 | 文件名 | 说明 |
|---|---|---|
| NSIS（推荐） | `C-DiskCleaner_x.y.z_x64-setup.exe` | 安装向导，体积更小 |
| MSI | `C-DiskCleaner_x.y.z_x64_en-US.msi` | 适合企业环境批量部署（`msiexec /i`） |
| 便携版 | `C-DiskCleaner_x.y.z_portable_x64.zip` | 解压即用，数据存在同目录 `portable_data/`，不写注册表与 `%APPDATA%` |
| ARM64 | `C-DiskCleaner_x.y.z_arm64-setup.exe` / `..._arm64_en-US.msi` | Windows on ARM 设备（如骁龙本），安装流程与 x64 相同 |
| CLI | `c-clean-cli.exe`（含在便携版 zip 内，也单独提供） | 命令行入口，见 [`docs/CLI.md`](docs/CLI.md) |

> **首次运行会被 SmartScreen 拦截**（安装包未做代码签名）。点「更多信息 → 仍要运行」即可。
> 为什么不做签名、什么条件下会做，见 [`docs/research/code-signing-evaluation.md`](docs/research/code-signing-evaluation.md)。

**系统要求**：Windows 10 1809+ 或 Windows 11，64 位。需要 WebView2 Runtime（Win11 自带，Win10 通常已随 Edge 安装）。

## 开发

前置依赖：

```powershell
rustc --version    # Rust stable（rustup）
node --version     # Node.js >= 20
pnpm --version     # pnpm >= 9（corepack enable 后可用）
# 另需：Microsoft C++ Build Tools、WebView2 Runtime
```

常用命令（仓库根目录执行）：

```powershell
pnpm install                        # 安装前端 workspace 依赖
pnpm tauri dev                      # 开发模式：编译 Rust 壳 + 拉起 Vite dev server
pnpm tauri build                    # 打包（产物在 target/release/bundle/）
pnpm --filter app test              # 前端单测（vitest）
cargo test --workspace              # Rust 全量测试
cargo clippy --workspace --all-targets -- -D warnings
cargo run -p c-clean-cli -- --help  # 跑 CLI（不进 GUI 包，构建快）
```

打包需要 updater 签名私钥（缺失会以「public key found but no private key」失败）：

```powershell
$env:TAURI_SIGNING_PRIVATE_KEY = Get-Content .\cclean-new.key -Raw
pnpm tauri build
```

## 技术栈

| 层 | 选型 |
|---|---|
| 桌面框架 | [Tauri 2](https://tauri.app/)（Rust 核心 + 系统 WebView，安装包约 4.5 MB） |
| 前端 | React 18 + TypeScript + Vite |
| 核心引擎 | Rust（扫描 / 分级 / 执行 / 保险箱 / 审计）——GUI 与 CLI 共用同一份 |
| CLI | 纯 Rust binary（零第三方参数解析依赖，复用 engine，不链 Tauri） |
| 本地存储 | SQLite（`rusqlite` bundled，带手写迁移器） |
| 系统集成 | Windows Restart Manager（占用进程处置）、DISM（组件存储分析/清理）、系统还原点、UAC 提权独立 exe、托盘与通知、注册表直接读写（`windows` crate FFI，不引第三方 winreg 封装） |
| 规则库 | JSON（远端拉取 + checksum 校验 + 本地回滚） |

## 目录结构

```
C-clean/
├── app/                  Tauri 应用（React 前端 + src-tauri 主进程壳）
├── engine/               Rust 核心（db / scan / execute / ipc）
├── cli/                  命令行入口（c-clean-cli，不依赖 Tauri，复用 engine）
├── elevation/            独立提权 exe（按需 UAC，完成即退出）
├── rules/                JSON 规则库
├── scripts/              发版与构建工具（release-lib.mjs 等；扫描已全量 Rust 化）
├── docs/                 设计文档、评审报告、测试报告、技术评估、项目状态白板
├── tasks/                任务文档（按编号拆分）
├── CHANGELOG.md          更新日志
└── LICENSE               MIT
```

## 安全与隐私基线

这是产品生命线，不是宣传语：

- **L3 红线硬编码**：系统关键路径的禁止项在 UI 不出现，代码层二次校验路径白名单。
- **保险箱默认开启**：所有清理先移入保险箱，7 天内可恢复。
- **dry-run 预演**：执行前展示将被删除的完整清单。
- **不可逆操作前留退路**：L2 项与 WinSxS 清理前自动创建系统还原点，建点失败默认中止；删注册表启动项前自动导出 `.reg` 备份。
- **最小权限**：主进程普通权限，仅写操作按需 UAC 提权，无常驻提权进程；提权程序只认白名单命令、参数硬编码，外部无法注入额外参数。
- **全本地处理**：无遥测、无云上传、无广告 SDK。运行时出站网络仅用于 GitHub Releases 应用更新检查与 GitHub Raw 规则库更新，两项自动检查均可关闭；没有其他运行时外联。
- **安全披露**：杀软 / SmartScreen 误报说明、支持版本与漏洞报告流程见 [`docs/SECURITY.md`](docs/SECURITY.md)。

## 贡献

欢迎提 Issue 与 PR。改动前建议先读：

- [`CONTRIBUTING.md`](CONTRIBUTING.md)——开发环境、代码风格、安全红线与 PR 流程
- [`docs/PROJECT_STATE.md`](docs/PROJECT_STATE.md)——项目当前状态与已知问题
- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)——模块边界与关键约束
- [`docs/USER_GUIDE.md`](docs/USER_GUIDE.md)——面向用户的功能说明（改 UI 时请同步更新）
- [`docs/CLI.md`](docs/CLI.md)——命令行用法与 JSON 输出字段（改 CLI 时请同步更新）

提交前请确保 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`pnpm --filter app lint/test/build` 全部通过。

## 许可证

[MIT](LICENSE) © 2026 An0114
