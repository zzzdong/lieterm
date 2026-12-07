//! weaveui 应用层：连接对话框（本地 / SSH）+ 终端画面 + 菜单栏 + 后台事件泵。
//!
//! 启动即打开一个模态对话框：两个选项卡（本地终端 / SSH），本地终端用下拉选择 shell。
//! 菜单栏的「文件 / 会话 / 帮助」下拉与 shell 下拉都走 weaveui 的 `MenuItem` 浮层；
//! 终端像素是 Component 树内的 `NodeData::Image`，不再是整窗底图。

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc as std_mpsc};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use weaveui::platform::{AppHandler, WindowContext, WindowId, WindowOpener};

use crate::{
    local, sftp,
    sftp::SftpAction,
    ssh,
    ssh::SshConnection,
    ssh::{AuthOptions, ConnectOptions},
    term::{self, Terminal},
    ui::{Root, UiNotice},
};

/// 本地 shell 选项：(显示名, 命令)。
pub const SHELLS: &[(&str, &str)] = &[
    ("PowerShell 7", "pwsh.exe"),
    ("Windows PowerShell", "powershell.exe"),
    ("Git Bash", r"C:\Program Files\Git\bin\bash.exe"),
    ("命令提示符", "cmd.exe"),
];

pub type SessionId = u64;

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

/// 一个标签页持有的连接配方：复制会话时按它重新建连。
#[derive(Clone, Debug)]
pub enum SessionKind {
    Local { shell: String },
    Ssh { options: Box<ConnectOptions> },
}

/// 一个终端标签的完整状态；`Shared::sessions` 是唯一真源。
#[derive(Clone)]
pub struct Session {
    pub id: SessionId,
    pub title: String,
    pub kind: SessionKind,
    pub terminal: Arc<Mutex<Terminal>>,
    pub input: InputSlot,
    pub screen: Screen,
    pub dirty: bool,
}

#[derive(Clone, Debug)]
pub enum SshEvent {
    Connected(String),
    Data(Vec<u8>),
    Error(String),
    Closed,
    /// SFTP 连接成功并拿到首屏目录。
    SftpReady {
        path: String,
        entries: Vec<SftpEntry>,
    },
    /// SFTP 懒加载某个目录完成（展开时用）。
    SftpListing {
        path: String,
        entries: Vec<SftpEntry>,
    },
    /// SFTP 树根切换（「上一层」），旧的目录缓存作废。
    SftpRoot {
        path: String,
        entries: Vec<SftpEntry>,
    },
    /// SFTP 操作提示 / 错误（不切换主会话状态）。
    SftpNotice(String),
    SftpError(String),
    /// 远端发起了 ZMODEM 传输，需要用户选文件（上传）或目录（下载）。
    ZmodemRequest {
        upload: bool,
    },
    /// ZMODEM 结束提示。
    ZmodemNotice(String),
}

pub enum UiAction {
    /// 新建本地终端标签（由应用层分配 session id）。
    OpenLocal {
        shell: String,
    },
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
    /// 复制 SSH 会话配置并新建标签（重新建 TCP 连接）。
    Duplicate(SessionId),
    /// 在同一 SSH 连接上开一个新 shell channel。
    DuplicateChannel(SessionId),
    /// 关闭窗口。
    Quit,
    Scroll {
        session: SessionId,
        delta: f64,
    },
    /// 打开 SFTP 侧边栏（独立 SSH 连接）。
    SftpOpen {
        options: AuthOptions,
    },
    /// 转交给当前 SFTP 任务的请求。
    SftpAction(SftpAction),
    SftpClose,
}

/// 远端目录项（UI 与 SFTP 任务之间的值类型）。
#[derive(Clone, Debug, Default)]
pub struct SftpEntry {
    pub name: String,
    pub is_dir: bool,
}

/// SFTP 侧边栏状态（由后台事件更新，Component 每帧读取）。
///
/// 树是懒加载的：`listings` 只保存已经拉过的目录，展开时再补。
#[derive(Clone, Debug, Default)]
pub struct SftpState {
    pub open: bool,
    /// 树根目录（连接建立时的远端路径；「上一层」把它切到父目录）。
    pub path: String,
    /// 已加载的目录内容：远端绝对路径 → 条目。
    pub listings: HashMap<String, Vec<SftpEntry>>,
    /// 选中的远端项：完整路径 + 是否目录。
    pub selected: Option<(String, bool)>,
    pub notice: String,
}

impl SftpState {
    /// 某目录已加载的条目。
    #[must_use]
    pub fn entries_of(&self, path: &str) -> Option<&[SftpEntry]> {
        self.listings.get(path).map(Vec::as_slice)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// 没有会话（启动后的默认状态，连接对话框打开）。
    #[default]
    Idle,
    Connecting,
    Session,
    Failed,
}

type InputSlot = Arc<Mutex<Option<UnboundedSender<UiEvent>>>>;

/// 侧栏里可双击快速连接的一条保存记录（不保存密码）。
#[derive(Clone, Debug, Default)]
pub struct SavedSession {
    pub name: String,
    /// 所属文件夹名；空串表示直接挂在根级。
    pub folder: String,
    pub kind: u8,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identity: String,
}

fn config_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".lieterm")
}

fn sessions_path() -> PathBuf {
    config_dir().join("sessions.tsv")
}

fn folders_path() -> PathBuf {
    config_dir().join("folders.tsv")
}

fn escape_field(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

fn unescape_field(value: &str) -> String {
    let mut out = String::new();
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

pub fn load_saved_sessions() -> Vec<SavedSession> {
    let Ok(text) = fs::read_to_string(sessions_path()) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 6 {
                return None;
            }
            Some(SavedSession {
                name: unescape_field(fields[0]),
                folder: fields
                    .get(6)
                    .map(|field| unescape_field(field))
                    .unwrap_or_default(),
                kind: fields[1].parse().unwrap_or(1),
                host: unescape_field(fields[2]),
                port: fields[3].parse().unwrap_or(22),
                user: unescape_field(fields[4]),
                identity: unescape_field(fields[5]),
            })
        })
        .collect()
}

/// 读取侧栏文件夹顺序；旧版本没有这个文件时返回空表。
pub fn load_saved_folders() -> Vec<String> {
    let Ok(text) = fs::read_to_string(folders_path()) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.is_empty())
        .map(unescape_field)
        .collect()
}

/// 追加一个文件夹名：空名或同名返回 `false`（落盘由调用方决定）。
pub fn add_folder(folders: &mut Vec<String>, name: &str) -> bool {
    let name = name.trim();
    if name.is_empty() || folders.iter().any(|folder| folder == name) {
        return false;
    }
    folders.push(name.to_owned());
    true
}

pub fn save_saved_folders(folders: &[String]) -> std::io::Result<()> {
    let path = folders_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut text = String::new();
    for folder in folders {
        text.push_str(&escape_field(folder));
        text.push('\n');
    }
    fs::write(path, text)
}

pub fn save_saved_sessions(sessions: &[SavedSession]) -> std::io::Result<()> {
    let path = sessions_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut text = String::new();
    for session in sessions {
        text.push_str(&escape_field(&session.name));
        text.push('\t');
        text.push_str(&session.kind.to_string());
        text.push('\t');
        text.push_str(&escape_field(&session.host));
        text.push('\t');
        text.push_str(&session.port.to_string());
        text.push('\t');
        text.push_str(&escape_field(&session.user));
        text.push('\t');
        text.push_str(&escape_field(&session.identity));
        text.push('\t');
        text.push_str(&escape_field(&session.folder));
        text.push('\n');
    }
    fs::write(path, text)
}

pub struct Shared {
    pub screen: Screen,
    pub width: f64,
    pub height: f64,
    /// 连接状态原文（不含尺寸装饰）。
    pub label: String,
    /// 状态栏最终显示文本。
    pub status: String,
    /// 逻辑像素到设备像素的比例；终端光栅化在 Component 内按节点矩形使用它。
    pub scale: f64,
    /// 终端画面是否需要重画；由写入终端的一方置位，Component 在 `tick` 里消费。
    pub term_dirty: bool,
    /// 左侧栏是否展开（工具栏按钮切换；收起时为 0 宽）。
    pub sidebar_open: bool,
    /// 左侧栏当前页：0=会话管理，1=SFTP 传输。
    pub sidebar_tab: usize,
    /// 侧栏里可双击连接的保存记录。
    pub saved: Vec<SavedSession>,
    /// 侧栏文件夹（顺序即显示顺序）；会话通过 `SavedSession.folder` 归属。
    pub folders: Vec<String>,
    /// 是否允许系统 IME（默认关闭：终端里输入 ASCII 命令时不该被拼音组合）。
    pub ime: bool,
    /// 连接对话框是否打开（启动时为 true；连接建立后关闭）。
    pub dialog_open: bool,
    /// SFTP 侧边栏状态。
    pub sftp: SftpState,
    pub input: InputSlot,
    /// 全部终端标签；会话状态唯一真源。
    pub sessions: Vec<Session>,
    /// 当前活动标签。
    pub active: Option<SessionId>,
    /// 下一个会话 id（单调递增，关闭后不复用）。
    pub next_session_id: SessionId,
}

impl Shared {
    #[must_use]
    pub fn active_session(&self) -> Option<&Session> {
        self.sessions
            .iter()
            .find(|session| Some(session.id) == self.active)
    }
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            screen: Screen::Idle,
            width: 800.0,
            height: 600.0,
            label: String::new(),
            status: String::new(),
            scale: 1.0,
            term_dirty: false,
            sidebar_open: true,
            sidebar_tab: 0,
            saved: Vec::new(),
            folders: Vec::new(),
            ime: false,
            dialog_open: true,
            sftp: SftpState::default(),
            input: Arc::new(Mutex::new(None)),
            sessions: Vec::new(),
            active: None,
            next_session_id: 1,
        }
    }
}

/// 后台任务用它把数据到达事件送到 UI 线程，并请求一次重画。
#[derive(Clone)]
pub struct Bridge {
    events: UnboundedSender<SessionEvent>,
    redraw: Arc<Mutex<Option<(WindowOpener, WindowId)>>>,
    session: SessionId,
}

impl Bridge {
    pub fn new(
        events: UnboundedSender<SessionEvent>,
        redraw: Arc<Mutex<Option<(WindowOpener, WindowId)>>>,
    ) -> Self {
        Self {
            events,
            redraw,
            session: 0,
        }
    }

    /// 派生一个绑定到指定会话的 Bridge（SFTP 等全局任务仍使用 session 0）。
    #[must_use]
    pub fn for_session(&self, session: SessionId) -> Self {
        Self {
            events: self.events.clone(),
            redraw: Arc::clone(&self.redraw),
            session,
        }
    }

    pub fn notify(&self, event: SshEvent) {
        let _ = self.events.send(SessionEvent {
            session: self.session,
            event,
        });
        if let Ok(slot) = self.redraw.lock()
            && let Some((opener, id)) = slot.as_ref()
        {
            opener.redraw(*id);
        }
    }
    /// 测试用：只收事件、不需要窗口的 Bridge（内存 SSH 服务器集成测试）。
    #[cfg(test)]
    pub(crate) fn from_events(events: UnboundedSender<SessionEvent>) -> Self {
        Self {
            events,
            redraw: Arc::new(Mutex::new(None)),
            session: 0,
        }
    }
}

pub struct LietermApp {
    shared: Arc<Mutex<Shared>>,
    actions_tx: std_mpsc::Sender<UiAction>,
    actions_rx: std_mpsc::Receiver<UiAction>,
    events_rx: UnboundedReceiver<SessionEvent>,
    /// 当前 SFTP 任务的请求通道（`None` 表示未打开）。
    sftp_actions: Option<UnboundedSender<SftpAction>>,
    bridge: Bridge,
    /// 已建立认证的 SSH 连接；复制 channel 时复用。
    ssh_connections: Arc<Mutex<HashMap<SessionId, Arc<SshConnection>>>>,
    /// 新建标签复用的字体配置。
    font: term::FontConfig,

    runtime: tokio::runtime::Handle,
    redraw: Arc<Mutex<Option<(WindowOpener, WindowId)>>>,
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
            saved: load_saved_sessions(),
            folders: load_saved_folders(),
            // 终端默认关 IME：`LIETERM_IME=1` 时才允许拼音输入。
            ime: std::env::var_os("LIETERM_IME").is_some(),
            ..Shared::default()
        }));
        let (actions_tx, actions_rx) = std_mpsc::channel();
        let (events_tx, events_rx) = unbounded_channel();
        let redraw = Arc::new(Mutex::new(None));
        let bridge = Bridge::new(events_tx, Arc::clone(&redraw));
        Self {
            shared,
            actions_tx,
            actions_rx,
            events_rx,
            sftp_actions: None,
            bridge,
            ssh_connections: Arc::new(Mutex::new(HashMap::new())),
            font,

            runtime,
            redraw,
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
        if let Ok(mut shared) = self.shared.lock() {
            if let Some(target) = shared.sessions.iter_mut().find(|item| item.id == session) {
                target.dirty = true;
            }
            if shared.active == Some(session) {
                shared.term_dirty = true;
            }
        }
    }

    fn new_session(&mut self, kind: SessionKind, title: String) -> SessionId {
        let (id, terminal) = {
            let Ok(mut shared) = self.shared.lock() else {
                return 0;
            };
            let id = shared.next_session_id;
            shared.next_session_id += 1;
            (
                id,
                Arc::new(Mutex::new(Terminal::new(80, 24, self.font.clone()))),
            )
        };
        let input: InputSlot = Arc::new(Mutex::new(None));
        let session = Session {
            id,
            title: title.clone(),
            kind,
            terminal,
            input: Arc::clone(&input),
            screen: Screen::Connecting,
            dirty: true,
        };
        if let Ok(mut shared) = self.shared.lock() {
            shared.sessions.push(session);
            shared.active = Some(id);
            shared.screen = Screen::Connecting;
            shared.label = title;
            shared.input = input;
            shared.dialog_open = false;
            shared.term_dirty = true;
        }
        self.notify_ui(UiNotice::Body);
        self.notify_ui(UiNotice::Dialog);
        id
    }

    fn select_session(&mut self, id: SessionId) {
        if let Ok(mut shared) = self.shared.lock() {
            let Some(index) = shared.sessions.iter().position(|item| item.id == id) else {
                return;
            };
            if shared.active == Some(id) {
                return;
            }
            let (screen, label, input) = {
                let session = &shared.sessions[index];
                (
                    session.screen,
                    session.title.clone(),
                    Arc::clone(&session.input),
                )
            };
            shared.active = Some(id);
            shared.screen = screen;
            shared.label = label;
            shared.input = input;
            shared.term_dirty = true;
        }
        self.notify_ui(UiNotice::Body);
        self.focus_pending = true;
    }

    fn close_session(&mut self, id: SessionId) {
        if let Ok(mut map) = self.ssh_connections.lock()
            && let Some(connection) = map.remove(&id)
            && connection.active_channels() > 0
        {
            // 复制出的 channel 仍活着：把连接登记转给同主机的另一个标签。
            let heir = self.shared.lock().ok().and_then(|shared| {
                shared
                    .sessions
                    .iter()
                    .find(|session| {
                        session.id != id
                            && matches!(
                                &session.kind,
                                SessionKind::Ssh { options }
                                    if connection.matches_host(&options.host, options.port)
                            )
                    })
                    .map(|session| session.id)
            });
            if let Some(heir) = heir {
                map.insert(heir, connection);
            }
        }
        let mut should_close_sftp = false;
        if let Ok(mut shared) = self.shared.lock() {
            let Some(index) = shared.sessions.iter().position(|item| item.id == id) else {
                return;
            };
            shared.sessions.remove(index);
            if shared.active == Some(id) {
                let next = shared
                    .sessions
                    .get(index)
                    .or_else(|| index.checked_sub(1).and_then(|i| shared.sessions.get(i)))
                    .map(|session| {
                        (
                            session.id,
                            session.screen,
                            session.title.clone(),
                            Arc::clone(&session.input),
                        )
                    });
                if let Some((id, screen, label, input)) = next {
                    shared.active = Some(id);
                    shared.screen = screen;
                    shared.label = label;
                    shared.input = input;
                    shared.term_dirty = true;
                } else {
                    shared.active = None;
                    shared.screen = Screen::Idle;
                    shared.label = String::new();
                    shared.input = Arc::new(Mutex::new(None));
                    shared.dialog_open = true;
                    shared.sftp = SftpState::default();
                    should_close_sftp = true;
                }
            }
        }
        self.notify_ui(UiNotice::Body);
        self.notify_ui(UiNotice::Dialog);
        if should_close_sftp && let Some(actions) = self.sftp_actions.take() {
            let _ = actions.send(SftpAction::Close);
        }
        self.focus_pending = false;
    }

    fn label(&mut self, text: impl Into<String>) {
        let text = text.into();
        if let Ok(mut shared) = self.shared.lock() {
            shared.label = text.clone();
            if let Some(id) = shared.active
                && let Some(session) = shared.sessions.iter_mut().find(|item| item.id == id)
            {
                session.title = text;
            }
        }
    }

    fn refresh_status(&mut self) {
        let (label, title, cols, rows) = {
            let Ok(shared) = self.shared.lock() else {
                return;
            };
            let Some(session) = shared.active_session() else {
                return;
            };
            let (title, cols, rows) = session
                .terminal
                .lock()
                .map(|terminal| (terminal.title(), terminal.cols(), terminal.rows()))
                .unwrap_or_else(|_| ("lieterm".to_owned(), 80, 24));
            (shared.label.clone(), title, cols, rows)
        };
        let status = format!("{title}  |  {cols}×{rows}  |  {label}");
        if let Ok(mut shared) = self.shared.lock() {
            shared.status = status;
        }
        self.notify_ui(UiNotice::Status);
    }

    /// 启动本地 shell：每个标签有自己的输入通道，事件也带 session id。
    fn start_local(&mut self, session: SessionId, shell: String) {
        let (input_tx, input_rx) = unbounded_channel();
        let is_active = self
            .shared
            .lock()
            .is_ok_and(|shared| shared.active == Some(session));
        let mut cols = 80;
        let mut rows = 24;
        let mut slot = None;
        if let Ok(mut shared) = self.shared.lock()
            && let Some(target) = shared.sessions.iter_mut().find(|item| item.id == session)
        {
            *target.input.lock().expect("input slot 未中毒") = Some(input_tx.clone());
            slot = Some(Arc::clone(&target.input));
            (cols, rows) = target
                .terminal
                .lock()
                .map(|terminal| (terminal.cols(), terminal.rows()))
                .unwrap_or((80, 24));
        }
        if is_active
            && let Some(slot) = slot
            && let Ok(mut shared) = self.shared.lock()
        {
            shared.input = slot;
        }
        self.label(format!("正在启动 {shell}…"));
        local::spawn(
            &shell,
            u16::try_from(cols).unwrap_or(u16::MAX),
            u16::try_from(rows).unwrap_or(u16::MAX),
            input_rx,
            self.bridge.for_session(session),
        );
        if let Ok(command) = std::env::var("LIETERM_LOCAL_CMD") {
            let _ = input_tx.send(UiEvent::Input(format!("{command}\r\n").into_bytes()));
        }
    }

    fn connect_ssh(&mut self, session: SessionId, mut options: ConnectOptions) {
        let (input_tx, input_rx) = unbounded_channel();
        let is_active = self
            .shared
            .lock()
            .is_ok_and(|shared| shared.active == Some(session));
        let mut slot = None;
        if let Ok(mut shared) = self.shared.lock()
            && let Some(target) = shared.sessions.iter_mut().find(|item| item.id == session)
        {
            let (cols, rows) = target
                .terminal
                .lock()
                .map(|terminal| (terminal.cols(), terminal.rows()))
                .unwrap_or((80, 24));
            options.cols = cols as u32;
            options.rows = rows as u32;
            *target.input.lock().expect("input slot 未中毒") = Some(input_tx);
            slot = Some(Arc::clone(&target.input));
        }
        if is_active
            && let Some(slot) = slot
            && let Ok(mut shared) = self.shared.lock()
        {
            shared.input = slot;
        }
        let connections = Arc::clone(&self.ssh_connections);
        ssh::spawn(
            &self.runtime,
            options,
            input_rx,
            self.bridge.for_session(session),
            move |connection| {
                if let Ok(mut map) = connections.lock() {
                    map.insert(session, connection);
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
            let connection = self
                .ssh_connections
                .lock()
                .ok()
                .and_then(|map| map.get(&id).cloned());
            let Some(connection) = connection else {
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
        let new_id = self.new_session(
            SessionKind::Ssh {
                options: Box::new(options.clone()),
            },
            title,
        );
        let (input_tx, input_rx) = unbounded_channel();
        let mut slot = None;
        if let Ok(mut shared) = self.shared.lock()
            && let Some(target) = shared.sessions.iter_mut().find(|item| item.id == new_id)
        {
            let (cols, rows) = target
                .terminal
                .lock()
                .map(|terminal| (terminal.cols(), terminal.rows()))
                .unwrap_or((80, 24));
            *target.input.lock().expect("input slot 未中毒") = Some(input_tx);
            slot = Some((Arc::clone(&target.input), cols, rows));
        }
        if let Some((input, cols, rows)) = slot
            && let Ok(mut shared) = self.shared.lock()
        {
            shared.input = input;
            connection.spawn_channel(
                &self.runtime,
                cols as u32,
                rows as u32,
                input_rx,
                self.bridge.for_session(new_id),
            );
        }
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
                let new_id = self.new_session(
                    SessionKind::Local {
                        shell: shell.clone(),
                    },
                    shell.clone(),
                );
                self.start_local(new_id, shell);
            }
            SessionKind::Ssh { options } => {
                let title = format!("{}@{}:{}", options.user, options.host, options.port);
                let new_id = self.new_session(
                    SessionKind::Ssh {
                        options: options.clone(),
                    },
                    title,
                );
                self.connect_ssh(new_id, *options);
            }
        }
    }
}

impl AppHandler for LietermApp {
    fn build_ui(&mut self, ctx: &mut WindowContext<'_>) {
        ctx.runtime
            .ui_mut()
            .set_theme(weaveui::widget::UiTheme::light());
        let mut root = Root::new(Arc::clone(&self.shared), self.actions_tx.clone());
        if let Ok(shell) = std::env::var("LIETERM_LOCAL") {
            for (index, (name, _)) in SHELLS.iter().enumerate() {
                if name.eq_ignore_ascii_case(&shell) {
                    root.set_shell(index);
                    break;
                }
            }
        }
        let handle = ctx.runtime.mount(root);
        if let Some(root) = ctx.runtime.component_mut::<Root>(handle.id) {
            self.ui_mailbox = root.mailbox();
        }
    }

    fn window_opened(&mut self, ctx: &mut WindowContext<'_>) {
        if let Ok(mut slot) = self.redraw.lock() {
            *slot = Some((ctx.opener.clone(), ctx.id));
        }
    }

    fn on_frame(&mut self, ctx: &mut WindowContext<'_>) {
        if let Some(shell) = self.pending_local.take() {
            let id = self.new_session(
                SessionKind::Local {
                    shell: shell.clone(),
                },
                shell.clone(),
            );
            self.start_local(id, shell);
        }

        let viewport = ctx.runtime.viewport();
        let scale = ctx.runtime.scale();
        let mut body_dirty = false;
        if let Ok(mut shared) = self.shared.lock() {
            let scale_changed = shared.scale != scale;
            body_dirty = shared.width != viewport.width || shared.height != viewport.height;
            shared.scale = scale;
            shared.width = viewport.width;
            shared.height = viewport.height;
            if scale_changed {
                for session in &mut shared.sessions {
                    session.dirty = true;
                }
                shared.term_dirty = true;
            }
        }
        if body_dirty {
            self.notify_ui(UiNotice::Body);
        }

        while let Ok(action) = self.actions_rx.try_recv() {
            match action {
                UiAction::OpenLocal { shell } => {
                    let id = self.new_session(
                        SessionKind::Local {
                            shell: shell.clone(),
                        },
                        shell.clone(),
                    );
                    self.start_local(id, shell);
                }
                UiAction::OpenSsh { options } => {
                    let title = format!("{}@{}:{}", options.user, options.host, options.port);
                    let payload = options.clone();
                    let id = self.new_session(
                        SessionKind::Ssh {
                            options: Box::new(payload.clone()),
                        },
                        title,
                    );
                    self.connect_ssh(id, payload);
                }
                UiAction::Clear(session) => {
                    if let Ok(mut shared) = self.shared.lock()
                        && let Some(target) =
                            shared.sessions.iter_mut().find(|item| item.id == session)
                        && let Ok(mut terminal) = target.terminal.lock()
                    {
                        terminal.advance(b"\x1b[2J\x1b[H");
                    }
                    self.mark_term_dirty(session);
                }
                UiAction::Disconnect(session) => self.close_session(session),
                UiAction::Select(session) => self.select_session(session),
                UiAction::Duplicate(session) => self.duplicate_session(session),
                UiAction::DuplicateChannel(session) => self.duplicate_channel(session),
                UiAction::Quit => {
                    ctx.opener.close(ctx.id);
                    return;
                }
                UiAction::Scroll { session, delta } => {
                    let lines = (-(delta / self.font.cell_height)).round() as i32;
                    if lines != 0 {
                        if let Ok(mut shared) = self.shared.lock()
                            && let Some(target) =
                                shared.sessions.iter_mut().find(|item| item.id == session)
                            && let Ok(mut terminal) = target.terminal.lock()
                        {
                            terminal.scroll(lines);
                        }
                        self.mark_term_dirty(session);
                    }
                }
                UiAction::SftpOpen { options } => {
                    let (actions, rx) = unbounded_channel();
                    sftp::spawn(&self.runtime, options, rx, self.bridge.clone());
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
            }
        }

        while let Ok(SessionEvent { session, event }) = self.events_rx.try_recv() {
            match event {
                SshEvent::Connected(label) => {
                    if session == 0 {
                        self.label(label);
                    } else {
                        if let Ok(mut shared) = self.shared.lock() {
                            let is_active = shared.active == Some(session);
                            if let Some(target) =
                                shared.sessions.iter_mut().find(|item| item.id == session)
                            {
                                target.screen = Screen::Session;
                                target.title = label.clone();
                                target.dirty = true;
                                if is_active {
                                    shared.screen = Screen::Session;
                                    shared.label = label;
                                    shared.term_dirty = true;
                                    self.focus_pending = true;
                                }
                            }
                        }
                        self.notify_ui(UiNotice::Body);
                    }
                }
                SshEvent::Data(bytes) => {
                    if let Ok(mut shared) = self.shared.lock()
                        && let Some(target) =
                            shared.sessions.iter_mut().find(|item| item.id == session)
                    {
                        if let Ok(mut terminal) = target.terminal.lock() {
                            terminal.advance(&bytes);
                        }
                        target.dirty = true;
                        if shared.active == Some(session) {
                            shared.term_dirty = true;
                        }
                    }
                }
                SshEvent::Error(message) => {
                    if let Ok(mut shared) = self.shared.lock()
                        && let Some(target) =
                            shared.sessions.iter_mut().find(|item| item.id == session)
                    {
                        target.screen = Screen::Failed;
                        target.title = message.clone();
                        if shared.active == Some(session) {
                            shared.screen = Screen::Failed;
                            shared.label = message;
                        }
                    }
                    self.notify_ui(UiNotice::Body);
                }
                SshEvent::Closed => {
                    if let Ok(mut shared) = self.shared.lock() {
                        let is_active = shared.active == Some(session);
                        let title = if let Some(target) =
                            shared.sessions.iter_mut().find(|item| item.id == session)
                        {
                            target.screen = Screen::Idle;
                            target.title.push_str("  (连接已关闭)");
                            Some(target.title.clone())
                        } else {
                            None
                        };
                        if is_active {
                            shared.screen = Screen::Idle;
                            if let Some(title) = title {
                                shared.label = title;
                            }
                        }
                    }
                    self.notify_ui(UiNotice::Body);
                }
                SshEvent::SftpReady { path, entries } => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.listings.clear();
                        shared.sftp.listings.insert(path.clone(), entries);
                        shared.sftp.path = path.clone();
                        shared.sftp.selected = None;
                        shared.sftp.notice = format!("SFTP 目录：{path}");
                    }
                    self.notify_ui(UiNotice::Sftp);
                }
                SshEvent::SftpListing { path, entries } => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.listings.insert(path, entries);
                    }
                    self.notify_ui(UiNotice::Sftp);
                }
                SshEvent::SftpRoot { path, entries } => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.listings.clear();
                        shared.sftp.listings.insert(path.clone(), entries);
                        shared.sftp.path = path.clone();
                        shared.sftp.selected = None;
                        shared.sftp.notice = path;
                    }
                    self.notify_ui(UiNotice::Sftp);
                }
                SshEvent::SftpNotice(message) => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.notice = message;
                    }
                    self.notify_ui(UiNotice::Sftp);
                }
                SshEvent::SftpError(message) => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.notice = format!("错误：{message}");
                    }
                    self.notify_ui(UiNotice::Sftp);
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
                            terminal.advance(
                                format!("\r\n\x1b[36m[lieterm] {message}\x1b[0m\r\n").as_bytes(),
                            );
                        }
                        target.dirty = true;
                        if shared.active == Some(session) {
                            shared.term_dirty = true;
                        }
                    }
                }
            }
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
            ctx.set_title(&format!("{title} — lieterm"));
        }

        self.refresh_status();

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
