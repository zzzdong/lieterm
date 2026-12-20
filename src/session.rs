//! 会话与共享状态：`Shared::sessions` 是"有哪些终端、各自处于什么连接状态"的唯一真源。
//!
//! 这里不再保留"活动会话"的镜像字段（`screen` / `label` / `input` 之类）：
//! 它们全部由 [`Shared::active_session`] 派生，避免同一个事实在手写同步里漂移。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::UnboundedSender;

use crate::app::UiEvent;
use crate::ssh::{ConnectOptions, SshConnection};
use crate::storage::SavedSession;
use crate::term::Terminal;

pub type SessionId = u64;

pub type InputSlot = Arc<Mutex<Option<UnboundedSender<UiEvent>>>>;

/// 会话的当前阶段：由后台事件推进，界面只读。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// 没有会话（启动后的默认状态，连接对话框打开）。
    #[default]
    Idle,
    Connecting,
    /// 认证阶段等待用户在终端里输入（密码 / 键盘交互提示）。
    Prompt,
    Session,
    Failed,
}

impl Screen {
    /// 是否显示终端画布并接收键盘输入（已连接，或连接中等待输入密码）。
    #[must_use]
    pub fn shows_terminal(self) -> bool {
        matches!(self, Self::Session | Self::Prompt)
    }
}

/// 一个标签页持有的连接配方：复制会话时按它重新建连。
#[derive(Clone, Debug)]
pub enum SessionKind {
    Local { shell: String },
    Ssh { options: Box<ConnectOptions> },
}

/// 一个终端标签的完整状态。
#[derive(Clone)]
pub struct Session {
    pub id: SessionId,
    pub title: String,
    pub kind: SessionKind,
    pub terminal: Arc<Mutex<Terminal>>,
    pub input: InputSlot,
    pub screen: Screen,
    /// 已认证的 SSH 连接；只在 SSH 会话上有值，`None` 表示尚未连上或已断开。
    ///
    /// 连接随会话最后一个引用释放，不需要按主机名迁移"连接归属"。
    pub connection: Option<Arc<SshConnection>>,
    /// 最近一次连接失败的原因（成功连接时清空）；与短标题分开，避免长错误污染状态栏。
    pub error: Option<String>,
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
    pub notice: String,
}

impl SftpState {
    /// 某目录已加载的条目。
    #[must_use]
    pub fn entries_of(&self, path: &str) -> Option<&[SftpEntry]> {
        self.listings.get(path).map(Vec::as_slice)
    }
}

pub struct Shared {
    pub width: f64,
    pub height: f64,
    /// 逻辑像素到设备像素的比例；终端光栅化在 Component 内按节点矩形使用它。
    pub scale: f64,
    /// 终端画面是否需要重画；由写入终端的一方置位，Component 在 `tick` 里消费。
    pub term_dirty: bool,
    /// 侧栏里可双击连接的保存记录。
    pub saved: Vec<SavedSession>,
    /// 侧栏文件夹（顺序即显示顺序）；会话通过 `SavedSession.folder` 归属。
    pub folders: Vec<String>,
    /// 是否允许系统 IME（默认关闭：终端里输入 ASCII 命令时不该被拼音组合）。
    pub ime: bool,
    /// SFTP 侧边栏状态。
    pub sftp: SftpState,
    /// 全部终端标签；会话状态唯一真源。
    pub sessions: Vec<Session>,
    /// 当前活动标签。
    pub active: Option<SessionId>,
    /// 下一个会话 id（单调递增，关闭后不复用）。
    pub next_session_id: SessionId,
    /// 进行中的 ZMODEM 传输（有值时在状态栏显示进度）。
    pub zmodem_transfer: Option<ZmodemTransferInfo>,
}

/// 进行中的 ZMODEM 传输信息。
#[derive(Clone, Debug)]
pub struct ZmodemTransferInfo {
    pub name: String,
    /// true = 下载（远端 → 本地），false = 上传（本地 → 远端）。
    pub download: bool,
    pub transferred: u64,
    pub total: Option<u64>,
}

impl Shared {
    #[must_use]
    pub fn active_session(&self) -> Option<&Session> {
        self.sessions
            .iter()
            .find(|session| Some(session.id) == self.active)
    }

    /// 当前会话阶段；没有活动会话即 [`Screen::Idle`]。
    #[must_use]
    pub fn screen(&self) -> Screen {
        self.active_session()
            .map_or(Screen::Idle, |session| session.screen)
    }

    /// 状态栏里的连接标签：活动会话的短标题，失败 / 连接中显示固定短语。
    #[must_use]
    pub fn status_label(&self) -> &str {
        self.active_session()
            .map_or("", |session| match session.screen {
                Screen::Connecting => "正在连接…",
                Screen::Prompt => "等待认证输入…",
                Screen::Failed => "连接失败",
                Screen::Session | Screen::Idle => session.title.as_str(),
            })
    }

    /// 活动会话最近一次连接失败的原因；没有错误时为空串。
    #[must_use]
    pub fn active_error(&self) -> &str {
        self.active_session()
            .and_then(|session| session.error.as_deref())
            .unwrap_or("")
    }

    /// 按 id 找会话（可变），没有时返回 `None`。
    pub fn session_mut(&mut self, id: SessionId) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|session| session.id == id)
    }
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            width: 800.0,
            height: 600.0,
            scale: 1.0,
            term_dirty: false,
            saved: Vec::new(),
            folders: Vec::new(),
            ime: false,
            sftp: SftpState::default(),
            sessions: Vec::new(),
            active: None,
            next_session_id: 1,
            zmodem_transfer: None,
        }
    }
}
