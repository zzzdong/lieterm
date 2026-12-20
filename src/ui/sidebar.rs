//! 侧栏：会话树（保存记录 + 文件夹）、新建文件夹与树的交互。

use weaveui::dom::{Element, Icon, Length, WidgetId};
use weaveui::markup::Built;
use weaveui::widget::{Ctx, Tree, TreeAction, TreeNode};

use super::{Root, SIDEBAR_XML, TreeIds};
use crate::app::UiAction;
use crate::storage::{self, SavedSession};

/// 侧栏视图 + 会话树。
pub(super) struct SidebarUi {
    pub(super) view: Built,
    sessions: SessionTree,
}

impl SidebarUi {
    /// 会话树的实例 id：`on_child_action` 靠它分辨动作来自哪棵树。
    pub(super) fn tree_id(&self, cx: &Ctx<'_>) -> WidgetId {
        self.sessions.tree.handle(cx).id
    }
}

/// 会话树里一行的业务身份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SessionNode {
    Folder(String),
    /// 会话以名称为唯一键（保存逻辑按名去重）。
    Session(String),
}

/// 侧栏会话树：树句柄 + 行身份表 + 稳定 id 发号。
///
/// id 只在这一棵树内有效；`TreeIds` 让同一业务 key 在重建前后拿到同一个 id，
/// 展开态与选中项因此能跨重建保持。
pub(super) struct SessionTree {
    pub(super) tree: Tree,
    pub(super) ids: TreeIds,
    pub(super) rows: Vec<(u64, SessionNode)>,
}

impl SessionTree {
    fn build(cx: &mut Ctx<'_>, parent: Element) -> Self {
        let tree = Tree::build(cx, parent, Vec::new());
        // 文件夹整行点一下就开合；会话行是叶子，只上报选中 / 连击次数。
        tree.set_toggle_on_row_click(true);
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

impl Root {
    /// 用侧栏输入框里的名字新建文件夹；同名直接忽略。
    pub(super) fn create_folder(&mut self, cx: &mut Ctx<'_>) {
        let name = self.folder_name.trim().to_owned();
        if name.is_empty() {
            return;
        }
        let created = {
            let Ok(mut shared) = self.shared.lock() else {
                return;
            };
            if storage::add_folder(&mut shared.folders, &name) {
                let _ = storage::save_saved_folders(&shared.folders);
                true
            } else {
                false
            }
        };
        if !created {
            return;
        }
        // 谁改状态谁报告失效：直接刷新侧栏会话树，不再走 rev 计数。
        self.refresh_saved_tree();
        self.folder_name.clear();
        if let Some(sidebar) = self.sidebar_ui.as_mut()
            && let Some(field) = sidebar.view.control_mut("folder_name")
        {
            field.set_str(cx, "");
        }
    }

    pub(super) fn build_sidebar(
        &mut self,
        cx: &mut Ctx<'_>,
        parent: Element,
        tab: usize,
    ) -> Element {
        let mut view = weaveui::markup::build_in(cx, parent, SIDEBAR_XML);
        let root = view.root();
        if let Some(tabs) = view.control_mut("sidebar_tabs") {
            tabs.choose(cx, Some(tab));
        }
        show_sidebar_page(cx, &mut view, tab);

        let tree_host = view.node("saved_tree");
        let sessions = SessionTree::build(cx, tree_host);
        self.sidebar_ui = Some(SidebarUi { view, sessions });
        if tab == 1 {
            self.maybe_build_sftp(cx);
        }
        self.refresh_saved_tree();
        root
    }

    /// 按需挂载 SFTP 树：仅当侧栏开启、处于 SFTP 页、且 SFTP 已连接时才 build。
    pub(super) fn maybe_build_sftp(&mut self, cx: &mut Ctx<'_>) {
        let (should_build, sftp_tree) = {
            let Ok(shared) = self.shared.lock() else {
                return;
            };
            if !shared.sftp.open || self.sidebar_tab != 1 || shared.sftp.path.is_empty() {
                return;
            }
            // 需要重新获取 view 中的 sftp_tree 节点
            if let Some(sidebar) = self.sidebar_ui.as_ref() {
                (true, sidebar.view.node("sftp_tree"))
            } else {
                return;
            }
        };
        if should_build && self.sftp.is_none() {
            self.sftp = Some(super::sftp_panel::SftpUi::build(cx, sftp_tree));
            self.refresh_sftp_tree();
        }
    }

    /// 把保存记录 / 文件夹推给会话树；结构对齐由 `Tree` 自己完成。
    pub(super) fn refresh_saved_tree(&mut self) {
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

    /// 会话树上报的动作；不是会话树的动作返回 `false`。
    pub(super) fn session_tree_action(&mut self, action: &TreeAction) -> bool {
        match action {
            TreeAction::Toggled(_) => {
                // 展开态的唯一真源在 Tree 内部（`set_nodes` 按 id 保留），宿主不再镜像。
                true
            }
            TreeAction::Selected { id, clicks } => {
                // 会话行双击连接、单击只选中；文件夹行双击不开连接（开合已由 Toggled 负责）。
                if *clicks < 2 {
                    return true;
                }
                let session = self.sidebar_ui.as_ref().and_then(|sidebar| {
                    sidebar
                        .sessions
                        .rows
                        .iter()
                        .find(|(row, _)| row == id)
                        .map(|(_, node)| node.clone())
                });
                if let Some(SessionNode::Session(name)) = session {
                    self.connect_saved_named(&name);
                }
                true
            }
            TreeAction::Dropped {
                source,
                target_parent,
            } => {
                let Some(sidebar) = self.sidebar_ui.as_ref() else {
                    return true;
                };
                let Some((_, SessionNode::Session(name))) =
                    sidebar.sessions.rows.iter().find(|(id, _)| id == source)
                else {
                    return true;
                };
                let folder = match target_parent {
                    None => String::new(),
                    Some(target) => match sidebar.sessions.rows.iter().find(|(id, _)| id == target)
                    {
                        Some((_, SessionNode::Folder(folder))) => folder.clone(),
                        _ => return true,
                    },
                };
                let name = name.clone();
                if let Ok(mut shared) = self.shared.lock() {
                    if let Some(session) = shared.saved.iter_mut().find(|item| item.name == name) {
                        session.folder = folder;
                    }
                    let _ = storage::save_saved_sessions(&shared.saved);
                }
                true
            }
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
                self.form.shell_command()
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
                jump: (!session.jump.trim().is_empty()).then(|| session.jump.trim().to_owned()),
                jump_password: String::new(),
                known_hosts: None,
                cols: 80,
                rows: 24,
            };
            let _ = self.actions.send(UiAction::OpenSsh { options });
        }
    }
}

/// 侧栏两页互斥显示：只切 `display`，不增删结构。
pub(super) fn show_sidebar_page(cx: &mut Ctx<'_>, view: &mut Built, tab: usize) {
    if let Some(page) = view.control_mut("session_page") {
        page.set_visible(cx, tab == 0);
    }
    if let Some(page) = view.control_mut("sftp_page") {
        page.set_visible(cx, tab == 1);
    }
}
