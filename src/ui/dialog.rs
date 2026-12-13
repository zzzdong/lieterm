//! 连接对话框：浮层视图、表单状态，以及连接 / 保存动作。

use std::sync::{Arc, Mutex};

use weaveui::dom::OverlaySpec;
use weaveui::geom::Color;
use weaveui::markup::Built;
use weaveui::widget::{Ctx, OverlayHandle};

use super::{DIALOG_XML, Root, resolve_shell};
use crate::app::{SHELLS, UiAction};
use crate::session::{Screen, Shared};
use crate::storage::{self, SavedSession};

/// 对话框里“不放进任何文件夹”的选项名。
pub(super) const ROOT_FOLDER_LABEL: &str = "（根目录）";

/// 连接对话框：浮层句柄 + XML 物化结果。
pub(super) struct DialogUi {
    pub(super) handle: OverlayHandle,
    pub(super) view: Built,
}

/// 连接对话框的表单：新建连接与保存会话共用同一份，切页签不丢字段。
#[derive(Default)]
pub(super) struct DialogForm {
    session_name: String,
    /// 会话归属的文件夹索引（0 = 根级）。
    folder: usize,
    host: String,
    port: String,
    user: String,
    password: String,
    identity: String,
    /// 页签（0 本地 / 1 SSH）。
    tab: usize,
    /// 本地 shell 选中项。
    shell: usize,
    /// 打开对话框时捕获的终端网格尺寸（用于 SSH 连接初始化）。
    term_cols: u32,
    term_rows: u32,
}

impl DialogForm {
    pub(super) fn new() -> Self {
        Self {
            port: "22".to_owned(),
            ..Self::default()
        }
    }

    /// 启动参数指定的本地 shell（越界钳到末项）。
    pub(super) fn set_shell(&mut self, index: usize) {
        self.shell = index.min(SHELLS.len() - 1);
    }

    fn shell_index(&self) -> usize {
        self.shell.min(SHELLS.len() - 1)
    }

    /// 当前选中的本地 shell 可执行文件（解析成绝对路径）。
    pub(super) fn shell_command(&self) -> String {
        resolve_shell(SHELLS[self.shell_index()].1)
    }

    /// SFTP 复用当前表单里的 SSH 凭据。
    pub(super) fn auth_options(&self) -> crate::ssh::AuthOptions {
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

    /// 点「连接」要发出的动作：本地起 shell，SSH 以当前终端网格尺寸起会话。
    fn connect_action(&self) -> UiAction {
        if self.tab == 0 {
            UiAction::OpenLocal {
                shell: self.shell_command(),
            }
        } else {
            UiAction::OpenSsh {
                options: crate::ssh::ConnectOptions {
                    host: self.host.clone(),
                    port: self.port.parse().unwrap_or(22),
                    user: self.user.clone(),
                    password: self.password.clone(),
                    identity: (!self.identity.trim().is_empty())
                        .then(|| self.identity.trim().to_owned()),
                    known_hosts: None,
                    cols: self.term_cols.max(20),
                    rows: self.term_rows.max(6),
                },
            }
        }
    }

    /// 表单当前值 → 待持久化的保存记录；`folders` 用于把索引换回文件夹名。
    fn to_record(&self, folders: &[String]) -> SavedSession {
        let name = if self.session_name.trim().is_empty() {
            if self.tab == 0 {
                SHELLS[self.shell_index()].0.to_owned()
            } else {
                self.host.clone()
            }
        } else {
            self.session_name.trim().to_owned()
        };
        let folder = if self.folder == 0 {
            String::new()
        } else {
            folders.get(self.folder - 1).cloned().unwrap_or_default()
        };
        SavedSession {
            name,
            folder,
            kind: if self.tab == 0 { 0 } else { 1 },
            host: if self.tab == 0 {
                self.shell_command()
            } else {
                self.host.clone()
            },
            port: self.port.parse().unwrap_or(22),
            user: self.user.clone(),
            identity: self.identity.clone(),
        }
    }
}

impl Root {
    pub(super) fn open_dialog(&mut self, cx: &mut Ctx<'_>) {
        self.dialog_open = true;
        if self.dialog.is_some() {
            return;
        }
        // 捕获当前终端网格尺寸，供 SSH 连接初始化使用。
        let (term_cols, term_rows) = {
            let shared = self.shared.lock().ok();
            let term = shared
                .as_ref()
                .and_then(|s| s.active_session())
                .and_then(|session| session.terminal.lock().ok());
            term.map(|t| (t.cols() as u32, t.rows() as u32))
                .unwrap_or((80, 24))
        };
        self.form.term_cols = term_cols;
        self.form.term_rows = term_rows;

        let handle = cx.open_overlay(
            OverlaySpec::centered()
                .mask(Color::rgba(0x80, 0x80, 0x80, 130))
                .fit_content(),
        );
        let folders = self
            .shared
            .lock()
            .map(|shared| shared.folders.clone())
            .unwrap_or_default();
        let mut view = weaveui::markup::build_in(cx, handle.root, DIALOG_XML);

        // 选项集在运行期写入：XML 里只留空的 <Select>，避免把文件夹名拼进标记。
        let shell_names: Vec<&str> = SHELLS.iter().map(|(name, _)| *name).collect();
        if let Some(select) = view.control_mut("shell") {
            select.set_items(cx, &shell_names);
            select.choose(cx, Some(self.form.shell_index()));
        }
        let mut folder_names = Vec::with_capacity(folders.len() + 1);
        folder_names.push(ROOT_FOLDER_LABEL);
        folder_names.extend(folders.iter().map(String::as_str));
        if let Some(select) = view.control_mut("folder") {
            let selected = self.form.folder.min(folders.len());
            self.form.folder = selected;
            select.set_items(cx, &folder_names);
            select.choose(cx, Some(selected));
        }

        if let Some(tabs) = view.control_mut("dialog_tabs") {
            tabs.choose(cx, Some(self.form.tab));
        }
        for (id, value) in [
            ("local_name", &self.form.session_name),
            ("ssh_name", &self.form.session_name),
            ("ssh_host", &self.form.host),
            ("ssh_port", &self.form.port),
            ("ssh_user", &self.form.user),
            ("ssh_password", &self.form.password),
            ("ssh_identity", &self.form.identity),
        ] {
            if let Some(field) = view.control_mut(id) {
                field.set_str(cx, value);
            }
        }
        show_dialog_page(cx, &mut view, self.form.tab);
        update_dialog_summary(cx, &mut view, &self.form);
        update_dialog_error(cx, &mut view, &self.shared);

        self.dialog = Some(DialogUi { handle, view });
    }

    pub(super) fn close_dialog(&mut self, cx: &mut Ctx<'_>) {
        self.dialog_open = false;
        if let Some(dialog) = self.dialog.take() {
            cx.close_overlay(dialog.handle);
        }
    }

    pub(super) fn refresh_dialog_page(&mut self, cx: &mut Ctx<'_>, index: usize) {
        if let Some(dialog) = self.dialog.as_mut() {
            if let Some(tabs) = dialog.view.control_mut("dialog_tabs") {
                tabs.choose(cx, Some(index));
            }
            show_dialog_page(cx, &mut dialog.view, index);
            update_dialog_summary(cx, &mut dialog.view, &self.form);
        }
    }

    pub(super) fn refresh_dialog_summary(&mut self, cx: &mut Ctx<'_>) {
        if let Some(dialog) = self.dialog.as_mut() {
            update_dialog_summary(cx, &mut dialog.view, &self.form);
        }
    }

    fn connect(&mut self) {
        let action = self.form.connect_action();
        let _ = self.actions.send(action);
    }

    fn save_current_session(&mut self) {
        let Ok(mut shared) = self.shared.lock() else {
            return;
        };
        let record = self.form.to_record(&shared.folders);
        match shared
            .saved
            .iter_mut()
            .find(|item| item.name == record.name)
        {
            Some(existing) => *existing = record,
            None => shared.saved.push(record),
        }
        let _ = storage::save_saved_sessions(&shared.saved);
        drop(shared);
        // 谁改状态谁报告失效：直接刷新侧栏会话树，不再走 rev 计数。
        self.refresh_saved_tree();
    }

    /// 对话框相关 XML 动作；不是对话框的动作返回 `false`。
    pub(super) fn dialog_action(
        &mut self,
        name: &str,
        index: Option<usize>,
        value: Option<&str>,
        cx: &mut Ctx<'_>,
    ) -> bool {
        match name {
            "NewConnection" | "NewSession" => self.open_dialog(cx),
            "SwitchDialogTab" => {
                let Some(index) = index else { return true };
                self.form.tab = index;
                self.refresh_dialog_page(cx, index);
            }
            "PickFolder" => {
                self.form.folder = index.unwrap_or(0);
            }
            "PickShell" => {
                let Some(index) = index else { return true };
                self.form.shell = index;
                if let Some(dialog) = self.dialog.as_mut()
                    && let Some(select) = dialog.view.control_mut("shell")
                {
                    select.choose(cx, Some(index));
                }
                self.refresh_dialog_summary(cx);
            }
            "RenameSession" => {
                let Some(value) = value else { return true };
                self.form.session_name = value.to_owned();
                if let Some(dialog) = self.dialog.as_mut() {
                    for id in ["local_name", "ssh_name"] {
                        if let Some(field) = dialog.view.control_mut(id) {
                            field.set_str(cx, value);
                        }
                    }
                }
            }
            "SetHost" => {
                self.form.host = value.unwrap_or_default().to_owned();
                self.refresh_dialog_summary(cx);
            }
            "SetPort" => {
                self.form.port = value.unwrap_or_default().to_owned();
                self.refresh_dialog_summary(cx);
            }
            "SetUser" => {
                self.form.user = value.unwrap_or_default().to_owned();
                self.refresh_dialog_summary(cx);
            }
            "SetPassword" => {
                self.form.password = value.unwrap_or_default().to_owned();
            }
            "SetIdentity" => {
                self.form.identity = value.unwrap_or_default().to_owned();
            }
            "DismissDialog" => self.close_dialog(cx),
            "SaveSession" => self.save_current_session(),
            "Connect" => self.connect(),
            _ => return false,
        }
        true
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
fn update_dialog_summary(cx: &mut Ctx<'_>, view: &mut Built, form: &DialogForm) {
    let shell_name = SHELLS[form.shell_index()].0;
    if let Some(text) = view.control_mut("local_summary") {
        text.set_text(cx, &format!("当前 Shell：{shell_name}"));
    }
    let ssh = if form.host.trim().is_empty() {
        "填写主机后即可连接".to_owned()
    } else {
        format!("{}@{}:{}", form.user, form.host, form.port)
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
                shared.screen() == Screen::Failed && !shared.status_label().is_empty(),
                shared.status_label().to_owned(),
            )
        })
        .unwrap_or((false, String::new()));
    if let Some(text) = view.control_mut("error") {
        text.set_text(cx, &message);
        text.set_visible(cx, failed);
    }
}
