//! 终端 UI 的 retained 实现：`Root` 直接持句柄写 DOM，状态由 `tick` 从 `Shared` 取变化时同步。

use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::Instant;

use weaveui::dom::{
    AlignItems, Element, EventFlow, FontSpec, Icon, ImageData, ImageFit, ImageQuality,
    JustifyContent, Length, NodeData, OverlaySpec, PointerButton, PointerEvents, PositionType,
    RawCommand, Style, TextAlign, UiEvent, UiEventKind,
};
use weaveui::geom::{Color, Corners, Edges, Size};
use weaveui::widget::{
    BgToken, BorderToken, Button, ButtonVariant, Component, Ctx, MenuBar, MenuBarAction, MenuItem,
    MenuItemAction, OverlayHandle, Row, Scroll, Shade, Tabs, TabsTheme, TextField, TextToken,
};

use crate::app::{
    SHELLS, SavedSession, Screen, SessionId, SessionKind, Shared, UiAction, save_saved_sessions,
};
use crate::{keys, sftp, term, term::Terminal};

const MENUBAR_HEIGHT: f64 = 28.0;
const TOOLBAR_HEIGHT: f64 = 34.0;
const SIDEBAR_WIDTH: f64 = 260.0;
const COMMAND_HEIGHT: f64 = 38.0;
const TERM_TAB_HEIGHT: f64 = 30.0;
const STATUS_HEIGHT: f64 = term::STATUS_HEIGHT;
const TIMER_BLINK: u64 = 1;
const TIMER_RELAYOUT: u64 = 2;
const BLINK_SECONDS: f64 = 0.53;
/// 旧库的整份写入在这里拆成两条通道。
fn apply_style(cx: &mut Ctx<'_>, node: Element, style: Style) {
    cx.set_layout(node, style.layout);
    cx.set_visual(node, style.visual);
}

/// 终端捕获面的数据：字段固定，只有 IME 开关随 Shared 变化。
fn capture_data(ime: bool) -> NodeData {
    NodeData::TextInput {
        initial: "".into(),
        placeholder: "".into(),
        font: FontSpec::default(),
        multiline: false,
        secure: false,
        placeholder_color: None,
        selection_color: None,
        passive: true,
        ime,
    }
}

const MENUS: &[(&str, &[&str])] = &[
    ("文件", &["新建连接", "退出"]),
    ("会话", &["清屏", "断开", "SFTP 侧边栏"]),
    ("帮助", &["关于"]),
];

/// 连接对话框的句柄集合。
struct DialogUi {
    handle: OverlayHandle,
    tabs: Tabs,
    body: Element,
    body_children: Vec<Element>,
    fields: Option<DialogFields>,
    shell: Option<MenuItem>,
    cancel: Button,
    save: Button,
    connect: Button,
}

#[derive(Clone, Copy)]
struct DialogFields {
    name: Element,
    host: Element,
    port: Element,
    user: Element,
    password: Element,
    identity: Element,
}

/// SFTP 侧边栏的句柄集合。
struct SftpUi {
    path: TextField,
    local: TextField,
    list: Element,
    up: Element,
    refresh: Element,
    enter: Element,
    upload: Element,
    download: Element,
    close: Element,
    notice: Element,
    rows: Vec<Element>,
    hovered: Option<Element>,
    last_signature: String,
}

/// 工具栏：把菜单里的高频动作提成一行按钮。
struct ToolbarUi {
    new_conn: Button,
    disconnect: Button,
    clear: Button,
    sidebar: Button,
    sftp: Button,
}

/// 左侧栏：页签 + 内容区；会话页与 SFTP 页互斥显示。
struct SidebarUi {
    root: Element,
    tabs: Tabs,
    content: Element,
    children: Vec<Element>,
    new_session: Element,
    session_row: Option<Element>,
    saved_rows: Vec<(Element, usize)>,
}

/// 快捷命令行：输入框 + 发送 + 宏按钮。
struct CommandUi {
    field: TextField,
    send: Element,
    macros: Vec<Element>,
}

/// 终端画面：布局内的图像节点 + 覆盖其上的被动键盘捕获面。
struct TerminalSurface {
    root: Element,
    tabs: Vec<(Element, SessionId)>,
    tab_new: Element,
    context_menu_local: MenuItem,
    context_menu_ssh: MenuItem,
    context_target: Option<SessionId>,
    image: Element,
    capture: Element,
    last_size: Size,
    last_scale: f64,
    last_cols: usize,
    last_rows: usize,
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
    body: Element,
    body_children: Vec<Element>,
    status: Element,
    hint: Element,
    terminal_surface: Option<TerminalSurface>,
    menu_bar: Option<MenuBar>,
    toolbar: Option<ToolbarUi>,
    sidebar_ui: Option<SidebarUi>,
    command_ui: Option<CommandUi>,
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
    last_ime: bool,
    last_width: f64,
    last_height: f64,
    cursor_visible: bool,
    last_click: Option<(Element, Instant)>,
}

impl Root {
    pub fn new(shared: Arc<Mutex<Shared>>, actions: std_mpsc::Sender<UiAction>) -> Self {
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
            body: Element::default(),
            body_children: Vec::new(),
            status: Element::default(),
            hint: Element::default(),
            terminal_surface: None,
            menu_bar: None,
            toolbar: None,
            sidebar_ui: None,
            command_ui: None,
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
            last_ime: false,
            last_width: 0.0,
            last_height: 0.0,
            cursor_visible: true,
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

    fn active_terminal(&self) -> Option<Arc<Mutex<Terminal>>> {
        self.shared
            .lock()
            .ok()?
            .active_session()
            .map(|session| Arc::clone(&session.terminal))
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

    /// 重建工作区（左侧栏 + 终端 / 空态提示）。
    fn rebuild_body(&mut self, cx: &mut Ctx<'_>) {
        for child in self.body_children.drain(..) {
            cx.remove(child);
        }
        self.terminal_surface = None;
        self.sftp = None;
        self.sidebar_ui = None;
        let (screen, sftp_open, sidebar_open, sidebar_tab, ime, width, height) = {
            let shared = self.shared.lock().expect("shared lock");
            (
                shared.screen,
                shared.sftp.open,
                shared.sidebar_open,
                shared.sidebar_tab,
                shared.ime,
                shared.width.max(1.0),
                shared.height.max(1.0),
            )
        };
        let mut root_style = Style::default();
        root_style.layout.direction = weaveui::dom::FlexDirection::Column;
        root_style.layout.width = Length::px(width);
        root_style.layout.height = Length::px(height);
        apply_style(cx, self.root, root_style);

        if sidebar_open {
            let sidebar = self.build_sidebar(cx, self.body, sidebar_tab);
            self.body_children.push(sidebar.root);
            self.sidebar_ui = Some(sidebar);
        }

        let entering_session = screen == Screen::Session && self.last_screen != Screen::Session;
        if screen == Screen::Session {
            let surface = self.build_terminal(cx, self.body, ime);
            self.body_children.push(surface.root);
            self.terminal_surface = Some(surface);
            if entering_session {
                self.cursor_visible = true;
                if let Some(terminal) = self.active_terminal()
                    && let Ok(mut terminal) = terminal.lock()
                {
                    terminal.set_cursor_visible(true);
                }
                cx.wake_in(BLINK_SECONDS, TIMER_BLINK);
            }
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
        self.last_ime = ime;
        self.last_width = width;
        self.last_height = height;
    }

    fn build_toolbar(&self, cx: &mut Ctx<'_>, parent: Element) -> ToolbarUi {
        let bar = cx.create_child(parent, NodeData::Div);
        let mut style = Style::default();
        style.layout.direction = weaveui::dom::FlexDirection::Row;
        style.layout.align_items = AlignItems::Center;
        style.layout.height = Length::px(TOOLBAR_HEIGHT);
        style.layout.padding = Edges::new(0.0, 8.0, 0.0, 8.0);
        style.layout.gap = Size::new(2.0, 0.0);
        style.visual.background = cx.theme().bg(BgToken::SecondaryContainer);
        style.visual.border_color = cx.theme().border(BorderToken::Level2);
        style.layout.border = Edges::new(0.0, 0.0, 1.0, 0.0);
        apply_style(cx, bar, style);

        let new_conn = icon_only_button(cx, bar, Icon::Plus, "新建连接");
        toolbar_separator(cx, bar);
        let disconnect = icon_only_button(cx, bar, Icon::Poweroff, "断开");
        let clear = icon_only_button(cx, bar, Icon::Clear, "清屏");
        toolbar_separator(cx, bar);
        let sidebar = icon_only_button(cx, bar, Icon::Menu, "显示 / 隐藏侧栏");
        let sftp = icon_only_button(cx, bar, Icon::Folder, "打开 / 关闭 SFTP");
        ToolbarUi {
            new_conn,
            disconnect,
            clear,
            sidebar,
            sftp,
        }
    }

    fn build_command_bar(&self, cx: &mut Ctx<'_>, parent: Element) -> CommandUi {
        let bar = cx.create_child(parent, NodeData::Div);
        let mut style = Style::default();
        style.layout.direction = weaveui::dom::FlexDirection::Row;
        style.layout.align_items = AlignItems::Center;
        style.layout.height = Length::px(COMMAND_HEIGHT);
        style.layout.padding = Edges::new(4.0, 8.0, 4.0, 8.0);
        style.layout.gap = Size::new(6.0, 0.0);
        style.visual.background = cx.theme().bg(BgToken::Container);
        style.visual.border_color = cx.theme().border(BorderToken::Level2);
        style.layout.border = Edges::new(1.0, 0.0, 0.0, 0.0);
        apply_style(cx, bar, style);

        let mut field = TextField::build(cx, bar, "快捷命令（回车或点发送）");
        field.set_width(cx, 320.0);
        field.set_value(cx, &self.command);
        let send = Button::build(cx, bar, "发送").root;
        let macros = ["清屏", "日期", "帮助"]
            .into_iter()
            .map(|label| {
                let mut button = Button::build(cx, bar, label);
                button.set_variant(cx, ButtonVariant::Text);
                button.root
            })
            .collect();
        CommandUi {
            field,
            send,
            macros,
        }
    }

    fn build_sidebar(&mut self, cx: &mut Ctx<'_>, parent: Element, tab: usize) -> SidebarUi {
        let root = cx.create_child(parent, NodeData::Div);
        let mut style = Style::default();
        style.layout.direction = weaveui::dom::FlexDirection::Column;
        style.layout.width = Length::px(SIDEBAR_WIDTH);
        style.layout.padding = Edges::all(8.0);
        style.layout.gap = Size::new(0.0, 6.0);
        style.visual.background = cx.theme().bg(BgToken::SecondaryContainer);
        apply_style(cx, root, style);

        let tabs = Tabs::build(cx, root, &["会话", "SFTP"], tab, TabsTheme::Normal);
        let content = cx.create_child(root, NodeData::Div);
        let mut content_style = Style::default();
        content_style.layout.direction = weaveui::dom::FlexDirection::Column;
        content_style.layout.flex_grow = 1.0;
        content_style.layout.gap = Size::new(0.0, 6.0);
        apply_style(cx, content, content_style);

        self.sidebar_ui = Some(SidebarUi {
            root,
            tabs,
            content,
            children: Vec::new(),
            new_session: Element::default(),
            session_row: None,
            saved_rows: Vec::new(),
        });
        self.rebuild_sidebar_content(cx);
        self.sidebar_ui.take().expect("侧栏刚建好")
    }

    fn rebuild_sidebar_content(&mut self, cx: &mut Ctx<'_>) {
        let Some(sidebar) = self.sidebar_ui.as_mut() else {
            return;
        };
        for child in sidebar.children.drain(..) {
            cx.remove(child);
        }
        sidebar.new_session = Element::default();
        sidebar.session_row = None;
        sidebar.saved_rows.clear();
        let content = sidebar.content;
        let tab = self
            .shared
            .lock()
            .map(|shared| shared.sidebar_tab)
            .unwrap_or(0);

        if tab == 1 {
            self.build_sftp_sidebar(cx, content);
            return;
        }

        let (screen, label) = self
            .shared
            .lock()
            .map(|shared| (shared.screen, shared.label.clone()))
            .unwrap_or((Screen::Idle, String::new()));
        let title = weaveui::widget::Text::build(
            cx,
            content,
            "会话",
            FontSpec {
                size: 13.0,
                ..FontSpec::default()
            },
        )
        .root;
        let mut title_style = Style::default();
        title_style.visual.color = cx.theme().text(TextToken::Primary);
        apply_style(cx, title, title_style);
        let row = cx.create_child(content, NodeData::Div);
        let mut row_style = Style::default();
        row_style.layout.direction = weaveui::dom::FlexDirection::Row;
        row_style.layout.align_items = AlignItems::Center;
        row_style.layout.height = Length::px(34.0);
        row_style.layout.padding = Edges::new(0.0, 8.0, 0.0, 8.0);
        row_style.visual.background = if screen == Screen::Session {
            cx.theme().bg(BgToken::ComponentActive)
        } else {
            cx.theme().bg(BgToken::ContainerHover)
        };
        row_style.visual.border_color = cx.theme().brand(Shade::Base);
        row_style.layout.border = if screen == Screen::Session {
            Edges::new(2.0, 0.0, 0.0, 0.0)
        } else {
            Edges::all(0.0)
        };
        row_style.visual.color = cx.theme().text(TextToken::Primary);
        row_style.visual.cursor = weaveui::dom::Cursor::Pointer;
        apply_style(cx, row, row_style);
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
        let text = weaveui::widget::Text::build(
            cx,
            row,
            name,
            FontSpec {
                size: 12.0,
                ..FontSpec::default()
            },
        );
        let mut text_style = Style::default();
        text_style.visual.inherit_color = true;
        text_style.visual.pointer_events = PointerEvents::None;
        apply_style(cx, text.root, text_style);

        let saved = self
            .shared
            .lock()
            .map(|shared| shared.saved.clone())
            .unwrap_or_default();
        let saved_title = weaveui::widget::Text::build(
            cx,
            content,
            "保存的连接（双击连接）",
            FontSpec {
                size: 12.0,
                ..FontSpec::default()
            },
        )
        .root;
        let mut saved_title_style = Style::default();
        saved_title_style.visual.color = cx.theme().text(TextToken::Secondary);
        apply_style(cx, saved_title, saved_title_style);

        let mut saved_rows = Vec::new();
        for (index, session) in saved.iter().enumerate() {
            let row = cx.create_child(content, NodeData::Div);
            let mut row_style = Style::default();
            row_style.layout.direction = weaveui::dom::FlexDirection::Column;
            row_style.layout.height = Length::px(36.0);
            row_style.layout.padding = Edges::new(0.0, 8.0, 0.0, 8.0);
            row_style.visual.background = cx.theme().bg(BgToken::ContainerHover);
            row_style.visual.cursor = weaveui::dom::Cursor::Pointer;
            apply_style(cx, row, row_style);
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
            let name_node = weaveui::widget::Text::build(
                cx,
                row,
                label,
                FontSpec {
                    size: 12.0,
                    ..FontSpec::default()
                },
            )
            .root;
            let detail_node = weaveui::widget::Text::build(
                cx,
                row,
                detail,
                FontSpec {
                    size: 10.0,
                    ..FontSpec::default()
                },
            )
            .root;
            for node in [name_node, detail_node] {
                let mut text_style = Style::default();
                text_style.visual.pointer_events = PointerEvents::None;
                text_style.visual.color = cx.theme().text(TextToken::Primary);
                apply_style(cx, node, text_style);
            }
            saved_rows.push((row, index));
        }

        let mut new_session = Button::build(cx, content, "+ 新建连接");
        new_session.set_variant(cx, ButtonVariant::Outline);
        let new_session = new_session.root;
        let hint = weaveui::widget::Text::build(
            cx,
            content,
            "工具栏：新建 / 断开 / 清屏 / 侧栏\n命令行：发送文本或触发宏",
            FontSpec {
                size: 11.0,
                ..FontSpec::default()
            },
        )
        .root;
        let mut hint_style = Style::default();
        hint_style.visual.color = cx.theme().text(TextToken::Secondary);
        apply_style(cx, hint, hint_style);

        let sidebar = self.sidebar_ui.as_mut().expect("侧栏存在");
        sidebar
            .children
            .extend([title, row, saved_title, new_session, hint]);
        sidebar
            .children
            .extend(saved_rows.iter().map(|(node, _)| *node));
        sidebar.saved_rows = saved_rows;
        sidebar.new_session = new_session;
        sidebar.session_row = Some(row);
    }

    fn build_terminal(&self, cx: &mut Ctx<'_>, parent: Element, ime: bool) -> TerminalSurface {
        let root = cx.create_child(parent, NodeData::Div);
        let mut style = Style::default();
        style.layout.direction = weaveui::dom::FlexDirection::Column;
        style.layout.flex_grow = 1.0;
        apply_style(cx, root, style);

        let tab_bar = cx.create_child(root, NodeData::Div);
        let mut tab_style = Style::default();
        tab_style.layout.direction = weaveui::dom::FlexDirection::Row;
        tab_style.layout.align_items = AlignItems::Center;
        tab_style.layout.height = Length::px(TERM_TAB_HEIGHT);
        tab_style.layout.padding = Edges::new(0.0, 6.0, 0.0, 6.0);
        tab_style.layout.gap = Size::new(4.0, 0.0);
        tab_style.visual.background = cx.theme().bg(BgToken::SecondaryContainer);
        tab_style.visual.border_color = cx.theme().border(BorderToken::Level2);
        tab_style.layout.border = Edges::new(0.0, 0.0, 1.0, 0.0);
        apply_style(cx, tab_bar, tab_style);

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
            let tab = cx.create_child(tab_bar, NodeData::Div);
            let mut item_style = Style::default();
            item_style.layout.direction = weaveui::dom::FlexDirection::Row;
            item_style.layout.align_items = AlignItems::Center;
            item_style.layout.height = Length::px(TERM_TAB_HEIGHT - 4.0);
            item_style.layout.padding = Edges::new(0.0, 10.0, 0.0, 10.0);
            item_style.visual.background = if *active {
                cx.theme().bg(BgToken::Component)
            } else {
                Color::TRANSPARENT
            };
            item_style.visual.border_color = cx.theme().brand(Shade::Base);
            item_style.layout.border = if *active {
                Edges::new(0.0, 0.0, 2.0, 0.0)
            } else {
                Edges::all(0.0)
            };
            item_style.visual.cursor = weaveui::dom::Cursor::Pointer;
            apply_style(cx, tab, item_style);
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
            )
            .root;
            let mut label_style = Style::default();
            label_style.visual.pointer_events = PointerEvents::None;
            label_style.visual.color = cx.theme().text(if *active {
                TextToken::Primary
            } else {
                TextToken::Secondary
            });
            apply_style(cx, label_node, label_style);
            tabs.push((tab, *id));
        }
        let tab_new = icon_only_button(cx, tab_bar, Icon::Plus, "新建连接").root;

        let mut context_menu_local = MenuItem::build(cx, root, "", &["复制会话", "关闭会话"]);
        let mut context_menu_ssh = MenuItem::build(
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

        let placeholder = ImageData::new(1, 1, vec![0, 0, 0, 0]).expect("1×1 透明占位合法");
        let image = cx.create_child(
            root,
            NodeData::Image {
                data: placeholder,
                fit: ImageFit::Fill,
                quality: ImageQuality::Bilinear,
            },
        );
        let mut image_style = Style::default();
        image_style.layout.flex_grow = 1.0;
        apply_style(cx, image, image_style);

        let capture = cx.create_child(root, capture_data(ime));
        let mut capture_style = Style::default();
        capture_style.layout.position = PositionType::Absolute;
        capture_style.layout.inset = Edges::new(TERM_TAB_HEIGHT, 0.0, 0.0, 0.0);
        capture_style.visual.background = Color::TRANSPARENT;
        apply_style(cx, capture, capture_style);

        TerminalSurface {
            root,
            tabs,
            tab_new,
            context_menu_local,
            context_menu_ssh,
            context_target: None,
            image,
            capture,
            last_size: Size::new(0.0, 0.0),
            last_scale: -1.0,
            last_cols: 0,
            last_rows: 0,
        }
    }

    fn build_sftp_sidebar(&mut self, cx: &mut Ctx<'_>, parent: Element) {
        let col = cx.create_child(parent, NodeData::Div);
        let mut style = Style::default();
        style.layout.direction = weaveui::dom::FlexDirection::Column;
        style.layout.flex_grow = 1.0;
        style.layout.gap = Size::new(0.0, 6.0);
        apply_style(cx, col, style);

        weaveui::widget::Text::build(
            cx,
            col,
            "SFTP",
            FontSpec {
                size: 14.0,
                ..FontSpec::default()
            },
        );
        let path = TextField::build(cx, col, "远端路径");
        let row = Row::build(cx, col, 6.0);
        let up = Button::build(cx, row.root, "↑ 上级").root;
        let refresh = Button::build(cx, row.root, "刷新").root;
        let enter = Button::build(cx, row.root, "进入").root;
        let list = Scroll::build(cx, col, SIDEBAR_WIDTH - 16.0, 220.0);
        let local = TextField::build(cx, col, "本地文件");
        let actions = Row::build(cx, col, 6.0);
        let upload = Button::build(cx, actions.root, "上传").root;
        let download = Button::build(cx, actions.root, "下载").root;
        let close = Button::build(cx, actions.root, "关闭").root;
        let notice = weaveui::widget::Text::build(
            cx,
            col,
            "",
            FontSpec {
                size: 12.0,
                ..FontSpec::default()
            },
        )
        .root;

        self.sftp = Some(SftpUi {
            path,
            local,
            list: list.root,
            up,
            refresh,
            enter,
            upload,
            download,
            close,
            notice,
            rows: Vec::new(),
            hovered: None,
            last_signature: String::new(),
        });
        self.refresh_sftp_rows(cx);
    }

    /// SFTP 目录项按共享状态的变化增量重建行。
    fn refresh_sftp_rows(&mut self, cx: &mut Ctx<'_>) {
        let Some(scroll) = self.sftp.as_ref().map(|sftp| sftp.list) else {
            return;
        };
        let state = self.shared.lock().expect("shared lock").sftp.clone();
        let signature = format!(
            "{}|{}|{:?}|{}",
            state.path,
            state.entries.len(),
            state.selected,
            state.notice
        );
        let sftp = self.sftp.as_mut().expect("侧边栏存在");
        if signature == sftp.last_signature {
            return;
        }
        sftp.last_signature = signature;
        for row in sftp.rows.drain(..) {
            cx.remove(row);
        }
        cx.set_text(sftp.path.root, state.path.clone());
        cx.set_text(sftp.local.root, state.local_path.clone());
        cx.set_text(sftp.notice, state.notice.clone());
        for (index, entry) in state.entries.iter().enumerate().take(100) {
            let row = cx.create_child(scroll, NodeData::Div);
            let mut style = Style::default();
            style.layout.direction = weaveui::dom::FlexDirection::Row;
            style.layout.align_items = weaveui::dom::AlignItems::Center;
            style.layout.height = Length::px(22.0);
            style.layout.padding = Edges::new(0.0, 6.0, 0.0, 6.0);
            style.visual.cursor = weaveui::dom::Cursor::Pointer;
            if state.selected == Some(index) {
                style.visual.background = cx.theme().brand(Shade::Base);
                style.visual.color = Color::WHITE;
            }
            apply_style(cx, row, style);
            let text = if index == 0 {
                "..".to_owned()
            } else {
                let suffix = if entry.is_dir {
                    "/".to_owned()
                } else {
                    format!("  {}", entry.size)
                };
                format!("{}{}", entry.name, suffix)
            };
            let label = weaveui::widget::Text::build(
                cx,
                row,
                text,
                FontSpec {
                    size: 12.0,
                    ..FontSpec::default()
                },
            );
            let mut label_style = Style::default();
            label_style.visual.inherit_color = true;
            label_style.visual.pointer_events = PointerEvents::None;
            apply_style(cx, label.root, label_style);
            sftp.rows.push(row);
        }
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
        apply_style(cx, handle.root, panel_style(cx, true));
        let tabs = Tabs::build(
            cx,
            handle.root,
            &["本地终端", "SSH"],
            self.tab,
            TabsTheme::Normal,
        );
        cx.edit_layout(tabs.root, |layout| layout.width = Length::px(488.0));

        let body = cx.create_child(handle.root, NodeData::Div);
        let mut body_style = Style::default();
        body_style.layout.direction = weaveui::dom::FlexDirection::Column;
        body_style.layout.width = Length::px(488.0);
        body_style.layout.padding = Edges::new(12.0, 0.0, 4.0, 0.0);
        body_style.layout.gap = Size::new(0.0, 10.0);
        apply_style(cx, body, body_style);

        let actions = Row::build(cx, handle.root, 8.0).with_justify(cx, JustifyContent::End);
        cx.edit_layout(actions.root, |layout| layout.width = Length::px(488.0));
        let cancel = Button::build(cx, actions.root, "取消");
        let save = Button::build(cx, actions.root, "保存连接");
        let connect = Button::build(cx, actions.root, "连接");
        self.dialog = Some(DialogUi {
            handle,
            tabs,
            body,
            body_children: Vec::new(),
            fields: None,
            shell: None,
            cancel,
            save,
            connect,
        });
        self.rebuild_dialog_body(cx);
    }

    fn rebuild_dialog_body(&mut self, cx: &mut Ctx<'_>) {
        let body = self.dialog.as_ref().expect("对话框存在").body;
        for child in self
            .dialog
            .as_mut()
            .expect("对话框存在")
            .body_children
            .drain(..)
        {
            cx.remove(child);
        }
        let dialog = self.dialog.as_mut().expect("对话框存在");
        dialog.fields = None;
        dialog.shell = None;
        let (name_row, name) = field_row(cx, body, "名称", &self.session_name, false);
        dialog.body_children.push(name_row);
        if self.tab == 0 {
            let names: Vec<&str> = SHELLS.iter().map(|(name, _)| *name).collect();
            let mut menu =
                MenuItem::build(cx, body, SHELLS[self.shell.min(SHELLS.len() - 1)].0, &names);
            let mut trigger = Style::default();
            trigger.layout.width = Length::px(300.0);
            trigger.layout.height = Length::px(32.0);
            trigger.layout.padding = Edges::new(0.0, 10.0, 0.0, 10.0);
            trigger.layout.border = Edges::all(1.0);
            trigger.visual.border_color = cx.theme().border(BorderToken::Level2);
            trigger.visual.background = cx.theme().bg(BgToken::SpecialComponent);
            trigger.visual.corner_radius = Corners::all(3.0);
            trigger.visual.color = cx.theme().text(TextToken::Primary);
            let hover = cx.theme().bg(BgToken::ContainerHover);
            menu.set_trigger_style(cx, trigger, Some(hover));
            dialog.body_children.push(menu.root);
            dialog.shell = Some(menu);
            dialog.fields = Some(DialogFields {
                name,
                host: Element::default(),
                port: Element::default(),
                user: Element::default(),
                password: Element::default(),
                identity: Element::default(),
            });
        } else {
            let (host_row, host) = field_row(cx, body, "主机", &self.host, false);
            let (port_row, port) = field_row(cx, body, "端口", &self.port, false);
            let (user_row, user) = field_row(cx, body, "用户", &self.user, false);
            let (password_row, password) = field_row(cx, body, "密码", &self.password, true);
            let (identity_row, identity) = field_row(cx, body, "密钥", &self.identity, false);
            dialog
                .body_children
                .extend([host_row, port_row, user_row, password_row, identity_row]);
            dialog.fields = Some(DialogFields {
                name,
                host,
                port,
                user,
                password,
                identity,
            });
        }
        let shared = self.shared.lock().expect("shared lock");
        if shared.screen == Screen::Failed && !shared.label.is_empty() {
            let reason = weaveui::widget::Text::build(
                cx,
                body,
                shared.label.clone(),
                FontSpec {
                    size: 12.0,
                    ..FontSpec::default()
                },
            );
            let mut reason_style = Style::default();
            reason_style.layout.width = Length::px(360.0);
            reason_style.visual.color = Color::rgb(0xd5, 0x49, 0x49);
            reason_style.visual.text_align = TextAlign::Center;
            apply_style(cx, reason.root, reason_style);
            self.dialog
                .as_mut()
                .expect("对话框存在")
                .body_children
                .push(reason.root);
        }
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
        let Some(index) = sftp.rows.iter().position(|row| *row == node) else {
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

fn toolbar_separator(cx: &mut Ctx<'_>, parent: Element) -> Element {
    let separator = cx.create_child(parent, NodeData::Div);
    let mut style = Style::default();
    style.layout.width = Length::px(1.0);
    style.layout.height = Length::px(18.0);
    style.layout.margin = Edges::new(4.0, 0.0, 4.0, 0.0);
    style.visual.background = cx.theme().border(BorderToken::Level2);
    apply_style(cx, separator, style);
    separator
}

fn icon_only_button(cx: &mut Ctx<'_>, parent: Element, icon: Icon, tooltip: &str) -> Button {
    let mut button = Button::build(cx, parent, "");
    button.set_variant(cx, ButtonVariant::Icon);
    let glyph = cx.create_child(button.root, NodeData::Icon { icon, size: 16.0 });
    let mut glyph_style = Style::default();
    glyph_style.visual.inherit_color = true;
    glyph_style.visual.pointer_events = PointerEvents::None;
    apply_style(cx, glyph, glyph_style);
    cx.insert_before(button.root, glyph, Some(button.label));
    cx.set_tooltip(button.root, Some(Arc::from(tooltip)));
    button
}

impl Component for Root {
    fn build(&mut self, cx: &mut Ctx<'_>) -> Element {
        let mut root_style = Style::default();
        root_style.layout.direction = weaveui::dom::FlexDirection::Column;
        root_style.layout.width = Length::px(self.shared.lock().map(|s| s.width).unwrap_or(800.0));
        root_style.layout.height =
            Length::px(self.shared.lock().map(|s| s.height).unwrap_or(600.0));
        let root = cx.create(NodeData::Div);
        apply_style(cx, root, root_style);
        self.root = root;

        self.menu_bar = Some(MenuBar::build(cx, root, MENUBAR_HEIGHT, MENUS));
        self.toolbar = Some(self.build_toolbar(cx, root));

        self.body = cx.create_child(root, NodeData::Div);
        let mut body_style = Style::default();
        body_style.layout.direction = weaveui::dom::FlexDirection::Row;
        body_style.layout.flex_grow = 1.0;
        apply_style(cx, self.body, body_style);

        self.command_ui = Some(self.build_command_bar(cx, root));

        let status_bar = cx.create_child(root, NodeData::Div);
        let mut status_style = Style::default();
        status_style.layout.height = Length::px(STATUS_HEIGHT);
        status_style.layout.padding = Edges::new(5.0, 8.0, 0.0, 8.0);
        status_style.visual.background = cx.theme().bg(BgToken::SecondaryContainer);
        apply_style(cx, status_bar, status_style);
        self.status = weaveui::widget::Text::build(
            cx,
            status_bar,
            "",
            FontSpec {
                size: 13.0,
                ..FontSpec::default()
            },
        )
        .root;
        let mut status_text_style = Style::default();
        status_text_style.visual.color = cx.theme().text(TextToken::Primary);
        apply_style(cx, self.status, status_text_style);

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
                        .saved_rows
                        .iter()
                        .find(|(node, _)| *node == event.target)
                        .map(|(_, index)| *index)
                });
                if let Some(index) = index {
                    self.connect_saved(index);
                    return EventFlow::Handled;
                }
            }
        }
        if let Some(bar) = &mut self.menu_bar
            && bar.on_event(event, cx) == EventFlow::Handled
        {
            return EventFlow::Handled;
        }
        if let Some(surface) = &mut self.terminal_surface
            && (surface.context_menu_local.on_event(event, cx) == EventFlow::Handled
                || surface.context_menu_ssh.on_event(event, cx) == EventFlow::Handled)
        {
            return EventFlow::Handled;
        }
        if let Some(sidebar) = &mut self.sidebar_ui
            && sidebar.tabs.on_event(event, cx) == EventFlow::Handled
        {
            return EventFlow::Handled;
        }
        if let Some(dialog) = &mut self.dialog
            && let Some(shell) = &mut dialog.shell
        {
            let flow = shell.on_event(event, cx);
            if flow == EventFlow::Handled {
                return flow;
            }
        }
        if let UiEventKind::PointerEnter { .. } | UiEventKind::PointerLeave { .. } = &event.kind
            && let Some(sftp) = &mut self.sftp
        {
            let next = if matches!(event.kind, UiEventKind::PointerEnter { .. }) {
                sftp.rows.iter().copied().find(|row| *row == event.target)
            } else {
                None
            };
            if next != sftp.hovered {
                sftp.hovered = next;
                for row in &sftp.rows {
                    let mut style = Style::default();
                    style.layout.direction = weaveui::dom::FlexDirection::Row;
                    style.layout.align_items = weaveui::dom::AlignItems::Center;
                    style.layout.height = Length::px(22.0);
                    style.layout.padding = Edges::new(0.0, 6.0, 0.0, 6.0);
                    style.visual.cursor = weaveui::dom::Cursor::Pointer;
                    if sftp.hovered == Some(*row) {
                        style.visual.background = cx.theme().bg(BgToken::ContainerHover);
                    }
                    apply_style(cx, *row, style);
                }
                return EventFlow::Handled;
            }
        }
        EventFlow::Pass
    }

    fn sync(&mut self, cx: &mut Ctx<'_>) {
        if let Some(bar) = &mut self.menu_bar {
            bar.sync(cx);
        }
        if let Some(sidebar) = &mut self.sidebar_ui {
            sidebar.tabs.sync(cx);
        }
        if let Some(surface) = &mut self.terminal_surface {
            surface.context_menu_local.sync(cx);
            surface.context_menu_ssh.sync(cx);
        }
        if let Some(dialog) = &mut self.dialog {
            dialog.tabs.sync(cx);
            if let Some(shell) = &mut dialog.shell {
                shell.sync(cx);
            }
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
        if let RawCommand::Timer { tag, .. } = command
            && *tag == TIMER_BLINK
        {
            let in_session = self
                .shared
                .lock()
                .map(|shared| shared.screen == Screen::Session)
                .unwrap_or(false);
            if in_session {
                self.cursor_visible = !self.cursor_visible;
                if let Some(terminal) = self.active_terminal()
                    && let Ok(mut terminal) = terminal.lock()
                {
                    terminal.set_cursor_visible(self.cursor_visible);
                }
                if let Ok(mut shared) = self.shared.lock() {
                    shared.term_dirty = true;
                }
                cx.wake_in(BLINK_SECONDS, TIMER_BLINK);
            }
            return true;
        }

        // 右键菜单由终端标签触发：先让菜单自己认领。
        let mut menu_action = None;
        let mut menu_target = None;
        let mut menu_ssh = false;
        if let Some(surface) = self.terminal_surface.as_mut() {
            if surface.context_menu_ssh.is_open() {
                menu_ssh = true;
                menu_target = surface.context_target;
                menu_action = Some(surface.context_menu_ssh.on_command(command, cx));
            } else if surface.context_menu_local.is_open() {
                menu_target = surface.context_target;
                menu_action = Some(surface.context_menu_local.on_command(command, cx));
            }
        }
        if let Some(action) = menu_action
            && !matches!(action, MenuItemAction::Ignored)
        {
            if let MenuItemAction::Selected(index) = action
                && let Some(id) = menu_target
            {
                match (menu_ssh, index) {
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
            let toolbar = self.toolbar.as_ref().map(|bar| {
                (
                    bar.new_conn.root,
                    bar.disconnect.root,
                    bar.clear.root,
                    bar.sidebar.root,
                    bar.sftp.root,
                )
            });
            if let Some((new_conn, disconnect, clear, sidebar, sftp)) = toolbar {
                if *key == new_conn {
                    self.set_dialog(true);
                    return true;
                }
                if *key == disconnect {
                    if let Some(id) = self.active_id() {
                        let _ = self.actions.send(UiAction::Disconnect(id));
                    }
                    return true;
                }
                if *key == clear {
                    if let Some(id) = self.active_id() {
                        let _ = self.actions.send(UiAction::Clear(id));
                    }
                    return true;
                }
                if *key == sidebar {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sidebar_open = !shared.sidebar_open;
                    }
                    return true;
                }
                if *key == sftp {
                    self.toggle_sftp();
                    return true;
                }
            }

            let tab_hit = self
                .sidebar_ui
                .as_ref()
                .and_then(|sidebar| sidebar.tabs.index_of(*key));
            if let Some(index) = tab_hit {
                if let Some(sidebar) = self.sidebar_ui.as_mut() {
                    sidebar.tabs.select(cx, index);
                }
                if let Ok(mut shared) = self.shared.lock() {
                    shared.sidebar_tab = index;
                }
                return true;
            }
            let new_session = self.sidebar_ui.as_ref().map(|sidebar| sidebar.new_session);
            if new_session == Some(*key) {
                self.set_dialog(true);
                return true;
            }

            let command_ids = self
                .command_ui
                .as_ref()
                .map(|bar| (bar.field.root, bar.send, bar.macros.clone()));
            if let Some((_, send, macros)) = command_ids {
                if *key == send {
                    let text = self.command.clone();
                    self.send_text(&text, true);
                    self.command.clear();
                    if let Some(bar) = self.command_ui.as_ref() {
                        cx.set_text(bar.field.root, "");
                    }
                    return true;
                }
                if let Some(index) = macros.iter().position(|node| *node == *key) {
                    let macro_text = ["clear", "date", "help"][index.min(2)];
                    self.send_text(macro_text, true);
                    return true;
                }
            }
        }

        if let RawCommand::Click { key: Some(key), .. } = command
            && self
                .terminal_surface
                .as_ref()
                .is_some_and(|surface| surface.tab_new == *key)
        {
            self.set_dialog(true);
            return true;
        }

        let dialog_buttons = self
            .dialog
            .as_ref()
            .map(|dialog| (dialog.cancel.root, dialog.save.root, dialog.connect.root));
        if let (Some((cancel, save, connect)), RawCommand::Click { key: Some(key), .. }) =
            (dialog_buttons, command)
        {
            if *key == cancel {
                self.close_dialog(cx);
                return true;
            }
            if *key == save {
                self.save_current_session();
                return true;
            }
            if *key == connect {
                self.connect();
                return true;
            }
        }

        // 菜单栏：开合互斥与语义认领都由 MenuBar 统一处理。
        if let Some(bar) = &mut self.menu_bar {
            match bar.on_command(command, cx) {
                MenuBarAction::Selected { menu, item } => {
                    self.on_menu(menu, item);
                    return true;
                }
                MenuBarAction::Handled => return true,
                MenuBarAction::Ignored => {}
            }
        }
        if let Some(dialog) = &mut self.dialog {
            match dialog.command(command, cx) {
                MenuItemAction::Selected(index) => {
                    self.shell = index;
                    if let Some(shell) = &mut dialog.shell {
                        shell.set_label(cx, SHELLS[index].0);
                    }
                    return true;
                }
                MenuItemAction::Ignored => {}
                _ => return true,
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

        if let RawCommand::TextChanged { key, value, .. } = command {
            let text = value.to_string();
            let dialog_fields = self.dialog.as_ref().and_then(|dialog| dialog.fields);
            let sftp_refs = self
                .sftp
                .as_ref()
                .map(|sftp| (sftp.path.root, sftp.local.root));
            let command_field = self.command_ui.as_ref().map(|bar| bar.field.root);
            if dialog_fields.is_some_and(|fields| fields.name == *key) {
                self.session_name = text;
                return true;
            }
            if command_field == Some(*key) {
                self.command = text;
                return true;
            }
            let matched = match (dialog_fields, sftp_refs) {
                (Some(fields), _) if *key == fields.host => {
                    self.host = text;
                    true
                }
                (Some(fields), _) if *key == fields.port => {
                    self.port = text;
                    true
                }
                (Some(fields), _) if *key == fields.user => {
                    self.user = text;
                    true
                }
                (Some(fields), _) if *key == fields.password => {
                    self.password = text;
                    true
                }
                (Some(fields), _) if *key == fields.identity => {
                    self.identity = text;
                    true
                }
                (_, Some((path, _))) if *key == path => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.path = text;
                    }
                    true
                }
                (_, Some((_, local))) if *key == local => {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.local_path = text;
                    }
                    true
                }
                _ => false,
            };
            return matched;
        }

        if self.handle_key(command) {
            return true;
        }
        if let RawCommand::Wheel { delta, .. } = command {
            if let Some(id) = self.active_id() {
                let _ = self.actions.send(UiAction::Scroll {
                    session: id,
                    delta: *delta,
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

        if let Some(dialog) = &mut self.dialog {
            if let Some(index) = dialog.tabs.index_of(*key) {
                self.tab = index;
                dialog.tabs.select(cx, index);
                self.rebuild_dialog_body(cx);
                return true;
            }
            if *key == dialog.cancel.root {
                self.close_dialog(cx);
                return true;
            }
            if *key == dialog.connect.root {
                self.connect();
                return true;
            }
        }

        // SFTP 侧边栏按钮：按句柄认领，动作送回后台任务。
        let Some(sftp) = self.sftp.as_ref() else {
            return false;
        };
        let path = self
            .shared
            .lock()
            .map(|shared| shared.sftp.path.clone())
            .unwrap_or_default();
        let action = if *key == sftp.up {
            Some(sftp::SftpAction::List(sftp::parent_path(&path)))
        } else if *key == sftp.refresh || *key == sftp.enter {
            Some(sftp::SftpAction::List(path))
        } else if *key == sftp.upload {
            let local = self
                .shared
                .lock()
                .map(|shared| shared.sftp.local_path.clone())
                .unwrap_or_default();
            if local.is_empty() {
                None
            } else {
                let name = std::path::Path::new(&local)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "upload".to_owned());
                Some(sftp::SftpAction::Upload {
                    local,
                    remote: sftp::join_remote(&path, &name),
                })
            }
        } else if *key == sftp.download {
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
            Some(sftp::SftpAction::Download { remote, local })
        } else if *key == sftp.close {
            if let Ok(mut shared) = self.shared.lock() {
                shared.sftp.open = false;
                shared.sftp.notice.clear();
            }
            let _ = self.actions.send(UiAction::SftpClose);
            return true;
        } else {
            None
        };
        if let Some(action) = action {
            let _ = self.actions.send(UiAction::SftpAction(action));
            return true;
        }
        false
    }

    fn tick(&mut self, _dt: f64, cx: &mut Ctx<'_>) {
        let (
            screen,
            sftp_open,
            sidebar_open,
            sidebar_tab,
            saved_rev,
            sessions_rev,
            ime,
            width,
            height,
            status,
            label,
            dialog_open,
            scale,
            mut dirty,
            session_count,
        ) = {
            let mut shared = self.shared.lock().expect("shared lock");
            (
                shared.screen,
                shared.sftp.open,
                shared.sidebar_open,
                shared.sidebar_tab,
                shared.saved_rev,
                shared.sessions_rev,
                shared.ime,
                shared.width.max(1.0),
                shared.height.max(1.0),
                shared.status.clone(),
                shared.label.clone(),
                shared.dialog_open,
                shared.scale.max(0.01),
                std::mem::take(&mut shared.term_dirty),
                shared.sessions.len(),
            )
        };
        if screen != self.last_screen
            || sftp_open != self.last_sftp_open
            || sidebar_open != self.last_sidebar_open
            || sidebar_tab != self.last_sidebar_tab
            || saved_rev != self.last_saved_rev
            || sessions_rev != self.last_sessions_rev
            || width != self.last_width
            || height != self.last_height
        {
            self.rebuild_body(cx);
            dirty = true;
        }
        if status != self.last_status {
            self.last_status = status.clone();
            cx.set_text(self.status, status);
        }
        if let Some(toolbar) = &mut self.toolbar {
            toolbar.sidebar.set_active(cx, sidebar_open);
            toolbar.sftp.set_active(cx, sftp_open);
            let connected = screen == Screen::Session;
            toolbar.disconnect.set_disabled(cx, !connected);
            toolbar.clear.set_disabled(cx, !connected);
        }
        self.last_tab_label = label.clone();
        if ime != self.last_ime {
            self.last_ime = ime;
            if let Some(surface) = self.terminal_surface.as_ref() {
                cx.set_data(surface.capture, capture_data(ime));
            }
        }
        if dialog_open && self.dialog.is_none() {
            self.open_dialog(cx);
        } else if !dialog_open && self.dialog.is_some() {
            self.close_dialog(cx);
        }
        if self.sftp.is_some() {
            self.refresh_sftp_rows(cx);
        }

        if screen != Screen::Session {
            return;
        }
        let Some(terminal) = self.active_terminal() else {
            return;
        };
        let Some(surface) = self.terminal_surface.as_mut() else {
            return;
        };
        let size = cx
            .bounds(surface.image)
            .map(|rect| Size::new(rect.width(), rect.height()))
            .unwrap_or_else(|| Size::new(0.0, 0.0));
        if size.width < 1.0 || size.height < 1.0 {
            // `tick` 先于布局：首帧 / 刚重建时还没有可用矩形，补一帧再画。
            cx.wake_in(0.0, TIMER_RELAYOUT);
            return;
        }
        let size_changed = size != surface.last_size || scale != surface.last_scale;
        if !dirty && !size_changed {
            return;
        }
        let px_width = (size.width * scale).round().max(1.0) as u32;
        let px_height = (size.height * scale).round().max(1.0) as u32;
        let (cols, rows) = terminal
            .lock()
            .map(|terminal| {
                let cell = terminal.cell_width().max(1.0);
                let cols = ((size.width.max(1.0) - 8.0) / cell)
                    .floor()
                    .clamp(20.0, 400.0) as usize;
                let rows = (size.height / term::CELL_HEIGHT).floor().clamp(6.0, 200.0) as usize;
                (cols, rows)
            })
            .unwrap_or((80, 24));

        if cols != surface.last_cols || rows != surface.last_rows {
            if let Ok(mut terminal) = terminal.lock() {
                terminal.resize(cols, rows);
            }
            surface.last_cols = cols;
            surface.last_rows = rows;
            if let Ok(shared) = self.shared.lock()
                && let Some(session) = shared.active_session()
                && let Ok(slot) = session.input.lock()
                && let Some(sender) = slot.as_ref()
            {
                let _ = sender.send(crate::app::UiEvent::Resize {
                    cols: cols as u32,
                    rows: rows as u32,
                    px_width,
                    px_height,
                });
            }
        }

        let trace = std::env::var_os("LIETERM_TRACE").is_some();
        let started = Instant::now();
        if let Ok(mut terminal) = terminal.lock() {
            terminal.render(px_width, px_height, scale, 0.0, 0.0);
            if trace {
                let (history, image_bytes) = terminal.memory_stats();
                eprintln!(
                    "[lieterm] sessions={} history={} image_kb={} image={}x{} received={} screen_lines={} cols={} rows={} render={:.2}ms",
                    session_count,
                    history,
                    image_bytes / 1024,
                    px_width,
                    px_height,
                    terminal.received(),
                    terminal.screen_lines(),
                    cols,
                    rows,
                    started.elapsed().as_secs_f64() * 1000.0,
                );
            }
            if let Some(image) = terminal.image() {
                cx.set_data(
                    surface.image,
                    NodeData::Image {
                        data: image,
                        fit: ImageFit::Fill,
                        quality: ImageQuality::Bilinear,
                    },
                );
            }
        }
        surface.last_size = size;
        surface.last_scale = scale;
    }
}

impl DialogUi {
    fn command(&mut self, command: &RawCommand, cx: &mut Ctx<'_>) -> MenuItemAction {
        match self.shell.as_mut() {
            Some(shell) => shell.on_command(command, cx),
            None => MenuItemAction::Ignored,
        }
    }
}

fn panel_style(cx: &Ctx<'_>, modal: bool) -> Style {
    let mut style = Style::default();
    style.layout.direction = weaveui::dom::FlexDirection::Column;
    style.layout.align_items = AlignItems::Start;
    style.layout.width = Length::px(520.0);
    style.layout.padding = Edges::all(16.0);
    style.layout.gap = Size::new(0.0, 12.0);
    style.visual.background = theme_bg(cx);
    if modal {
        style.visual.border_color = cx.theme().border(BorderToken::Level1);
        style.layout.border = Edges::all(1.0);
        style.visual.corner_radius = Corners::all(6.0);
    }
    style
}

fn field_row(
    cx: &mut Ctx<'_>,
    parent: Element,
    label: &str,
    value: &str,
    secure: bool,
) -> (Element, Element) {
    let row = Row::build(cx, parent, 8.0);
    let label_node = weaveui::widget::Text::build(cx, row.root, label, FontSpec::default()).root;
    let mut label_style = Style::default();
    label_style.layout.width = Length::px(64.0);
    label_style.visual.text_align = TextAlign::Center;
    apply_style(cx, label_node, label_style);
    // 用控件构造而不是裸 NodeData::TextInput：控件带高度/内边距/边框/焦点环，
    // 裸节点只设宽度时高度是 Auto，画面上等于没有输入框。
    let mut field = TextField::build(cx, row.root, "");
    field.set_value(cx, value);
    field.set_secure(cx, secure);
    field.set_width(cx, 380.0);
    (row.root, field.root)
}

fn theme_bg(cx: &Ctx<'_>) -> Color {
    cx.theme().bg(BgToken::Container)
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
