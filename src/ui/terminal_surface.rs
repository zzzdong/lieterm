//! 终端画面：布局内的图像节点、会话标签栏与标签右键菜单。
//!
//! 标签栏是增量的：会话集合变化时只增删 / 重排页签行，不再整块重建工作区。

use weaveui::dom::{
    AlignItems, Cursor, Element, FlexDirection, FontSpec, JustifyContent, Length, NodeData,
    PointerEvents, WidgetId,
};
use weaveui::geom::{Color, Edges};
use weaveui::markup::Built;
use weaveui::widget::{BgToken, Ctx, MenuItem, Shade, Text, TextToken};

use super::Root;
use crate::app::UiAction;
use crate::session::{SessionId, SessionKind};

/// 一个会话标签：命中节点、文案句柄、关闭按钮与所属会话。
struct TabRow {
    id: SessionId,
    row: Element,
    label: Text,
    close_btn: Element,
}

/// 终端画面：布局内的图像节点 + 覆盖其上的被动键盘捕获面 + 标签右键菜单。
pub(super) struct TerminalSurface {
    pub(super) root: Element,
    pub(super) view: Built,
    tab_items: Element,
    tabs: Vec<TabRow>,
    context_menu_local: MenuItem,
    context_menu_ssh: MenuItem,
    /// 右键菜单打开时指向的会话（选中菜单项后再回查）。
    context_target: Option<SessionId>,
}

impl TerminalSurface {
    pub(super) fn build(cx: &mut Ctx<'_>, parent: Element) -> Self {
        let built = weaveui::markup::build_in(cx, parent, super::TERMINAL_XML);
        let root = built.root();
        let tab_items = built.node("tab_items");
        let context_menu_local = MenuItem::build_context(cx, &["复制会话", "关闭会话"]);
        let context_menu_ssh =
            MenuItem::build_context(cx, &["复制会话", "复制 Channel（复用连接）", "关闭会话"]);
        Self {
            root,
            view: built,
            tab_items,
            tabs: Vec::new(),
            context_menu_local,
            context_menu_ssh,
            context_target: None,
        }
    }

    /// 把标签栏对齐到当前会话集合：同序时只更新文案与样式，变化时增量增删。
    pub(super) fn sync_tabs(&mut self, cx: &mut Ctx<'_>, sessions: &[(SessionId, String, bool)]) {
        let mut old = std::mem::take(&mut self.tabs);
        let same_order = old.len() == sessions.len()
            && old
                .iter()
                .zip(sessions)
                .all(|(tab, (id, ..))| tab.id == *id);
        if same_order {
            for (tab, (_, title, active)) in old.iter_mut().zip(sessions) {
                update_tab(cx, tab, title, *active);
            }
            self.tabs = old;
            return;
        }

        let mut tabs = Vec::with_capacity(sessions.len());
        for (id, title, active) in sessions {
            let existing = old
                .iter()
                .position(|tab| tab.id == *id)
                .map(|position| old.remove(position));
            let mut tab = existing.unwrap_or_else(|| TabRow::build(cx, self.tab_items, *id));
            // 按目标顺序重挂：rows 在 `tab_items` 下的 DOM 顺序就是标签顺序。
            cx.append(self.tab_items, tab.row);
            update_tab(cx, &mut tab, title, *active);
            tabs.push(tab);
        }
        for leftover in old {
            cx.remove(leftover.row);
        }
        self.tabs = tabs;
    }

    pub(super) fn tab_id(&self, node: Element) -> Option<SessionId> {
        self.tabs
            .iter()
            .find(|tab| tab.row == node || tab.close_btn == node)
            .map(|tab| tab.id)
    }

    /// 点击目标是否为标签的关闭按钮。
    pub(super) fn is_close_btn(&self, node: Element) -> bool {
        self.tabs.iter().any(|tab| tab.close_btn == node)
    }
}

impl TabRow {
    fn build(cx: &mut Ctx<'_>, parent: Element, id: SessionId) -> Self {
        let row = cx.create_child(parent, NodeData::Div);
        cx.edit_layout(row, |layout| {
            layout.direction = FlexDirection::Row;
            layout.align_items = AlignItems::Center;
        });
        let label = Text::build(
            cx,
            row,
            "",
            FontSpec {
                size: 12.0,
                ..FontSpec::default()
            },
        );
        label.set_pointer_events(cx, PointerEvents::None);
        // Icon 本身不参与命中测试：用一个可命中的小盒子包住图标作为关闭热区。
        let close_btn = cx.create_child(row, NodeData::Div);
        cx.edit_layout(close_btn, |layout| {
            layout.width = Length::px(18.0);
            layout.height = Length::px(18.0);
            layout.direction = FlexDirection::Row;
            layout.align_items = AlignItems::Center;
            layout.justify_content = JustifyContent::Center;
            layout.margin = Edges::new(0.0, 0.0, 0.0, 4.0);
        });
        let close_icon = cx.create_child(
            close_btn,
            NodeData::Icon {
                icon: weaveui::dom::Icon::Close,
                size: 12.0,
            },
        );
        cx.edit_visual(close_icon, |visual| {
            visual.pointer_events = PointerEvents::None;
        });
        cx.edit_visual(close_btn, |visual| {
            visual.cursor = Cursor::Pointer;
            visual.pointer_events = PointerEvents::Auto;
        });
        Self {
            id,
            row,
            label,
            close_btn,
        }
    }
}

fn update_tab(cx: &mut Ctx<'_>, tab: &mut TabRow, title: &str, active: bool) {
    let label = if title.is_empty() {
        format!("会话 {}", tab.id)
    } else {
        title.to_owned()
    };
    tab.label.set_text(cx, label);
    apply_tab_style(cx, tab, active);
    // 只有活动标签才显示关闭按钮，避免每个标签都有悬浮的 ×。
    let show_close = active;
    cx.edit_visual(tab.close_btn, |visual| {
        visual.opacity = if show_close { 1.0 } else { 0.0 };
        visual.pointer_events = if show_close {
            PointerEvents::Auto
        } else {
            PointerEvents::None
        };
    });
}

fn apply_tab_style(cx: &mut Ctx<'_>, tab: &TabRow, active: bool) {
    let theme = cx.theme();
    let background = if active {
        theme.bg(BgToken::Component)
    } else {
        Color::TRANSPARENT
    };
    let border = theme.brand(Shade::Base);
    let edges = if active {
        Edges::new(0.0, 0.0, 2.0, 0.0)
    } else {
        Edges::all(0.0)
    };
    cx.edit_layout(tab.row, |layout| {
        layout.direction = FlexDirection::Row;
        layout.align_items = AlignItems::Center;
        layout.height = Length::px(26.0);
        layout.padding = Edges::new(0.0, 10.0, 0.0, 10.0);
        layout.border = edges;
    });
    cx.edit_visual(tab.row, |visual| {
        visual.background = background;
        visual.border_color = border;
        visual.cursor = Cursor::Pointer;
    });
    tab.label.set_color(
        cx,
        if active {
            TextToken::Primary
        } else {
            TextToken::Secondary
        },
    );
}

impl Root {
    /// 标签上的次键点击：按会话类型开对应的上下文菜单。
    pub(super) fn open_tab_context_menu(
        &mut self,
        key: Element,
        x: f64,
        y: f64,
        cx: &mut Ctx<'_>,
    ) -> bool {
        let Some(surface) = self.terminal_surface.as_mut() else {
            return false;
        };
        let Some(id) = surface.tab_id(key) else {
            return false;
        };
        let is_ssh = self.shared.lock().is_ok_and(|shared| {
            shared
                .sessions
                .iter()
                .find(|session| session.id == id)
                .is_some_and(|session| matches!(session.kind, SessionKind::Ssh { .. }))
        });
        surface.context_target = Some(id);
        if is_ssh {
            surface.context_menu_ssh.open_at(cx, x, y);
        } else {
            surface.context_menu_local.open_at(cx, x, y);
        }
        true
    }

    /// 点标签：切到该会话。
    pub(super) fn tab_click(&mut self, key: Element) -> bool {
        let Some(id) = self
            .terminal_surface
            .as_ref()
            .and_then(|surface| surface.tab_id(key))
        else {
            return false;
        };
        let _ = self.actions.send(UiAction::Select(id));
        true
    }

    /// 标签右键菜单选中项；不是本菜单的动作返回 `false`。
    pub(super) fn context_menu_action(
        &mut self,
        from: WidgetId,
        index: usize,
        cx: &Ctx<'_>,
    ) -> bool {
        let Some(surface) = &self.terminal_surface else {
            return false;
        };
        let ssh = surface.context_menu_ssh.handle(cx).id == from;
        let local = surface.context_menu_local.handle(cx).id == from;
        if !ssh && !local {
            return false;
        }
        let Some(id) = surface.context_target else {
            return true;
        };
        let action = match (ssh, index) {
            (_, 0) => UiAction::Duplicate(id),
            (true, 1) => UiAction::DuplicateChannel(id),
            _ => UiAction::Disconnect(id),
        };
        let _ = self.actions.send(action);
        true
    }
}
