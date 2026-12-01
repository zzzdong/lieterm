//! 终端 UI 的 retained 实现：`Root` 直接持句柄写 DOM，状态由 `tick` 从 `Shared` 取变化时同步。

use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::Instant;

use weaveui::dom::{
    AlignItems, Element, EventFlow, FontSpec, Length, NodeData, OverlaySpec, PointerButton,
    PointerEvents, RawCommand, Style, UiEvent, UiEventKind,
};
use weaveui::geom::{Color, Edges};
use weaveui::markup::{Built, CustomWidget, ListBinder, RowView};
use weaveui::widget::{
    BgToken, Component, Ctx, MenuBar, MenuBarAction, MenuItem, MenuItemAction, OverlayHandle, Row,
    Shade, Text, TextToken,
};

use crate::app::{
    SHELLS, SavedSession, Screen, SessionId, SessionKind, Shared, UiAction, save_saved_sessions,
};
use crate::{keys, sftp};

const MENUBAR_HEIGHT: f64 = 28.0;
const TIMER_RELAYOUT: u64 = 2;

const TERMINAL_XML: &str = include_str!("ui/terminal.xml");
const SHELL_XML: &str = include_str!("ui/shell.xml");
const SIDEBAR_XML: &str = include_str!("ui/sidebar.xml");
const DIALOG_XML: &str = include_str!("ui/dialog.xml");

const MENUS: &[(&str, &[&str])] = &[
    ("文件", &["新建连接", "退出"]),
    ("会话", &["清屏", "断开", "SFTP 侧边栏"]),
    ("帮助", &["关于"]),
];

/// 连接对话框：浮层句柄 + XML 物化结果。
struct DialogUi {
    handle: OverlayHandle,
    view: Built,
}

/// SFTP 侧边栏：固定控件节点 + 目录行绑定。
struct SftpUi {
    rows: ListBinder<SftpRowView>,
    hovered: Option<Element>,
    selected: Option<usize>,
    last_signature: String,
}

/// SFTP 目录行：按 key 复用的行视图。
struct SftpRowView {
    root: Element,
    label: Text,
}

impl RowView for SftpRowView {
    fn root(&self) -> Element {
        self.root
    }
}

/// 左侧栏：XML 视图 + 已保存会话绑定 + 当前会话行文本。
struct SidebarUi {
    view: Built,
    saved: ListBinder<SavedRowView>,
    session_text: Text,
}

/// 已保存会话行：按 key 复用的行视图。
struct SavedRowView {
    root: Element,
    name: Text,
    detail: Text,
}

impl RowView for SavedRowView {
    fn root(&self) -> Element {
        self.root
    }
}

/// `<MenuBar/>` 自定义标签的句柄。
struct MenuBarTag {
    root: Element,
}

impl CustomWidget for MenuBarTag {
    fn node(&self) -> Element {
        self.root
    }
}

/// 终端画面：布局内的图像节点 + 覆盖其上的被动键盘捕获面。
struct TerminalSurface {
    root: Element,
    view: Built,
    tabs: Vec<(Element, SessionId)>,
    tab_new: Element,
    context_menu_local: MenuItem,
    context_menu_ssh: MenuItem,
    context_target: Option<SessionId>,
}

/// 保留式终端界面：菜单栏 / 终端画面 / 状态栏 / 对话框 / 侧边栏。
pub struct Root {
    pub shared: Arc<Mutex<Shared>>,
    actions: std_mpsc::Sender<UiAction>,

    session_name: String,
    host: String,
    port: String,
    user: String,
    password: String,
    identity: String,
    tab: usize,
    shell: usize,

    root: Element,
    shell_view: Option<Built>,
    body: Element,
    body_children: Vec<Element>,
    status: Element,
    hint: Element,
    terminal_surface: Option<TerminalSurface>,
    sidebar_ui: Option<SidebarUi>,
    dialog: Option<DialogUi>,
    sftp: Option<SftpUi>,

    command: String,
    last_screen: Screen,
    last_sftp_open: bool,
    last_sidebar_open: bool,
    last_sidebar_tab: usize,
    last_saved_rev: u64,
    last_sessions_rev: u64,
    last_status: String,
    last_tab_label: String,
    last_width: f64,
    last_height: f64,
    last_click: Option<(Element, Instant)>,
}

impl Root {
    pub fn new(shared: Arc<Mutex<Shared>>, actions: std_mpsc::Sender<UiAction>) -> Self {
        crate::terminal_view::register(Arc::clone(&shared));
        register_menu_bar();
        Self {
            shared,
            actions,
            session_name: String::new(),
            host: String::new(),
            port: "22".to_owned(),
            user: String::new(),
            password: String::new(),
            identity: String::new(),
            tab: 0,
            shell: 0,
            root: Element::default(),
            shell_view: None,
            body: Element::default(),
            body_children: Vec::new(),
            status: Element::default(),
            hint: Element::default(),
            terminal_surface: None,
            sidebar_ui: None,
            dialog: None,
            sftp: None,
            command: String::new(),
            last_screen: Screen::Idle,
            last_sftp_open: false,
            last_sidebar_open: false,
            last_sidebar_tab: 0,
            last_saved_rev: 0,
            last_sessions_rev: 0,
            last_status: String::new(),
            last_tab_label: String::new(),
            last_width: 0.0,
            last_height: 0.0,
            last_click: None,
        }
    }

    /// 启动参数：连接对话框默认把本地 shell 选中项留在 `shell`。
    pub fn set_shell(&mut self, index: usize) {
        self.shell = index.min(SHELLS.len() - 1);
    }

    fn auth_options(&self) -> crate::ssh::AuthOptions {
        let identity = self.identity.trim();
        crate::ssh::AuthOptions {
            host: self.host.clone(),
            port: self.port.parse().unwrap_or(22),
            user: self.user.clone(),
            password: self.password.clone(),
            identity: (!identity.is_empty()).then(|| identity.to_owned()),
            known_hosts: None,
        }
    }

    fn active_id(&self) -> Option<SessionId> {
        self.shared.lock().ok()?.active
    }

    fn set_dialog(&self, open: bool) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.dialog_open = open;
        }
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

    fn toggle_sftp(&mut self) {
        let open = self
            .shared
            .lock()
            .map(|shared| shared.sftp.open)
            .unwrap_or(false);
        if let Ok(mut shared) = self.shared.lock() {
            shared.sftp.open = !open;
            if open {
                shared.sftp.notice.clear();
                if shared.sidebar_tab == 1 {
                    shared.sidebar_tab = 0;
                }
            } else {
                shared.sftp.notice = "正在连接 SFTP…".to_owned();
                shared.sidebar_open = true;
                shared.sidebar_tab = 1;
            }
        }
        if open {
            let _ = self.actions.send(UiAction::SftpClose);
        } else {
            let _ = self.actions.send(UiAction::SftpOpen {
                options: self.auth_options(),
            });
        }
    }

    fn set_label(&self, text: impl Into<String>) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.label = text.into();
        }
    }

    fn connect(&mut self) {
        if self.tab == 0 {
            let command = SHELLS[self.shell.min(SHELLS.len() - 1)].1;
            let _ = self.actions.send(UiAction::OpenLocal {
                shell: resolve_shell(command),
            });
        } else {
            let options = crate::ssh::ConnectOptions {
                host: self.host.clone(),
                port: self.port.parse().unwrap_or(22),
                user: self.user.clone(),
                password: self.password.clone(),
                identity: (!self.identity.trim().is_empty())
                    .then(|| self.identity.trim().to_owned()),
                known_hosts: None,
                cols: 80,
                rows: 24,
            };
            let _ = self.actions.send(UiAction::OpenSsh { options });
        }
    }

    fn save_current_session(&mut self) {
        let name = if self.session_name.trim().is_empty() {
            if self.tab == 0 {
                SHELLS[self.shell.min(SHELLS.len() - 1)].0.to_owned()
            } else {
                self.host.clone()
            }
        } else {
            self.session_name.trim().to_owned()
        };
        let session = SavedSession {
            name: name.clone(),
            kind: if self.tab == 0 { 0 } else { 1 },
            host: if self.tab == 0 {
                resolve_shell(SHELLS[self.shell.min(SHELLS.len() - 1)].1)
            } else {
                self.host.clone()
            },
            port: self.port.parse().unwrap_or(22),
            user: self.user.clone(),
            identity: self.identity.clone(),
        };
        if let Ok(mut shared) = self.shared.lock() {
            if let Some(existing) = shared.saved.iter_mut().find(|item| item.name == name) {
                *existing = session;
            } else {
                shared.saved.push(session);
            }
            shared.saved_rev += 1;
            let _ = save_saved_sessions(&shared.saved);
        }
    }

    fn connect_saved(&mut self, index: usize) {
        let session = self
            .shared
            .lock()
            .ok()
            .and_then(|shared| shared.saved.get(index).cloned());
        let Some(session) = session else {
            return;
        };
        if session.kind == 0 {
            let shell = if session.host.is_empty() {
                resolve_shell(SHELLS[self.shell.min(SHELLS.len() - 1)].1)
            } else {
                session.host.clone()
            };
            let _ = self.actions.send(UiAction::OpenLocal { shell });
        } else {
            let options = crate::ssh::ConnectOptions {
                host: session.host.clone(),
                port: session.port,
                user: session.user.clone(),
                password: String::new(),
                identity: (!session.identity.trim().is_empty())
                    .then(|| session.identity.trim().to_owned()),
                known_hosts: None,
                cols: 80,
                rows: 24,
            };
            let _ = self.actions.send(UiAction::OpenSsh { options });
        }
    }

    fn on_menu(&mut self, menu: usize, item: usize) {
        match (menu, item) {
            (0, 0) => self.set_dialog(true),
            (0, 1) => {
                let _ = self.actions.send(UiAction::Quit);
            }
            (1, 0) => {
                if let Some(id) = self.active_id() {
                    let _ = self.actions.send(UiAction::Clear(id));
                }
            }
            (1, 1) => {
                if let Some(id) = self.active_id() {
                    let _ = self.actions.send(UiAction::Disconnect(id));
                }
            }
            (1, 2) => self.toggle_sftp(),
            (2, 0) => self.set_label("lieterm 0.1 · weaveui 终端试作"),
            _ => {}
        }
    }

    /// 从各 XML 视图里解析事件动作。
    fn action_of(&self, command: &RawCommand) -> Option<(String, Option<usize>, Option<String>)> {
        let views = [
            self.shell_view.as_ref(),
            self.sidebar_ui.as_ref().map(|sidebar| &sidebar.view),
            self.dialog.as_ref().map(|dialog| &dialog.view),
            self.terminal_surface.as_ref().map(|surface| &surface.view),
        ];
        for view in views.into_iter().flatten() {
            if let Some(action) = view.action_of(command) {
                return Some((
                    action.name.to_owned(),
                    action.index,
                    action.value.map(str::to_owned),
                ));
            }
        }
        None
    }

    /// 执行 XML 声明的动作；未识别返回 `false` 交给后续处理。
    fn dispatch_action(
        &mut self,
        name: &str,
        index: Option<usize>,
        value: Option<&str>,
        cx: &mut Ctx<'_>,
    ) -> bool {
        match name {
            "NewConnection" | "NewSession" => self.set_dialog(true),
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
                if let Ok(mut shared) = self.shared.lock() {
                    shared.sidebar_open = !shared.sidebar_open;
                }
            }
            "ToggleSftp" => self.toggle_sftp(),
            "EditCommand" => {
                self.command = value.unwrap_or_default().to_owned();
            }
            "SendCommand" => {
                let text = self.command.clone();
                self.send_text(&text, true);
                self.command.clear();
                if let Some(shell) = self.shell_view.as_mut() {
                    if let Some(field) = shell.control_mut("command") {
                        field.set_str(cx, "");
                    }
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
            "SwitchSidebarTab" => {
                if let Some(index) = index {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sidebar_tab = index;
                    }
                }
            }
            "SwitchDialogTab" => {
                if let Some(index) = index {
                    self.tab = index;
                    self.refresh_dialog_page(cx, index);
                }
            }
            "PickShell" => {
                if let Some(index) = index {
                    self.shell = index;
                    if let Some(dialog) = self.dialog.as_mut() {
                        if let Some(select) = dialog.view.control_mut("shell") {
                            select.choose(cx, Some(index));
                        }
                    }
                    self.refresh_dialog_summary(cx);
                }
            }
            "RenameSession" => {
                if let Some(value) = value {
                    self.session_name = value.to_owned();
                    if let Some(dialog) = self.dialog.as_mut() {
                        for id in ["local_name", "ssh_name"] {
                            if let Some(field) = dialog.view.control_mut(id) {
                                field.set_str(cx, value);
                            }
                        }
                    }
                }
            }
            "SetHost" => {
                self.host = value.unwrap_or_default().to_owned();
                self.refresh_dialog_summary(cx);
            }
            "SetPort" => {
                self.port = value.unwrap_or_default().to_owned();
                self.refresh_dialog_summary(cx);
            }
            "SetUser" => {
                self.user = value.unwrap_or_default().to_owned();
                self.refresh_dialog_summary(cx);
            }
            "SetPassword" => {
                self.password = value.unwrap_or_default().to_owned();
            }
            "SetIdentity" => {
                self.identity = value.unwrap_or_default().to_owned();
            }
            "DismissDialog" => self.close_dialog(cx),
            "SaveSession" => self.save_current_session(),
            "Connect" => self.connect(),
            "SetSftpPath" => {
                if let (Some(value), Ok(mut shared)) = (value, self.shared.lock()) {
                    shared.sftp.path = value.to_owned();
                }
            }
            "SetSftpLocal" => {
                if let (Some(value), Ok(mut shared)) = (value, self.shared.lock()) {
                    shared.sftp.local_path = value.to_owned();
                }
            }
            "SftpUp" => {
                let path = self.sftp_path();
                let _ = self
                    .actions
                    .send(UiAction::SftpAction(sftp::SftpAction::List(sftp::parent_path(
                        &path,
                    ))));
            }
            "SftpRefresh" | "SftpEnter" => {
                let path = self.sftp_path();
                let _ = self
                    .actions
                    .send(UiAction::SftpAction(sftp::SftpAction::List(path)));
            }
            "SftpUpload" => {
                let path = self.sftp_path();
                let local = self
                    .shared
                    .lock()
                    .map(|shared| shared.sftp.local_path.clone())
                    .unwrap_or_default();
                if !local.is_empty() {
                    let name = std::path::Path::new(&local)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "upload".to_owned());
                    let _ = self.actions.send(UiAction::SftpAction(sftp::SftpAction::Upload {
                        local,
                        remote: sftp::join_remote(&path, &name),
                    }));
                }
            }
            "SftpDownload" => {
                let shared = self.shared.lock().expect("shared lock");
                let Some(index) = shared.sftp.selected else {
                    return true;
                };
                let Some(entry) = shared.sftp.entries.get(index).cloned() else {
                    return true;
                };
                if entry.is_dir {
                    return true;
                }
                let remote = sftp::join_remote(&shared.sftp.path, &entry.name);
                let local = if shared.sftp.local_path.is_empty() {
                    default_local_path(&entry.name)
                } else {
                    shared.sftp.local_path.clone()
                };
                drop(shared);
                let _ = self
                    .actions
                    .send(UiAction::SftpAction(sftp::SftpAction::Download { remote, local }));
            }
            "SftpClosePanel" => {
                if let Ok(mut shared) = self.shared.lock() {
                    shared.sftp.open = false;
                    shared.sftp.notice.clear();
                }
                let _ = self.actions.send(UiAction::SftpClose);
            }
            _ => return false,
        }
        true
    }

    fn sftp_path(&self) -> String {
        self.shared
            .lock()
            .map(|shared| shared.sftp.path.clone())
            .unwrap_or_default()
    }

    fn refresh_dialog_page(&mut self, cx: &mut Ctx<'_>, index: usize) {
        if let Some(dialog) = self.dialog.as_mut() {
            if let Some(tabs) = dialog.view.control_mut("dialog_tabs") {
                tabs.choose(cx, Some(index));
            }
            show_dialog_page(cx, &mut dialog.view, index);
            update_dialog_summary(
                cx,
                &mut dialog.view,
                self.shell,
                &self.host,
                &self.user,
                &self.port,
            );
        }
    }

    fn refresh_dialog_summary(&mut self, cx: &mut Ctx<'_>) {
        if let Some(dialog) = self.dialog.as_mut() {
            update_dialog_summary(
                cx,
                &mut dialog.view,
                self.shell,
                &self.host,
                &self.user,
                &self.port,
            );
        }
    }

    /// 重建工作区（左侧栏 + 终端 / 空态提示）。
    fn rebuild_body(&mut self, cx: &mut Ctx<'_>) {
        for child in self.body_children.drain(..) {
            cx.remove(child);
        }
        self.terminal_surface = None;
        self.sftp = None;
        self.sidebar_ui = None;
        let (screen, sftp_open, sidebar_open, sidebar_tab, width, height) = {
            let shared = self.shared.lock().expect("shared lock");
            (
                shared.screen,
                shared.sftp.open,
                shared.sidebar_open,
                shared.sidebar_tab,
                shared.width.max(1.0),
                shared.height.max(1.0),
            )
        };

        if sidebar_open {
            let sidebar = self.build_sidebar(cx, self.body, sidebar_tab);
            self.body_children.push(sidebar);
        }

        if screen == Screen::Session {
            let surface = self.build_terminal(cx, self.body);
            self.body_children.push(surface.root);
            self.terminal_surface = Some(surface);
        } else {
            let hint = if screen == Screen::Connecting {
                "正在连接…".to_owned()
            } else if self
                .shared
                .lock()
                .map(|s| s.label.is_empty())
                .unwrap_or(true)
            {
                "文件 > 新建连接".to_owned()
            } else {
                self.shared
                    .lock()
                    .map(|s| s.label.clone())
                    .unwrap_or_default()
            };
            self.hint = weaveui::widget::Text::build(cx, self.body, hint, FontSpec::default()).root;
            self.body_children.push(self.hint);
        }
        if let Ok(mut shared) = self.shared.lock() {
            shared.term_dirty = true;
            self.last_saved_rev = shared.saved_rev;
            self.last_sessions_rev = shared.sessions_rev;
        }
        self.last_screen = screen;
        self.last_sftp_open = sftp_open;
        self.last_sidebar_open = sidebar_open;
        self.last_sidebar_tab = sidebar_tab;
        self.last_width = width;
        self.last_height = height;
    }

    fn build_sidebar(&mut self, cx: &mut Ctx<'_>, parent: Element, tab: usize) -> Element {
        let mut view = weaveui::markup::build_in(cx, parent, SIDEBAR_XML);
        let root = view.root();
        if let Some(tabs) = view.control_mut("sidebar_tabs") {
            tabs.choose(cx, Some(tab));
        }
        show_sidebar_page(cx, &mut view, tab);

        let rows = ListBinder::new(view.node("sftp_list"));
        let saved_list = view.node("saved_list");
        let session_row = view.node("current_session");
        let session_text = Text::build(
            cx,
            session_row,
            "",
            FontSpec {
                size: 12.0,
                ..FontSpec::default()
            },
        );
        session_text.set_pointer_events(cx, PointerEvents::None);

        self.sidebar_ui = Some(SidebarUi {
            view,
            saved: ListBinder::new(saved_list),
            session_text,
        });
        self.sftp = Some(SftpUi {
            rows,
            hovered: None,
            selected: None,
            last_signature: String::new(),
        });
        self.refresh_saved_rows(cx);
        self.update_session_row(cx);
        if tab == 1 {
            self.refresh_sftp_rows(cx);
        }
        root
    }

    /// 当前会话行：状态变化只改颜色与文本。
    fn update_session_row(&mut self, cx: &mut Ctx<'_>) {
        let (screen, label) = self
            .shared
            .lock()
            .map(|shared| (shared.screen, shared.label.clone()))
            .unwrap_or((Screen::Idle, String::new()));
        let Some(sidebar) = self.sidebar_ui.as_mut() else {
            return;
        };
        let row = sidebar.view.node("current_session");
        let active = screen == Screen::Session;
        let row_bg = if active {
            cx.theme().bg(BgToken::ComponentActive)
        } else {
            cx.theme().bg(BgToken::ContainerHover)
        };
        let border = if active {
            Edges::new(2.0, 0.0, 0.0, 0.0)
        } else {
            Edges::all(0.0)
        };
        let border_color = cx.theme().brand(Shade::Base);
        let text_color = cx.theme().text(TextToken::Primary);
        cx.edit_layout(row, |layout| layout.border = border);
        cx.edit_visual(row, |visual| {
            visual.background = row_bg;
            visual.border_color = border_color;
            visual.color = text_color;
            visual.cursor = weaveui::dom::Cursor::Pointer;
        });
        let name = if label.is_empty() {
            match screen {
                Screen::Idle => "本地终端（未连接）".to_owned(),
                Screen::Connecting => "正在连接…".to_owned(),
                Screen::Session => "当前会话".to_owned(),
                Screen::Failed => "连接失败".to_owned(),
            }
        } else {
            label
        };
        sidebar.session_text.set_text(cx, name);
    }

    /// 已保存会话按 key 对齐：数据变化只改行内文本，不重建整列。
    fn refresh_saved_rows(&mut self, cx: &mut Ctx<'_>) {
        let Some(sidebar) = self.sidebar_ui.as_mut() else {
            return;
        };
        let saved = self
            .shared
            .lock()
            .map(|shared| shared.saved.clone())
            .unwrap_or_default();
        let row_bg = cx.theme().bg(BgToken::ContainerHover);
        let row_padding = Edges::new(0.0, 8.0, 0.0, 8.0);
        sidebar.saved.sync(
            cx,
            &saved,
            |session| session.name.clone(),
            |cx, parent| {
                let root = cx.create_child(parent, NodeData::Div);
                cx.edit_layout(root, |layout| {
                    layout.direction = weaveui::dom::FlexDirection::Column;
                    layout.height = Length::px(36.0);
                    layout.padding = row_padding;
                });
                cx.edit_visual(root, |visual| {
                    visual.background = row_bg;
                    visual.cursor = weaveui::dom::Cursor::Pointer;
                });
                let name = Text::build(
                    cx,
                    root,
                    "",
                    FontSpec {
                        size: 12.0,
                        ..FontSpec::default()
                    },
                );
                name.set_pointer_events(cx, PointerEvents::None);
                let detail = Text::build(
                    cx,
                    root,
                    "",
                    FontSpec {
                        size: 10.0,
                        ..FontSpec::default()
                    },
                );
                detail.set_pointer_events(cx, PointerEvents::None);
                SavedRowView { root, name, detail }
            },
            |row, cx, session| {
                let label = if session.name.is_empty() {
                    session.host.clone()
                } else {
                    session.name.clone()
                };
                let detail = if session.kind == 0 {
                    "本地终端".to_owned()
                } else {
                    format!("{}@{}:{}", session.user, session.host, session.port)
                };
                row.name.set_text(cx, label);
                row.detail.set_text(cx, detail);
            },
        );
    }

    fn build_terminal(&self, cx: &mut Ctx<'_>, parent: Element) -> TerminalSurface {
        let built = weaveui::markup::build_in(cx, parent, TERMINAL_XML);
        let root = built.root();
        let tab_items = built.node("tab_items");
        let tab_new = built.node("tab_new");

        let sessions = self
            .shared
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
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut tabs = Vec::new();
        for (index, (id, title, active)) in sessions.iter().enumerate() {
            let tab_bg = if *active {
                cx.theme().bg(BgToken::Component)
            } else {
                Color::TRANSPARENT
            };
            let border = cx.theme().brand(Shade::Base);
            let tab_border = if *active {
                Edges::new(0.0, 0.0, 2.0, 0.0)
            } else {
                Edges::all(0.0)
            };
            let tab = Row::build(cx, tab_items, 0.0)
                .with_align(cx, AlignItems::Center)
                .with_height(cx, Some(26.0))
                .with_padding(cx, Edges::new(0.0, 10.0, 0.0, 10.0))
                .with_background(cx, tab_bg)
                .with_border(cx, tab_border)
                .with_border_color(cx, border)
                .with_cursor(cx, weaveui::dom::Cursor::Pointer)
                .root;
            let label = if title.is_empty() {
                format!("会话 {}", index + 1)
            } else {
                title.clone()
            };
            let label_node = weaveui::widget::Text::build(
                cx,
                tab,
                label,
                FontSpec {
                    size: 12.0,
                    ..FontSpec::default()
                },
            );
            let label_color = if *active {
                TextToken::Primary
            } else {
                TextToken::Secondary
            };
            label_node.set_color(cx, label_color);
            label_node.set_pointer_events(cx, PointerEvents::None);
            tabs.push((tab, *id));
        }
        let context_menu_local = MenuItem::build(cx, root, "", &["复制会话", "关闭会话"]);
        let context_menu_ssh = MenuItem::build(
            cx,
            root,
            "",
            &["复制会话", "复制 Channel（复用连接）", "关闭会话"],
        );
        let mut hidden = Style::default();
        hidden.layout.width = Length::px(0.0);
        hidden.layout.height = Length::px(0.0);
        hidden.visual.pointer_events = PointerEvents::None;
        context_menu_local.set_trigger_style(cx, hidden.clone(), None);
        context_menu_ssh.set_trigger_style(cx, hidden, None);

        TerminalSurface {
            root,
            view: built,
            tabs,
            tab_new,
            context_menu_local,
            context_menu_ssh,
            context_target: None,
        }
    }

    /// SFTP 目录项按 key 对齐：路径 / 选中变化只改行内文本与底色。
    fn refresh_sftp_rows(&mut self, cx: &mut Ctx<'_>) {
        let state = self.shared.lock().expect("shared lock").sftp.clone();
        let signature = format!(
            "{}|{}|{:?}|{}",
            state.path,
            state.entries.len(),
            state.selected,
            state.notice
        );
        let Some(sftp) = self.sftp.as_mut() else {
            return;
        };
        if signature == sftp.last_signature {
            return;
        }
        sftp.last_signature = signature;
        sftp.selected = state.selected;

        if let Some(sidebar) = self.sidebar_ui.as_mut() {
            if let Some(field) = sidebar.view.control_mut("sftp_path") {
                field.set_str(cx, &state.path);
            }
            if let Some(field) = sidebar.view.control_mut("sftp_local") {
                field.set_str(cx, &state.local_path);
            }
            if let Some(notice) = sidebar.view.control_mut("sftp_notice") {
                notice.set_text(cx, &state.notice);
            }
        }

        let sftp = self.sftp.as_mut().expect("侧边栏存在");
        let selected_bg = cx.theme().brand(Shade::Base);
        let hover_bg = cx.theme().bg(BgToken::ContainerHover);
        let row_color = cx.theme().text(TextToken::Primary);
        let selected = state.selected;
        let hovered = sftp.hovered;
        let entries: Vec<(usize, &crate::app::SftpEntry)> =
            state.entries.iter().enumerate().take(100).collect();
        sftp.rows.sync(
            cx,
            &entries,
            |(_, entry)| entry.name.clone(),
            |cx, parent| {
                let root = cx.create_child(parent, NodeData::Div);
                cx.edit_layout(root, |layout| {
                    layout.direction = weaveui::dom::FlexDirection::Row;
                    layout.align_items = AlignItems::Center;
                    layout.height = Length::px(22.0);
                    layout.padding = Edges::new(0.0, 6.0, 0.0, 6.0);
                });
                cx.edit_visual(root, |visual| visual.cursor = weaveui::dom::Cursor::Pointer);
                let label = Text::build(
                    cx,
                    root,
                    "",
                    FontSpec {
                        size: 12.0,
                        ..FontSpec::default()
                    },
                );
                label.set_pointer_events(cx, PointerEvents::None);
                SftpRowView { root, label }
            },
            |row, cx, (index, entry)| {
                let text = if *index == 0 {
                    "..".to_owned()
                } else {
                    let suffix = if entry.is_dir {
                        "/".to_owned()
                    } else {
                        format!("  {}", entry.size)
                    };
                    format!("{}{}", entry.name, suffix)
                };
                row.label.set_text(cx, text);
                let background = if selected == Some(*index) {
                    selected_bg
                } else if hovered == Some(row.root) {
                    hover_bg
                } else {
                    Color::TRANSPARENT
                };
                cx.edit_visual(row.root, |visual| {
                    visual.background = background;
                    visual.color = if selected == Some(*index) {
                        Color::WHITE
                    } else {
                        row_color
                    };
                });
            },
        );
    }

    fn open_dialog(&mut self, cx: &mut Ctx<'_>) {
        if self.dialog.is_some() {
            return;
        }
        let handle = cx.open_overlay(
            OverlaySpec::centered()
                .mask(Color::rgba(0x80, 0x80, 0x80, 130))
                .fit_content(),
        );
        let shell_items = SHELLS
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(",");
        let xml = DIALOG_XML.replace("__SHELL_ITEMS__", &shell_items);
        let mut view = weaveui::markup::build_in(cx, handle.root, &xml);

        if let Some(tabs) = view.control_mut("dialog_tabs") {
            tabs.choose(cx, Some(self.tab));
        }
        for (id, value) in [
            ("local_name", &self.session_name),
            ("ssh_name", &self.session_name),
            ("ssh_host", &self.host),
            ("ssh_port", &self.port),
            ("ssh_user", &self.user),
            ("ssh_password", &self.password),
            ("ssh_identity", &self.identity),
        ] {
            if let Some(field) = view.control_mut(id) {
                field.set_str(cx, value);
            }
        }
        if let Some(select) = view.control_mut("shell") {
            select.choose(cx, Some(self.shell));
        }
        show_dialog_page(cx, &mut view, self.tab);
        update_dialog_summary(
            cx,
            &mut view,
            self.shell,
            &self.host,
            &self.user,
            &self.port,
        );
        update_dialog_error(cx, &mut view, &self.shared);

        self.dialog = Some(DialogUi { handle, view });
    }

    fn close_dialog(&mut self, cx: &mut Ctx<'_>) {
        self.set_dialog(false);
        if let Some(dialog) = self.dialog.take() {
            cx.close_overlay(dialog.handle);
        }
    }

    fn sftp_click(&mut self, node: Element) -> bool {
        let Some(sftp) = &self.sftp else {
            return false;
        };
        let Some((index, _)) = sftp
            .rows
            .lookup(node, |row, node| (row.root == node).then_some(()))
        else {
            return false;
        };
        let state = {
            let shared = self.shared.lock().expect("shared lock");
            if shared.screen != Screen::Session || !shared.sftp.open {
                return false;
            }
            shared.sftp.clone()
        };
        let Some(entry) = state.entries.get(index).cloned() else {
            return false;
        };
        let action = if index == 0 {
            Some(sftp::SftpAction::List(sftp::parent_path(&state.path)))
        } else if entry.is_dir {
            Some(sftp::SftpAction::List(sftp::join_remote(
                &state.path,
                &entry.name,
            )))
        } else {
            if let Ok(mut shared) = self.shared.lock() {
                shared.sftp.selected = Some(index);
                if shared.sftp.local_path.is_empty() {
                    shared.sftp.local_path = default_local_path(&entry.name);
                }
            }
            None
        };
        if let Some(action) = action {
            let _ = self.actions.send(UiAction::SftpAction(action));
        }
        true
    }

    fn handle_key(&self, command: &RawCommand) -> bool {
        let RawCommand::Key {
            name,
            text,
            ctrl,
            shift,
            alt,
            ..
        } = command
        else {
            return false;
        };
        let input = {
            let shared = self.shared.lock().expect("shared lock");
            shared
                .active_session()
                .map(|session| Arc::clone(&session.input))
        };
        let Some(input) = input else {
            return false;
        };
        let bytes = keys::encode(name, text.as_deref(), *ctrl, *shift, *alt);
        if !bytes.is_empty()
            && let Ok(slot) = input.lock()
            && let Some(sender) = slot.as_ref()
        {
            let _ = sender.send(crate::app::UiEvent::Input(bytes));
        }
        true
    }
}

/// 注册 `<MenuBar/>` 自定义标签：菜单数据仍是代码里的 `MENUS`。
fn register_menu_bar() {
    weaveui::markup::register_custom(
        "MenuBar",
        Rc::new(|cx, parent, _attrs| {
            let bar = MenuBar::build(cx, parent, MENUBAR_HEIGHT, MENUS);
            Box::new(MenuBarTag { root: bar.root })
        }),
    );
}

impl Component for Root {
    fn build(&mut self, cx: &mut Ctx<'_>) -> Element {
        let built = weaveui::markup::build(cx, SHELL_XML);
        let root = built.root();
        self.root = root;
        self.body = built.node("body");
        self.status = built.node("status");
        self.shell_view = Some(built);

        self.rebuild_body(cx);
        self.open_dialog(cx);
        root
    }

    fn on(&mut self, event: &UiEvent, cx: &mut Ctx<'_>) -> EventFlow {
        if let UiEventKind::PointerDown {
            button: PointerButton::Primary,
            ..
        } = &event.kind
        {
            let now = Instant::now();
            let double = self.last_click.is_some_and(|(node, at)| {
                node == event.target && now.duration_since(at).as_millis() < 400
            });
            self.last_click = Some((event.target, now));
            if double {
                let index = self.sidebar_ui.as_ref().and_then(|sidebar| {
                    sidebar
                        .saved
                        .lookup(event.target, |row, node| (row.root == node).then_some(()))
                        .map(|(index, _)| index)
                });
                if let Some(index) = index {
                    self.connect_saved(index);
                    return EventFlow::Handled;
                }
            }
        }
        if let UiEventKind::PointerEnter { .. } | UiEventKind::PointerLeave { .. } = &event.kind
            && let Some(sftp) = &mut self.sftp
        {
            let next = if matches!(event.kind, UiEventKind::PointerEnter { .. }) {
                sftp.rows
                    .lookup(event.target, |row, node| (row.root == node).then_some(row.root))
                    .map(|(_, root)| root)
            } else {
                None
            };
            if next != sftp.hovered {
                sftp.hovered = next;
                let selected = sftp.selected;
                let selected_bg = cx.theme().brand(Shade::Base);
                let hover_bg = cx.theme().bg(BgToken::ContainerHover);
                let row_color = cx.theme().text(TextToken::Primary);
                let count = sftp.rows.len();
                let mut rows = Vec::with_capacity(count);
                for index in 0..count {
                    if let Some(row) = sftp.rows.row(index) {
                        rows.push((index, row.root));
                    }
                }
                for (index, root) in rows {
                    let background = if selected == Some(index) {
                        selected_bg
                    } else if sftp.hovered == Some(root) {
                        hover_bg
                    } else {
                        Color::TRANSPARENT
                    };
                    let color = if selected == Some(index) {
                        Color::WHITE
                    } else {
                        row_color
                    };
                    cx.edit_visual(root, |visual| {
                        visual.background = background;
                        visual.color = color;
                    });
                }
                return EventFlow::Handled;
            }
        }
        EventFlow::Pass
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
    }

    fn command(&mut self, command: &RawCommand, cx: &mut Ctx<'_>) -> bool {
        if let RawCommand::Timer { tag, .. } = command
            && *tag == TIMER_RELAYOUT
        {
            if let Ok(mut shared) = self.shared.lock() {
                shared.term_dirty = true;
            }
            return true;
        }

        if let RawCommand::ContextClick { key, x, y, .. } = command
            && let Some(surface) = self.terminal_surface.as_mut()
            && let Some((_, id)) = surface.tabs.iter().find(|(node, _)| node == key)
        {
            let id = *id;
            let is_ssh = self.shared.lock().is_ok_and(|shared| {
                shared
                    .sessions
                    .iter()
                    .find(|session| session.id == id)
                    .is_some_and(|session| matches!(session.kind, SessionKind::Ssh { .. }))
            });
            surface.context_target = Some(id);
            if is_ssh {
                surface.context_menu_ssh.open_at(cx, *x, *y);
            } else {
                surface.context_menu_local.open_at(cx, *x, *y);
            }
            return true;
        }

        if let Some((name, index, value)) = self.action_of(command) {
            return self.dispatch_action(&name, index, value.as_deref(), cx);
        }

        if let RawCommand::Click { key: Some(key), .. } = command {
            let tab_click = self
                .terminal_surface
                .as_ref()
                .and_then(|surface| surface.tabs.iter().find(|(node, _)| node == key))
                .map(|(_, id)| *id);
            if let Some(id) = tab_click {
                let _ = self.actions.send(UiAction::Select(id));
                return true;
            }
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

        if self.handle_key(command) {
            return true;
        }
        if let RawCommand::Wheel { delta_y, .. } = command {
            if let Some(id) = self.active_id() {
                let _ = self.actions.send(UiAction::Scroll {
                    session: id,
                    delta: *delta_y,
                });
            }
            return true;
        }

        let RawCommand::Click { key: Some(key), .. } = command else {
            return false;
        };

        if self.sftp_click(*key) {
            return true;
        }
        false
    }

    fn on_child_action(
        &mut self,
        from: weaveui::dom::WidgetId,
        action: &mut dyn std::any::Any,
        _cx: &mut Ctx<'_>,
    ) -> bool {
        if let Some(MenuBarAction::Selected { menu, item }) = action.downcast_ref::<MenuBarAction>()
        {
            self.on_menu(*menu, *item);
            return true;
        }
        let Some(MenuItemAction::Selected(index)) = action.downcast_ref::<MenuItemAction>() else {
            return false;
        };
        let Some(surface) = &self.terminal_surface else {
            return false;
        };
        let ssh = surface.context_menu_ssh.handle().id == from;
        let local = surface.context_menu_local.handle().id == from;
        if !ssh && !local {
            return false;
        }
        if let Some(id) = surface.context_target {
            match (ssh, *index) {
                (false, 0) | (true, 0) => {
                    let _ = self.actions.send(UiAction::Duplicate(id));
                }
                (true, 1) => {
                    let _ = self.actions.send(UiAction::DuplicateChannel(id));
                }
                _ => {
                    let _ = self.actions.send(UiAction::Disconnect(id));
                }
            }
        }
        true
    }

    fn tick(&mut self, _dt: f64, cx: &mut Ctx<'_>) {
        let (
            screen,
            sftp_open,
            sidebar_open,
            sidebar_tab,
            saved_rev,
            sessions_rev,
            width,
            height,
            status,
            label,
            dialog_open,
        ) = {
            let shared = self.shared.lock().expect("shared lock");
            (
                shared.screen,
                shared.sftp.open,
                shared.sidebar_open,
                shared.sidebar_tab,
                shared.saved_rev,
                shared.sessions_rev,
                shared.width.max(1.0),
                shared.height.max(1.0),
                shared.status.clone(),
                shared.label.clone(),
                shared.dialog_open,
            )
        };
        if screen != self.last_screen
            || sftp_open != self.last_sftp_open
            || sidebar_open != self.last_sidebar_open
            || sidebar_tab != self.last_sidebar_tab
            || sessions_rev != self.last_sessions_rev
            || width != self.last_width
            || height != self.last_height
        {
            self.rebuild_body(cx);
        }
        if saved_rev != self.last_saved_rev {
            self.last_saved_rev = saved_rev;
            if sidebar_open && sidebar_tab == 0 {
                self.refresh_saved_rows(cx);
            }
        }
        if status != self.last_status {
            self.last_status = status.clone();
            cx.set_text(self.status, status);
        }
        if let Some(shell) = &mut self.shell_view {
            if let Some(button) = shell.control_mut("sidebar") {
                button.set_active(cx, sidebar_open);
            }
            if let Some(button) = shell.control_mut("sftp") {
                button.set_active(cx, sftp_open);
            }
            let connected = screen == Screen::Session;
            if let Some(button) = shell.control_mut("disconnect") {
                button.set_enabled(cx, connected);
            }
            if let Some(button) = shell.control_mut("clear") {
                button.set_enabled(cx, connected);
            }
        }
        if label != self.last_tab_label {
            self.last_tab_label = label.clone();
            self.update_session_row(cx);
        }
        if dialog_open && self.dialog.is_none() {
            self.open_dialog(cx);
        } else if !dialog_open && self.dialog.is_some() {
            self.close_dialog(cx);
        }
        if self.sftp.is_some() {
            self.refresh_sftp_rows(cx);
        }
    }
}

/// 侧栏两页互斥显示：只切 `display`，不增删结构。
fn show_sidebar_page(cx: &mut Ctx<'_>, view: &mut Built, tab: usize) {
    if let Some(page) = view.control_mut("session_page") {
        page.set_visible(cx, tab == 0);
    }
    if let Some(page) = view.control_mut("sftp_page") {
        page.set_visible(cx, tab == 1);
    }
}

/// 对话框两页互斥显示。
fn show_dialog_page(cx: &mut Ctx<'_>, view: &mut Built, tab: usize) {
    if let Some(page) = view.control_mut("local_page") {
        page.set_visible(cx, tab == 0);
    }
    if let Some(page) = view.control_mut("ssh_page") {
        page.set_visible(cx, tab == 1);
    }
}

/// 连接摘要：两页各一行，随字段与 Shell 选择更新。
fn update_dialog_summary(
    cx: &mut Ctx<'_>,
    view: &mut Built,
    shell: usize,
    host: &str,
    user: &str,
    port: &str,
) {
    let shell_name = SHELLS[shell.min(SHELLS.len() - 1)].0;
    if let Some(text) = view.control_mut("local_summary") {
        text.set_text(cx, &format!("当前 Shell：{shell_name}"));
    }
    let ssh = if host.trim().is_empty() {
        "填写主机后即可连接".to_owned()
    } else {
        format!("{user}@{host}:{port}")
    };
    if let Some(text) = view.control_mut("ssh_summary") {
        text.set_text(cx, &ssh);
    }
}

/// 连接失败原因：写文本并按需显示。
fn update_dialog_error(cx: &mut Ctx<'_>, view: &mut Built, shared: &Arc<Mutex<Shared>>) {
    let (failed, message) = shared
        .lock()
        .map(|shared| {
            (
                shared.screen == Screen::Failed && !shared.label.is_empty(),
                shared.label.clone(),
            )
        })
        .unwrap_or((false, String::new()));
    if let Some(text) = view.control_mut("error") {
        text.set_text(cx, &message);
        text.set_visible(cx, failed);
    }
}

fn default_local_path(name: &str) -> String {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    if home.is_empty() {
        name.to_owned()
    } else {
        std::path::PathBuf::from(home)
            .join(name)
            .to_string_lossy()
            .into_owned()
    }
}

fn resolve_shell(command: &str) -> String {
    let direct = std::path::Path::new(command);
    if direct.is_file() {
        return command.to_owned();
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return command.to_owned();
    };
    std::env::split_paths(&paths)
        .map(|dir| dir.join(command))
        .find(|candidate| candidate.is_file())
        .map_or_else(
            || command.to_owned(),
            |path| path.to_string_lossy().into_owned(),
        )
}
