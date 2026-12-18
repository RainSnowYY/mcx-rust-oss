# Mcx-Rust

> *Minimal Core, eXecution Refined.* — 轻量、便携、单文件终端 Coding Agent。

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/RainSnowYY/mcx-rust-oss?label=release&color=orange)](https://github.com/RainSnowYY/mcx-rust-oss/releases)
[![Rust](https://img.shields.io/badge/Rust-1.80%2B-dea584?logo=rust&logoColor=white)](https://www.rust-lang.org)
[![Single Binary](https://img.shields.io/badge/binary-~3%20MB-2ea44f)](https://github.com/RainSnowYY/mcx-rust-oss/releases/latest)
[![Build MCX Mobile APK](https://github.com/RainSnowYY/mcx-rust-oss/actions/workflows/android-apk.yml/badge.svg)](https://github.com/RainSnowYY/mcx-rust-oss/actions/workflows/android-apk.yml)

[English Documentation](README_EN.md) | [架构设计](docs/ARCHITECTURE.md) | [更新日志](CHANGELOG.md) | [参与贡献](CONTRIBUTING.md)

**Mcx-Rust**（`mcx` / `mcxr`）是一个用纯 Rust 编写的极简终端 AI 编程助手。整个 Release 产物压缩在 **~3 MB 单文件**内，无需 Node.js、Python 或外部运行库，放进 U 盘即可在任意电脑上双击运行，自带交互式首启配置向导，原生兼容 OpenAI Chat Completions 与 Responses 双协议，专为 DeepSeek、GLM、Qwen、Kimi、Claude、GPT 等各类官方与中转模型网关打磨。

> 当前版本 **v3.7.0**：可在 [Releases](https://github.com/RainSnowYY/mcx-rust-oss/releases/latest) 直接下载 `mcx-windows-x86_64.exe`，免编译运行。

![Mcx-Rust TUI 截图](docs/assets/tui.png)

### 架构一览

```mermaid
flowchart LR
    CLI["mcx-cli<br/>入口 · TTY/管道路由 · 向导 · serve.rs"]
    TUI["mcx-tui<br/>差分视口 · Markdown · 输入总线 · 弹窗"]
    CORE["mcx-core<br/>Agent 主循环 · 15 工具 · 审批 · undo · subagent"]
    GW["mcx-gw<br/>HTTP 连接池 · SSE · chat/completions + responses"]
    WIN["mcx-win<br/>唯一平台层：Win32 桌面控制 · 热键 · 剪贴板"]
    AND["mcx-android-ffi + android/<br/>JNI 桥 · Kotlin 双模 App"]
    API(("任意 OpenAI 兼容网关<br/>DeepSeek · GLM · Qwen · Claude · GPT · OpenRouter"))

    CLI --> TUI --> CORE --> GW --> API
    CLI --> WIN
    TUI --> WIN
    CORE --> WIN
    AND --> CORE
    AND --> WIN
```

## 核心特性

- **单文件极致轻量**：桌面端 5 个精简 crate（外加可选 Android JNI 壳），无 C/C++ 编译期依赖（无需 OpenSSL / MSVC），开启 `opt-level = "z"` + `lto = "fat"` + `strip`，桌面 Release 二进制仅约 3 MB。
- **双协议模型网关**：支持 `/chat/completions` 与 `/responses` 流式 SSE，原生透传 `reasoning_content`，支持自定义网关与自动降级重试；内置真实 `Usage` 统计与 `cached_tokens` 命中率仪表盘。
- **KV Cache 友好设计**：对话历史坚持 append-only，避免贴近窗口红线时每步改写前缀导致缓存失效；超阈值后执行一次性批量折叠，配合 `prompt_cache_key` / 显式缓存控制降低延迟与成本。
- **15 个高密度核心工具（14 常驻 + 按需开启桌面控制）**：
  - 文件与检索：`read_file`、`read_many_files`、`list_files`、`search_files`（支持 `rg` 内容检索与 `files_only: true` 秒搜文件名，无 `rg` 自动降级纯 Rust）、`code_outline`（纯 `std` 零依赖结构透视，一眼看清 Rust/Python/JS/TS/Go 文件或目录的符号骨架，遵守 `.gitignore` 并受 `max_chars` 预算保护）
  - 原子修改与历史：`edit_file`（多文件原子提交 + 四级模糊/缩进容错匹配 + 精确行号报错）、`write_file`、`undo_history`（`list` / `diff` / `restore` 查看并回滚历史快照，其中 `restore` 即使在 YOLO 模式下也强制确认）
  - 视觉与网络：`view_image`（支持路径、截屏与剪贴板贴图）、`web_fetch`（网页抓取，并可传 `query` 做**免密钥** DuckDuckGo / Bing 搜索）
  - 执行与交互：`shell`（Windows 默认 PowerShell，可传 `shell: "bash"` 切 Git Bash 解锁 `heredoc`/多行脚本；90 秒非阻塞自动转后台无损接管 + 完成回告；输出经 ANSI 清理 + 错误行摘录 + 首尾截断塑形，超长内容自动落盘为溢出日志）、`update_plan`、`ask_user`（回合内单选/自由输入弹窗）
  - 并行只读探索：`subagent`（纯只读 6 工具白名单，与连续只读工具天然并发扇出并按原 `tool_call_id` 严格保序写回，带并发限流）
  - 原生桌面操作（按需启用）：`computer`（Win32 GDI+ 截屏、DPI 归一化坐标、无痕剪贴板、宿主自保护与进程黑名单，支持 `/computer` 独立开关）
- **自研差分渲染 TUI**：基于 alt-screen 的逐行差分渲染 + 60fps 帧合并 + 每 10 秒全量自愈；支持无 `#` 号的 Clear Frost Markdown 标题、流式表格、`@` 文件补全、`/` 实时筛选选择器、中途插话（Steering）、免按 Shift 的鼠标跨屏拖选（松手自动复制），以及 `Ctrl+X` / 全局 `Ctrl+Shift+X` 单工具急停（不断对话）与 `Ctrl+C` 全回合中止；底部输入框支持鼠标点击定位光标（兼容 CJK/Emoji 双宽与软折行）及 `Shift` 方向键 / `Ctrl+A` 选区级编辑（整段删除或替换），`/doctor` 可一键只读体检工作区、配置回退、网关延迟与工具可用性。
- **Windows 一等体验 & 严格平台隔离**：所有 `#[cfg(windows)]` 代码严格隔离在 `mcx-win` 单个 crate 内；在 Windows Terminal 下自动启用 OSC 9;4 任务栏进度环、OSC 8 可点击文件路径、TrueColor 流光与 Win32 零子进程原生剪贴板，在普通终端自动干净降级。

### v3.5 → v3.6 亮点速览

- **Markdown 去 `#` 渲染**：Clear Frost 标题不再输出字面 `#`，支持标题内嵌套加粗与行内代码
- **无 Shift 鼠标跨屏拖选**：按住即选、越出窗口自动滚动，松手自动复制到剪贴板
- **目录记忆**：`/cd -` 在当前目录与上一个目录之间秒切（跨会话记住 `last_cwd`）
- **免密钥 `web_fetch` 搜索**：`query` 参数直连 DuckDuckGo / Bing HTML，无需任何搜索 API Key
- **真实 Token 锚点与输出塑形**：状态卡展示真实用量锚点；`shell` 长输出按“首部 + 错误摘录 + 尾部”塑形并保留溢出日志
- **全仓严格 Lint**：`[workspace.lints]` 统一把 `unwrap_used`、`undocumented_unsafe_blocks`、`let_underscore_future`、`perf` 设为 deny，`cargo clippy --workspace --all-targets -- -D warnings` 零警告
- **可选观测开关**：设置 `MCXR_TRACE_PATH` 环境变量即可输出 JSONL 调用轨迹（默认关闭）

### v3.6 → v3.7 亮点速览

- **`code_outline` 结构透视工具**：纯 `std` 启发式（零新增依赖），支持单文件或目录扫描（遵守 `.gitignore`，跳过 `target`/`.git`）与 `max_chars` 预算截断，已接入并行只读批次与 `subagent` 白名单（工具总数 15）
- **`/doctor` 与 `mcx --doctor` 只读体检**：覆盖工作区指令加载、配置命中与旧路径回退、网关连通性（可取消的短超时探测）、Shell / `rg` 可用性、桌面控制模式与上下文水位，输出 Clear Frost 诊断卡片
- **输入框鼠标光标与选区编辑**：点击精准落位（正确处理中文/Emoji 双宽字符、软折行与横向滚动），支持 `Shift` 方向键 / `Home` / `End` 与 `Ctrl+A` 全选，选区可整段删除或直接输入/粘贴替换
- **细节抛光**：`shaper.rs` 溢出日志的 `read_file` 提示改用正斜杠路径；`fs_tools` 复用 `resolve_ripgrep`；`/doctor` 非交互探测可取消、绝不卡住 TUI

## 设计哲学与刻意不做（Non-Goals）

Mcx-Rust 的核心红线是**“能 10 行绝不 50 行”**，把每一 KB 体积和每一毫秒响应留给真正高频的写代码体验。以下能力是我们**刻意不做**的：

- **轻量分级审批（无重型沙箱）**：内置极简 3 级审批门控（L0 只读直通、L1 工作区修改可会话放行、L2 命令/外部写入确认），支持 `/mode ask|yolo` 一键切换，搭配 `UndoStack`、`undo_history` 与 `Ctrl+X` 急停。
- **不内置 MCP / 插件系统 / 向量检索 / 复杂多代理编排**：工具集克制锁定在 15 个可预测原子工具，保持提示词短小、启动极快。
- **不引入重型 TUI 框架或 C/C++ 绑定依赖**：保持低依赖面、快编译和单文件便携性。

## 快速开始

### 1. 从源码构建

需要 Rust 1.80+ 工具链（edition 2021）：

```bash
git clone https://github.com/RainSnowYY/mcx-rust-oss.git
cd mcx-rust-oss
cargo build --release
```

编译产物位于 `target/release/mcx`（Windows 为 `target\release\mcx.exe`）。

运行完整工作区测试：

```bash
cargo test --workspace
```

> **Windows（`x86_64-pc-windows-gnu`）提示**：如果本地使用 GNU 工具链配合 `rust-lld` 构建，请确保 MinGW `dlltool` 位于 `PATH` 中，以便 `windows-sys` 顺利完成链接。

### 2. 首次运行与配置

直接运行 `./mcx`（或双击 `mcx.exe`）。若全局配置不存在或尚未配置 `apiKey`，程序会自动进入交互式首启配置向导，引导输入 Base URL、API Key 并拉取可用模型列表。

配置查找顺序（先命中的生效）：

1. `<当前目录>/mcx.json`（兼容旧名 `minicodex.json`；仅接受只读白名单字段，避免陌生仓库的配置劫持网关地址）
2. `<exe 所在目录>/mcx.json`（便携模式，随 U 盘一起走）
3. `~/.mcx/mcx.json`（默认全局配置，`/key` 等命令写入这里）
4. `~/.minicodex/minicodex.json`（旧版配置兼容回退）

会话记录保存在 `~/.mcx/sessions/`，本地状态保存在 `~/.mcx/state.json`：

```json
{
  "baseUrl": "https://api.example.com/v1",
  "apiKey": "your-api-key",
  "model": "deepseek-chat",
  "apiMode": "chat",
  "stream": true
}
```

也支持非交互管道模式：

```bash
echo "总结一下当前仓库的目录结构" | ./mcx
```

## 常用斜杠命令

| 命令 | 说明 |
|---|---|
| `/help` 或 `?` | 查看命令与快捷键帮助 |
| `/status` | 查看当前模型、上下文占比、真实 Token 用量与缓存命中率 |
| `/doctor` | 只读一键体检（工作区指令 / 配置回退 / 网关延迟 / Shell 与 `rg` / 上下文水位） |
| `/model [名称]` | 交互式搜索并切换模型 |
| `/effort [档位]` | 调整推理强度（`reasoningEffort`） |
| `/mode [ask\|yolo]` | 切换审批模式（`Ask` 分级确认 / `YOLO` 全自动） |
| `/computer [off\|ask\|yolo]` | 开关并配置桌面 Computer Use 模式 |
| `/resume [会话]` | 交互式搜索并恢复历史会话 |
| `/compact` | 手动压缩当前会话上下文 |
| `/clear` | 清空当前对话开启新会话 |
| `/diff` | 查看当前工作区文件改动摘要 |
| `/undo` | 回滚上一批文件修改 |
| `/jobs [子命令]` | 查看、查看日志或停止后台运行的 shell 任务 |
| `/cd [目录]` | 切换当前工作目录；`/cd -` 回到上一个目录 |
| `/skill [名称]` | 查看或加载技能文档（`SKILL.md`） |
| `/key` | 更新或切换 API Key 配置 |
| `/copy` | 复制最近一条助手回复到剪贴板 |
| `/mouse` | 开关鼠标滚轮翻页 |
| `!<命令>` | 直接在本地执行一条 Shell 命令 |
| `/exit` 或 `/quit` | 退出程序 |

## 目录结构

```text
crates/
├── mcx-gw/          # HTTP 连接池、SSE 流式解析、双协议适配与 Usage 统计
├── mcx-core/        # Agent 主循环、15 个工具、审批门控、subagent、jobs、undo、protocol.rs
├── mcx-tui/         # alt-screen 差分渲染视口、流式 Markdown、输入总线与弹窗浮层
├── mcx-win/         # 唯一平台层：全部 #[cfg(windows)]、Win32 CUA 与全局急停热键
├── mcx-cli/         # 命令行入口、TTY/管道模式、首启向导与远程服务（serve.rs）
└── mcx-android-ffi/ # Android Phone Local 模式 JNI 桥接库
android/             # Kotlin + Jetpack Compose 双模移动端 App（本地 + 远程连 PC）
docs/
├── ARCHITECTURE.md      # 架构与关键设计约束
├── CODEBASE_MAP.md      # 代码地图（改代码前先读，含跨文件耦合链）
├── MCX.md               # 项目级行为约定（作为工作区指令自动加载）
└── ANDROID_APK_GUIDE.md # Android APK 构建指南
tools/
├── deploy.ps1  # Windows 热替换部署脚本（不杀正在运行的自身进程）
└── tui-send.ps1
```

## 开源协议

本项目基于 **GNU General Public License v3.0 (GPL-3.0)** 开源，详见 [LICENSE](LICENSE)。
