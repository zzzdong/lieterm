//! 终端 UI 的 retained 实现：`Root` 直接持句柄写 DOM，状态由 `tick` 从 `Shared` 取变化时同步。

use std::sync::{Arc, Mutex, mpsc as std_mpsc};

use tokio::sync::mpsc::unbounded_channel;
use zzzui::dom::{
    AlignItems, EventFlow, FontSpec, JustifyContent, Length, NodeData, NodeId, OverlaySpec,
    PointerEvents, RawCommand, Style, TextAlign, UiEvent, UiEventKind,
};
use zzzui::geom::{Color, Corners, Edges, Size};
use zzzui::widget::{
    BgToken, BorderToken, Button, Ctx, MenuBar, MenuBarAction, MenuItem, MenuItemAction,
    OverlayHandle, Row, Scroll, Shade, Tabs, TabsTheme, TextField, TextToken, Widget,
};

use crate::app::{SHELLS, Screen, Shared, UiAction};
use crate::{keys, sftp, term};

const MENUBAR_HEIGHT: f64 = 28.0;
const SIDEBAR_WIDTH: f64 = 280.0;
const STATUS_HEIGHT: f64 = term::STATUS_HEIGHT;
const MENUS: &[(&str, &[&str])] = &[
    ("文件", &["新建连接", "退出"]),
    ("会话", &["清屏", "断开", "SFTP 侧边栏"]),
    ("帮助", &["关于"]),
];

/// 连接对话框的句柄集合。
struct DialogUi {
    handle: OverlayHandle,
    tabs: Tabs,
    body: NodeId,
    body_children: Vec<NodeId>,
    fields: Option<DialogFields>,
    shell: Option<MenuItem>,
    cancel: Button,
    connect: Button,
}

#[derive(Clone, Copy)]
struct DialogFields {
    host: NodeId,
    port: NodeId,
    user: NodeId,
    password: NodeId,
    identity: NodeId,
}

/// SFTP 侧边栏的句柄集合。
struct SftpUi {
    path: TextField,
    local: TextField,
    list: NodeId,
    up: NodeId,
    refresh: NodeId,
    enter: NodeId,
    upload: NodeId,
    download: NodeId,
    close: NodeId,
    notice: NodeId,
    rows: Vec<NodeId>,
    hovered: Option<NodeId>,
    last_signature: String,
}

/// 保留式终端界面：菜单栏 / 终端捕获面 / 状态栏 / 对话框 / 侧边栏。
pub struct Root {
    pub shared: Arc<Mutex<Shared>>,
    actions: std_mpsc::Sender<UiAction>,

    host: String,
    port: String,
    user: String,
    password: String,
    identity: String,
    tab: usize,
    shell: usize,

    root: NodeId,
    body: NodeId,
    body_children: Vec<NodeId>,
    status: NodeId,
    hint: NodeId,
    terminal: Option<NodeId>,
    menu_bar: Option<MenuBar>,
    dialog: Option<DialogUi>,
    sftp: Option<SftpUi>,

    last_screen: Screen,
    last_sftp_open: bool,
    last_status: String,
    last_ime: bool,
    last_width: f64,
    last_height: f64,
}

impl Root {
    pub fn new(shared: Arc<Mutex<Shared>>, actions: std_mpsc::Sender<UiAction>) -> Self {
        Self {
            shared,
            actions,
            host: String::new(),
            port: "22".to_owned(),
            user: String::new(),
            password: String::new(),
            identity: String::new(),
            tab: 0,
            shell: 0,
            root: NodeId::default(),
            body: NodeId::default(),
            body_children: Vec::new(),
            status: NodeId::default(),
            hint: NodeId::default(),
            terminal: None,
            menu_bar: None,
            dialog: None,
            sftp: None,
            last_screen: Screen::Idle,
            last_sftp_open: false,
            last_status: String::new(),
            last_ime: false,
            last_width: 0.0,
            last_height: 0.0,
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

    fn set_dialog(&self, open: bool) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.dialog_open = open;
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
            let _ = self.actions.send(UiAction::ConnectLocal {
                shell: resolve_shell(command),
            });
        } else {
            let (input_tx, input_rx) = unbounded_channel();
            if let Ok(shared) = self.shared.lock()
                && let Ok(mut slot) = shared.input.lock()
            {
                *slot = Some(input_tx);
            }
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
            let _ = self.actions.send(UiAction::Connect {
                options,
                input: input_rx,
            });
        }
        if let Ok(mut shared) = self.shared.lock() {
            shared.screen = Screen::Connecting;
            shared.dialog_open = false;
            shared.label = "正在连接…".to_owned();
        }
    }

    fn on_menu(&mut self, menu: usize, item: usize) {
        match (menu, item) {
            (0, 0) => self.set_dialog(true),
            (0, 1) => {
                let _ = self.actions.send(UiAction::Quit);
            }
            (1, 0) => {
                let _ = self.actions.send(UiAction::Clear);
            }
            (1, 1) => {
                let _ = self.actions.send(UiAction::Disconnect);
            }
            (1, 2) => {
                let open = self
                    .shared
                    .lock()
                    .map(|shared| shared.sftp.open)
                    .unwrap_or(false);
                if open {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.open = false;
                        shared.sftp.notice.clear();
                    }
                    let _ = self.actions.send(UiAction::SftpClose);
                } else {
                    if let Ok(mut shared) = self.shared.lock() {
                        shared.sftp.open = true;
                        shared.sftp.notice = "正在连接 SFTP…".to_owned();
                    }
                    let _ = self.actions.send(UiAction::SftpOpen {
                        options: self.auth_options(),
                    });
                }
            }
            (2, 0) => self.set_label("lieterm 0.1 · zzzui 终端试作"),
            _ => {}
        }
    }

    /// 重建中间区域（会话时的终端 / 侧边栏，非会话时的提示）。
    fn rebuild_body(&mut self, cx: &mut Ctx<'_>) {
        for child in self.body_children.drain(..) {
            cx.remove(child);
        }
        self.terminal = None;
        self.sftp = None;
        let (screen, sftp_open, ime, width, height) = {
            let shared = self.shared.lock().expect("shared lock");
            (
                shared.screen,
                shared.sftp.open,
                shared.ime,
                shared.width.max(1.0),
                shared.height.max(1.0),
            )
        };
        let area = (height - MENUBAR_HEIGHT - STATUS_HEIGHT).max(1.0);
        if screen == Screen::Session {
            let capture_width = if sftp_open {
                (width - SIDEBAR_WIDTH).max(1.0)
            } else {
                width
            };
            if sftp_open {
                let row = Row::build(cx, self.body, 0.0);
                self.body_children.push(row.root);
                self.build_sftp_sidebar(cx, row.root, area);
                self.terminal = Some(self.build_terminal(cx, row.root, capture_width, area, ime));
            } else {
                self.terminal = Some(self.build_terminal(cx, self.body, width, area, ime));
            }
            if let Some(terminal) = self.terminal {
                self.body_children.push(terminal);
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
            self.hint = zzzui::widget::Text::build(cx, self.body, hint, FontSpec::default()).root;
            self.body_children.push(self.hint);
        }
        self.last_screen = screen;
        self.last_sftp_open = sftp_open;
        self.last_ime = ime;
        self.last_width = width;
        self.last_height = height;
    }

    fn build_terminal(
        &self,
        cx: &mut Ctx<'_>,
        parent: NodeId,
        width: f64,
        height: f64,
        ime: bool,
    ) -> NodeId {
        let node = cx.create_child(
            parent,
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
            },
        );
        let mut style = Style::default();
        style.layout.width = Length::px(width);
        style.layout.height = Length::px(height);
        style.visual.background = Color::TRANSPARENT;
        cx.set_style(node, style);
        node
    }

    fn build_sftp_sidebar(&mut self, cx: &mut Ctx<'_>, parent: NodeId, height: f64) {
        let col = cx.create_child(parent, NodeData::Div);
        let mut style = Style::default();
        style.layout.direction = zzzui::dom::FlexDirection::Column;
        style.layout.width = Length::px(SIDEBAR_WIDTH);
        style.layout.height = Length::px(height);
        style.layout.padding = Edges::all(8.0);
        style.layout.gap = Size::new(0.0, 6.0);
        style.visual.background = theme_bg(cx);
        cx.set_style(col, style);

        zzzui::widget::Text::build(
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
        let notice = zzzui::widget::Text::build(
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
            style.layout.direction = zzzui::dom::FlexDirection::Row;
            style.layout.align_items = zzzui::dom::AlignItems::Center;
            style.layout.height = Length::px(22.0);
            style.layout.padding = Edges::new(0.0, 6.0, 0.0, 6.0);
            style.visual.cursor = zzzui::dom::Cursor::Pointer;
            if state.selected == Some(index) {
                style.visual.background = cx.theme().brand(Shade::Base);
                style.visual.color = Color::WHITE;
            }
            cx.set_style(row, style);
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
            let label = zzzui::widget::Text::build(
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
            cx.set_style(label.root, label_style);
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
        cx.set_style(handle.root, panel_style(cx, true));
        let tabs = Tabs::build(
            cx,
            handle.root,
            &["本地终端", "SSH"],
            self.tab,
            TabsTheme::Normal,
        );
        let body = cx.create_child(handle.root, NodeData::Div);
        let mut body_style = Style::default();
        body_style.layout.direction = zzzui::dom::FlexDirection::Column;
        body_style.layout.align_items = AlignItems::Center;
        body_style.layout.gap = Size::new(0.0, 8.0);
        cx.set_style(body, body_style);
        let cancel = Button::build(cx, handle.root, "取消");
        let connect = Button::build(cx, handle.root, "连接");
        let actions = Row::build(cx, handle.root, 8.0).with_justify(cx, JustifyContent::Center);
        cx.append(actions.root, cancel.root);
        cx.append(actions.root, connect.root);
        self.dialog = Some(DialogUi {
            handle,
            tabs,
            body,
            body_children: Vec::new(),
            fields: None,
            shell: None,
            cancel,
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
                host,
                port,
                user,
                password,
                identity,
            });
        }
        let shared = self.shared.lock().expect("shared lock");
        if shared.screen == Screen::Failed && !shared.label.is_empty() {
            let reason = zzzui::widget::Text::build(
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
            cx.set_style(reason.root, reason_style);
            self.dialog
                .as_mut()
                .expect("对话框存在")
                .body_children
                .push(reason.root);
        }
    }

    fn close_dialog(&mut self, cx: &mut Ctx<'_>) {
        if let Some(dialog) = self.dialog.take() {
            cx.close_overlay(dialog.handle);
        }
    }

    fn sftp_click(&mut self, node: NodeId) -> bool {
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
        let (screen, input) = {
            let shared = self.shared.lock().expect("shared lock");
            (shared.screen, Arc::clone(&shared.input))
        };
        if screen != Screen::Session {
            return false;
        }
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

impl Widget for Root {
    fn build(&mut self, cx: &mut Ctx<'_>) -> NodeId {
        let mut root_style = Style::default();
        root_style.layout.direction = zzzui::dom::FlexDirection::Column;
        root_style.layout.width = Length::px(self.shared.lock().map(|s| s.width).unwrap_or(800.0));
        root_style.layout.height =
            Length::px(self.shared.lock().map(|s| s.height).unwrap_or(600.0));
        let root = cx.create(NodeData::Div);
        cx.set_style(root, root_style);
        self.root = root;

        self.menu_bar = Some(MenuBar::build(cx, root, MENUBAR_HEIGHT, MENUS));

        self.body = cx.create_child(root, NodeData::Div);
        let mut body_style = Style::default();
        body_style.layout.direction = zzzui::dom::FlexDirection::Row;
        body_style.layout.flex_grow = 1.0;
        cx.set_style(self.body, body_style);

        let status_bar = cx.create_child(root, NodeData::Div);
        let mut status_style = Style::default();
        status_style.layout.height = Length::px(STATUS_HEIGHT);
        status_style.layout.padding = Edges::new(5.0, 8.0, 0.0, 8.0);
        status_style.visual.background = Color::rgb(0x28, 0x28, 0x28);
        cx.set_style(status_bar, status_style);
        self.status = zzzui::widget::Text::build(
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
        status_text_style.visual.color = Color::rgb(0xd0, 0xd0, 0xd0);
        cx.set_style(self.status, status_text_style);

        self.rebuild_body(cx);
        self.open_dialog(cx);
        root
    }

    fn on_event(&mut self, event: &UiEvent, cx: &mut Ctx<'_>) -> EventFlow {
        if let Some(bar) = &mut self.menu_bar
            && bar.on_event(event, cx) == EventFlow::Handled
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
                    style.layout.direction = zzzui::dom::FlexDirection::Row;
                    style.layout.align_items = zzzui::dom::AlignItems::Center;
                    style.layout.height = Length::px(22.0);
                    style.layout.padding = Edges::new(0.0, 6.0, 0.0, 6.0);
                    style.visual.cursor = zzzui::dom::Cursor::Pointer;
                    if sftp.hovered == Some(*row) {
                        style.visual.background = cx.theme().bg(BgToken::ContainerHover);
                    }
                    cx.set_style(*row, style);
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
        if let Some(dialog) = &mut self.dialog {
            dialog.tabs.sync(cx);
            if let Some(shell) = &mut dialog.shell {
                shell.sync(cx);
            }
        }
    }

    fn on_command(&mut self, command: &RawCommand, cx: &mut Ctx<'_>) -> bool {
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
            match dialog.on_command(command, cx) {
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
            let _ = self.actions.send(UiAction::Scroll(*delta));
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
        let (screen, sftp_open, ime, width, height, status, dialog_open) = {
            let shared = self.shared.lock().expect("shared lock");
            (
                shared.screen,
                shared.sftp.open,
                shared.ime,
                shared.width.max(1.0),
                shared.height.max(1.0),
                shared.status.clone(),
                shared.dialog_open,
            )
        };
        if screen != self.last_screen
            || sftp_open != self.last_sftp_open
            || width != self.last_width
            || height != self.last_height
        {
            self.rebuild_body(cx);
        }
        if status != self.last_status {
            self.last_status = status.clone();
            cx.set_text(self.status, status);
        }
        if ime != self.last_ime
            && let Some(terminal) = self.terminal
        {
            self.last_ime = ime;
            let Some(mut data) = cx.node(terminal).map(|node| node.data().clone()) else {
                return;
            };
            if let NodeData::TextInput { ime: slot, .. } = &mut data {
                *slot = ime;
            }
            cx.set_data(terminal, data);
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

impl DialogUi {
    fn on_command(&mut self, command: &RawCommand, cx: &mut Ctx<'_>) -> MenuItemAction {
        match self.shell.as_mut() {
            Some(shell) => shell.on_command(command, cx),
            None => MenuItemAction::Ignored,
        }
    }
}

fn panel_style(cx: &Ctx<'_>, modal: bool) -> Style {
    let mut style = Style::default();
    style.layout.direction = zzzui::dom::FlexDirection::Column;
    style.layout.align_items = AlignItems::Center;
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
    parent: NodeId,
    label: &str,
    value: &str,
    secure: bool,
) -> (NodeId, NodeId) {
    let row = Row::build(cx, parent, 8.0).with_justify(cx, JustifyContent::Center);
    zzzui::widget::Text::build(cx, row.root, label, FontSpec::default());
    // 用控件构造而不是裸 NodeData::TextInput：控件带高度/内边距/边框/焦点环，
    // 裸节点只设宽度时高度是 Auto，画面上等于没有输入框。
    let mut field = TextField::build(cx, row.root, "");
    field.set_value(cx, value);
    field.set_secure(cx, secure);
    field.set_width(cx, 300.0);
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
