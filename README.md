# lieterm

基于 `weaveui` 0.0.1 的 PuTTY 式 SSH 终端。终端仿真用 `alacritty_terminal` 0.26，SSH 客户端用 `russh` 0.65.2，宿主密钥/认证均在独立的 tokio 运行时里处理，UI 线程只负责渲染与事件转发。

## 运行

```powershell
cargo run --release
```

GitHub Actions 会在 push / PR 时运行 Linux 的 `fmt`、`clippy` 与测试；在 Actions 页面
手动触发 **Windows Release** 工作流可构建 `lieterm-windows-x86_64-<version>.zip`
（默认取 `Cargo.toml` 版本，可输入版本号覆盖），并附带 `.sha256` 校验文件。

启动即打开「新建连接」对话框：

- **本地终端** 页：下拉框列出本机真实探测到且可执行的 shell（Unix 取 `$SHELL`、`/etc/shells` 与 `PATH`，Windows 探测 PowerShell 7 / Windows PowerShell / Git Bash / 命令提示符）；
- **SSH** 页：主机、端口、用户、密码、密钥（可留空），以及可选的跳板机（`user@host:port`，逗号分隔多跳）与跳板密码（留空则沿用目标密码）。

点「连接」后对话框关闭、进入终端。顶部标题栏右侧可切换主题 / 打开设置与关于，
工具栏提供「新建连接」「断开」「清屏」「侧栏」「SFTP」「复制会话」快捷入口；
窗口尺寸变化会自动同步远端 PTY；滚轮查看回滚；键盘事件按 xterm 控制序列编码后发往远端。
无会话时显示欢迎页，提供 SSH、本地终端、SFTP 与已保存会话的快捷卡片。

### 字体配置

- `LIETERM_FONT`：字体文件路径（注册为 `Lieterm Mono`）或系统字体家族名（如 `Consolas`）。未设置时按 Consolas → Cascadia → DejaVu Sans Mono → Menlo 顺序探测。
- `LIETERM_FONT_SIZE`：字号，6–72，默认 14；行高按 19/14 的比例随之缩放。
- 所有会话标签共用同一份字体配置。

当前 `Cargo.toml` 使用 `weaveui = { path = "../weaveui" }`，直接跟进本地 weaveui 开发版本。

### SFTP 文件管理

工具栏的「SFTP」按钮（或欢迎页的「SFTP 文件」卡片）打开左侧 SFTP 页（终端区域自动缩窄，关闭后恢复）：

- 只展示服务器端目录树：根为当前远端路径，展开目录才按需拉取子项；
- 工具栏四个图标：上一层 / 上传文件 / 上传文件夹 / 下载，均使用系统原生文件选择框；
- 下载文件用保存框，下载目录按同名递归写入所选目录；上传支持多选文件与整目录递归；
- 操作结果与错误显示在面板底部。

SFTP 走**独立的 SSH 连接**（复用 `known_hosts` 与同一套认证顺序），不占用终端会话。

### ZMODEM 文件传输（rz / sz）

SSH 会话里直接跑 `rz` / `sz` 即可，无需额外配置：

- 远端 `sz file`：终端自动识别 ZMODEM 起始帧，弹出原生目录选择框（首次选择后记住），
  文件接收完再回到 shell；重名文件自动追加 ` (1)`、` (2)`，不覆盖已有文件。
- 远端 `rz`：弹出原生多选文件框，选中的文件按顺序上传到远端当前目录；取消对话框会
  向远端发取消序列，会话照常可用。
- 传输期间终端输入只认 `Ctrl+C`（中止传输）；结束后在终端里打印一行完成 / 失败提示。
- 协议由 `zmodem2` 调用方驱动状态机实现，限制单文件 < 4GB，断点续传 / 崩溃恢复未接入。

### 本地 shell（不需要 SSH 服务器）

```powershell
$env:LIETERM_LOCAL='pwsh'   # 或 cmd / bash（Windows 走 ConPTY，Unix 走 pty）
cargo run --release
```

试验用环境变量：

- `LIETERM_LOCAL_CMD`：启动后自动下发一条命令（无键盘交互也能验证渲染链路）。
- `LIETERM_IME=1`：允许系统 IME（默认关闭，避免终端里的 ASCII 命令被输入法组合成汉字）。

### SSH 认证与安全

- **主机密钥**：`~/.ssh/known_hosts` 按 TOFU 记录首次见到的密钥（等同
  `StrictHostKeyChecking=accept-new`）；同一主机密钥变化即拒绝连接，并把指纹回报到
  连接对话框。`LIETERM_KNOWN_HOSTS` 可覆盖路径。
  - 22 端口记为 `host`，其它端口记为 `[host]:port`；`|1|` hashed hostname 当作"未知"。
- **认证顺序**：指定私钥（或 `~/.ssh/config` 的 `IdentityFile`，再回退
  `~/.ssh/id_ed25519` / `id_ecdsa` / `id_rsa`）→ 密码 → 键盘交互（密码回填）。
  加密私钥会用密码字段尝试解锁一次。
- **终端密码提示**：密码留空且公钥认证未通过时，会在终端里提示
  `user@host's password:` 并等待输入（不回显，最多重试 3 次，Ctrl+C 取消）；
  服务端只提供 keyboard-interactive 时按服务端提示逐项询问。用户名留空时与
  OpenSSH 一致，依次回退 `~/.ssh/config` 的 `User` 与当前系统用户。
- **SSH 配置**：`~/.ssh/config` 的 `HostName` / `Port` / `User` / `IdentityFile` /
  `ProxyJump` 作为兜底（支持 `*` / `?` 与 `!` 否定，首个匹配值生效）；
  `LIETERM_SSH_CONFIG` 可覆盖路径。IP 直连不走别名配置。
- **跳板机 / 堡垒机**：通过 `direct-tcpip` 转发到目标，支持 `[user@]host[:port]` 与
  逗号分隔的多跳链；每一跳独立记录主机密钥到 `known_hosts`。跳板机用户 / 端口 / 密钥
  可由 `~/.ssh/config` 的对应 Host 别名补齐，跳板密码留空时复用目标密码。
- **超时/保活**：连接 15 s 超时；keepalive 20 s × 3。
- 连接失败原因显示在重新打开的连接对话框里（红字）。

## 结构

- `src/term.rs`：`alacritty_terminal::Term` + `vte::ansi::Processor`，把可见单元格拼成 weaveui `Scene`，用 `VelloPixmapRenderer` 光栅化成 RGBA 位图（`Pixmap::into_pixels` 零拷贝取出）。
- `src/keys.rs`：逻辑键名 → xterm 转义序列（方向键、功能键、Ctrl/Alt/Shift 修饰、IME）。
- `src/ssh.rs`：russh 连接、known_hosts 校验、私钥/密码/键盘交互认证、PTY、shell、双向数据中继。
- `src/known_hosts.rs` / `src/ssh_config.rs`：OpenSSH `known_hosts` 与精简 `~/.ssh/config` 解析。
- `src/sftp.rs`：`russh-sftp` 子系统、目录列表 / 上传 / 下载任务；复用 `ssh::connect_authenticated`。
- `src/zmodem.rs`：扫描终端输出里的 ZMODEM 起始帧，驱动 `zmodem2` 状态机完成 `rz` / `sz` 收发。
- `src/app.rs`：事件泵与窗口状态；只把视口 / 缩放 / 终端数据写进 `Shared` 并标记脏，
  不再自己算终端矩形、不再铺整窗底图。
- `src/session.rs`：`Session` / `Shared` 等运行时状态；`Shared::sessions` 是会话状态的
  唯一真源，"活动会话的屏幕阶段 / 标题 / 输入通道"全部由 `active_session()` 派生。
- `src/storage.rs`：侧栏保存记录与文件夹的 TSV 编解码与读写（`~/.lieterm/*.tsv`）。
- `src/ui.rs`：唯一的自定义 `Component`（`Root`）。终端是布局内的一个画面：
  `NodeData::Image`（`ImageFit::Fill`）显示光栅化结果，绝对定位的 passive `TextInput`
  覆盖其上只借焦点与键盘；尺寸、DPI、滚动条位置全部由 DOM/layout 决定。

## 布局（SecureCRT / VSCode 风格）

```text
标题栏（lieterm v0.1 · 主题 / 设置 / 关于）
工具栏（新建连接 · 断开 · 清屏 · 侧栏 · SFTP · 复制会话 / 复制 Channel）
工作区 ─ 左侧栏 260px（保存的连接 | SFTP，可折叠）│ 主区域（会话标签条 + 终端画面 / 连接空态 / 欢迎页）
快捷命令行（输入框 · 发送 · 清屏/日期/帮助宏）
状态栏（终端标题 · 列×行 · 会话短标签，单行截断）
```

- 整体使用 `UiTheme::light()` 浅色主题；终端画布本身仍是深色 ANSI 配色。
- 侧栏“保存的连接”列出 `~/.lieterm/sessions.tsv` 中的记录（不保存密码）；在“新建连接”
  对话框填好信息后点“保存连接”，回到侧栏**双击**该行即可快速连接。
- 侧栏的 `sidebar_open` / `sidebar_tab` 存在 `Shared`，Toolbar 按钮和页签点击只改状态；
  改动方直接失效（页签点击经 XML 动作立即切页、宿主变化经 `UiNotice::Body` 重建工作区），
  终端像素缓存不受影响。
- 终端区域顶部是多会话标签条：每个标签一个独立 `Terminal` / 输入通道，点标签切换，
  `+` 打开新建连接；**右键标签**可“复制会话”或“关闭会话”。SSH 复制会话会复用同一份
  连接参数（含认证信息，仅内存）重新建连；本地会话复制复用同一 shell。SSH 标签的右键菜单
  额外提供“复制 Channel（复用连接）”：不重新认证，直接在原 SSH 连接上开新的 PTY channel；
  关闭最后一个 channel 时才断开 TCP 连接。
- 后台事件由 `Bridge::for_session(id)` 打上会话 id，`Shared::sessions` 是会话状态唯一真源，
  后台数据不会写进当前活动标签。
- 对话框为左对齐表单 + 右下角按钮（取消 / 保存连接 / 连接）；取消会同步
  `Shared::dialog_open`，连接建立后宿主经 `UiNotice::Dialog` 把它关掉。
- 快捷命令行的“发送”把文本加 `\r` 写入会话输入通道；宏按钮发送 `clear` / `date` / `help`。
  未连接时这些按钮无副作用。

## 迁移后的 weaveui API

全部来自本地 path 依赖的 weaveui（`../weaveui`，含 `markup` feature），无本地补丁：

1. `NodeData::TextInput { passive: true, .. }`：只借焦点和键盘，不改文本、不画插入符；
   按键与滚轮以 `RawCommand::Key` / `RawCommand::Wheel` 上报。
2. `Runtime::focus_passive()`：连接建立后把键盘交给第一个捕获面（不必自己遍历实体表）。
3. `NodeData::Image { fit: ImageFit::Fill, .. }` + `Ctx::set_data`：终端位图是 DOM 节点，
   重画只登记该节点矩形，不再整窗 damage。
4. `Ctx::wake_in` + `RawCommand::Timer`：光标闪烁由 Component 自己的定时器驱动，
   精确剩余秒数、失焦即停。
5. `Mailbox`（`Ctx::mailbox()`）：宿主在 `on_frame` 里改完 `Shared` 后投递
   `UiNotice`，`Root::message` 立即更新界面——没有 rev 计数器，也没有每帧快照 diff；
   `send` 自带跨线程唤醒，不再需要手工 `WindowOpener::redraw` 通知 UI 状态同步。
6. `Ctx::request_after_layout` + `Component::after_layout`：终端位图在布局后回调里
   绘制（此时 bounds 已可用），首帧 / 重建不再需要 `wake_in(0.0)` 补帧。
7. `MenuItem::build_context`：程序化上下文菜单，免触发器、不占布局。

## 内存与性能诊断

- 每个终端会话保留 2000 行回滚（`SCROLLBACK_LINES`）；alacritty 默认 10000 行，200 列时单个 Term 的网格可达约 100 MB，多会话线性叠加。
- 终端行缓冲跨帧复用（`row_buffer`），避免每帧重建 `Vec<Vec<CellView>>`。
- `LIETERM_TRACE=1` 的日志输出 `sessions` / `history` / `image_kb` / `render`，用于定位内存与帧时间。
- 尚未做脏行渲染：终端持续输出时仍会每帧重建整屏 Scene 与像素缓冲。

## 集成测试（Podman 真实 sshd）

默认 `cargo test` 会跳过容器相关用例。本机有 Podman 时可用真实 OpenSSH 服务端验证连接与操作：

```bash
LIETERM_PODMAN_IT=1 cargo test podman_ -- --nocapture --test-threads=1
```

- 镜像默认使用 `localhost/lieterm-sshd-test:latest`，不存在时会按 `tests/podman/Containerfile` 构建；可用 `LIETERM_PODMAN_IMAGE` 指定其他镜像。
- 容器内启动三个 sshd：`2222`（密码 / 公钥）、`2223`（仅 keyboard-interactive）、`2224`（空密码），账号与密钥在镜像构建时生成。
- 覆盖：密码 / 公钥 / keyboard-interactive / 空密码认证、终端交互式密码提示与重试 / 取消、shell 命令与 PTY resize、同一连接复制 Channel、`known_hosts` TOFU 记录，SFTP 上传 / 列表刷新 / 下载 / 重命名，以及经跳板机容器转发到私有网络目标的 shell 与 SFTP 操作。

## 当前限制

- 尚未接入 Pageant / ssh-agent、证书认证与 `~/.ssh/config` 的 `Include` / `Match`。
- SFTP 支持树浏览、多文件与整目录递归上传 / 下载；无进度条与断点续传。
- ZMODEM 单文件上限 4GB，未接入断点续传 / 崩溃恢复。
- `known_hosts` 只核对明文 hostname；`|1|` hashed hostname 条目按"未知"处理，不会误报不匹配（也不会被复用）。
- 终端鼠标支持拖选与右键菜单（复制 / 粘贴 / 选择全部；无选区时不显示复制项，粘贴支持 bracketed paste）；OSC52 剪贴板透传、鼠标上报（SGR）尚未实现。
- 宽字符按**列位置**绘制：每个宽字符单独成段，起点为 `col × cell_width`；窄字符按
  "列连续 + 同色同属性"成段，段起点同样是 `col × cell_width`。parley 只负责字形与段内
  排版，跨段位置全部由列号决定。像素级核对：20 个 CJK 后的 `X` 与 40 个 ASCII 后的
  `X` 落在同一列。
- 光标闪烁由终端 Component 的 `wake_in` 定时器驱动（0.53 s）。
- 性能参考（release，960×640）：ASCII 满屏约 8 ms/帧，全中文满屏（32 行 × 60 字）约 21 ms/帧
  （耗时在 parley 排版与 vello 绘制字形，不在网格定位）。终端已改为节点内重绘，
  但仍是整屏 Scene 重建；脏行缓存尚未做。
