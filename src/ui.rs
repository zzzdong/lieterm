//! 终端 UI 的 retained 实现：`Root` 直接持句柄写 DOM，状态由 `tick` 从 `Shared` 取变化时同步。

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::Instant;

use weaveui::dom::{
    AlignItems, Element, EventFlow, FontSpec, Icon, Length, OverlaySpec, PointerButton,
    PointerEvents, RawCommand, Style, UiEvent, UiEventKind,
};
use weaveui::geom::{Color, Edges};
use weaveui::markup::{Built, CustomWidget};
use weaveui::widget::{
    BgToken, Component, Ctx, MenuBar, MenuBarAction, MenuItem, MenuItemAction, OverlayHandle, Row,
    Shade, TextToken, Tree, TreeAction, TreeNode,
};

use crate::app::{
    SHELLS, SavedSession, Screen, SessionId, SessionKind, SftpState, Shared, UiAction,
    save_saved_folders, save_saved_sessions,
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

/// 连接对话框里“不放进任何文件夹”的选项名。
const ROOT_FOLDER_LABEL: &str = "（根目录）";

/// 连接对话框：浮层句柄 + XML 物化结果。
struct DialogUi {
    handle: OverlayHandle,
    view: Built,
}

/// SFTP 侧边栏：远端树 + 已展开目录（懒加载）。
struct SftpUi {
    tree: Tree,
    ids: TreeIds,
    /// id → （远端完整路径, 是否目录），命中与选中都靠它反查。
    rows: Vec<(u64, String, bool)>,
    expanded: HashSet<String>,
}

/// 树 id 发号：同一业务 key 在重建前后拿到同一个 id（展开态 / 选中项靠它保持）。
#[derive(Default)]
struct TreeIds {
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

/// 左侧栏：XML 视图 + 会话树 + 当前会话行文本。
struct SidebarUi {
    view: Built,
    sessions: SessionTree,
}

/// 会话树里一行的业务身份。
#[derive(Clone, Debug, PartialEq, Eq)]
enum SessionNode {
    Folder(String),
    /// 会话以名称为唯一键（保存逻辑按名去重）。
    Session(String),
}

/// 侧栏会话树：树句柄 + 行身份表 + 稳定 id 发号。
///
/// id 只在这一棵树内有效；树重建时整份一起换掉，展开态也随之重置。
struct SessionTree {
    tree: Tree,
    ids: TreeIds,
    rows: Vec<(u64, SessionNode)>,
}

impl SessionTree {
    fn build(cx: &mut Ctx<'_>, parent: Element) -> Self {
        let tree = Tree::build(cx, parent, Vec::new());
        cx.edit_layout(tree.root, |layout| {
            layout.width = Length::Auto;
            layout.height = Length::Auto;
            layout.flex_grow = 1.0;
        });
        Self {
            tree,
            ids: TreeIds::default(),
            rows: Vec::new(),
        }
    }

    /// 同一业务身份在树重建前后拿到同一个 id（展开态 / 选中项靠它保持）。
    fn id_for(&mut self, is_folder: bool, key: &str) -> u64 {
        self.ids
            .id(format!("{}:{key}", if is_folder { 'f' } else { 's' }))
    }

    /// 命中的行（叶子文本不参与命中，目标就是行根）。
    fn hit(&self, node: Element) -> Option<(u64, SessionNode)> {
        self.rows
            .iter()
            .find(|(id, _)| self.tree.row_of(*id) == Some(node))
            .cloned()
    }

    /// 用当前保存记录与文件夹重建整棵树。
    fn sync(&mut self, saved: &[SavedSession], folders: &[String]) {
        let mut nodes = Vec::new();
        let mut rows = Vec::new();
        for folder in folders {
            let mut children = Vec::new();
            for session in saved.iter().filter(|session| session.folder == *folder) {
                let id = self.id_for(false, &session.name);
                children.push(TreeNode::leaf_ex(
                    id,
                    session_label(session),
                    Some(Icon::Terminal),
                    true,
                ));
                rows.push((id, SessionNode::Session(session.name.clone())));
            }
            let id = self.id_for(true, folder);
            nodes.push(TreeNode::branch_ex(
                id,
                folder.clone(),
                children,
                Some(Icon::Folder),
                false,
            ));
            rows.push((id, SessionNode::Folder(folder.clone())));
        }
        for session in saved
            .iter()
            .filter(|session| session.folder.is_empty() || !folders.contains(&session.folder))
        {
            let id = self.id_for(false, &session.name);
            nodes.push(TreeNode::leaf_ex(
                id,
                session_label(session),
                Some(Icon::Terminal),
                true,
            ));
            rows.push((id, SessionNode::Session(session.name.clone())));
        }
        self.rows = rows;
        self.tree.set_nodes(nodes);
    }
}

/// 树行 / 连接摘要用的会话显示名：没起名时退回主机名。
fn session_label(session: &SavedSession) -> String {
    if session.name.is_empty() {
        session.host.clone()
    } else {
        session.name.clone()
    }
}

impl SftpUi {
    fn build(cx: &mut Ctx<'_>, parent: Element) -> Self {
        let tree = Tree::build(cx, parent, Vec::new());
        cx.edit_layout(tree.root, |layout| {
            layout.width = Length::Auto;
            layout.height = Length::Auto;
            layout.flex_grow = 1.0;
        });
        Self {
            tree,
            ids: TreeIds::default(),
            rows: Vec::new(),
            expanded: HashSet::new(),
        }
    }

    /// 命中的树行（叶子文本不参与命中，目标就是行根）。
    fn hit(&self, node: Element) -> Option<(u64, String, bool)> {
        self.rows
            .iter()
            .find(|(id, _, _)| self.tree.row_of(*id) == Some(node))
            .cloned()
    }

    fn row(&self, id: u64) -> Option<(String, bool)> {
        self.rows
            .iter()
            .find(|(row, _, _)| *row == id)
            .map(|(_, path, is_dir)| (path.clone(), *is_dir))
    }

    /// 用已加载的目录缓存重建远端树；未加载的目录显示为可展开的懒分支。
    fn sync(&mut self, state: &SftpState) {
        if state.path.is_empty() {
            self.rows.clear();
            self.tree.set_nodes(Vec::new());
            return;
        }
        let mut rows = Vec::new();
        let node = self.dir_node(state, &state.path, state.path.clone(), &mut rows);
        self.rows = rows;
        self.tree.set_nodes(vec![node]);
    }

    fn dir_node(
        &mut self,
        state: &SftpState,
        path: &str,
        label: String,
        rows: &mut Vec<(u64, String, bool)>,
    ) -> TreeNode {
        let id = self.ids.id(path.to_owned());
        rows.push((id, path.to_owned(), true));
        let Some(entries) = state.entries_of(path) else {
            return TreeNode::lazy_ex(id, label, Some(Icon::Folder), true);
        };
        let mut children = Vec::with_capacity(entries.len());
        for entry in entries {
            let child = sftp::join_remote(path, &entry.name);
            if entry.is_dir {
                children.push(self.dir_node(state, &child, entry.name.clone(), rows));
            } else {
                let child_id = self.ids.id(child.clone());
                rows.push((child_id, child, false));
                children.push(TreeNode::leaf_ex(
                    child_id,
                    entry.name.clone(),
                    Some(Icon::Named("file")),
                    true,
                ));
            }
        }
        TreeNode::branch_ex(id, label, children, Some(Icon::Folder), true)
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
    context_menu_local: MenuItem,
    context_menu_ssh: MenuItem,
    context_target: Option<SessionId>,
}

/// 保留式终端界面：菜单栏 / 终端画面 / 状态栏 / 对话框 / 侧边栏。
pub struct Root {
    pub shared: Arc<Mutex<Shared>>,
    actions: std_mpsc::Sender<UiAction>,

    session_name: String,
    /// 会话归属的文件夹（对话框里选；索引 0 表示根级）。
    folder: usize,
    /// 侧栏「新建文件夹」输入框的当前文本。
    folder_name: String,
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
            session_name: String::new(),
            folder: 0,
            folder_name: String::new(),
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
        let folder = if self.folder == 0 {
            String::new()
        } else {
            let folders = self
                .shared
                .lock()
                .map(|shared| shared.folders.clone())
                .unwrap_or_default();
            folders.get(self.folder - 1).cloned().unwrap_or_default()
        };
        let session = SavedSession {
            name: name.clone(),
            folder,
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

    /// 树行只带会话名：连接时按名字回查下标，避免结点顺序变化后再去对下标。
    fn connect_saved_named(&mut self, name: &str) {
        let index = self
            .shared
            .lock()
            .ok()
            .and_then(|shared| shared.saved.iter().position(|item| item.name == name));
        if let Some(index) = index {
            self.connect_saved(index);
        }
    }

    /// 记录文件夹的展开态（行点击与箭头点击两条路都要经过这里）。
    fn toggle_expanded_folder(&mut self, name: String) {
        if self.expanded_folders.contains(&name) {
            self.expanded_folders.retain(|item| item != &name);
        } else {
            self.expanded_folders.push(name);
        }
    }

    /// 用侧栏输入框里的名字新建文件夹；同名直接忽略。
    fn create_folder(&mut self, cx: &mut Ctx<'_>) {
        let name = self.folder_name.trim().to_owned();
        if name.is_empty() {
            return;
        }
        let created = {
            let Ok(mut shared) = self.shared.lock() else {
                return;
            };
            if crate::app::add_folder(&mut shared.folders, &name) {
                shared.saved_rev += 1;
                let _ = save_saved_folders(&shared.folders);
                true
            } else {
                false
            }
        };
        if !created {
            return;
        }
        self.folder_name.clear();
        if let Some(sidebar) = self.sidebar_ui.as_mut()
            && let Some(field) = sidebar.view.control_mut("folder_name")
        {
            field.set_str(cx, "");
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
            "EditFolderName" => {
                self.folder_name = value.unwrap_or_default().to_owned();
            }
            "NewFolder" => self.create_folder(cx),
            "PickFolder" => {
                self.folder = index.unwrap_or(0);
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
            "SwitchSidebarTab" => {
                if let Some(index) = index
                    && let Ok(mut shared) = self.shared.lock()
                {
                    shared.sidebar_tab = index;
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
                    if let Some(dialog) = self.dialog.as_mut()
                        && let Some(select) = dialog.view.control_mut("shell")
                    {
                        select.choose(cx, Some(index));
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
            "SftpUp" => {
                let path = self.sftp_path();
                let parent = sftp::parent_path(&path);
                if parent != path {
                    if let Some(sftp) = self.sftp.as_mut() {
                        sftp.expanded.clear();
                    }
                    let _ = self
                        .actions
                        .send(UiAction::SftpAction(sftp::SftpAction::Open(parent)));
                }
            }
            "SftpUploadFile" => self.sftp_pick_upload(false),
            "SftpUploadDir" => self.sftp_pick_upload(true),
            "SftpDownload" => self.sftp_download(),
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

    fn set_sftp_notice(&self, message: impl Into<String>) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.sftp.notice = message.into();
            shared.sftp.rev += 1;
        }
    }

    /// 行主体单击：Tree 不会自己翻转，由这里翻转后同步展开记录。
    ///
    /// 箭头点击不走这里——`Tree::on_command` 已翻转并只上报 `TreeAction::Toggled`，
    /// 由 [`Self::sftp_sync_expanded`] 收尾；两条路都只翻一次。
    fn sftp_toggle(&mut self, id: u64, cx: &mut Ctx<'_>) {
        let Some(sftp) = self.sftp.as_mut() else {
            return;
        };
        if !sftp.row(id).is_some_and(|(_, is_dir)| is_dir) {
            return;
        }
        sftp.tree.toggle(cx, id);
        self.sftp_sync_expanded(id);
    }

    /// 树的展开态已翻转：同步展开记录，首次展开时按需拉取子项。
    fn sftp_sync_expanded(&mut self, id: u64) {
        let Some((path, is_dir)) = self.sftp.as_ref().and_then(|sftp| sftp.row(id)) else {
            return;
        };
        if !is_dir {
            return;
        }
        let loaded = self
            .shared
            .lock()
            .is_ok_and(|shared| shared.sftp.listings.contains_key(&path));
        let opened = {
            let Some(sftp) = self.sftp.as_mut() else {
                return;
            };
            if sftp.expanded.remove(&path) {
                false
            } else {
                sftp.expanded.insert(path.clone());
                true
            }
        };
        if opened && !loaded {
            let _ = self
                .actions
                .send(UiAction::SftpAction(sftp::SftpAction::List(path)));
        }
    }

    /// 选中远端项（下载按它决定目标与方式）。
    fn sftp_select(&mut self, id: u64) {
        let Some((path, is_dir)) = self.sftp.as_ref().and_then(|sftp| sftp.row(id)) else {
            return;
        };
        if let Ok(mut shared) = self.shared.lock() {
            shared.sftp.selected = Some((path, is_dir));
        }
    }

    /// 原生选择框选本地文件 / 文件夹，上传到当前远端目录。
    fn sftp_pick_upload(&mut self, folder: bool) {
        let root = self.sftp_path();
        if root.is_empty() {
            self.set_sftp_notice("SFTP 尚未连接");
            return;
        }
        if folder {
            let Some(dir) = rfd::FileDialog::new()
                .set_title("选择要上传的文件夹")
                .pick_folder()
            else {
                return;
            };
            let Some(name) = dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
            else {
                return;
            };
            let _ = self
                .actions
                .send(UiAction::SftpAction(sftp::SftpAction::UploadDir {
                    local: dir.to_string_lossy().into_owned(),
                    remote: sftp::join_remote(&root, &name),
                }));
            return;
        }
        let Some(files) = rfd::FileDialog::new()
            .set_title("选择要上传的文件")
            .pick_files()
        else {
            return;
        };
        for local in files {
            let Some(name) = local
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            let _ = self
                .actions
                .send(UiAction::SftpAction(sftp::SftpAction::Upload {
                    local: local.to_string_lossy().into_owned(),
                    remote: sftp::join_remote(&root, &name),
                }));
        }
    }

    /// 下载选中项：文件走保存框，目录走文件夹选择框（递归下载）。
    fn sftp_download(&mut self) {
        let Some((remote, is_dir)) = self
            .shared
            .lock()
            .ok()
            .and_then(|shared| shared.sftp.selected.clone())
        else {
            self.set_sftp_notice("先在 SFTP 树里选中要下载的项");
            return;
        };
        let name = remote
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("download")
            .to_owned();
        if is_dir {
            let Some(dir) = rfd::FileDialog::new()
                .set_title("选择下载到哪个文件夹")
                .pick_folder()
            else {
                return;
            };
            let local = dir.join(&name);
            let _ = self
                .actions
                .send(UiAction::SftpAction(sftp::SftpAction::DownloadDir {
                    remote,
                    local: local.to_string_lossy().into_owned(),
                }));
        } else {
            let Some(local) = rfd::FileDialog::new()
                .set_title("保存到")
                .set_file_name(&name)
                .save_file()
            else {
                return;
            };
            let _ = self
                .actions
                .send(UiAction::SftpAction(sftp::SftpAction::Download {
                    remote,
                    local: local.to_string_lossy().into_owned(),
                }));
        }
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

        let sftp_tree = view.node("sftp_tree");
        let tree_host = view.node("saved_tree");

        let sessions = SessionTree::build(cx, tree_host);
        self.sidebar_ui = Some(SidebarUi { view, sessions });
        self.sftp = Some(SftpUi::build(cx, sftp_tree));
        self.refresh_saved_tree();
        if let Some(sidebar) = &self.sidebar_ui {
            for folder in &self.expanded_folders {
                if let Some(id) = sidebar.sessions.ids.get(&format!("f:{folder}")) {
                    sidebar.sessions.tree.toggle(cx, id);
                }
            }
        }
        self.refresh_sftp_tree();
        root
    }

    /// 把保存记录 / 文件夹推给会话树；结构对齐由 `Tree` 自己完成。
    fn refresh_saved_tree(&mut self) {
        let (saved, folders) = {
            let Ok(shared) = self.shared.lock() else {
                return;
            };
            (shared.saved.clone(), shared.folders.clone())
        };
        if let Some(sidebar) = self.sidebar_ui.as_mut() {
            sidebar.sessions.sync(&saved, &folders);
        }
    }

    fn build_terminal(&self, cx: &mut Ctx<'_>, parent: Element) -> TerminalSurface {
        let built = weaveui::markup::build_in(cx, parent, TERMINAL_XML);
        let root = built.root();
        let tab_items = built.node("tab_items");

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
            context_menu_local,
            context_menu_ssh,
            context_target: None,
        }
    }

    /// 把远端目录缓存推给 SFTP 树；未加载的目录显示成可展开的懒分支。
    fn refresh_sftp_tree(&mut self) {
        let state = self
            .shared
            .lock()
            .map(|shared| shared.sftp.clone())
            .unwrap_or_default();
        if let Some(sftp) = self.sftp.as_mut() {
            sftp.sync(&state);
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
        let shell_items = SHELLS
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(",");
        let folders = self
            .shared
            .lock()
            .map(|shared| shared.folders.clone())
            .unwrap_or_default();
        let folder_items = std::iter::once(ROOT_FOLDER_LABEL.to_owned())
            .chain(folders.iter().cloned())
            .collect::<Vec<_>>()
            .join(",");
        let xml = DIALOG_XML
            .replace("__SHELL_ITEMS__", &shell_items)
            .replace("__FOLDER_ITEMS__", &folder_items);
        let mut view = weaveui::markup::build_in(cx, handle.root, &xml);

        if let Some(tabs) = view.control_mut("dialog_tabs") {
            tabs.choose(cx, Some(self.tab));
        }
        if let Some(select) = view.control_mut("folder") {
            let selected = self.folder.min(folders.len());
            self.folder = selected;
            select.choose(cx, Some(selected));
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
            cx, &mut view, self.shell, &self.host, &self.user, &self.port,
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
            let hit = self
                .sidebar_ui
                .as_ref()
                .and_then(|sidebar| sidebar.sessions.hit(event.target));
            let now = Instant::now();
            let double = self.last_click.is_some_and(|(node, at)| {
                node == event.target && now.duration_since(at).as_millis() < 400
            });
            self.last_click = Some((event.target, now));
            if let Some((id, node)) = hit {
                match node {
                    // 文件夹行：单击即展开 / 收起（箭头由控件自己处理）。
                    SessionNode::Folder(name) if !double => {
                        if let Some(sidebar) = &self.sidebar_ui {
                            sidebar.sessions.tree.toggle(cx, id);
                        }
                        self.toggle_expanded_folder(name);
                        return EventFlow::Handled;
                    }
                    // 会话行：双击连接。
                    SessionNode::Session(name) if double => {
                        self.connect_saved_named(&name);
                        return EventFlow::Handled;
                    }
                    _ => {}
                }
            }
            // SFTP 树：目录行单击展开 / 收起（子项按需拉取）。
            let sftp_hit = self.sftp.as_ref().and_then(|sftp| sftp.hit(event.target));
            if let Some((id, _, true)) = sftp_hit {
                self.sftp_toggle(id, cx);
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

        false
    }

    fn on_child_action(
        &mut self,
        from: weaveui::dom::WidgetId,
        action: &mut dyn std::any::Any,
        cx: &mut Ctx<'_>,
    ) -> bool {
        if let Some(MenuBarAction::Selected { menu, item }) = action.downcast_ref::<MenuBarAction>()
        {
            self.on_menu(*menu, *item);
            return true;
        }
        let sessions_from = self
            .sidebar_ui
            .as_ref()
            .map(|sidebar| sidebar.sessions.tree.handle(cx).id);
        let sftp_from = self.sftp.as_ref().map(|sftp| sftp.tree.handle(cx).id);
        if let Some(tree_action) = action.downcast_ref::<TreeAction>() {
            match tree_action {
                TreeAction::Toggled(id) if sessions_from == Some(from) => {
                    // 记住展开的文件夹：body 重建（新建标签 / 缩放）后要按名字回放。
                    let folder = self.sidebar_ui.as_ref().and_then(|sidebar| {
                        sidebar
                            .sessions
                            .rows
                            .iter()
                            .find(|(row, _)| row == id)
                            .map(|(_, node)| node.clone())
                    });
                    if let Some(SessionNode::Folder(name)) = folder {
                        self.toggle_expanded_folder(name);
                    }
                    return true;
                }
                TreeAction::Toggled(id) if sftp_from == Some(from) => {
                    // 箭头点击：Tree 已翻转展开态，这里只同步记录并按需拉取。
                    self.sftp_sync_expanded(*id);
                    return true;
                }
                TreeAction::Selected(id) if sftp_from == Some(from) => {
                    self.sftp_select(*id);
                    return true;
                }
                TreeAction::Dropped {
                    source,
                    target_parent,
                } if sessions_from == Some(from) => {
                    let Some(sidebar) = self.sidebar_ui.as_ref() else {
                        return false;
                    };
                    // 反查 source id → 会话名
                    let Some((_, SessionNode::Session(name))) =
                        sidebar.sessions.rows.iter().find(|(id, _)| *id == *source)
                    else {
                        return false;
                    };
                    // 反查 target_parent → 文件夹名（None = 根级）
                    let folder_name = match target_parent {
                        None => String::new(),
                        Some(tp_id) => {
                            let Some((_, SessionNode::Folder(fname))) =
                                sidebar.sessions.rows.iter().find(|(id, _)| *id == *tp_id)
                            else {
                                return false;
                            };
                            fname.clone()
                        }
                    };
                    // 更新 Shared.saved 并持久化
                    let mut shared = self.shared.lock().unwrap();
                    for sess in shared.saved.iter_mut() {
                        if sess.name == *name {
                            sess.folder = folder_name;
                            break;
                        }
                    }
                    save_saved_sessions(&shared.saved).ok();
                    return true;
                }
                TreeAction::Dropped {
                    source,
                    target_parent,
                } if sftp_from == Some(from) => {
                    // 反查 source → 远端路径
                    let Some((_, source_path, _)) = self.sftp.as_ref().and_then(|sftp| {
                        sftp.rows.iter().find(|(id, _, _)| *id == *source).cloned()
                    }) else {
                        return false;
                    };
                    // 反查 target_parent → 目标父目录路径（None = SFTP 树根目录）
                    let target_dir = match target_parent {
                        None => {
                            // 根级：用 SFTP state.path 作为目标父目录
                            self.shared.lock().ok().map(|s| s.sftp.path.clone())
                        }
                        Some(tp_id) => self.sftp.as_ref().and_then(|sftp| {
                            sftp.rows
                                .iter()
                                .find(|(id, _, _)| *id == *tp_id)
                                .map(|(_, p, _)| p.clone())
                        }),
                    };
                    let Some(target_dir) = target_dir else {
                        return false;
                    };
                    // 构造新路径
                    let source_basename = source_path.rsplit('/').next().unwrap_or(&source_path);
                    let new_path = sftp::join_remote(&target_dir, source_basename);
                    // 如果源和目标相同就跳过（Tree 内部 move_node 防了自拖/环，但路径拼完可能相同）
                    if new_path == source_path {
                        return false;
                    }
                    let _ = self
                        .actions
                        .send(UiAction::SftpAction(sftp::SftpAction::Rename {
                            old_path: source_path,
                            new_path,
                        }));
                    return true;
                }
                _ => return false,
            }
        }
        let Some(MenuItemAction::Selected(index)) = action.downcast_ref::<MenuItemAction>() else {
            return false;
        };
        let Some(surface) = &self.terminal_surface else {
            return false;
        };
        let ssh = surface.context_menu_ssh.handle(cx).id == from;
        let local = surface.context_menu_local.handle(cx).id == from;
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
                let is_error = notice.starts_with("错误") || notice.starts_with("Error");
                if is_error {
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
