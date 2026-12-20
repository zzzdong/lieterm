//! 终端 UI 的 retained 实现：`Root` 持有各区域句柄直接写 DOM，`tick` 从 `Shared` 取变化时同步。
//!
//! 工作区是常驻结构：侧栏、终端面板与空态提示各建一次，之后只切显隐、增量增删标签；
//! 不再因为会话状态变化整块重建 body。纯界面状态（侧栏开合 / 页签、对话框开合、
//! SFTP 选中项、临时提示）住在 `Root`，`Shared` 只保留会话与连接真源。

mod dialog;
mod sftp_panel;
mod sidebar;
mod terminal_surface;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, mpsc as std_mpsc};

use weaveui::dom::{
    AlignItems, Cursor, Display, Element, FlexDirection, FontSpec, Icon, JustifyContent, Length,
    NodeData, PointerEvents, RawCommand, TextAlign, WidgetId,
};
use weaveui::geom::{Corners, Edges, Size};
use weaveui::markup::Built;
use weaveui::widget::{
    BgToken, BorderToken, Component, Ctx, Mailbox, MenuItemAction, Shade, Text, TextToken,
    TreeAction,
};

use crate::app::UiAction;
use crate::session::{Screen, SessionId, Shared};
use dialog::{DialogForm, DialogUi};
use sftp_panel::SftpUi;
use sidebar::{SidebarUi, show_sidebar_page};
use terminal_surface::TerminalSurface;

const TERMINAL_XML: &str = include_str!("ui/terminal.xml");
const SHELL_XML: &str = include_str!("ui/shell.xml");
const SIDEBAR_XML: &str = include_str!("ui/sidebar.xml");
const DIALOG_XML: &str = include_str!("ui/dialog.xml");

/// 宿主在帧边界把 `Shared` 的变化直接报告给 `Root` 的消息。
///
/// 「谁改状态谁报告失效」：宿主在 `on_frame` 里改完 `Shared` 后投递对应通知，
/// `Root::message` 立即更新界面——不再需要 rev 计数器与每帧快照 diff。
/// 消息经 weaveui 的跨线程 [`Mailbox`](weaveui::widget::Mailbox) 投递，帧内
/// 「事件之后、命令之前」送达。
#[derive(Debug, Clone)]
pub enum UiNotice {
    /// 会话集合 / 活动项 / 连接阶段变化：刷新工作区显隐、标签栏与空态提示。
    Sessions,
    /// SFTP 远端状态或提示文本变化：刷新 SFTP 树与提示行。
    Sftp,
    /// 连接对话框开合变化。
    Dialog(bool),
    /// 应用主题切换（true = 深色）。
    Theme(bool),
}

/// `Root` 的初始界面状态（启动参数与测试夹具用）。
#[derive(Debug, Clone, Copy)]
pub struct UiConfig {
    pub sidebar_open: bool,
    pub sidebar_tab: usize,
    pub dialog_open: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            sidebar_open: true,
            sidebar_tab: 0,
            dialog_open: true,
        }
    }
}

/// 树 id 发号：同一业务 key 在重建前后拿到同一个 id（展开态 / 选中项靠它保持）。
#[derive(Default)]
pub(super) struct TreeIds {
    map: HashMap<String, u64>,
    next: u64,
}

impl TreeIds {
    fn id(&mut self, key: String) -> u64 {
        if let Some(id) = self.map.get(&key) {
            return *id;
        }
        self.next += 1;
        let id = self.next;
        self.map.insert(key, id);
        id
    }
}

/// 一条从 XML 视图取回的动作（名称 + 复合控件下标 + 新文本）。
struct OwnedAction {
    name: String,
    index: Option<usize>,
    value: Option<String>,
}

/// 命令来源视图：由 `Built::owns` 按 DOM 子树判定，不靠动作名猜测。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Area {
    Terminal,
    Sidebar,
    Dialog,
    Shell,
}

/// 保留式终端界面：常驻侧栏 + 常驻终端面板 + 浮层。
pub struct Root {
    pub shared: Arc<Mutex<Shared>>,
    actions: std_mpsc::Sender<UiAction>,

    /// 连接对话框的表单状态（新建连接与保存会话共用）。
    form: DialogForm,
    /// 侧栏「新建文件夹」输入框的当前文本。
    folder_name: String,
    /// 命令行输入框的当前文本。
    command: String,

    /// 纯界面状态：侧栏开合 / 当前页。
    sidebar_open: bool,
    sidebar_tab: usize,
    /// 连接对话框是否打开。
    dialog_open: bool,
    /// 深色主题是否启用。
    dark_theme: bool,
    /// SFTP 树里选中的远端项：完整路径 + 是否目录。
    pub(crate) sftp_selected: Option<(String, bool)>,
    /// 上一次读到的远端根目录：路径变化时清掉选中项。
    sftp_last_path: String,
    /// 临时的状态文本（"关于"等）；工作区状态变化后自动清除。
    notice: Option<String>,

    root: Element,
    shell_view: Option<Built>,
    body: Element,
    status: Element,
    /// 终端连接中 / 失败时展示在画布位置的说明文本。
    hint_text: Option<Text>,
    /// 欢迎区（无会话时显示）。
    welcome_area: Element,
    welcome_card: Element,
    welcome_items: Vec<Element>,
    welcome_actions: Vec<(Element, &'static str)>,
    terminal_surface: Option<TerminalSurface>,
    sidebar_ui: Option<SidebarUi>,
    dialog: Option<DialogUi>,
    sftp: Option<SftpUi>,

    /// 本实例的跨线程邮箱：宿主经它投递 [`UiNotice`]。
    mailbox: Option<Mailbox>,
    /// 上一次写进状态栏的文本：只在变化时改 DOM。
    last_status: String,
    /// tick 脏检查缓存：避免每帧重复写按钮 active/enabled。
    last_sidebar_open: bool,
    last_sftp_open: bool,
    last_connected: bool,
    last_dark_theme: bool,
}

impl Root {
    pub fn new(shared: Arc<Mutex<Shared>>, actions: std_mpsc::Sender<UiAction>) -> Self {
        Self::with_config(shared, actions, UiConfig::default())
    }

    pub fn with_config(
        shared: Arc<Mutex<Shared>>,
        actions: std_mpsc::Sender<UiAction>,
        config: UiConfig,
    ) -> Self {
        crate::terminal_view::register(Arc::clone(&shared));
        Self {
            shared,
            actions,
            form: DialogForm::new(),
            folder_name: String::new(),
            command: String::new(),
            sidebar_open: config.sidebar_open,
            sidebar_tab: config.sidebar_tab,
            dialog_open: config.dialog_open,
            dark_theme: false,
            sftp_selected: None,
            sftp_last_path: String::new(),
            notice: None,
            root: Element::default(),
            shell_view: None,
            body: Element::default(),
            status: Element::default(),
            hint_text: None,
            welcome_area: Element::default(),
            welcome_card: Element::default(),
            welcome_items: Vec::new(),
            welcome_actions: Vec::new(),
            terminal_surface: None,
            sidebar_ui: None,
            dialog: None,
            sftp: None,
            mailbox: None,
            last_status: String::new(),
            last_sidebar_open: !config.sidebar_open, // 强制首帧写入
            last_sftp_open: false,
            last_connected: false,
            last_dark_theme: false,
        }
    }

    /// 本实例的邮箱；宿主在挂载后取走并存住，用它投递 [`UiNotice`]。
    #[must_use]
    pub fn mailbox(&self) -> Option<Mailbox> {
        self.mailbox.clone()
    }

    /// 启动参数：连接对话框默认把本地 shell 选中项留在 `index`。
    pub fn set_shell(&mut self, index: usize) {
        self.form.set_shell(index);
    }

    fn active_id(&self) -> Option<SessionId> {
        self.shared.lock().ok()?.active
    }

    fn send_text(&self, text: &str, submit: bool) {
        let mut bytes = text.as_bytes().to_vec();
        if submit {
            bytes.push(b'\r');
        }
        if let Ok(shared) = self.shared.lock()
            && let Some(session) = shared.active_session()
            && let Ok(slot) = session.input.lock()
            && let Some(sender) = slot.as_ref()
        {
            let _ = sender.send(crate::app::UiEvent::Input(bytes));
        }
    }

    /// "关于"之类的临时状态文本：优先于会话标题显示，工作区变化后自动失效。
    fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some(text.into());
    }

    /// 当前会话集合：(id, 标题, 是否活动)，按标签栏顺序。
    fn session_tabs(&self) -> Vec<(SessionId, String, bool)> {
        self.shared
            .lock()
            .map(|shared| {
                shared
                    .sessions
                    .iter()
                    .map(|session| {
                        (
                            session.id,
                            session.title.clone(),
                            Some(session.id) == shared.active,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 工作区两块的显隐与内容都按当前 `Shared` 对齐（幂等，事件驱动）。
    fn refresh_workspace(&mut self, cx: &mut Ctx<'_>) {
        self.refresh_sidebar(cx);
        self.refresh_terminal(cx);
    }

    fn refresh_sidebar(&mut self, cx: &mut Ctx<'_>) {
        let Some(sidebar) = self.sidebar_ui.as_mut() else {
            return;
        };
        set_visible(cx, sidebar.view.root(), self.sidebar_open);
        if let Some(tabs) = sidebar.view.control_mut("sidebar_tabs") {
            tabs.choose(cx, Some(self.sidebar_tab));
        }
        show_sidebar_page(cx, &mut sidebar.view, self.sidebar_tab);
        if self.sidebar_tab == 1 {
            self.maybe_build_sftp(cx);
        }
    }

    fn refresh_terminal(&mut self, cx: &mut Ctx<'_>) {
        let (screen, has_sessions, error, label, window_width) = self
            .shared
            .lock()
            .map(|shared| {
                (
                    shared.screen(),
                    !shared.sessions.is_empty(),
                    shared.active_error().to_owned(),
                    shared.status_label().to_owned(),
                    shared.width,
                )
            })
            .unwrap_or((Screen::Idle, false, String::new(), String::new(), 640.0));
        let sessions = self.session_tabs();
        let in_session = screen.shows_terminal();
        let show_surface = has_sessions;
        let show_state = has_sessions && !in_session;

        if let Some(surface) = self.terminal_surface.as_mut() {
            set_visible(cx, surface.root, show_surface);
            if show_surface {
                surface.sync_tabs(cx, &sessions);
            }
            // 通过 `Control` 改显隐：XML 的 `display="none"` 会在主题 sync 时重放，
            // 直接改节点布局会被下一次 sync 覆盖。
            if let Some(state) = surface.view.control_mut("state") {
                state.set_visible(cx, show_state);
            }
        }
        // 欢迎区只在完全没有会话时显示；会话连接中 / 失败由画布区的空态接管。
        set_visible(cx, self.welcome_area, !has_sessions);

        if show_state && let Some(text) = self.hint_text.as_ref() {
            let (message, color) = match screen {
                Screen::Connecting => (
                    "正在连接…".to_owned(),
                    cx.theme().text(TextToken::Secondary),
                ),
                Screen::Failed => {
                    let message = if error.is_empty() {
                        "连接失败".to_owned()
                    } else {
                        format!("连接失败\n{error}")
                    };
                    (message, cx.theme().error(Shade::Base))
                }
                Screen::Idle | Screen::Prompt | Screen::Session => {
                    (label.clone(), cx.theme().text(TextToken::Secondary))
                }
            };
            text.set_text(cx, message);
            text.set_color_value(cx, color);
            let sidebar = if self.sidebar_open { 260.0 } else { 0.0 };
            let avail = (window_width - sidebar - 64.0).clamp(200.0, 560.0);
            cx.edit_layout(text.root, |layout| layout.max_width = Length::px(avail));
        }
        if let Ok(mut shared) = self.shared.lock() {
            shared.term_dirty = true;
        }
    }

    /// 命令属于哪块视图：先查更具体的子视图（它们嵌在 shell 的 body 里）。
    fn area_of(&self, cx: &Ctx<'_>, command: &RawCommand) -> Option<Area> {
        if self
            .dialog
            .as_ref()
            .is_some_and(|dialog| dialog.view.owns(cx, command))
        {
            return Some(Area::Dialog);
        }
        if self
            .terminal_surface
            .as_ref()
            .is_some_and(|surface| surface.view.owns(cx, command))
        {
            return Some(Area::Terminal);
        }
        if self
            .sidebar_ui
            .as_ref()
            .is_some_and(|sidebar| sidebar.view.owns(cx, command))
        {
            return Some(Area::Sidebar);
        }
        if self
            .shell_view
            .as_ref()
            .is_some_and(|view| view.owns(cx, command))
        {
            return Some(Area::Shell);
        }
        None
    }

    fn action_in(&self, area: Area, command: &RawCommand) -> Option<OwnedAction> {
        let view = match area {
            Area::Terminal => &self.terminal_surface.as_ref()?.view,
            Area::Sidebar => &self.sidebar_ui.as_ref()?.view,
            Area::Dialog => &self.dialog.as_ref()?.view,
            Area::Shell => self.shell_view.as_ref()?,
        };
        view.action_of(command).map(|action| OwnedAction {
            name: action.name.to_owned(),
            index: action.index,
            value: action.value.map(str::to_owned),
        })
    }

    /// 按来源视图把动作交给对应子模块，不再用动作名跨区回退试探。
    fn dispatch_area(&mut self, area: Area, action: OwnedAction, cx: &mut Ctx<'_>) -> bool {
        match area {
            Area::Terminal => self.terminal_action(&action.name, cx),
            Area::Sidebar => {
                self.sidebar_action(&action.name, action.index, action.value.as_deref(), cx)
            }
            Area::Dialog => {
                self.dialog_action(&action.name, action.index, action.value.as_deref(), cx)
            }
            Area::Shell => self.shell_action(&action.name, action.value.as_deref(), cx),
        }
    }

    fn terminal_action(&mut self, name: &str, cx: &mut Ctx<'_>) -> bool {
        match name {
            "NewConnection" => {
                self.open_dialog(cx);
                true
            }
            _ => false,
        }
    }

    fn shell_action(&mut self, name: &str, value: Option<&str>, cx: &mut Ctx<'_>) -> bool {
        match name {
            "NewConnection" => self.open_dialog(cx),
            "OpenSshDialog" => self.open_dialog_on(cx, 1),
            "NewLocalConnection" => {
                let _ = self.actions.send(UiAction::NewLocalConnection);
            }
            "Disconnect" => {
                if let Some(id) = self.active_id() {
                    let _ = self.actions.send(UiAction::Disconnect(id));
                }
            }
            "ClearTerminal" => {
                if let Some(id) = self.active_id() {
                    let _ = self.actions.send(UiAction::Clear(id));
                }
            }
            "ToggleSidebar" => {
                self.sidebar_open = !self.sidebar_open;
                self.refresh_sidebar(cx);
            }
            "ShowSavedSessions" => {
                self.sidebar_open = true;
                self.sidebar_tab = 0;
                self.refresh_sidebar(cx);
            }
            "ToggleSftp" => self.toggle_sftp(cx),
            "ToggleTheme" => {
                self.dark_theme = !self.dark_theme;
                let _ = self.actions.send(UiAction::SetTheme {
                    dark: self.dark_theme,
                });
            }
            "OpenSettings" => {
                self.set_notice("设置：暂未提供独立设置页，可通过环境变量 LIETERM_* 调整");
            }
            "ShowAbout" => {
                self.set_notice("lieterm 0.1 · 基于 weaveui 的 SSH 终端 · 内置 SSH、ZMODEM、SFTP");
            }
            "DuplicateSession" => {
                if let Some(id) = self.active_id() {
                    let _ = self.actions.send(UiAction::Duplicate(id));
                }
            }
            "DuplicateChannel" => {
                if let Some(id) = self.active_id() {
                    let _ = self.actions.send(UiAction::DuplicateChannel(id));
                }
            }
            "EditCommand" => {
                self.command = value.unwrap_or_default().to_owned();
            }
            "SendCommand" => {
                let text = self.command.clone();
                self.send_text(&text, true);
                self.command.clear();
                if let Some(shell) = self.shell_view.as_mut()
                    && let Some(field) = shell.control_mut("command")
                {
                    field.set_str(cx, "");
                }
            }
            "MacroClear" | "MacroDate" | "MacroHelp" => {
                let text = match name {
                    "MacroClear" => "clear",
                    "MacroDate" => "date",
                    _ => "help",
                };
                self.send_text(text, true);
            }
            _ => return false,
        }
        true
    }

    fn sidebar_action(
        &mut self,
        name: &str,
        index: Option<usize>,
        value: Option<&str>,
        cx: &mut Ctx<'_>,
    ) -> bool {
        match name {
            "NewSession" => self.open_dialog(cx),
            "SwitchSidebarTab" => {
                let Some(index) = index else {
                    return true;
                };
                self.sidebar_tab = index;
                self.refresh_sidebar(cx);
            }
            "EditFolderName" => {
                self.folder_name = value.unwrap_or_default().to_owned();
            }
            "NewFolder" => self.create_folder(cx),
            "SftpUp" | "SftpUploadFile" | "SftpUploadDir" | "SftpDownload" => {
                return self.sftp_action(name, cx);
            }
            _ => return false,
        }
        true
    }
}

/// 切一个节点的显隐（结构常驻，只改 `display`）。
fn set_visible(cx: &mut Ctx<'_>, node: Element, visible: bool) {
    cx.edit_layout(node, |layout| {
        layout.display = if visible {
            Display::Flex
        } else {
            Display::None
        };
    });
}

impl Component for Root {
    fn build(&mut self, cx: &mut Ctx<'_>) -> Element {
        let built = weaveui::markup::build(cx, SHELL_XML);
        let root = built.root();
        self.root = root;
        self.body = built.node("body");
        self.status = built.node("status");
        self.shell_view = Some(built);
        self.mailbox = Some(cx.mailbox());

        // 侧栏（固定宽度，可开合）
        self.build_sidebar(cx, self.body, self.sidebar_tab);

        // 主内容区：终端面板（标签栏 + 画布 / 空态）与欢迎页（中间可伸缩列）
        let main_area = cx.create_child(self.body, NodeData::Div);
        cx.edit_layout(main_area, |layout| {
            layout.direction = FlexDirection::Column;
            layout.flex_grow = 1.0;
            layout.gap = Size::new(0.0, 0.0);
        });
        self.terminal_surface = Some(TerminalSurface::build(cx, main_area));
        let state = self
            .terminal_surface
            .as_ref()
            .expect("终端面板应已构建")
            .view
            .node("state");
        let hint = Text::build(cx, state, "", FontSpec::default());
        hint.set_align(cx, TextAlign::Center);
        hint.set_color(cx, TextToken::Secondary);
        self.hint_text = Some(hint);

        // 欢迎页（无会话时显示）
        self.welcome_area = cx.create_child(main_area, NodeData::Div);
        cx.edit_layout(self.welcome_area, |layout| {
            layout.flex_grow = 1.0;
            layout.direction = FlexDirection::Column;
            layout.align_items = AlignItems::Center;
            layout.justify_content = JustifyContent::Center;
            layout.padding = Edges::all(12.0);
            layout.gap = Size::new(8.0, 0.0);
        });
        self.build_welcome_page(cx, self.welcome_area);

        self.sftp_last_path = self
            .shared
            .lock()
            .map(|shared| shared.sftp.path.clone())
            .unwrap_or_default();
        self.sync_sftp_notice(cx);

        self.refresh_workspace(cx);
        if self.dialog_open {
            self.open_dialog(cx);
        }
        root
    }

    fn sync(&mut self, cx: &mut Ctx<'_>) {
        if let Some(shell) = &mut self.shell_view {
            shell.sync(cx);
        }
        if let Some(sidebar) = &mut self.sidebar_ui {
            sidebar.view.sync(cx);
        }
        if let Some(dialog) = &mut self.dialog {
            dialog.view.sync(cx);
        }
        if let Some(surface) = &mut self.terminal_surface {
            surface.view.sync(cx);
        }
    }

    fn command(&mut self, command: &RawCommand, cx: &mut Ctx<'_>) -> bool {
        if let RawCommand::ContextClick { key, x, y, .. } = command
            && self.open_tab_context_menu(*key, *x, *y, cx)
        {
            return true;
        }

        let area = self.area_of(cx, command);
        if let Some(area) = area
            && let Some(action) = self.action_in(area, command)
        {
            return self.dispatch_area(area, action, cx);
        }

        if let RawCommand::OverlayDismiss { key, .. } = command
            && self
                .dialog
                .as_ref()
                .is_some_and(|dialog| dialog.handle.key == *key)
        {
            self.close_dialog(cx);
            return true;
        }

        // 欢迎页快捷卡片是动态节点：按点击落点所在卡片派发对应动作。
        if let RawCommand::Click { key: Some(key), .. } = command
            && let Some(action) = self
                .welcome_actions
                .iter()
                .find_map(|(root, action)| cx.belongs_to(*root, *key).then_some(*action))
        {
            return self.shell_action(action, None, cx);
        }

        // 终端标签是动态节点，没有 XML 动作：按节点身份直接切会话或关闭。
        if area == Some(Area::Terminal)
            && let RawCommand::Click { key: Some(key), .. } = command
        {
            let surface = self.terminal_surface.as_ref().expect("终端面板应已构建");
            if surface.is_close_btn(*key) {
                if let Some(id) = surface.tab_id(*key) {
                    let _ = self.actions.send(UiAction::CloseTab(id));
                }
                return true;
            }
            if self.tab_click(*key) {
                return true;
            }
        }

        false
    }

    fn on_child_action(
        &mut self,
        from: WidgetId,
        action: &mut dyn std::any::Any,
        cx: &mut Ctx<'_>,
    ) -> bool {
        if let Some(tree_action) = action.downcast_ref::<TreeAction>() {
            if self.session_tree_id(cx) == Some(from) {
                return self.session_tree_action(tree_action);
            }
            if self.sftp_tree_id(cx) == Some(from) {
                return self.sftp_tree_action(tree_action);
            }
            return false;
        }
        if let Some(MenuItemAction::Selected(index)) = action.downcast_ref::<MenuItemAction>() {
            return self.context_menu_action(from, *index, cx);
        }
        false
    }

    fn message(&mut self, msg: &mut dyn std::any::Any, cx: &mut Ctx<'_>) -> bool {
        let Some(notice) = msg.downcast_ref::<UiNotice>() else {
            return false;
        };
        match notice {
            UiNotice::Sessions => {
                // 会话状态变了，"关于"这类临时文本失效，状态栏回到真实状态。
                self.notice = None;
                self.refresh_workspace(cx);
            }
            UiNotice::Sftp => {
                let path = self
                    .shared
                    .lock()
                    .map(|shared| shared.sftp.path.clone())
                    .unwrap_or_default();
                if path != self.sftp_last_path {
                    self.sftp_last_path = path;
                    self.sftp_selected = None;
                }
                self.refresh_sftp_tree();
                self.sync_sftp_notice(cx);
            }
            UiNotice::Dialog(open) => {
                if *open {
                    self.open_dialog(cx);
                } else {
                    self.close_dialog(cx);
                }
            }
            UiNotice::Theme(dark) => {
                self.dark_theme = *dark;
                self.restyle_welcome(cx);
                self.refresh_workspace(cx);
            }
        }
        true
    }

    /// 幂等重写外壳按钮态：只由 `Root` / `Shared` 当前值决定，没有快照 diff。
    fn tick(&mut self, _dt: f64, cx: &mut Ctx<'_>) {
        let (sftp_open, connected) = {
            let Ok(shared) = self.shared.lock() else {
                return;
            };
            (shared.sftp.open, shared.screen() == Screen::Session)
        };
        self.sync_status(cx);
        if let Some(shell) = &mut self.shell_view {
            if self.sidebar_open != self.last_sidebar_open {
                if let Some(button) = shell.control_mut("sidebar") {
                    button.set_active(cx, self.sidebar_open);
                }
                self.last_sidebar_open = self.sidebar_open;
            }
            if sftp_open != self.last_sftp_open {
                if let Some(button) = shell.control_mut("sftp") {
                    button.set_active(cx, sftp_open);
                }
                self.last_sftp_open = sftp_open;
            }
            if connected != self.last_connected {
                if let Some(button) = shell.control_mut("disconnect") {
                    button.set_enabled(cx, connected);
                }
                if let Some(button) = shell.control_mut("clear") {
                    button.set_enabled(cx, connected);
                }
                self.last_connected = connected;
            }
            if self.dark_theme != self.last_dark_theme {
                if let Some(button) = shell.control_mut("btn_theme") {
                    button.set_active(cx, self.dark_theme);
                }
                self.last_dark_theme = self.dark_theme;
            }
        }
    }
}

impl Root {
    /// 建欢迎页内容（无会话时显示在终端画布区）。
    ///
    /// 两列两行的紧凑卡片，宽度按 640px 窗口下侧栏展开时的剩余空间设计，
    /// 每张卡片都是可点击入口（点击落点由 `welcome_actions` 匹配）。
    fn build_welcome_page(&mut self, cx: &mut Ctx<'_>, parent: Element) {
        let card = cx.create_child(parent, NodeData::Div);
        cx.edit_layout(card, |layout| {
            layout.width = Length::px(352.0);
            layout.padding = Edges::all(16.0);
            layout.gap = Size::new(10.0, 0.0);
            layout.direction = FlexDirection::Column;
            layout.align_items = AlignItems::Stretch;
            layout.border = Edges::all(1.0);
        });
        self.welcome_card = card;

        let header = cx.create_child(card, NodeData::Div);
        cx.edit_layout(header, |layout| {
            layout.direction = FlexDirection::Column;
            layout.align_items = AlignItems::Center;
            layout.gap = Size::new(4.0, 0.0);
        });
        let title = Text::build(
            cx,
            header,
            "lieterm",
            FontSpec {
                size: 20.0,
                ..FontSpec::default()
            },
        );
        title.set_color(cx, TextToken::Primary);
        let sub = Text::build(
            cx,
            header,
            "SSH 终端 · 内置 ZMODEM 与 SFTP",
            FontSpec {
                size: 12.0,
                ..FontSpec::default()
            },
        );
        sub.set_color(cx, TextToken::Secondary);

        let quick_items = [
            ("SSH 连接", "连接远程主机", "OpenSshDialog"),
            ("本地终端", "运行本地 shell", "NewLocalConnection"),
            ("SFTP 文件", "浏览远端目录", "ToggleSftp"),
            ("已保存会话", "从左侧列表连接", "ShowSavedSessions"),
        ];
        for pair in quick_items.chunks(2) {
            let row = cx.create_child(card, NodeData::Div);
            cx.edit_layout(row, |layout| {
                layout.direction = FlexDirection::Row;
                layout.align_items = AlignItems::Stretch;
                layout.gap = Size::new(8.0, 0.0);
                layout.width = Length::px(320.0);
            });
            for (item_title, desc, action) in pair {
                let item = cx.create_child(row, NodeData::Div);
                cx.edit_layout(item, |layout| {
                    layout.width = Length::px(156.0);
                    layout.direction = FlexDirection::Row;
                    layout.align_items = AlignItems::Center;
                    layout.gap = Size::new(6.0, 0.0);
                    layout.padding = Edges::new(8.0, 10.0, 8.0, 10.0);
                    layout.border = Edges::all(1.0);
                });
                cx.edit_visual(item, |visual| {
                    visual.cursor = Cursor::Pointer;
                });
                let texts = cx.create_child(item, NodeData::Div);
                cx.edit_layout(texts, |layout| {
                    layout.direction = FlexDirection::Column;
                    layout.flex_grow = 1.0;
                    layout.gap = Size::new(2.0, 0.0);
                });
                let t = Text::build(
                    cx,
                    texts,
                    *item_title,
                    FontSpec {
                        size: 13.0,
                        ..FontSpec::default()
                    },
                );
                t.set_color(cx, TextToken::Primary);
                t.set_pointer_events(cx, PointerEvents::None);
                let d = Text::build(
                    cx,
                    texts,
                    *desc,
                    FontSpec {
                        size: 11.0,
                        ..FontSpec::default()
                    },
                );
                d.set_color(cx, TextToken::Secondary);
                d.set_pointer_events(cx, PointerEvents::None);
                let arrow = cx.create_child(
                    item,
                    NodeData::Icon {
                        icon: Icon::ChevronRight,
                        size: 12.0,
                    },
                );
                let arrow_color = cx.theme().text(TextToken::Secondary);
                cx.edit_visual(arrow, |visual| {
                    visual.color = arrow_color;
                    visual.pointer_events = PointerEvents::None;
                });
                self.welcome_items.push(item);
                self.welcome_actions.push((item, *action));
            }
        }

        let hint = Text::build(
            cx,
            card,
            "拖拽选中文本 · Ctrl+Shift+C 复制 · Ctrl+N 新建连接",
            FontSpec {
                size: 11.0,
                ..FontSpec::default()
            },
        );
        hint.set_color(cx, TextToken::Placeholder);
        hint.set_align(cx, TextAlign::Center);
        self.restyle_welcome(cx);
    }

    /// 主题切换时刷新欢迎页卡片的手写视觉样式（控件文字色由各自的 `sync` 刷新）。
    fn restyle_welcome(&self, cx: &mut Ctx<'_>) {
        let card_bg = cx.theme().bg(BgToken::Container);
        let card_border = cx.theme().border(BorderToken::Level1);
        cx.edit_visual(self.welcome_card, |visual| {
            visual.background = card_bg;
            visual.border_color = card_border;
            visual.corner_radius = Corners::all(8.0);
        });
        let item_bg = cx.theme().bg(BgToken::Component);
        let item_border = cx.theme().border(BorderToken::Level2);
        for &item in &self.welcome_items {
            cx.edit_visual(item, |visual| {
                visual.background = item_bg;
                visual.border_color = item_border;
                visual.corner_radius = Corners::all(6.0);
                visual.cursor = Cursor::Pointer;
            });
        }
    }

    /// 状态栏：由当前会话的标题 / 网格尺寸与连接标签拼成，只在变化时写 DOM。
    ///
    /// 状态文本属于界面状态，不放进 `Shared`，也就不需要宿主每帧投递通知。
    fn sync_status(&mut self, cx: &mut Ctx<'_>) {
        let Ok(shared) = self.shared.lock() else {
            return;
        };
        let zmodem_text = shared
            .zmodem_transfer
            .as_ref()
            .map(|t| {
                let dir = if t.download { "↓" } else { "↑" };
                match t.total {
                    Some(total) if total > 0 => {
                        let pct = (t.transferred as f64 / total as f64 * 100.0).round() as u32;
                        format!(" {dir} {} {pct}% ({}/{})", t.name, t.transferred, total)
                    }
                    _ => format!(" {dir} {} {} B", t.name, t.transferred),
                }
            })
            .unwrap_or_default();
        let raw = match shared.active_session() {
            None => self.notice.clone().unwrap_or_default(),
            Some(session) => {
                let (title, cols, rows) = session
                    .terminal
                    .lock()
                    .map(|terminal| (terminal.title(), terminal.cols(), terminal.rows()))
                    .unwrap_or_else(|_| ("lieterm".to_owned(), 80, 24));
                let label = self
                    .notice
                    .clone()
                    .unwrap_or_else(|| shared.status_label().to_owned());
                format!("{title}  |  {cols}×{rows}  |  {label}{zmodem_text}")
            }
        };
        // 状态栏固定单行：按窗口宽度折算成可容纳的等宽单元格数并截断。
        let max_cells = ((shared.width - 16.0) / 7.5).max(24.0) as usize;
        let text = elide_line(&raw, max_cells);
        drop(shared);
        if text == self.last_status {
            return;
        }
        self.last_status.clone_from(&text);
        cx.set_text(self.status, text);
    }

    /// 把 SFTP 提示文本写进侧栏；颜色按内容分档。
    fn sync_sftp_notice(&mut self, cx: &mut Ctx<'_>) {
        let notice = self
            .shared
            .lock()
            .map(|shared| shared.sftp.notice.clone())
            .unwrap_or_default();
        if let Some(sidebar) = self.sidebar_ui.as_mut()
            && let Some(text) = sidebar.view.control_mut("sftp_notice")
        {
            text.set_text(cx, &notice);
            if notice.starts_with("错误") || notice.starts_with("Error") {
                text.set_color_value(cx, cx.theme().error(Shade::Base));
            } else if notice.is_empty() {
                text.set_color(cx, TextToken::Placeholder);
            } else {
                text.set_color(cx, TextToken::Secondary);
            }
        }
    }

    /// 会话树的实例 id（没建侧栏时为空）。
    fn session_tree_id(&self, cx: &Ctx<'_>) -> Option<WidgetId> {
        self.sidebar_ui.as_ref().map(|sidebar| sidebar.tree_id(cx))
    }

    /// SFTP 树的实例 id（没建 SFTP 面板时为空）。
    fn sftp_tree_id(&self, cx: &Ctx<'_>) -> Option<WidgetId> {
        self.sftp.as_ref().map(|sftp| sftp.tree_id(cx))
    }
}

/// 把任意长度文本压成单行并按显示单元格数截断（CJK 按 2 格计）。
fn elide_line(text: &str, max_cells: usize) -> String {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    let mut cells = 0usize;
    for ch in single.chars() {
        let width = if ch.is_ascii() { 1 } else { 2 };
        if cells + width > max_cells {
            out.pop();
            out.push('…');
            return out;
        }
        cells += width;
        out.push(ch);
    }
    out
}
