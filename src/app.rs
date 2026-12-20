//! weaveui 应用层：连接对话框（本地 / SSH）+ 终端画面 + 菜单栏 + 后台事件泵。
//!
//! 启动即打开一个模态对话框：两个选项卡（本地终端 / SSH），本地终端用下拉选择 shell。
//! 菜单栏的「文件 / 会话 / 帮助」下拉与 shell 下拉都走 weaveui 的 `MenuItem` 浮层；
//! 终端像素是 Component 树内的 `NodeData::Image`，不再是整窗底图。

use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc as std_mpsc};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use weaveui::platform::{AppHandler, WindowContext, WindowId, WindowOpener};

use crate::{
    local,
    session::{Screen, Session, SessionId, SessionKind, SftpState, Shared},
    sftp,
    sftp::{SftpAction, SftpEvent},
    ssh,
    ssh::{AuthOptions, ConnectOptions},
    storage,
    term::{self, Terminal},
    ui::{Root, UiNotice},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiEvent {
    Input(Vec<u8>),
    Resize {
        cols: u32,
        rows: u32,
        px_width: u32,
        px_height: u32,
    },
    /// 远端 `rz`：用户选好的上传文件（空 = 取消）。
    ZmodemFiles(Vec<PathBuf>),
    /// 远端 `sz`：用户选好的接收目录（`None` = 取消）。
    ZmodemTarget(Option<PathBuf>),
}

/// 后台事件带上会话 id，避免后台数据写进当前活动标签。
#[derive(Clone, Debug)]
pub struct SessionEvent {
    pub session: SessionId,
    pub event: SshEvent,
}

#[derive(Clone, Debug)]
pub enum SshEvent {
    Connected(String),
    /// 认证阶段要在终端里显示提示并等待键盘输入（例如密码）。
    AuthPrompt,
    Data(Vec<u8>),
    Error(String),
    Closed,
    /// 远端发起了 ZMODEM 传输，需要用户选文件（上传）或目录（下载）。
    ZmodemRequest {
        upload: bool,
    },
    /// ZMODEM 传输开始：文件名、方向（true=下载）。
    ZmodemTransferStarted {
        name: String,
        download: bool,
    },
    /// ZMODEM 传输进度：已传字节数、总字节数（None 表示未知）。
    ZmodemTransferProgress {
        transferred: u64,
        total: Option<u64>,
    },
    /// ZMODEM 传输结束（成功或取消）。
    ZmodemTransferFinished,
    /// ZMODEM 结束提示。
    ZmodemNotice(String),
}

pub enum UiAction {
    /// 新建本地终端标签（由应用层分配 session id）。
    OpenLocal {
        shell: String,
    },
    /// 欢迎页：新建本地会话（使用默认 shell）。
    NewLocalConnection,
    /// 新建 SSH 标签（由应用层分配 session id）。
    OpenSsh {
        options: ConnectOptions,
    },
    /// 清屏（菜单「会话 > 清屏」）。
    Clear(SessionId),
    /// 断开指定会话（关闭标签）。
    Disconnect(SessionId),
    /// 切换活动标签。
    Select(SessionId),
    /// 关闭指定标签。
    CloseTab(SessionId),
    /// 复制 SSH 会话配置并新建标签（重新建 TCP 连接）。
    Duplicate(SessionId),
    /// 在同一 SSH 连接上开一个新 shell channel。
    DuplicateChannel(SessionId),
    /// 应用主题切换（UI 状态由 `Root` 持有，这里只负责设置运行时主题）。
    SetTheme {
        dark: bool,
    },
    /// 打开 SFTP 侧栏（独立 SSH 连接）。
    SftpOpen {
        options: AuthOptions,
    },
    /// 转交给当前 SFTP 任务的请求。
    SftpAction(SftpAction),
    SftpClose,
}

/// 后台任务用它把数据到达事件送到 UI 线程，并请求一次重画。
/// 重画请求：后台任务把结果送到 UI 线程后顺手唤醒一次重绘。
#[derive(Clone, Default)]
pub struct Wake {
    slot: Arc<Mutex<Option<(WindowOpener, WindowId)>>>,
}

impl Wake {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 窗口就绪后绑定 opener；绑定之前的唤醒请求直接丢弃。
    pub fn bind(&self, opener: WindowOpener, id: WindowId) {
        if let Ok(mut slot) = self.slot.lock() {
            *slot = Some((opener, id));
        }
    }

    pub fn request(&self) {
        if let Ok(slot) = self.slot.lock()
            && let Some((opener, id)) = slot.as_ref()
        {
            opener.redraw(*id);
        }
    }
}

/// 会话后台任务 → UI 线程的事件通道；每个 `Bridge` 绑定一个会话。
#[derive(Clone)]
pub struct Bridge {
    events: UnboundedSender<SessionEvent>,
    wake: Wake,
    session: SessionId,
}

impl Bridge {
    #[must_use]
    pub fn new(events: UnboundedSender<SessionEvent>, wake: Wake, session: SessionId) -> Self {
        Self {
            events,
            wake,
            session,
        }
    }

    pub fn notify(&self, event: SshEvent) {
        let _ = self.events.send(SessionEvent {
            session: self.session,
            event,
        });
        self.wake.request();
    }
}

pub struct LietermApp {
    shared: Arc<Mutex<Shared>>,
    actions_tx: std_mpsc::Sender<UiAction>,
    actions_rx: std_mpsc::Receiver<UiAction>,
    events_tx: UnboundedSender<SessionEvent>,
    events_rx: UnboundedReceiver<SessionEvent>,
    /// SFTP 任务有独立的通道与事件类型，不借用会话 id。
    sftp_events_tx: UnboundedSender<SftpEvent>,
    sftp_events_rx: UnboundedReceiver<SftpEvent>,
    /// 当前 SFTP 任务的请求通道（`None` 表示未打开）。
    sftp_actions: Option<UnboundedSender<SftpAction>>,
    wake: Wake,
    /// 新建标签复用的字体配置。
    font: term::FontConfig,

    runtime: tokio::runtime::Handle,
    focus_pending: bool,
    /// 远程标题同步（只在变化时调 `set_title`）。
    last_title: String,
    /// ZMODEM 下载目录（首次选择后记住，后续 `sz` 直接落盘）。
    zmodem_dir: Option<PathBuf>,
    /// `LIETERM_LOCAL` 指定的本地 shell：首帧自动进入会话（试验 / 演示用）。
    pending_local: Option<String>,
    /// `Root` 的跨线程邮箱：`on_frame` 里改完 `Shared` 后投递 [`UiNotice`]。
    ui_mailbox: Option<weaveui::widget::Mailbox>,
}

impl LietermApp {
    pub fn new(
        terminal: Terminal,
        runtime: tokio::runtime::Handle,
        pending_local: Option<String>,
    ) -> Self {
        let font = terminal.font().clone();
        let shared = Arc::new(Mutex::new(Shared {
            width: 800.0,
            height: 600.0,
            saved: storage::load_saved_sessions(),
            folders: storage::load_saved_folders(),
            // 终端默认关 IME：`LIETERM_IME=1` 时才允许拼音输入。
            ime: std::env::var_os("LIETERM_IME").is_some(),
            ..Shared::default()
        }));
        let (actions_tx, actions_rx) = std_mpsc::channel();
        let (events_tx, events_rx) = unbounded_channel();
        let (sftp_events_tx, sftp_events_rx) = unbounded_channel();
        Self {
            shared,
            actions_tx,
            actions_rx,
            events_tx,
            events_rx,
            sftp_events_tx,
            sftp_events_rx,
            sftp_actions: None,
            wake: Wake::new(),
            font,

            runtime,
            focus_pending: false,
            last_title: String::new(),
            zmodem_dir: None,
            pending_local,
            ui_mailbox: None,
        }
    }

    /// 把界面相关的状态变化直接报告给 `Root`（「谁改状态谁报告失效」）。
    fn notify_ui(&self, notice: crate::ui::UiNotice) {
        if let Some(mailbox) = &self.ui_mailbox {
            mailbox.send(notice);
        }
    }

    /// 给指定会话的后台任务发一条 UI→后台事件。
    fn send_session_event(&self, session: SessionId, event: UiEvent) {
        let Ok(shared) = self.shared.lock() else {
            return;
        };
        let Some(target) = shared.sessions.iter().find(|item| item.id == session) else {
            return;
        };
        let Ok(slot) = target.input.lock() else {
            return;
        };
        if let Some(sender) = slot.as_ref() {
            let _ = sender.send(event);
        }
    }

    fn mark_term_dirty(&self, session: SessionId) {
        if let Ok(mut shared) = self.shared.lock()
            && shared.active == Some(session)
        {
            shared.term_dirty = true;
        }
    }

    /// 每个会话后台任务拿到的 Bridge：事件带会话 id，唤醒同一个窗口。
    fn bridge_for(&self, session: SessionId) -> Bridge {
        Bridge::new(self.events_tx.clone(), self.wake.clone(), session)
    }

    /// 给会话装上输入通道，返回终端当前网格尺寸（作为 PTY 初始尺寸）。
    fn attach_input(&self, session: SessionId, input: UnboundedSender<UiEvent>) -> (u32, u32) {
        let Ok(mut shared) = self.shared.lock() else {
            return (80, 24);
        };
        let Some(target) = shared.session_mut(session) else {
            return (80, 24);
        };
        if let Ok(mut slot) = target.input.lock() {
            *slot = Some(input);
        }
        target
            .terminal
            .lock()
            .map(|terminal| (terminal.cols() as u32, terminal.rows() as u32))
            .unwrap_or((80, 24))
    }

    fn new_session(&mut self, kind: SessionKind, title: String) -> Option<SessionId> {
        let (id, terminal) = {
            let Ok(mut shared) = self.shared.lock() else {
                return None;
            };
            let id = shared.next_session_id;
            shared.next_session_id += 1;
            (
                id,
                Arc::new(Mutex::new(Terminal::new(80, 24, self.font.clone()))),
            )
        };
        let session = Session {
            id,
            title,
            kind,
            terminal,
            input: Arc::new(Mutex::new(None)),
            screen: Screen::Connecting,
            connection: None,
            error: None,
        };
        if let Ok(mut shared) = self.shared.lock() {
            shared.sessions.push(session);
            shared.active = Some(id);
            shared.term_dirty = true;
        }
        self.notify_ui(UiNotice::Sessions);
        self.notify_ui(UiNotice::Dialog(false));
        Some(id)
    }

    fn select_session(&mut self, id: SessionId) {
        if let Ok(mut shared) = self.shared.lock() {
            if shared.active == Some(id) || shared.session_mut(id).is_none() {
                return;
            }
            shared.active = Some(id);
            shared.term_dirty = true;
        }
        self.notify_ui(UiNotice::Sessions);
        self.focus_pending = true;
    }

    fn close_session(&mut self, id: SessionId) {
        let mut should_close_sftp = false;
        let mut show_dialog = false;
        if let Ok(mut shared) = self.shared.lock() {
            let Some(index) = shared.sessions.iter().position(|item| item.id == id) else {
                return;
            };
            let was_active = shared.active == Some(id);
            shared.sessions.remove(index);
            if was_active {
                // 优先接上原来的下一个标签，没有就退到前一个；都没有则回到空闲态。
                let next = shared
                    .sessions
                    .get(index)
                    .or_else(|| index.checked_sub(1).and_then(|i| shared.sessions.get(i)))
                    .map(|session| session.id);
                shared.active = next;
                shared.term_dirty = true;
                if next.is_none() {
                    show_dialog = true;
                    shared.sftp = SftpState::default();
                    should_close_sftp = true;
                }
            }
        }
        self.notify_ui(UiNotice::Sessions);
        if show_dialog {
            self.notify_ui(UiNotice::Dialog(true));
        }
        if should_close_sftp {
            if let Some(actions) = self.sftp_actions.take() {
                let _ = actions.send(SftpAction::Close);
            }
            self.notify_ui(UiNotice::Sftp);
        }
        self.focus_pending = false;
    }

    /// 改活动会话的标题：状态栏与标签名都取它，只有一处真源。
    fn set_session_title(&mut self, text: impl Into<String>) {
        let text = text.into();
        if let Ok(mut shared) = self.shared.lock()
            && let Some(id) = shared.active
            && let Some(session) = shared.session_mut(id)
        {
            session.title = text;
        }
    }

    /// 启动本地 shell：每个标签有自己的输入通道，事件也带 session id。
    fn start_local(&mut self, session: SessionId, shell: String) {
        let (input_tx, input_rx) = unbounded_channel();
        let (cols, rows) = self.attach_input(session, input_tx.clone());
        self.set_session_title(format!("正在启动 {shell}…"));
        self.notify_ui(UiNotice::Sessions);
        local::spawn(
            &shell,
            u16::try_from(cols).unwrap_or(u16::MAX),
            u16::try_from(rows).unwrap_or(u16::MAX),
            input_rx,
            self.bridge_for(session),
        );
        if let Ok(command) = std::env::var("LIETERM_LOCAL_CMD") {
            let _ = input_tx.send(UiEvent::Input(format!("{command}\r\n").into_bytes()));
        }
    }

    fn connect_ssh(&mut self, session: SessionId, mut options: ConnectOptions) {
        let (input_tx, input_rx) = unbounded_channel();
        let (cols, rows) = self.attach_input(session, input_tx);
        options.cols = cols;
        options.rows = rows;
        // 连接成功后把句柄挂回会话本身，复制 channel 与释放生命周期都由它决定。
        let shared = Arc::clone(&self.shared);
        ssh::spawn(
            &self.runtime,
            options,
            input_rx,
            self.bridge_for(session),
            move |connection| {
                if let Ok(mut shared) = shared.lock()
                    && let Some(target) = shared.session_mut(session)
                {
                    target.connection = Some(connection);
                }
            },
        );
    }

    fn duplicate_channel(&mut self, id: SessionId) {
        let (connection, options, title) = {
            let Ok(shared) = self.shared.lock() else {
                return;
            };
            let Some(session) = shared.sessions.iter().find(|item| item.id == id) else {
                return;
            };
            let SessionKind::Ssh { options } = &session.kind else {
                return;
            };
            let Some(connection) = session.connection.clone() else {
                return;
            };
            (
                connection,
                (**options).clone(),
                format!(
                    "{}@{}:{} (channel)",
                    options.user, options.host, options.port
                ),
            )
        };
        let Some(new_id) = self.new_session(
            SessionKind::Ssh {
                options: Box::new(options),
            },
            title,
        ) else {
            return;
        };
        let (input_tx, input_rx) = unbounded_channel();
        let (cols, rows) = self.attach_input(new_id, input_tx);
        // 新 channel 与源标签共享同一条 SSH 连接，后续还能继续复制 Channel。
        if let Ok(mut shared) = self.shared.lock()
            && let Some(target) = shared.session_mut(new_id)
        {
            target.connection = Some(Arc::clone(&connection));
        }
        connection.spawn_channel(&self.runtime, cols, rows, input_rx, self.bridge_for(new_id));
    }

    fn duplicate_session(&mut self, id: SessionId) {
        let kind = {
            let Ok(shared) = self.shared.lock() else {
                return;
            };
            shared
                .sessions
                .iter()
                .find(|item| item.id == id)
                .map(|item| item.kind.clone())
        };
        let Some(kind) = kind else {
            return;
        };
        match kind {
            SessionKind::Local { shell } => {
                if let Some(new_id) = self.new_session(
                    SessionKind::Local {
                        shell: shell.clone(),
                    },
                    shell.clone(),
                ) {
                    self.start_local(new_id, shell);
                }
            }
            SessionKind::Ssh { options } => {
                let title = format!("{}@{}:{}", options.user, options.host, options.port);
                if let Some(new_id) = self.new_session(
                    SessionKind::Ssh {
                        options: options.clone(),
                    },
                    title,
                ) {
                    self.connect_ssh(new_id, *options);
                }
            }
        }
    }
}

/// 把输出写进终端解析器，并把 DA / 颜色 / 文本区尺寸等查询应答写回会话 PTY。
fn write_terminal_output(target: &Session, bytes: &[u8]) {
    let replies = target
        .terminal
        .lock()
        .map(|mut terminal| terminal.advance(bytes))
        .unwrap_or_default();
    if replies.is_empty() {
        return;
    }
    if let Ok(slot) = target.input.lock()
        && let Some(sender) = slot.as_ref()
    {
        let _ = sender.send(UiEvent::Input(replies));
    }
}

impl AppHandler for LietermApp {
    fn build_ui(&mut self, ctx: &mut WindowContext<'_>) {
        ctx.runtime
            .ui_mut()
            .set_theme(weaveui::widget::UiTheme::light());
        let mut root = Root::new(Arc::clone(&self.shared), self.actions_tx.clone());
        if let Ok(shell) = std::env::var("LIETERM_LOCAL") {
            let shell = shell.trim();
            let index = local::detect_shells().iter().position(|option| {
                option.name.eq_ignore_ascii_case(shell)
                    || option.command.eq_ignore_ascii_case(shell)
                    || PathBuf::from(&option.command)
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case(shell))
            });
            if let Some(index) = index {
                root.set_shell(index);
            }
        }
        let handle = ctx.runtime.mount(root);
        if let Some(root) = ctx.runtime.component_mut::<Root>(handle.id) {
            self.ui_mailbox = root.mailbox();
        }
    }

    fn window_opened(&mut self, ctx: &mut WindowContext<'_>) {
        self.wake.bind(ctx.opener.clone(), ctx.id);
    }

    fn on_resize(&mut self, ctx: &mut WindowContext<'_>, viewport: weaveui::geom::Size) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.width = viewport.width;
            shared.height = viewport.height;
            shared.scale = ctx.runtime.scale();
            shared.term_dirty = true;
        }
    }

    fn on_frame(&mut self, ctx: &mut WindowContext<'_>) {
        if let Some(shell) = self.pending_local.take()
            && let Some(id) = self.new_session(
                SessionKind::Local {
                    shell: shell.clone(),
                },
                shell.clone(),
            )
        {
            self.start_local(id, shell);
        }

        while let Ok(action) = self.actions_rx.try_recv() {
            match action {
                UiAction::OpenLocal { shell } => {
                    let Some(id) = self.new_session(
                        SessionKind::Local {
                            shell: shell.clone(),
                        },
                        shell.clone(),
                    ) else {
                        continue;
                    };
                    self.start_local(id, shell);
                }
                UiAction::NewLocalConnection => {
                    let shell = local::default_shell();
                    let Some(id) = self.new_session(
                        SessionKind::Local {
                            shell: shell.clone(),
                        },
                        shell.clone(),
                    ) else {
                        continue;
                    };
                    self.start_local(id, shell);
                }
                UiAction::OpenSsh { options } => {
                    let title = format!("{}@{}:{}", options.user, options.host, options.port);
                    let payload = options.clone();
                    let Some(id) = self.new_session(
                        SessionKind::Ssh {
                            options: Box::new(payload.clone()),
                        },
                        title,
                    ) else {
                        continue;
                    };
                    self.connect_ssh(id, payload);
                }
                UiAction::Clear(session) => {
                    if let Ok(mut shared) = self.shared.lock()
                        && let Some(target) =
                            shared.sessions.iter_mut().find(|item| item.id == session)
                        && let Ok(mut terminal) = target.terminal.lock()
                    {
                        let _ = terminal.advance(b"\x1b[2J\x1b[H");
                    }
                    self.mark_term_dirty(session);
                }
                UiAction::Disconnect(session) => self.close_session(session),
                UiAction::Select(session) => self.select_session(session),
                UiAction::Duplicate(session) => self.duplicate_session(session),
                UiAction::DuplicateChannel(session) => self.duplicate_channel(session),
                UiAction::SftpOpen { options } => {
                    let (actions, rx) = unbounded_channel();
                    let bridge = sftp::Bridge::new(self.sftp_events_tx.clone(), self.wake.clone());
                    sftp::spawn(&self.runtime, options, rx, bridge);
                    self.sftp_actions = Some(actions);
                }
                UiAction::SftpAction(action) => {
                    if let Some(actions) = &self.sftp_actions {
                        let _ = actions.send(action);
                    }
                }
                UiAction::SftpClose => {
                    if let Some(actions) = self.sftp_actions.take() {
                        let _ = actions.send(SftpAction::Close);
                    }
                }
                UiAction::CloseTab(session) => {
                    self.close_session(session);
                }
                UiAction::SetTheme { dark } => {
                    let theme = if dark {
                        weaveui::widget::UiTheme::dark()
                    } else {
                        weaveui::widget::UiTheme::light()
                    };
                    ctx.runtime.ui_mut().set_theme(theme);
                    self.notify_ui(UiNotice::Theme(dark));
                }
            }
        }

        while let Ok(SessionEvent { session, event }) = self.events_rx.try_recv() {
            match event {
                SshEvent::Connected(label) => {
                    let mut became_active = false;
                    if let Ok(mut shared) = self.shared.lock() {
                        let active = shared.active == Some(session);
                        if let Some(target) = shared.session_mut(session) {
                            target.screen = Screen::Session;
                            target.title = label;
                            target.error = None;
                        }
                        if active {
                            shared.term_dirty = true;
                            became_active = true;
                        }
                    }
                    if became_active {
                        self.focus_pending = true;
                    }
                    self.notify_ui(UiNotice::Sessions);
                }
                SshEvent::AuthPrompt => {
                    let mut became_active = false;
                    if let Ok(mut shared) = self.shared.lock()
                        && let Some(target) = shared.session_mut(session)
                    {
                        if target.screen != Screen::Failed {
                            target.screen = Screen::Prompt;
                        }
                        if shared.active == Some(session) {
                            shared.term_dirty = true;
                            became_active = true;
                        }
                    }
                    if became_active {
                        self.focus_pending = true;
                    }
                    self.notify_ui(UiNotice::Sessions);
                }
                SshEvent::Data(bytes) => {
                    if let Ok(mut shared) = self.shared.lock()
                        && let Some(target) = shared.session_mut(session)
                    {
                        write_terminal_output(target, &bytes);
                        if shared.active == Some(session) {
                            shared.term_dirty = true;
                        }
                    }
                }
                SshEvent::Error(message) => {
                    if let Ok(mut shared) = self.shared.lock()
                        && let Some(target) = shared.session_mut(session)
                    {
                        target.screen = Screen::Failed;
                        target.title = match &target.kind {
                            SessionKind::Local { shell } => format!("本地 {shell}"),
                            SessionKind::Ssh { options } => {
                                format!("{}@{}:{}", options.user, options.host, options.port)
                            }
                        };
                        target.error = Some(message);
                    }
                    self.notify_ui(UiNotice::Sessions);
                }
                SshEvent::Closed => {
                    if let Ok(mut shared) = self.shared.lock()
                        && let Some(target) = shared.session_mut(session)
                    {
                        // 启动失败（例如找不到 shell）后紧接着的 Closed 不覆盖失败状态。
                        if target.screen != Screen::Failed {
                            target.screen = Screen::Idle;
                            target.title.push_str("  (连接已关闭)");
                        }
                        // 连接句柄随会话失效：不再允许从这条会话复制 channel。
                        target.connection = None;
                    }
                    self.notify_ui(UiNotice::Sessions);
                }
                SshEvent::ZmodemRequest { upload } => {
                    if upload {
                        let files = rfd::FileDialog::new()
                            .set_title("ZMODEM：选择要发送的文件")
                            .pick_files()
                            .unwrap_or_default();
                        self.send_session_event(session, UiEvent::ZmodemFiles(files));
                    } else {
                        let dir = self.zmodem_dir.clone().or_else(|| {
                            rfd::FileDialog::new()
                                .set_title("ZMODEM：选择接收目录")
                                .pick_folder()
                        });
                        if dir.is_some() {
                            self.zmodem_dir = dir.clone();
                        }
                        self.send_session_event(session, UiEvent::ZmodemTarget(dir));
                    }
                }
                SshEvent::ZmodemNotice(message) => {
                    if let Ok(mut shared) = self.shared.lock()
                        && let Some(target) =
                            shared.sessions.iter_mut().find(|item| item.id == session)
                    {
                        if let Ok(mut terminal) = target.terminal.lock() {
                            let _ = terminal.advance(
                                format!("\r\n\x1b[36m[lieterm] {message}\x1b[0m\r\n").as_bytes(),
                            );
                        }
                        if shared.active == Some(session) {
                            shared.term_dirty = true;
                        }
                    }
                }
                SshEvent::ZmodemTransferStarted { name, download } => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.zmodem_transfer = Some(crate::session::ZmodemTransferInfo {
                            name,
                            download,
                            transferred: 0,
                            total: None,
                        });
                        if shared.active == Some(session) {
                            shared.term_dirty = true;
                        }
                    }
                    self.notify_ui(UiNotice::Sessions);
                }
                SshEvent::ZmodemTransferProgress { transferred, total } => {
                    if let Ok(mut shared) = self.shared.lock() {
                        if let Some(ref mut transfer) = shared.zmodem_transfer {
                            transfer.transferred = transferred;
                            transfer.total = total;
                        }
                        if shared.active == Some(session) {
                            shared.term_dirty = true;
                        }
                    }
                }
                SshEvent::ZmodemTransferFinished => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.zmodem_transfer = None;
                        if shared.active == Some(session) {
                            shared.term_dirty = true;
                        }
                    }
                    self.notify_ui(UiNotice::Sessions);
                }
            }
        }

        while let Ok(event) = self.sftp_events_rx.try_recv() {
            if let Ok(mut shared) = self.shared.lock() {
                match event {
                    SftpEvent::Ready { path, entries } => {
                        shared.sftp.listings.clear();
                        shared.sftp.listings.insert(path.clone(), entries);
                        shared.sftp.path = path.clone();
                        shared.sftp.notice = format!("SFTP 目录：{path}");
                    }
                    SftpEvent::Root { path, entries } => {
                        shared.sftp.listings.clear();
                        shared.sftp.listings.insert(path.clone(), entries);
                        shared.sftp.path = path.clone();
                        shared.sftp.notice = path;
                    }
                    SftpEvent::Listing { path, entries } => {
                        shared.sftp.listings.insert(path, entries);
                    }
                    SftpEvent::Notice(message) => {
                        shared.sftp.notice = message;
                    }
                    SftpEvent::Error(message) => {
                        shared.sftp.notice = format!("错误：{message}");
                    }
                }
            }
            self.notify_ui(UiNotice::Sftp);
        }

        let title = match self.shared.lock() {
            Ok(shared) => shared.active_session().map_or_else(
                || "lieterm".to_owned(),
                |session| {
                    session
                        .terminal
                        .lock()
                        .map_or_else(|_| "lieterm".to_owned(), |terminal| terminal.title())
                },
            ),
            Err(_) => "lieterm".to_owned(),
        };
        if title != self.last_title {
            self.last_title = title.clone();
            // 终端默认标题就是应用名，避免出现 “lieterm — lieterm” 这种重复。
            let window_title = if title == "lieterm" {
                "lieterm".to_owned()
            } else {
                format!("{title} — lieterm")
            };
            ctx.set_title(&window_title);
        }

        if self.focus_pending {
            if ctx.runtime.focus_passive() {
                self.focus_pending = false;
            } else {
                ctx.opener.redraw(ctx.id);
            }
        }
    }
}

#[cfg(test)]
mod tests;
