//! 终端 UI 的 retained 实现：`Root` 持有各区域句柄直接写 DOM，`tick` 从 `Shared` 取变化时同步。
//!
//! 拆分约定：本文件只留外壳（菜单栏 / 状态栏 / body 重建）与事件路由；
//! 对话框、侧栏会话树、SFTP 面板、终端画面各自在子模块里拥有数据与处理逻辑。

mod dialog;
mod sftp_panel;
mod sidebar;
mod terminal_surface;

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::Instant;

use weaveui::dom::{
    Element, EventFlow, FontSpec, PointerButton, RawCommand, UiEvent, UiEventKind, WidgetId,
};
use weaveui::markup::{Built, CustomWidget};
use weaveui::widget::{
    Component, Ctx, MenuBar, MenuBarAction, MenuItemAction, Shade, TextToken, TreeAction,
};

use crate::app::{Screen, SessionId, Shared, UiAction};
use crate::keys;
use dialog::{DialogForm, DialogUi};
use sftp_panel::SftpUi;
use sidebar::{SidebarUi, show_sidebar_page};
use terminal_surface::TerminalSurface;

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

    fn get(&self, key: &str) -> Option<u64> {
        self.map.get(key).copied()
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

/// 保留式终端界面：外壳 + 四个可重建区域（对话框 / 侧栏 / 终端画面 / 空态提示）。
pub struct Root {
    pub shared: Arc<Mutex<Shared>>,
    actions: std_mpsc::Sender<UiAction>,

    /// 连接对话框的表单状态（新建连接与保存会话共用）。
    form: DialogForm,
    /// 侧栏「新建文件夹」输入框的当前文本。
    folder_name: String,
    /// 命令行输入框的当前文本。
    command: String,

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

    last_screen: Screen,
    last_sidebar_open: bool,
    last_sidebar_tab: usize,
    last_saved_rev: u64,
    last_sessions_rev: u64,
    last_status: String,
    last_tab_label: String,
    last_width: f64,
    last_height: f64,
    last_click: Option<(Element, Instant)>,
    /// 侧栏会话树里展开着的文件夹名：body 重建后按名字恢复。
    expanded_folders: Vec<String>,
    /// 最近一次同步到 SFTP 树的版本号（后台事件递增）。
    last_sftp_rev: u64,
}

impl Root {
    pub fn new(shared: Arc<Mutex<Shared>>, actions: std_mpsc::Sender<UiAction>) -> Self {
        crate::terminal_view::register(Arc::clone(&shared));
        register_menu_bar();
        Self {
            shared,
            actions,
            form: DialogForm::new(),
            folder_name: String::new(),
            command: String::new(),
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
            last_screen: Screen::Idle,
            last_sidebar_open: false,
            last_sidebar_tab: 0,
            last_saved_rev: 0,
            last_sessions_rev: 0,
            last_status: String::new(),
            last_tab_label: String::new(),
            last_width: 0.0,
            last_height: 0.0,
            last_click: None,
            expanded_folders: Vec::new(),
            last_sftp_rev: 0,
        }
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

    fn set_label(&self, text: impl Into<String>) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.label = text.into();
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

    /// 执行 XML 声明的动作：先分给各区域的子模块，剩下的才是外壳自己的。
    fn dispatch_action(
        &mut self,
        name: &str,
        index: Option<usize>,
        value: Option<&str>,
        cx: &mut Ctx<'_>,
    ) -> bool {
        if self.dialog_action(name, index, value, cx) {
            return true;
        }
        if self.sftp_action(name) {
            return true;
        }
        match name {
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
            "EditFolderName" => {
                self.folder_name = value.unwrap_or_default().to_owned();
            }
            "NewFolder" => self.create_folder(cx),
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
            "SwitchSidebarTab" => {
                if let Some(index) = index
                    && let Ok(mut shared) = self.shared.lock()
                {
                    shared.sidebar_tab = index;
                }
            }
            _ => return false,
        }
        true
    }

    /// 重建工作区（左侧栏 + 终端 / 空态提示）。
    fn rebuild_body(&mut self, cx: &mut Ctx<'_>) {
        for child in self.body_children.drain(..) {
            cx.remove(child);
        }
        self.terminal_surface = None;
        self.sftp = None;
        self.sidebar_ui = None;
        let (screen, sidebar_open, sidebar_tab, width, height) = {
            let shared = self.shared.lock().expect("shared lock");
            (
                shared.screen,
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
                .map(|shared| shared.label.is_empty())
                .unwrap_or(true)
            {
                "文件 > 新建连接".to_owned()
            } else {
                self.shared
                    .lock()
                    .map(|shared| shared.label.clone())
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
        self.last_sidebar_open = sidebar_open;
        self.last_sidebar_tab = sidebar_tab;
        self.last_width = width;
        self.last_height = height;
    }

    /// 终端按键：有活动会话就按原样编码送出，没会话不拦。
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
            && (self.session_pointer_down(event.target, cx)
                || self.sftp_pointer_down(event.target, cx))
        {
            return EventFlow::Handled;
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
            && self.open_tab_context_menu(*key, *x, *y, cx)
        {
            return true;
        }

        if let Some((name, index, value)) = self.action_of(command) {
            return self.dispatch_action(&name, index, value.as_deref(), cx);
        }

        if let RawCommand::Click { key: Some(key), .. } = command
            && self.tab_click(*key)
        {
            return true;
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

        false
    }

    fn on_child_action(
        &mut self,
        from: WidgetId,
        action: &mut dyn std::any::Any,
        cx: &mut Ctx<'_>,
    ) -> bool {
        if let Some(MenuBarAction::Selected { menu, item }) = action.downcast_ref::<MenuBarAction>()
        {
            self.on_menu(*menu, *item);
            return true;
        }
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
            || sidebar_open != self.last_sidebar_open
            || sessions_rev != self.last_sessions_rev
            || width != self.last_width
            || height != self.last_height
        {
            self.rebuild_body(cx);
        } else if sidebar_tab != self.last_sidebar_tab {
            // 侧栏两页只切 display：重建 body 会重挂终端并造成闪烁。
            self.last_sidebar_tab = sidebar_tab;
            if let Some(sidebar) = self.sidebar_ui.as_mut() {
                show_sidebar_page(cx, &mut sidebar.view, sidebar_tab);
            }
        }
        if saved_rev != self.last_saved_rev {
            self.last_saved_rev = saved_rev;
            if sidebar_open {
                self.refresh_saved_tree();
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
        }
        if dialog_open && self.dialog.is_none() {
            self.open_dialog(cx);
        } else if !dialog_open && self.dialog.is_some() {
            self.close_dialog(cx);
        }
        if self.sftp.is_some() {
            let (rev, notice) = {
                let shared = self.shared.lock().expect("shared lock");
                (shared.sftp.rev, shared.sftp.notice.clone())
            };
            if rev != self.last_sftp_rev {
                self.last_sftp_rev = rev;
                self.refresh_sftp_tree();
            }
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
    }
}

impl Root {
    /// 会话树的实例 id（没建侧栏时为空）。
    fn session_tree_id(&self, cx: &Ctx<'_>) -> Option<WidgetId> {
        self.sidebar_ui.as_ref().map(|sidebar| sidebar.tree_id(cx))
    }

    /// SFTP 树的实例 id（没建 SFTP 面板时为空）。
    fn sftp_tree_id(&self, cx: &Ctx<'_>) -> Option<WidgetId> {
        self.sftp.as_ref().map(|sftp| sftp.tree_id(cx))
    }
}

/// 把 shell 命令解析成可执行文件路径；解析不到就原样返回交给系统查找。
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
