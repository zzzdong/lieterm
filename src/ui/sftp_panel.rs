//! SFTP 侧栏：远端目录树、懒加载展开、上传 / 下载与拖放重命名。

use std::collections::HashSet;

use weaveui::dom::{Element, Icon, Length, WidgetId};
use weaveui::widget::{Ctx, Tree, TreeAction, TreeNode};

use super::{Root, TreeIds};
use crate::app::{SftpState, UiAction};
use crate::sftp;

/// SFTP 面板：远端树 + 已展开目录（懒加载）。
pub(super) struct SftpUi {
    tree: Tree,
    ids: TreeIds,
    /// id → （远端完整路径, 是否目录），命中与选中都靠它反查。
    rows: Vec<(u64, String, bool)>,
    expanded: HashSet<String>,
}

impl SftpUi {
    pub(super) fn build(cx: &mut Ctx<'_>, parent: Element) -> Self {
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

    /// SFTP 树的实例 id：`on_child_action` 靠它分辨动作来自哪棵树。
    pub(super) fn tree_id(&self, cx: &Ctx<'_>) -> WidgetId {
        self.tree.handle(cx).id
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

impl Root {
    /// 工具栏 / 菜单里的「SFTP」：开合侧栏面板并发起连接 / 关闭。
    pub(super) fn toggle_sftp(&mut self) {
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
            let options = self.form.auth_options();
            let _ = self.actions.send(UiAction::SftpOpen { options });
        }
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

    /// 把远端目录缓存推给 SFTP 树；未加载的目录显示成可展开的懒分支。
    pub(super) fn refresh_sftp_tree(&mut self) {
        let state = self
            .shared
            .lock()
            .map(|shared| shared.sftp.clone())
            .unwrap_or_default();
        if let Some(sftp) = self.sftp.as_mut() {
            sftp.sync(&state);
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

    fn sftp_up(&mut self) {
        let path = self.sftp_path();
        let parent = sftp::parent_path(&path);
        if parent == path {
            return;
        }
        if let Some(sftp) = self.sftp.as_mut() {
            sftp.expanded.clear();
        }
        let _ = self
            .actions
            .send(UiAction::SftpAction(sftp::SftpAction::Open(parent)));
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

    /// SFTP 树上的按下：目录行单击展开 / 收起（子项按需拉取）。未命中返回 `false`。
    pub(super) fn sftp_pointer_down(&mut self, target: Element, cx: &mut Ctx<'_>) -> bool {
        let hit = self.sftp.as_ref().and_then(|sftp| sftp.hit(target));
        let Some((id, _, true)) = hit else {
            return false;
        };
        self.sftp_toggle(id, cx);
        true
    }

    /// SFTP 树上报的动作；不是 SFTP 树的动作返回 `false`。
    pub(super) fn sftp_tree_action(&mut self, action: &TreeAction) -> bool {
        match action {
            TreeAction::Toggled(id) => {
                // 箭头点击：Tree 已翻转展开态，这里只同步记录并按需拉取。
                self.sftp_sync_expanded(*id);
            }
            TreeAction::Selected(id) => self.sftp_select(*id),
            TreeAction::Dropped {
                source,
                target_parent,
            } => self.sftp_rename(*source, *target_parent),
        }
        true
    }

    /// 把拖动的远端项移动到目标目录下（同会话内的 rename）。
    fn sftp_rename(&mut self, source: u64, target_parent: Option<u64>) {
        let Some(source_path) = self
            .sftp
            .as_ref()
            .and_then(|sftp| sftp.rows.iter().find(|(id, _, _)| *id == source))
            .map(|(_, path, _)| path.clone())
        else {
            return;
        };
        let target_dir = match target_parent {
            // 根级：远端树的根就是当前目录。
            None => self
                .shared
                .lock()
                .ok()
                .map(|shared| shared.sftp.path.clone()),
            Some(id) => self
                .sftp
                .as_ref()
                .and_then(|sftp| sftp.rows.iter().find(|(row, _, _)| *row == id))
                .map(|(_, path, _)| path.clone()),
        };
        let Some(target_dir) = target_dir else {
            return;
        };
        let basename = source_path.rsplit('/').next().unwrap_or(&source_path);
        let new_path = sftp::join_remote(&target_dir, basename);
        // Tree 内部已挡自拖 / 环，但路径拼完仍可能相同。
        if new_path == source_path {
            return;
        }
        let _ = self
            .actions
            .send(UiAction::SftpAction(sftp::SftpAction::Rename {
                old_path: source_path,
                new_path,
            }));
    }

    /// SFTP 相关 XML 动作；不是 SFTP 的动作返回 `false`。
    pub(super) fn sftp_action(&mut self, name: &str) -> bool {
        match name {
            "SftpUp" => self.sftp_up(),
            "SftpUploadFile" => self.sftp_pick_upload(false),
            "SftpUploadDir" => self.sftp_pick_upload(true),
            "SftpDownload" => self.sftp_download(),
            _ => return false,
        }
        true
    }
}
