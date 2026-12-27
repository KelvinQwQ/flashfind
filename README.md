# FlashFind

跨平台、低权限的“Everything 风格”文件搜索器。它由**每用户后台守护进程**和**轻量终端 TUI**组成：关闭 TUI 后索引与监听仍继续运行；再次启动 TUI 时通过本机 IPC 即时查询。

不会读取 NTFS MFT、安装内核驱动或请求管理员/root 权限。它仅索引当前用户可读取的**已登记根目录**，因此在 Windows、macOS、Linux 具有一致、可审计的权限模型；它不会无权限扫描整个系统盘。首次后台启动或执行不带路径的 `flashfind index` 时，默认根目录是当前用户主目录。

## 终端演示

下面的演示由仓库脚本在独立的 `/tmp/flashfind-demo` 测试目录中自动生成，并渲染为像素级动画 GIF（不依赖 GitHub 的字体回退，等宽对齐在所有平台保持一致）。演示不会读取或展示本机 home、项目目录或用户文件；每次录制使用独立 `XDG_DATA_HOME`，结束后会停止临时 daemon 并删除 fixture。

### Unicode 与组合查询

<details open>
<summary>打开真实 TUI，自动输入中文查询并即时显示高亮结果</summary>

![FlashFind search demo](docs/assets/search-demo.gif)

原始录像：[`docs/demos/search.cast`](docs/demos/search.cast)
</details>

### 守护进程状态

<details>
<summary>查看 daemon 健康状态、监听 root、overflow 与 queue-rescan 指标</summary>

![FlashFind daemon status demo](docs/assets/daemon-status.gif)

原始录像：[`docs/demos/daemon-status.cast`](docs/demos/daemon-status.cast)
</details>

### 实时索引更新

<details>
<summary>文件 create、rename、delete 后搜索结果自动同步</summary>

![FlashFind live indexing demo](docs/assets/live-indexing.gif)

原始录像：[`docs/demos/live-indexing.cast`](docs/demos/live-indexing.cast)
</details>

详细文档：

- [架构](docs/architecture.md)
- [配置](docs/configuration.md)
- [daemon 管理](docs/daemon-management.md)
- [故障排查](docs/troubleshooting.md)
- [贡献指南](CONTRIBUTING.md)
- [安全策略](SECURITY.md)

## 架构与资源策略

```text
TUI / CLI ──数据目录私有回环 endpoint + 随机令牌──► flashfind daemon
                                             │
                              SQLite WAL ◄───┼──► notify 原生文件监听
                                             │
                                  ignore 并行初始扫描
```

- **后台守护进程**：后台独占索引写入及原生通知监听（Windows ReadDirectoryChangesW / macOS FSEvents / Linux inotify，由 `notify` 统一适配）。首次 TUI/CLI 查询会自动拉起它；首次运行默认索引用户主目录，`daemon --root` 指定的已有文件也会在启动时立即登记扫描。每个数据目录有独立进程锁，重复启动的 daemon 会直接退出；后台启动进程若立即崩溃会快速报错而不是等待 30 秒。IPC 使用阻塞 accept、4 个有界 worker 与连接过载丢弃，不再靠轮询等待连接或阻塞 accept。
- **TUI**：不扫描、不写数据库；只发送查询和文件操作请求。按键输入经 110ms 去抖，避免每个字符都发请求；查询去抖/加载期间禁用打开、改名、删除，避免误操作上一批旧结果。界面只在状态变化时重绘（仅搜索/文件操作进行中为旋转指示刷新），只构造可见行的渲染项，高亮词干每帧折叠一次。打开、重命名、删除、撤销等文件操作在后台线程执行，不阻塞按键和渲染。使用终端原生配色与语义样式、反显选中行、`F1` 帮助浮层、状态图标（`✓/!/✗`）和旋转指示；支持 `NO_COLOR`/`TERM=dumb` 单色模式与不足 20 行时的紧凑单行搜索栏。
- **存储与并发**：SQLite WAL + `synchronous=NORMAL`。监听写入不会阻塞 TUI 读取；根目录重建在单一事务内完成，读取方要么看到旧索引，要么看到完整新索引。批量文件事件复用预编译 DELETE/INSERT 语句；已是最新 schema/WAL 的数据库打开时跳过重复 DDL 与 journal_mode 写入。daemon 运行时，`flashfind index` 与 `roots remove` 也通过 IPC 交给唯一的 writer 线程执行。
- **搜索**：条目名称先做 NFC 规范化及 Unicode 小写折叠，再由 SQLite FTS5 `trigram` 索引缩小候选集，Rust 精确校验并打分（完整名称 > 前缀 > 子串；多词累加）。`&` 运算使用候选集交集，`|` 使用并集。排序在固定候选窗口内计算，因此分页和 TUI 继续加载使用同一排序；单名词相关度查询只选取所需 top-k 而不对全部候选排序，复合表达式用哈希表求交/并，FTS 候选带确定性 rowid 次序。单个表达式最多 128 个词、括号嵌套最多 64 层，防止恶意查询耗尽栈或 CPU。
- **安全与隔离**：应用数据目录以 `0700` 创建并拒绝符号链接/非本人所有目录，endpoint、token、PID、日志和锁文件以 `0600` 原子创建且使用 `O_NOFOLLOW` 打开；daemon 每次在 `127.0.0.1` 的随机端口监听，IPC 同时需要 256-bit 随机令牌（常量时间比较），限制单个请求不超过 64 KiB，畸形 JSON 返回类型化错误而不中断服务，索引请求最多 64 个根目录/单根路径 4 KiB，未认证连接最多占用 worker 2 秒且队列满时直接丢弃。Linux 重命名与回收站移动使用 `renameat2(RENAME_NOREPLACE)` 防止覆盖竞态。不同 `XDG_DATA_HOME` 使用独立 endpoint、索引和 daemon。TUI、CLI 所有错误链与日志查看都会转义控制字符、ANSI 转义和 Unicode 双向控制符，恶意文件名无法注入终端序列。删除/重命名仍受当前用户原有的文件系统权限限制。
- **监听健壮性**：普通文件事件采用单路径增量更新，每次刷新只做一次元数据查询；目录创建、删除、改名仅替换受影响子树，避免重扫无关的大 root，批量事件去重与子树裁剪从 O(n²) 降为近似 O(n)。SQLite 数据目录事件会被忽略；notify/inotify 报告事件溢出时才对 root 执行兜底重建。根目录协调通过 SQLite `data_version` 感知外部变更，不再每 2 秒聚合整张 `files` 表。若 inotify 配额不足或 root 暂时不可用，状态显示 `degraded` 并每 60 秒重试监听/重扫未监视的 root，而不是停止整个 daemon。
- **路径限制**：协议与索引使用 UTF-8 路径；非 UTF-8 文件名会在扫描时计入 `skipped`，不会以 lossy 方式错误存储。CLI 的相对路径参数（`index`、`open`、`reveal`、`rename`、`delete`、`roots remove`）一律按调用者当前目录解析后再交给 daemon。

## 构建

安装稳定版 Rust 后执行：

```bash
cargo build --release
```

产物为 `target/release/flashfind`（Windows 为 `.exe`）。SQLite 使用内置 FTS5，不依赖系统 SQLite 的编译选项。

## 二进制发行版

对 `v*` Git tag，GitHub Actions 会构建并附加以下校验过 SHA-256 的发行包：

| 平台 | CPU 架构 | 归档 |
|---|---|---|
| Linux（静态 musl） | x86_64 | `flashfind-vX.Y.Z-linux-x86_64.tar.gz` |
| Linux（静态 musl） | aarch64 / ARM64 | `flashfind-vX.Y.Z-linux-aarch64.tar.gz` |
| Windows | x86_64 | `flashfind-vX.Y.Z-windows-x86_64.zip` |
| Windows | aarch64 / ARM64 | `flashfind-vX.Y.Z-windows-aarch64.zip` |

解压后直接运行 `flashfind`（Windows 为 `flashfind.exe`）。Linux 可使用 `sha256sum -c <归档>.sha256` 校验；PowerShell 可使用 `Get-FileHash <归档> -Algorithm SHA256`。发布者执行 `git push origin main --follow-tags` 后，tag 会自动创建 GitHub Release。

### 本地交叉构建（中国网络优化）

仓库提供不需要 `sudo` 或 Docker 的本地交叉构建脚本。Cargo crates 默认沿用已配置的 rsproxy；脚本将 Rustup 配置为 rsproxy，并从 `ziglang.com.cn` 下载 Zig。工具和发行产物均放在项目内的忽略目录，不污染系统环境：

```bash
# 可断点续传地下载 Zig，并安装四个 Rust target / cargo-zigbuild
scripts/bootstrap-cross.sh

# 生成 Linux x86_64/aarch64、Windows x86_64/aarch64 的归档和 SHA-256
scripts/build-release-local.sh
```

默认产物位置为 `dist/v<版本>/`。可按需替换镜像或工具目录：

```bash
ZIG_MIRROR=https://<你的内网或国内镜像>/download scripts/bootstrap-cross.sh
FLASHFIND_TOOLS_DIR=$HOME/.cache/flashfind-tools scripts/build-release-local.sh
```

## TUI 使用

```bash
# 自动启动后台服务；首次运行默认索引用户主目录
flashfind
# 或等价命令
flashfind tui
```

界面顶部是搜索框，底部实时显示结果。支持：

```text
report                 # 子串查询
*.pdf                  # 通配符：匹配任意 PDF 文件
项目?告.*              # ? 匹配一个字符，* 匹配零个或多个字符
report quarterly       # 空格为 AND
report & quarterly     # 显式 AND
invoice | receipt      # OR
"2025 final" & *.pdf  # 引号内为一个词组
(report | invoice) & final   # 括号分组
```

`&` 的优先级高于 `|`，括号可显式覆盖优先级。没有通配符的词按“包含”匹配；带 `*` 或 `?` 的词按完整**条目名称**的 glob 匹配。目录名命中时只返回该目录，绝不会因为父目录命中而返回其所有子文件。短关键词、`*`、`?` 等纯通配符也是合法的实时查询：后台会根据模式选取 FTS 三元组、受限 LIKE 或最小长度筛选，并始终限制候选数；非法表达式会在状态栏提示，不会让 TUI 退出。

相关度排序优先完整名称，其次前缀，再其次子串；带 `&` 的查询累加各词得分。为保证分页稳定，排序在固定候选窗口内计算（每个词最多 40,000 个候选，结果窗口 10,001）；`--sort size`/`modified` 也只对该窗口内的匹配生效，不会扫描整库求全局最大/最新文件。

| 按键 | 操作 |
|---|---|
| `↑` / `↓`、`PageUp` / `PageDown`、`Home` / `End` | 选择结果（`End` 靠近末尾时继续加载下一页） |
| `Enter` | 用系统默认程序打开所选文件/目录 |
| `Shift+Enter` | 用系统文件管理器打开所选条目的所在目录 |
| `F2` | 重命名（预填文件名，也可输入完整路径；空名称或未更改会直接取消） |
| `Delete` | 移入回收站，确认框会显示待删除路径；需 `y` 或 `Enter` 确认，其他键取消 |
| `F1` | 打开/关闭帮助浮层（搜索语法、快捷键与排序方向；`Esc`/`Enter` 也可关闭） |
| `Ctrl-Z` | 撤销最近一次删除（从回收站恢复） |
| `Ctrl-S` | 切换排序：相关度 → 名称（按条目文件名）→ 大小 → 时间；尽量保持当前选中项 |
| `Backspace` / `Ctrl-H` | 删除一个完整 Unicode 字素（中文、emoji 也不会被截断） |
| `Ctrl-W` | 删除前一个词（按字素边界） |
| `Ctrl-U` | 清空搜索框（重命名模式下清空输入） |
| `Esc` / `Ctrl-C` | 退出 TUI（帮助浮层中 `Esc` 仅关闭帮助）；后台服务继续运行 |

搜索模式**没有 Vim 单键快捷键**：`j`、`k`、`q`、`h` 和所有其他普通可打印字符都只会输入搜索框，避免与中文、英文搜索内容冲突。终端启用 bracketed paste，粘贴的多行内容会安全地转换为空格，控制字符也会替换为空格。界面会区分空查询引导（带示例与 `F1` 提示）、搜索中（旋转指示）、无匹配结果和查询错误（错误正文直接显示在结果区域），并在结果标题显示选中位置/已加载数量（`200+` 表示还有下一页）与排序方向（`↓`/`↑`）；`F1` 打开帮助浮层列出语法、快捷键和排序方向。状态反馈使用语义色与图标（`✓` 成功、`!` 警告、`✗` 错误），搜索或文件操作进行中显示旋转指示。32–63 列显示紧凑提示，终端高度不超过 19 行时搜索框自动压缩为单行输入条，小于 `24×7` 时显示“终端窗口过小”。查询去抖/加载期间按 Enter/F2/Delete 会提示“搜索中…”而不会操作旧结果；没有可操作结果时会明确提示。默认遵循终端配色；设置 `NO_COLOR` 或 `TERM=dumb` 时禁用颜色但保留加粗、下划线、反显与弱化等修饰。搜索结果会以黄色加粗下划线标出当前查询的普通文本片段（包括括号表达式中的词）。

结果列表采用 `D/F/L | 完整路径 | 大小 | 修改时间` 的响应式列布局：`D` 为目录，`F` 为普通文件/其他条目，`L` 为符号链接；选中行使用反显并带有左侧 `▌` 标记。父路径以弱化样式显示、文件名加粗，大小与修改时间右对齐弱化；大小自动使用 `B/KiB/MiB/GiB/TiB`，修改时间为本地时区的 `YYYY-MM-DD hh:mm:ss`。字段间使用两字符空隙。终端变窄时先隐藏修改时间，再隐藏大小；完整路径始终保留，并在必要时以中间 `…` 省略、保留路径前缀和文件名/扩展名。删除确认框使用独立全屏浮层（清除背景避免残影），父路径弱化、文件名加粗，超长路径中间省略并始终保留 `[y/Enter]`/`[Esc]` 操作提示；路径中的控制字符和双向文本控制符会显示为可见转义（如 `\u{1b}`）。

## 后台服务与根目录

```bash
# 前台运行，适合调试；首启时显式配置索引根目录
flashfind daemon --root ~/Documents --root ~/Projects run

# 前台查看每批原生文件事件和索引更新时使用
flashfind daemon --verbose run

# 管理后台 daemon：日志位于应用数据目录的 daemon.log
# 默认 start 在 IPC 可用后立即返回；大 root 建 watch 时用 --wait 等待完全就绪。
flashfind daemon start
flashfind daemon start --wait
flashfind daemon status
flashfind daemon status --json
flashfind daemon logs --lines 100
flashfind daemon restart
flashfind daemon stop

# 不带路径：建立/重建当前用户主目录；带路径：建立/重建指定根目录。
# 完成后显示每个 root 的实际索引条目数。
flashfind index
flashfind index ~/Documents ~/Projects

# 非 TUI 查询：默认最多显示 1000 条；可取 1..10000 条并手动分页
flashfind search 'report & quarterly'
flashfind search report --limit 10000
flashfind search report --limit 1000 --offset 1000
flashfind search report --json          # 结构化输出，便于脚本消费
flashfind search report --sort size     # 排序：relevance|name（文件名）|size|modified
# 在终端中无匹配时向 stderr 提示；管道/脚本输出保持为空

# 通过服务执行文件操作（与 TUI 语义一致；delete 可恢复）
flashfind open ~/Documents/report.pdf
flashfind reveal ~/Documents/report.pdf   # 在文件管理器中定位
flashfind rename ~/a.txt ~/b.txt
flashfind delete ~/a.txt                  # 提示可用 flashfind trash restore 恢复

# 查看/移除持久化根目录及每个 root 的实际条目数
flashfind roots
flashfind roots --json
flashfind roots remove ~/Projects          # 通过 daemon writer 立即停止监听并删除索引条目

# 回收站：delete 移入这里，默认可恢复
flashfind trash list
flashfind trash --json
flashfind trash restore [id]
flashfind trash purge
```

TUI 和 `search` 会尝试连接服务；若不存在便在当前用户会话中后台执行等价于 `flashfind daemon start` 的操作。后台服务输出追加到 `daemon.log`，可通过 `flashfind daemon logs` 查看（`--follow` 能跨日志轮转/重启继续读取，并安全转义控制字符）；`status` 会显示运行状态、PID、协议、版本及日志位置，`daemon status --json`、`roots --json`、`trash --json` 提供稳定的机器可读输出。TUI 首屏加载 200 条以保持流畅；选择项接近列表末尾时会自动继续加载，不存在 200 条总上限。daemon 运行时，`flashfind index` 通过 IPC 在唯一的 writer 线程中重建 root（新 root 会先建立监听再扫描，避免监听空窗；同一时刻只接受一个索引请求，重复请求会报错返回）；`flashfind roots remove <目录>` 也经同一 writer 立即停止监听并删除条目。`rename` 会拒绝覆盖已存在的目标路径，避免静默丢失目标文件；CLI 的相对路径按调用者当前目录解析。若希望登录时服务已就绪，可由系统登录项启动：

- **Linux systemd user unit**：`ExecStart=/绝对路径/flashfind daemon run`，执行 `systemctl --user enable --now flashfind`。
- **macOS LaunchAgent**：启动命令为 `/绝对路径/flashfind daemon run`。
- **Windows Task Scheduler**：创建“用户登录时”任务，动作为 `flashfind.exe daemon run`；不需要“使用最高权限”。

具体服务清单刻意未由程序自动写入，以免未经确认修改用户的系统启动配置。

### 升级后必须重启后台服务

TUI/CLI 与 daemon 是两个独立进程。升级 `flashfind` 二进制不会替换已经监听在本机端口上的旧 daemon；旧 daemon 也不会执行新版本的 SQLite/FTS migration。客户端会通过 IPC 协议和版本协商识别这种状态并明确要求重启，而不会静默复用旧服务。升级后先执行：

```bash
flashfind daemon restart
```

若提示端口上运行的是更早、不能接受受管关闭请求的 daemon，按提示只手动结束那一次旧进程；之后均可使用上述 CLI 命令。检查索引状态：

```bash
flashfind --version        # 应显示当前安装版本，例如 0.1.1
flashfind roots            # 重启后核对每个 root 的实际条目数
flashfind search '*' --limit 1000
```

由 systemd、LaunchAgent 或 Task Scheduler 启动的服务仍应通过相应服务管理器重启；它们运行 `daemon run`，日志通常由服务管理器收集。手动或自动拉起的 FlashFind daemon 则使用 `flashfind daemon restart` 与 `flashfind daemon logs` 管理。

## 测试

```bash
cargo fmt -- --check
cargo test
cargo clippy --all-targets -- -D warnings
```

## 重新生成终端演示

演示录像的原始 asciinema 文件和 README 使用的动画 GIF 预览均纳入版本控制：

```text
docs/demos/*.cast
docs/assets/*.gif
```

生成脚本只会创建并删除 `/tmp/flashfind-demo` 下的 fixture；它不会索引 `$HOME`，也不会连接或停止正常用户数据目录中的 daemon。先构建 release binary，并在同一个隔离 Python 环境中提供 `asciinema`、`pyte` 与 `Pillow`；GIF 渲染会自动查找支持 CJK 的等宽字体（Maple Mono NF CN / Noto Sans Mono CJK SC），也可用 `--font`、`--bold-font` 指定：

```bash
cargo build --release
/path/to/python -m pip install asciinema pyte pillow
/path/to/python scripts/record_demos.py --asciinema /path/to/asciinema
```

脚本会重新录制 Unicode/组合查询、daemon 状态和 create/rename/delete 实时索引三段演示，并覆盖对应的 `.cast`、`.gif` 文件。
