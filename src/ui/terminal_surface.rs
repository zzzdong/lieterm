//! 终端画面：布局内的图像节点、会话标签栏与标签右键菜单。

use weaveui::dom::{AlignItems, Cursor, Element, FontSpec, Length, PointerEvents, Style, WidgetId};
use weaveui::geom::{Color, Edges};
use weaveui::markup::Built;
use weaveui::widget::{BgToken, Ctx, MenuItem, Row, Shade, TextToken};

use super::Root;
use crate::app::{SessionId, SessionKind, UiAction};

/// 终端画面：布局内的图像节点 + 覆盖其上的被动键盘捕获面 + 标签右键菜单。
pub(super) struct TerminalSurface {
    pub(super) root: Element,
    pub(super) view: Built,
    /// 每个会话标签的命中节点与所属会话。
    tabs: Vec<(Element, SessionId)>,
    context_menu_local: MenuItem,
    context_menu_ssh: MenuItem,
    /// 右键菜单打开时指向的会话（选中菜单项后再回查）。
    context_target: Option<SessionId>,
}

impl Root {
    pub(super) fn build_terminal(&self, cx: &mut Ctx<'_>, parent: Element) -> TerminalSurface {
        let built = weaveui::markup::build_in(cx, parent, super::TERMINAL_XML);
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
                .with_cursor(cx, Cursor::Pointer)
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
        let Some((_, id)) = surface.tabs.iter().find(|(node, _)| *node == key) else {
            return false;
        };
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
            .and_then(|surface| surface.tabs.iter().find(|(node, _)| *node == key))
            .map(|(_, id)| *id)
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
