//! zzzui 应用层：连接对话框（本地 / SSH）+ 终端画面 + 菜单栏 + 后台事件泵。
//!
//! 启动即打开一个模态对话框：两个选项卡（本地终端 / SSH），本地终端用下拉选择 shell。
//! 菜单栏的「文件 / 会话 / 帮助」下拉与 shell 下拉都走 zzzui 的 `MenuItem` 浮层；
//! 终端像素走 `Runtime::set_background_image`，状态栏是普通 Widget 声明。

use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use zzzui::platform::{AppHandler, WindowContext, WindowId, WindowOpener};

use crate::{
    local, sftp,
    sftp::SftpAction,
    ssh,
    ssh::{AuthOptions, ConnectOptions},
    term::{self, STATUS_HEIGHT, Terminal},
    ui::Root,
};

/// 菜单栏高度（逻辑像素）。
const MENUBAR_HEIGHT: f64 = 28.0;
/// SFTP 侧边栏宽度（供终端画面计算捕获区域）。
const SIDEBAR_WIDTH: f64 = 280.0;

/// 本地 shell 选项：(显示名, 命令)。
pub const SHELLS: &[(&str, &str)] = &[
    ("PowerShell 7", "pwsh.exe"),
    ("Windows PowerShell", "powershell.exe"),
    ("Git Bash", r"C:\Program Files\Git\bin\bash.exe"),
    ("命令提示符", "cmd.exe"),
];

pub enum UiEvent {
    Input(Vec<u8>),
    Resize {
        cols: u32,
        rows: u32,
        px_width: u32,
        px_height: u32,
    },
}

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
    /// SFTP 列目录完成。
    SftpListing {
        path: String,
        entries: Vec<SftpEntry>,
    },
    /// SFTP 操作提示 / 错误（不切换主会话状态）。
    SftpNotice(String),
    SftpError(String),
}

pub enum UiAction {
    Connect {
        options: ConnectOptions,
        input: UnboundedReceiver<UiEvent>,
    },
    /// 启动本地 shell（pwsh / cmd / bash），不经过 SSH。
    ConnectLocal {
        shell: String,
    },
    /// 清屏（菜单「会话 > 清屏」）。
    Clear,
    /// 断开当前会话并重新打开连接对话框。
    Disconnect,
    /// 关闭窗口。
    Quit,
    Scroll(f64),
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
    pub size: u64,
}

/// SFTP 侧边栏状态（由后台事件更新，Widget 每帧读取）。
#[derive(Clone, Debug, Default)]
pub struct SftpState {
    pub open: bool,
    pub path: String,
    pub entries: Vec<SftpEntry>,
    pub selected: Option<usize>,
    /// 上传源文件 / 下载目标文件。
    pub local_path: String,
    pub notice: String,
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

pub struct Shared {
    pub screen: Screen,
    pub width: f64,
    pub height: f64,
    /// 连接状态原文（不含尺寸装饰）。
    pub label: String,
    /// 状态栏最终显示文本。
    pub status: String,
    /// 是否允许系统 IME（默认关闭：终端里输入 ASCII 命令时不该被拼音组合）。
    pub ime: bool,
    /// 连接对话框是否打开（启动时为 true；连接建立后关闭）。
    pub dialog_open: bool,
    /// SFTP 侧边栏状态。
    pub sftp: SftpState,
    pub input: InputSlot,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            screen: Screen::Idle,
            width: 800.0,
            height: 600.0,
            label: String::new(),
            status: String::new(),
            ime: false,
            dialog_open: true,
            sftp: SftpState::default(),
            input: Arc::new(Mutex::new(None)),
        }
    }
}

/// 后台任务用它把数据到达事件送到 UI 线程，并请求一次重画。
#[derive(Clone)]
pub struct Bridge {
    events: UnboundedSender<SshEvent>,
    redraw: Arc<Mutex<Option<(WindowOpener, WindowId)>>>,
}

impl Bridge {
    pub fn new(
        events: UnboundedSender<SshEvent>,
        redraw: Arc<Mutex<Option<(WindowOpener, WindowId)>>>,
    ) -> Self {
        Self { events, redraw }
    }

    pub fn notify(&self, event: SshEvent) {
        let _ = self.events.send(event);
        if let Ok(slot) = self.redraw.lock()
            && let Some((opener, id)) = slot.as_ref()
        {
            opener.redraw(*id);
        }
    }
    /// 测试用：只收事件、不需要窗口的 Bridge（内存 SSH 服务器集成测试）。
    #[cfg(test)]
    pub(crate) fn from_events(events: UnboundedSender<SshEvent>) -> Self {
        Self {
            events,
            redraw: Arc::new(Mutex::new(None)),
        }
    }
}

pub struct LietermApp {
    shared: Arc<Mutex<Shared>>,
    actions_tx: std_mpsc::Sender<UiAction>,
    actions_rx: std_mpsc::Receiver<UiAction>,
    events_rx: UnboundedReceiver<SshEvent>,
    /// 当前 SFTP 任务的请求通道（`None` 表示未打开）。
    sftp_actions: Option<UnboundedSender<SftpAction>>,
    bridge: Bridge,
    terminal: Terminal,
    runtime: tokio::runtime::Handle,
    redraw: Arc<Mutex<Option<(WindowOpener, WindowId)>>>,
    last_viewport: (f64, f64),
    focus_pending: bool,
    /// 远程标题同步（只在变化时调 `set_title`）。
    last_title: String,
    cursor_visible: bool,
    next_blink: Instant,
    /// `LIETERM_LOCAL` 指定的本地 shell：首帧自动进入会话（试验 / 演示用）。
    pending_local: Option<String>,
}

impl LietermApp {
    pub fn new(
        terminal: Terminal,
        runtime: tokio::runtime::Handle,
        pending_local: Option<String>,
    ) -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            width: 800.0,
            height: 600.0,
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
            terminal,
            runtime,
            redraw,
            last_viewport: (0.0, 0.0),
            focus_pending: false,
            last_title: String::new(),
            cursor_visible: true,
            next_blink: Instant::now() + Duration::from_millis(530),
            pending_local,
        }
    }

    fn label(&mut self, text: impl Into<String>) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.label = text.into();
        }
    }

    fn refresh_status(&mut self) {
        let label = self
            .shared
            .lock()
            .map(|shared| shared.label.clone())
            .unwrap_or_default();
        let status = format!(
            "{}  |  {}×{}  |  {}",
            self.terminal.title(),
            self.terminal.cols(),
            self.terminal.rows(),
            label
        );
        if let Ok(mut shared) = self.shared.lock() {
            shared.status = status;
        }
    }

    /// 启动本地 shell：与 SSH 共用 input 通道与事件，只是不再经过网络。
    fn start_local(&mut self, shell: String, ctx: &mut WindowContext<'_>) {
        let (input_tx, input_rx) = unbounded_channel();
        if let Ok(shared) = self.shared.lock()
            && let Ok(mut slot) = shared.input.lock()
        {
            *slot = Some(input_tx.clone());
        }
        self.label(format!("正在启动 {shell}…"));
        if let Ok(mut shared) = self.shared.lock() {
            shared.screen = Screen::Connecting;
            shared.dialog_open = false;
        }
        local::spawn(
            &shell,
            u16::try_from(self.terminal.cols()).unwrap_or(u16::MAX),
            u16::try_from(self.terminal.rows()).unwrap_or(u16::MAX),
            input_rx,
            self.bridge.clone(),
        );
        // 试验模式：启动后自动下发一条命令，方便无键盘交互地验证渲染链路。
        if let Ok(command) = std::env::var("LIETERM_LOCAL_CMD") {
            let _ = input_tx.send(UiEvent::Input(format!("{command}\r\n").into_bytes()));
        }
        ctx.invalidate();
    }

    fn disconnect(&mut self) {
        if let Some(actions) = self.sftp_actions.take() {
            let _ = actions.send(SftpAction::Close);
        }
        if let Ok(shared) = self.shared.lock()
            && let Ok(mut slot) = shared.input.lock()
        {
            *slot = None;
        }
        if let Ok(mut shared) = self.shared.lock() {
            shared.screen = Screen::Idle;
            shared.dialog_open = true;
            shared.label = String::new();
            shared.sftp = SftpState::default();
        }
        self.terminal.advance(b"\x1b[2J\x1b[H");
        self.focus_pending = false;
    }
}

impl AppHandler for LietermApp {
    fn build_ui(&mut self, ctx: &mut WindowContext<'_>) {
        let mut root = Root::new(Arc::clone(&self.shared), self.actions_tx.clone());
        if let Ok(shell) = std::env::var("LIETERM_LOCAL") {
            for (index, (name, _)) in SHELLS.iter().enumerate() {
                if name.eq_ignore_ascii_case(&shell) {
                    root.set_shell(index);
                    break;
                }
            }
        }
        ctx.runtime.mount_widget(root);
    }

    fn window_opened(&mut self, ctx: &mut WindowContext<'_>) {
        if let Ok(mut slot) = self.redraw.lock() {
            *slot = Some((ctx.opener.clone(), ctx.id));
        }
    }

    fn on_frame(&mut self, ctx: &mut WindowContext<'_>) {
        if let Some(shell) = self.pending_local.take() {
            self.start_local(shell, ctx);
        }

        let mut dirty = false;
        while let Ok(action) = self.actions_rx.try_recv() {
            match action {
                UiAction::Connect { mut options, input } => {
                    options.cols = self.terminal.cols() as u32;
                    options.rows = self.terminal.rows() as u32;
                    self.label(format!(
                        "正在连接 {}@{}:{}…",
                        options.user, options.host, options.port
                    ));
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.screen = Screen::Connecting;
                        shared.dialog_open = false;
                    }
                    ssh::spawn(&self.runtime, options, input, self.bridge.clone());
                    dirty = true;
                }
                UiAction::ConnectLocal { shell } => {
                    self.start_local(shell, ctx);
                    dirty = true;
                }
                UiAction::Clear => {
                    self.terminal.advance(b"\x1b[2J\x1b[H");
                    dirty = true;
                }
                UiAction::Disconnect => {
                    self.disconnect();
                    dirty = true;
                }
                UiAction::Quit => {
                    ctx.opener.close(ctx.id);
                    return;
                }
                UiAction::Scroll(delta) => {
                    let lines = (-(delta / term::CELL_HEIGHT)).round() as i32;
                    if lines != 0 {
                        self.terminal.scroll(lines);
                        dirty = true;
                    }
                }
                UiAction::SftpOpen { options } => {
                    let (actions, rx) = unbounded_channel();
                    sftp::spawn(&self.runtime, options, rx, self.bridge.clone());
                    self.sftp_actions = Some(actions);
                    dirty = true;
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
                    dirty = true;
                }
            }
        }

        while let Ok(event) = self.events_rx.try_recv() {
            match event {
                SshEvent::Connected(label) => {
                    self.label(label);
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.screen = Screen::Session;
                        shared.dialog_open = false;
                    }
                    self.focus_pending = true;
                    dirty = true;
                }
                SshEvent::Data(bytes) => {
                    self.terminal.advance(&bytes);
                    dirty = true;
                }
                SshEvent::Error(message) => {
                    self.label(message);
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.screen = Screen::Failed;
                        shared.dialog_open = true;
                    }
                    dirty = true;
                }
                SshEvent::Closed => {
                    if let Ok(mut shared) = self.shared.lock()
                        && shared.screen == Screen::Session
                    {
                        shared.label.push_str("  (连接已关闭)");
                    }
                    dirty = true;
                }
                SshEvent::SftpReady { path, entries } => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.path = path.clone();
                        shared.sftp.entries = entries;
                        shared.sftp.selected = None;
                        shared.sftp.notice = format!("SFTP 目录：{path}");
                    }
                    dirty = true;
                }
                SshEvent::SftpListing { path, entries } => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.path = path.clone();
                        shared.sftp.selected = None;
                        shared.sftp.notice =
                            format!("{}（{} 项）", path, entries.len().saturating_sub(1));
                        shared.sftp.entries = entries;
                    }
                    dirty = true;
                }
                SshEvent::SftpNotice(message) => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.notice = message;
                    }
                    dirty = true;
                }
                SshEvent::SftpError(message) => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.notice = format!("错误：{message}");
                    }
                    dirty = true;
                }
            }
        }

        // 远程标题（OSC 0/2）→ 窗口标题；只在变化时下发。
        let title = self.terminal.title();
        if title != self.last_title {
            self.last_title = title.clone();
            ctx.set_title(&format!("{title} — lieterm"));
        }

        // 终端光标是自绘的：用 0.5s 周期的重绘驱动闪烁（没有光标也算一帧静止）。
        let in_session = self
            .shared
            .lock()
            .map(|shared| shared.screen == Screen::Session)
            .unwrap_or(false);
        if in_session {
            let now = Instant::now();
            if now >= self.next_blink {
                self.cursor_visible = !self.cursor_visible;
                self.terminal.set_cursor_visible(self.cursor_visible);
                self.next_blink = now + Duration::from_millis(530);
                dirty = true;
            }
            // 宿主级定时帧：到点由平台自动重绘，不再依赖后台线程 `redraw`。
            ctx.wake_in((self.next_blink - now).as_secs_f64().max(0.0));
        }

        let viewport = ctx.runtime.viewport();
        let scale = ctx.runtime.scale();
        let sftp_inset = if self
            .shared
            .lock()
            .map(|shared| shared.sftp.open)
            .unwrap_or(false)
        {
            SIDEBAR_WIDTH
        } else {
            0.0
        };
        let term_width = (viewport.width - sftp_inset).max(1.0);
        let term_height = (viewport.height - MENUBAR_HEIGHT - STATUS_HEIGHT).max(1.0);
        if (term_width, term_height) != self.last_viewport {
            self.last_viewport = (term_width, term_height);
            let cols = ((term_width - 8.0) / self.terminal.cell_width()).floor() as usize;
            let cols = cols.clamp(20, 400);
            let rows = (term_height / term::CELL_HEIGHT).floor() as usize;
            let rows = rows.clamp(6, 200);
            self.terminal.resize(cols, rows);
            if let Ok(mut shared) = self.shared.lock() {
                shared.width = viewport.width;
                shared.height = viewport.height;
            }
            let px_width = (term_width * scale).round().max(1.0) as u32;
            let px_height = (term_height * scale).round().max(1.0) as u32;
            if let Ok(shared) = self.shared.lock()
                && let Ok(slot) = shared.input.lock()
                && let Some(sender) = slot.as_ref()
            {
                let _ = sender.send(UiEvent::Resize {
                    cols: cols as u32,
                    rows: rows as u32,
                    px_width,
                    px_height,
                });
            }
            dirty = true;
        }

        if dirty {
            let px_width = ctx.runtime.frame().width();
            let px_height = ctx.runtime.frame().height();
            let render_start = Instant::now();
            self.terminal.render(
                px_width,
                px_height,
                scale,
                MENUBAR_HEIGHT * scale,
                sftp_inset * scale,
            );
            let render_ms = render_start.elapsed().as_secs_f64() * 1000.0;
            if std::env::var_os("LIETERM_TRACE").is_some() {
                let image = self.terminal.image();
                eprintln!(
                    "[lieterm] frame={}x{} image={:?} received={} screen_lines={} cols={} rows={} render={render_ms:.2}ms",
                    px_width,
                    px_height,
                    image.as_ref().map(|image| (image.width, image.height)),
                    self.terminal.received(),
                    self.terminal.screen_lines(),
                    self.terminal.cols(),
                    self.terminal.rows()
                );
            }
            // 整窗底图 + 状态栏声明；像素与声明各自报告失效。
            ctx.runtime.set_background_image(self.terminal.image());
            self.refresh_status();
            ctx.invalidate();
        }

        if self.focus_pending {
            // 声明重建发生在本帧的 `run_frame` 里：`KeyCapture` 还没进实体表时
            // 找不到捕获面，再排一帧即可。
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
