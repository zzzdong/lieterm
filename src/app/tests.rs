//! retained UI 的结构测试：离屏跑一帧，直接检查 DOM 与浮层。

use std::sync::{Arc, Mutex, mpsc as std_mpsc};

use weaveui::dom::{Display, Dom, Element, ImageFit, NodeData};
use weaveui::id::WidgetId;
use weaveui::runtime::{NoHost, Runtime};
use weaveui::widget::UiTheme;

use super::*;
use crate::session::{Screen, Session, SftpEntry, SftpState, Shared};
use crate::storage::{self, SavedSession};
use crate::ui::UiConfig;

fn test_terminal() -> Arc<Mutex<Terminal>> {
    Arc::new(Mutex::new(Terminal::new(
        80,
        24,
        term::FontConfig {
            family: "monospace".to_owned(),
            cell_width: 8.4,
            font_size: term::DEFAULT_FONT_SIZE,
            cell_height: term::DEFAULT_CELL_HEIGHT,
        },
    )))
}

/// 一条保存记录：文件夹为空即挂在根级。
fn saved_session(name: &str, folder: &str, kind: u8, host: &str) -> SavedSession {
    SavedSession {
        name: name.to_owned(),
        folder: folder.to_owned(),
        kind,
        host: host.to_owned(),
        port: 22,
        user: "root".to_owned(),
        identity: String::new(),
        jump: String::new(),
    }
}

fn seed_session(shared: &mut Shared, screen: Screen, title: &str) {
    shared.sessions.push(Session {
        id: 1,
        title: title.to_owned(),
        kind: SessionKind::Local {
            shell: "pwsh".to_owned(),
        },
        terminal: test_terminal(),
        input: Arc::new(Mutex::new(None)),
        screen,
        connection: None,
        error: None,
    });
    shared.active = Some(1);
    shared.next_session_id = 2;
}

fn runtime_with(screen: Screen, label: &str, dialog: bool) -> (Runtime, WidgetId) {
    let mut shared = Shared {
        width: 320.0,
        height: 240.0,
        ..Shared::default()
    };
    if screen != Screen::Idle {
        seed_session(&mut shared, screen, label);
    }
    let shared = Arc::new(Mutex::new(shared));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(320, 240);
    runtime.ui_mut().set_theme(UiTheme::light());
    let config = UiConfig {
        dialog_open: dialog,
        ..UiConfig::default()
    };
    let id = runtime.mount(Root::with_config(shared, actions, config)).id;
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    (runtime, id)
}

fn walk(store: &Dom, id: Element, out: &mut Vec<Element>) {
    out.push(id);
    for child in store.children(id) {
        walk(store, *child, out);
    }
}

fn has_passive(store: &Dom, id: Element) -> bool {
    let mut nodes = Vec::new();
    walk(store, id, &mut nodes);
    nodes.iter().any(|node| {
        matches!(
            store.get(*node).map(|node| node.data()),
            Some(NodeData::TextInput { passive: true, .. })
        )
    })
}

fn find_text_node(store: &Dom, id: Element, needle: &str) -> Option<Element> {
    if matches!(
        store.get(id).map(|node| node.data()),
        Some(NodeData::Text { content, .. }) if content.contains(needle)
    ) {
        return Some(id);
    }
    store
        .children(id)
        .iter()
        .find_map(|child| find_text_node(store, *child, needle))
}

fn find_first_text_input(store: &Dom, id: Element) -> Option<Element> {
    if matches!(
        store.get(id).map(|node| node.data()),
        Some(NodeData::TextInput { .. })
    ) {
        return Some(id);
    }
    store
        .children(id)
        .iter()
        .find_map(|child| find_first_text_input(store, *child))
}

fn find_exact_text_node(store: &Dom, id: Element, text: &str) -> Option<Element> {
    if matches!(
        store.get(id).map(|node| node.data()),
        Some(NodeData::Text { content, .. }) if content.as_ref() == text
    ) {
        return Some(id);
    }
    store
        .children(id)
        .iter()
        .find_map(|child| find_exact_text_node(store, *child, text))
}

fn parent_of(store: &Dom, root: Element, target: Element) -> Option<Element> {
    if store.children(root).contains(&target) {
        return Some(root);
    }
    store
        .children(root)
        .iter()
        .find_map(|child| parent_of(store, *child, target))
}

fn click_ssh_tab(runtime: &mut Runtime) {
    let root = runtime.store().top_modal_root().expect("对话框浮层存在");
    let text = find_text_node(runtime.store(), root, "SSH").expect("SSH 页签存在");
    let tab = parent_of(runtime.store(), root, text).expect("页签行存在");
    let center = runtime
        .store()
        .get(tab)
        .expect("页签节点存在")
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(center.x, center.y);
    runtime.pointer_up(center.x, center.y);
}

fn has_terminal_image(store: &Dom, id: Element) -> bool {
    find_terminal_image(store, id).is_some()
}

fn find_terminal_image(store: &Dom, id: Element) -> Option<Element> {
    if matches!(
        store.get(id).map(|node| node.data()),
        Some(NodeData::Image {
            data,
            fit: ImageFit::Fill,
            ..
        }) if data.width > 1 && data.height > 1
    ) {
        return Some(id);
    }
    store
        .children(id)
        .iter()
        .find_map(|child| find_terminal_image(store, *child))
}

/// 节点自身或任一祖先 `display: none` 即视为不可见。
fn hidden_by_display(store: &Dom, root: Element, target: Element) -> bool {
    fn path(store: &Dom, from: Element, target: Element, stack: &mut Vec<Element>) -> bool {
        stack.push(from);
        if from == target {
            return true;
        }
        for child in store.children(from) {
            if path(store, *child, target, stack) {
                return true;
            }
        }
        stack.pop();
        false
    }
    let mut stack = Vec::new();
    if !path(store, root, target, &mut stack) {
        return true;
    }
    stack.iter().any(|node| {
        store
            .get(*node)
            .is_some_and(|node| node.style().layout.display == Display::None)
    })
}

fn has_text(store: &Dom, id: Element, needle: &str) -> bool {
    let mut nodes = Vec::new();
    walk(store, id, &mut nodes);
    nodes
        .iter()
        .any(|node| match store.get(*node).map(|node| node.data()) {
            Some(NodeData::Text { content, .. }) => content.contains(needle),
            Some(NodeData::TextInput {
                initial,
                placeholder,
                ..
            }) => initial.contains(needle) || placeholder.contains(needle),
            _ => false,
        })
}

#[test]
fn session_view_has_a_passive_capture_and_status_bar() {
    let (runtime, _) = runtime_with(Screen::Session, "lieterm | 80×24", false);
    let root = runtime.store().root();
    assert!(
        has_passive(runtime.store(), root),
        "终端画面必须有一个被动键盘捕获面"
    );
    assert!(
        has_terminal_image(runtime.store(), root),
        "终端像素必须是布局内的图像节点，而不是整窗底图"
    );
    assert!(
        has_text(runtime.store(), root, "80×24"),
        "状态栏文本必须写进 DOM"
    );
    assert!(!has_text(runtime.store(), root, "文件 > 新建连接"));
}

#[test]
fn idle_view_prompts_for_a_new_connection() {
    let (mut runtime, _) = runtime_with(Screen::Idle, "", false);
    let root = runtime.store().root();
    assert!(!runtime.focus_passive(), "没有会话时没有捕获面");
    for label in ["SSH 连接", "本地终端", "SFTP 文件", "已保存会话"] {
        assert!(
            has_text(runtime.store(), root, label),
            "欢迎页缺少快捷入口 {label}"
        );
    }
}

#[test]
fn layout_declares_toolbar_sidebar_tabs_and_command_bar() {
    let (runtime, _) = runtime_with(Screen::Session, "lieterm | 80×24", false);
    let root = runtime.store().root();
    for label in ["会话", "SFTP", "发送", "日期", "帮助"] {
        assert!(has_text(runtime.store(), root, label), "布局缺少 {label}");
    }
    let mut nodes = Vec::new();
    walk(runtime.store(), root, &mut nodes);
    let tooltips: Vec<String> = nodes
        .iter()
        .filter_map(|node| runtime.store().get(*node).and_then(|n| n.tooltip()))
        .map(|tip| tip.to_string())
        .collect();
    for needle in ["新建连接", "断开连接", "清屏", "侧栏", "SFTP"] {
        assert!(
            tooltips.iter().any(|tip| tip.contains(needle)),
            "工具栏缺少 {needle} 入口（tooltip）"
        );
    }
}

#[test]
fn dialog_is_modal_and_offers_local_and_ssh_tabs() {
    let (runtime, _) = runtime_with(Screen::Idle, "", true);
    let overlays = runtime.store().overlays();
    assert_eq!(overlays.len(), 1, "启动时对话框打开");
    assert!(overlays[0].spec.mask.is_some(), "对话框是模态的");
    let root = overlays[0].root;
    assert!(has_text(runtime.store(), root, "本地终端"));
    assert!(has_text(runtime.store(), root, "SSH"));
    assert!(has_text(runtime.store(), root, "连接"));
}

#[test]
fn dialog_groups_fields_and_hierarchizes_actions() {
    let (mut runtime, _) = runtime_with(Screen::Idle, "", true);
    let modal = runtime.store().overlays()[0].root;
    let detected = local::detect_shells();
    assert!(!detected.is_empty(), "应探测到至少一个本地 shell");
    let summary = format!("当前 Shell：{}", detected[0].name);
    for label in ["基本信息", "终端", summary.as_str()] {
        assert!(
            has_text(runtime.store(), modal, label),
            "本地页缺少 {label}"
        );
    }
    let action_style = |label: &str| {
        let text = find_exact_text_node(runtime.store(), modal, label).expect("按钮存在");
        let button = parent_of(runtime.store(), modal, text).expect("按钮父节点存在");
        let style = runtime.store().get(button).expect("按钮节点存在").style();
        (style.visual.background.a, style.layout.border.top)
    };
    let (cancel_bg, _) = action_style("取消");
    let (save_bg, save_border) = action_style("保存连接");
    let (connect_bg, _) = action_style("连接");
    assert_eq!(cancel_bg, 0u8, "取消是文字按钮，不抢主操作");
    assert_eq!(save_bg, 0u8, "保存是描边按钮");
    assert!(save_border > 0.0, "描边按钮必须有边框");
    assert!(connect_bg > 0u8, "连接是主按钮");

    let mut host = NoHost::default();
    click_ssh_tab(&mut runtime);
    runtime.run_frame(&mut host, 0.016);
    let modal = runtime.store().overlays()[0].root;
    for label in [
        "连接信息",
        "认证",
        "端口默认 22",
        "跳板机",
        "跳板密码",
        "填写主机后即可连接",
    ] {
        assert!(
            has_text(runtime.store(), modal, label),
            "SSH 页缺少 {label}"
        );
    }
}

#[test]
fn dialog_cancel_button_closes_the_overlay() {
    let (mut runtime, _) = runtime_with(Screen::Idle, "", true);
    let overlay_root = runtime.store().overlays()[0].root;
    let label = find_text_node(runtime.store(), overlay_root, "取消").expect("取消按钮存在");
    let button = parent_of(runtime.store(), overlay_root, label).expect("按钮父节点存在");
    let bounds = runtime
        .store()
        .get(button)
        .expect("按钮节点存在")
        .layout()
        .bounds();
    let x = (bounds.min_x() + bounds.max_x()) / 2.0;
    let y = (bounds.min_y() + bounds.max_y()) / 2.0;
    runtime.pointer_down(x, y);
    runtime.pointer_up(x, y);
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    assert!(
        runtime.store().overlays().is_empty(),
        "点击取消后浮层必须关闭，且不能被 tick 重新打开"
    );
}

#[test]
fn toolbar_icons_are_centered_in_their_buttons() {
    let (runtime, _) = runtime_with(Screen::Session, "probe", false);
    let mut nodes = Vec::new();
    walk(runtime.store(), runtime.store().root(), &mut nodes);
    let mut checked = 0;
    for node in nodes {
        if runtime
            .store()
            .get(node)
            .and_then(|n| n.tooltip())
            .is_none()
        {
            continue;
        }
        let button = runtime.store().get(node).unwrap().layout().bounds();
        let icon = runtime
            .store()
            .children(node)
            .iter()
            .copied()
            .find(|child| {
                matches!(
                    runtime.store().get(*child).map(|n| n.data()),
                    Some(NodeData::Icon { .. })
                )
            })
            .unwrap();
        let glyph = runtime.store().get(icon).unwrap().layout().bounds();
        let dx = ((glyph.min_x() + glyph.max_x()) - (button.min_x() + button.max_x())) / 2.0;
        let dy = ((glyph.min_y() + glyph.max_y()) - (button.min_y() + button.max_y())) / 2.0;
        assert!(
            dx.abs() < 0.6 && dy.abs() < 0.6,
            "图标偏离中心：({dx}, {dy})"
        );
        checked += 1;
    }
    assert!(checked >= 5);
}

#[test]
fn terminal_tab_bar_shows_every_session() {
    let mut shared = Shared {
        width: 640.0,
        height: 400.0,
        ..Shared::default()
    };
    seed_session(&mut shared, Screen::Session, "first");
    shared.next_session_id = 3;
    shared.sessions.push(Session {
        id: 2,
        title: "second".to_owned(),
        kind: SessionKind::Local {
            shell: "pwsh".to_owned(),
        },
        terminal: test_terminal(),
        input: Arc::new(Mutex::new(None)),
        screen: Screen::Session,
        connection: None,
        error: None,
    });
    let shared = Arc::new(Mutex::new(shared));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    let root = runtime.store().root();
    assert!(has_text(runtime.store(), root, "first"), "缺少第一个标签");
    assert!(has_text(runtime.store(), root, "second"), "缺少第二个标签");
}

/// 连接失败：标签栏仍在、错误展示在画布空态区，状态栏只保留短状态。
#[test]
fn failed_session_shows_error_outside_status_bar() {
    let mut shared = Shared {
        width: 640.0,
        height: 400.0,
        ..Shared::default()
    };
    seed_session(&mut shared, Screen::Failed, "本地 bash");
    let long_error = format!(
        "启动本地 shell 失败: Unable to spawn C:\\Program Files\\Git\\bin\\bash.exe because: {}",
        "No viable candidates found in PATH /very/long/path/entry:".repeat(6)
    );
    shared.sessions[0].error = Some(long_error.clone());
    let shared = Arc::new(Mutex::new(shared));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    let root = runtime.store().root();
    assert!(
        has_text(runtime.store(), root, "本地 bash"),
        "标签栏仍应显示会话"
    );
    assert!(
        has_text(runtime.store(), root, "连接失败"),
        "空态区应显示失败标题"
    );
    assert!(
        has_text(runtime.store(), root, "启动本地 shell 失败"),
        "失败原因应展示在内容区"
    );

    let mut nodes = Vec::new();
    walk(runtime.store(), root, &mut nodes);
    let status = nodes
        .into_iter()
        .filter_map(|node| match runtime.store().get(node).map(|n| n.data()) {
            Some(NodeData::Text { content, .. }) => Some(content.to_string()),
            _ => None,
        })
        .find(|text| text.contains("80×24") && text.contains("连接失败"))
        .expect("状态栏文本存在");
    assert!(
        !status.contains(&long_error) && status.chars().count() <= 90,
        "状态栏不应溢出长错误：{status}"
    );
    assert!(status.contains("连接失败"), "状态栏应显示短状态");
}

#[test]
fn tab_close_button_sends_close_action() {
    let mut shared = Shared {
        width: 640.0,
        height: 400.0,
        ..Shared::default()
    };
    seed_session(&mut shared, Screen::Session, "one");
    shared.sessions.push(Session {
        id: 2,
        title: "two".to_owned(),
        kind: SessionKind::Local {
            shell: "bash".to_owned(),
        },
        terminal: test_terminal(),
        input: Arc::new(Mutex::new(None)),
        screen: Screen::Session,
        connection: None,
        error: None,
    });
    shared.active = Some(2);
    shared.next_session_id = 3;
    let shared = Arc::new(Mutex::new(shared));
    let (actions, rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    let root = runtime.store().root();
    let mut nodes = Vec::new();
    walk(runtime.store(), root, &mut nodes);
    let close_nodes: Vec<Element> = nodes
        .into_iter()
        .filter(|node| {
            matches!(
                runtime.store().get(*node).map(|n| n.data()),
                Some(NodeData::Icon {
                    icon: weaveui::dom::Icon::Close,
                    ..
                })
            )
        })
        .collect();
    // 只有活动标签显示并启用关闭热区（第二个会话 id=2）。
    let close_icon = close_nodes.last().expect("活动标签关闭图标");
    let center = runtime
        .store()
        .get(*close_icon)
        .expect("图标节点")
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(center.x, center.y);
    runtime.pointer_up(center.x, center.y);
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    let mut closed = None;
    while let Ok(action) = rx.try_recv() {
        if let UiAction::CloseTab(id) = action {
            closed = Some(id);
        }
    }
    assert_eq!(closed, Some(2), "点击标签关闭按钮应发出 CloseTab(2)");
}

#[test]
fn tab_context_menu_can_duplicate_channel() {
    let mut shared = Shared {
        width: 640.0,
        height: 400.0,
        ..Shared::default()
    };
    shared.sessions.push(Session {
        id: 1,
        title: "host".to_owned(),
        kind: SessionKind::Ssh {
            options: Box::new(crate::ssh::ConnectOptions {
                host: "127.0.0.1".to_owned(),
                port: 22,
                user: "alex".to_owned(),
                password: String::new(),
                identity: None,
                jump: None,
                jump_password: String::new(),
                known_hosts: None,
                cols: 80,
                rows: 24,
            }),
        },
        terminal: test_terminal(),
        input: Arc::new(Mutex::new(None)),
        screen: Screen::Session,
        connection: None,
        error: None,
    });
    shared.active = Some(1);
    shared.next_session_id = 2;
    let shared = Arc::new(Mutex::new(shared));
    let (actions, rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    let label = find_exact_text_node(runtime.store(), runtime.store().root(), "host")
        .expect("标签文本存在");
    let tab = parent_of(runtime.store(), runtime.store().root(), label).expect("标签行存在");
    let center = runtime
        .store()
        .get(tab)
        .expect("标签节点")
        .layout()
        .bounds()
        .center();
    runtime.secondary_down(center.x, center.y);
    runtime.secondary_up(center.x, center.y);
    runtime.run_frame(&mut host, 0.016);
    assert_eq!(runtime.store().overlays().len(), 1, "标签右键应弹出菜单");
    let menu = runtime.store().overlays()[0].root;
    let row = menu_row(&runtime, menu, "复制 Channel（复用连接）");
    let center = runtime
        .store()
        .get(row)
        .expect("菜单项")
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(center.x, center.y);
    runtime.pointer_up(center.x, center.y);
    runtime.run_frame(&mut host, 0.016);
    match rx.try_recv().expect("应发出复制 Channel 动作") {
        UiAction::DuplicateChannel(1) => {}
        _ => panic!("动作不是 DuplicateChannel(1)"),
    }
}

/// 认证提示态：终端画布可见并接管键盘输入，空态遮罩不覆盖提示。
#[test]
fn auth_prompt_shows_terminal_for_password_input() {
    let mut shared = Shared {
        width: 640.0,
        height: 400.0,
        ..Shared::default()
    };
    seed_session(&mut shared, Screen::Prompt, "alex@127.0.0.1:22");
    let shared = Arc::new(Mutex::new(shared));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    let root = runtime.store().root();
    assert!(
        has_passive(runtime.store(), root),
        "认证提示态必须让终端捕获面接收键盘输入"
    );
    assert!(
        has_terminal_image(runtime.store(), root),
        "认证提示态应显示终端画布"
    );
    assert!(
        has_text(runtime.store(), root, "等待认证输入…"),
        "状态栏应提示正在等待认证输入"
    );
    assert!(
        !has_text(runtime.store(), root, "正在连接…"),
        "认证提示态不应被连接中空态遮住终端"
    );
}

/// 欢迎页快捷卡片必须真的能触发动作，而不是只画了可点击样式。
#[test]
fn welcome_quick_item_click_dispatches_action() {
    let shared = Arc::new(Mutex::new(Shared {
        width: 640.0,
        height: 400.0,
        ..Shared::default()
    }));
    let (actions, rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);

    let text = find_exact_text_node(runtime.store(), runtime.store().root(), "本地终端")
        .expect("欢迎页有本地终端入口");
    let center = runtime
        .store()
        .get(text)
        .expect("入口文本存在")
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(center.x, center.y);
    runtime.pointer_up(center.x, center.y);
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    assert!(
        matches!(rx.try_recv(), Ok(UiAction::NewLocalConnection)),
        "点击本地终端卡片应发出新建本地会话动作"
    );
}

/// 视觉探针：设置 `LIETERM_PROBE_PNG=1` 时导出失败态截图。
#[test]
fn failed_state_probe_png() {
    if std::env::var_os("LIETERM_PROBE_PNG").is_none() {
        return;
    }
    let mut shared = Shared {
        width: 640.0,
        height: 400.0,
        ..Shared::default()
    };
    seed_session(&mut shared, Screen::Failed, "本地 bash");
    shared.sessions[0].error = Some(
        "启动本地 shell 失败: Unable to spawn /usr/bin/bash because: No viable candidates found in PATH /usr/local/bin:/usr/bin:/bin".to_owned(),
    );
    let shared = Arc::new(Mutex::new(shared));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/out");
    std::fs::create_dir_all(&dir).expect("创建目录");
    let out = dir.join("failed_probe.png");
    std::fs::write(&out, runtime.frame().to_png()).expect("写 PNG");
    println!("wrote {}", out.display());
}

#[test]
fn app_header_exposes_theme_settings_and_about() {
    let (runtime, _) = runtime_with(Screen::Idle, "", false);
    let mut nodes = Vec::new();
    walk(runtime.store(), runtime.store().root(), &mut nodes);
    let tooltips: Vec<String> = nodes
        .iter()
        .filter_map(|node| runtime.store().get(*node).and_then(|n| n.tooltip()))
        .map(|tip| tip.to_string())
        .collect();
    for needle in ["主题", "设置", "关于"] {
        assert!(
            tooltips.iter().any(|tip| tip.contains(needle)),
            "顶栏缺少 {needle} 入口"
        );
    }
}

#[test]
fn sftp_sidebar_shows_a_remote_tree_with_icon_toolbar() {
    let mut listings = std::collections::HashMap::new();
    listings.insert(
        "/home".to_owned(),
        vec![
            SftpEntry {
                name: "logs".to_owned(),
                is_dir: true,
            },
            SftpEntry {
                name: "demo.txt".to_owned(),
                is_dir: false,
            },
        ],
    );
    let shared = Arc::new(Mutex::new(Shared {
        width: 320.0,
        height: 240.0,
        sftp: SftpState {
            open: true,
            path: "/home".to_owned(),
            listings,
            notice: "就绪".to_owned(),
        },
        ..Shared::default()
    }));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(320, 240);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            sidebar_tab: 1,
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);

    let root = runtime.store().root();
    for label in ["SFTP", "/home", "logs", "demo.txt", "就绪"] {
        assert!(has_text(runtime.store(), root, label), "侧边栏缺少 {label}");
    }

    // 工具栏是 4 个图标按钮，文案在 tooltip 上。
    let mut nodes = Vec::new();
    walk(runtime.store(), root, &mut nodes);
    let tooltips: Vec<String> = nodes
        .iter()
        .filter_map(|node| {
            runtime
                .store()
                .get(*node)?
                .tooltip()
                .map(|tip| tip.to_string())
        })
        .collect();
    for label in ["上一层", "上传文件", "上传文件夹", "下载"] {
        assert!(
            tooltips.iter().any(|tip| tip == label),
            "工具栏缺少 {label}"
        );
    }
}

/// SFTP 树：根已加载但收起；点目录行展开，未加载的目录按需发 List。
#[test]
fn sftp_tree_expands_and_lazily_lists_directories() {
    let mut listings = std::collections::HashMap::new();
    listings.insert(
        "/home".to_owned(),
        vec![
            SftpEntry {
                name: "logs".to_owned(),
                is_dir: true,
            },
            SftpEntry {
                name: "demo.txt".to_owned(),
                is_dir: false,
            },
        ],
    );
    let shared = Arc::new(Mutex::new(Shared {
        width: 640.0,
        height: 400.0,
        sftp: SftpState {
            open: true,
            path: "/home".to_owned(),
            listings,
            notice: "就绪".to_owned(),
        },
        ..Shared::default()
    }));
    let (actions, rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    let id = runtime
        .mount(Root::with_config(
            Arc::clone(&shared),
            actions,
            UiConfig {
                sidebar_tab: 1,
                dialog_open: false,
                ..UiConfig::default()
            },
        ))
        .id;
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);

    let root = runtime.store().root();
    let demo = find_exact_text_node(runtime.store(), root, "demo.txt").expect("文件行");
    assert!(
        hidden_by_display(runtime.store(), root, demo),
        "根目录默认收起"
    );

    let click_row = |runtime: &mut Runtime, host: &mut NoHost, label: &str| {
        let text = find_exact_text_node(runtime.store(), runtime.store().root(), label)
            .unwrap_or_else(|| panic!("找不到行 {label}"));
        let row = parent_of(runtime.store(), runtime.store().root(), text).expect("行根");
        let center = runtime
            .store()
            .get(row)
            .expect("行存在")
            .layout()
            .bounds()
            .center();
        runtime.pointer_down(center.x, center.y);
        runtime.pointer_up(center.x, center.y);
        runtime.run_frame(host, 0.016);
    };

    click_row(&mut runtime, &mut host, "/home");
    // 行主体单击既展开也选中：目录可被下载按钮取用。
    assert_eq!(
        runtime
            .component_mut::<Root>(id)
            .expect("界面存在")
            .sftp_selected
            .clone(),
        Some(("/home".to_owned(), true)),
        "点目录行应同时选中它"
    );
    let demo = find_exact_text_node(runtime.store(), runtime.store().root(), "demo.txt")
        .expect("文件行仍在");
    assert!(
        !hidden_by_display(runtime.store(), runtime.store().root(), demo),
        "展开根目录后子行可见"
    );

    // 未加载过的目录：展开时请求一次 List。
    click_row(&mut runtime, &mut host, "logs");
    match rx.try_recv() {
        Ok(UiAction::SftpAction(crate::sftp::SftpAction::List(path))) => {
            assert_eq!(path, "/home/logs")
        }
        Ok(_) => panic!("展开目录只应发 List"),
        Err(_) => panic!("展开未加载目录应发出 List"),
    }
}

/// 侧栏两页互斥显示时不能重建 body：终端一旦重新挂载就会闪一下。
#[test]
fn switching_sidebar_tab_keeps_the_terminal_mounted() {
    let shared = Arc::new(Mutex::new(Shared {
        width: 640.0,
        height: 400.0,
        ..Shared::default()
    }));
    if let Ok(mut shared) = shared.lock() {
        seed_session(&mut shared, Screen::Session, "term");
    }
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        Arc::clone(&shared),
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);

    let image = find_terminal_image(runtime.store(), runtime.store().root()).expect("终端图像节点");
    let sftp_toolbar = |runtime: &Runtime| {
        let mut nodes = Vec::new();
        walk(runtime.store(), runtime.store().root(), &mut nodes);
        nodes
            .into_iter()
            .find(|node| {
                runtime
                    .store()
                    .get(*node)
                    .and_then(|data| data.tooltip())
                    .is_some_and(|tip| tip.as_ref() == "上一层")
            })
            .expect("SFTP 页的工具栏")
    };
    assert!(
        hidden_by_display(
            runtime.store(),
            runtime.store().root(),
            sftp_toolbar(&runtime)
        ),
        "初始停在会话页"
    );

    // 走真实路径：点击侧栏「SFTP」页签（XML on-change → SwitchSidebarTab 动作）。
    let tab_row = find_exact_text_node(runtime.store(), runtime.store().root(), "SFTP")
        .and_then(|text| runtime.store().parent_of(text))
        .expect("SFTP 页签");
    let tab_center = runtime
        .store()
        .get(tab_row)
        .expect("页签存在")
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(tab_center.x, tab_center.y);
    runtime.pointer_up(tab_center.x, tab_center.y);
    runtime.run_frame(&mut host, 0.016);
    assert!(
        runtime.store().get(image).is_some(),
        "切到 SFTP 页不能重建终端画面"
    );
    assert!(
        !hidden_by_display(
            runtime.store(),
            runtime.store().root(),
            sftp_toolbar(&runtime)
        ),
        "切到 SFTP 页后工具栏应可见"
    );

    // 走真实路径：点击「会话」页签切回（在页签容器内找，避开菜单栏同名项）。
    let tabs_container = runtime.store().parent_of(tab_row).expect("页签容器");
    let session_tab = find_exact_text_node(runtime.store(), tabs_container, "会话")
        .and_then(|text| runtime.store().parent_of(text))
        .expect("会话页签");
    let session_center = runtime
        .store()
        .get(session_tab)
        .expect("页签存在")
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(session_center.x, session_center.y);
    runtime.pointer_up(session_center.x, session_center.y);
    runtime.run_frame(&mut host, 0.016);
    assert!(
        runtime.store().get(image).is_some(),
        "切回会话页同样不能重建终端画面"
    );
    assert!(
        hidden_by_display(
            runtime.store(),
            runtime.store().root(),
            sftp_toolbar(&runtime)
        ),
        "切回会话页后 SFTP 页隐藏"
    );
}

#[test]
fn add_folder_rejects_blank_and_duplicate_names() {
    let mut folders = vec!["服务器".to_owned()];
    assert!(!storage::add_folder(&mut folders, "  "), "空名不建");
    assert!(!storage::add_folder(&mut folders, "服务器"), "同名不重复");
    assert!(
        storage::add_folder(&mut folders, " 本地 "),
        "名字两端空白会被裁掉"
    );
    assert_eq!(folders, vec!["服务器".to_owned(), "本地".to_owned()]);
}

/// 会话树：文件夹在根、会话挂在文件夹下，点文件夹行展开。
#[test]
fn saved_sessions_render_as_a_tree_under_their_folder() {
    let shared = Arc::new(Mutex::new(Shared {
        width: 640.0,
        height: 400.0,
        folders: vec!["服务器".to_owned()],
        saved: vec![
            saved_session("prod", "服务器", 1, "example.com"),
            saved_session("pwsh", "", 0, "pwsh"),
        ],
        ..Shared::default()
    }));
    if let Ok(mut shared) = shared.lock() {
        seed_session(&mut shared, Screen::Session, "term");
    }
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);

    let root = runtime.store().root();
    let prod = find_exact_text_node(runtime.store(), root, "prod").expect("文件夹里的会话行");
    assert!(
        hidden_by_display(runtime.store(), root, prod),
        "文件夹默认收起，子行隐藏"
    );
    let pwsh = find_exact_text_node(runtime.store(), root, "pwsh").expect("根级会话行");
    assert!(
        !hidden_by_display(runtime.store(), root, pwsh),
        "根级会话直接可见"
    );

    // 文件夹行（箭头之外的区域）单击即展开。
    let folder_text = find_exact_text_node(runtime.store(), root, "服务器").expect("文件夹行");
    let row = parent_of(runtime.store(), root, folder_text).expect("文件夹行根");
    let center = runtime
        .store()
        .get(row)
        .expect("行存在")
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(center.x, center.y);
    runtime.pointer_up(center.x, center.y);
    runtime.run_frame(&mut host, 0.016);

    let prod = find_exact_text_node(runtime.store(), root, "prod").expect("会话行仍在");
    assert!(
        !hidden_by_display(runtime.store(), root, prod),
        "展开后子行可见"
    );
}

/// 会话行双击连接：走 `connect_saved`，行为与旧的平铺列表一致。
#[test]
fn double_clicking_a_saved_session_opens_it() {
    let shared = Arc::new(Mutex::new(Shared {
        width: 640.0,
        height: 400.0,
        saved: vec![saved_session("pwsh", "", 0, "pwsh")],
        ..Shared::default()
    }));
    if let Ok(mut shared) = shared.lock() {
        seed_session(&mut shared, Screen::Session, "term");
    }
    let (actions, rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);

    let root = runtime.store().root();
    let text = find_exact_text_node(runtime.store(), root, "pwsh").expect("会话行");
    let row = parent_of(runtime.store(), root, text).expect("会话行根");
    let center = runtime
        .store()
        .get(row)
        .expect("行存在")
        .layout()
        .bounds()
        .center();
    for _ in 0..2 {
        runtime.pointer_down(center.x, center.y);
        runtime.pointer_up(center.x, center.y);
        runtime.run_frame(&mut host, 0.016);
    }
    let mut count = 0;
    while let Ok(action) = rx.try_recv() {
        assert!(
            matches!(action, UiAction::OpenLocal { shell } if shell == "pwsh"),
            "双击只应发起本地连接"
        );
        count += 1;
    }
    assert_eq!(count, 1, "双击应恰好发起一次连接");
}

/// 点 SFTP 目录箭头（非行主体）应展开一次：Tree 自己翻转，宿主只同步展开记录。
#[test]
fn clicking_a_sftp_dir_arrow_expands_it_once() {
    let mut listings = std::collections::HashMap::new();
    listings.insert(
        "/home".to_owned(),
        vec![SftpEntry {
            name: "logs".to_owned(),
            is_dir: true,
        }],
    );
    listings.insert(
        "/home/logs".to_owned(),
        vec![SftpEntry {
            name: "a.log".to_owned(),
            is_dir: false,
        }],
    );
    let shared = Arc::new(Mutex::new(Shared {
        width: 320.0,
        height: 240.0,
        sftp: SftpState {
            open: true,
            path: "/home".to_owned(),
            listings,
            notice: "就绪".to_owned(),
        },
        ..Shared::default()
    }));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(320, 240);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            sidebar_tab: 1,
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);

    let root = runtime.store().root();
    let bounds_of = |runtime: &Runtime, node: Element| {
        runtime
            .store()
            .get(node)
            .expect("节点存在")
            .layout()
            .bounds()
    };
    let click_at = |runtime: &mut Runtime, host: &mut NoHost, x: f64, y: f64| {
        runtime.pointer_down(x, y);
        runtime.pointer_up(x, y);
        runtime.run_frame(host, 0.016);
    };

    // 根目录初始收起：先点行主体展开，logs 行才可见（隐藏行盒为零，点不到箭头）。
    let home = find_exact_text_node(runtime.store(), root, "/home").expect("根目录行");
    let home_row = parent_of(runtime.store(), root, home).expect("根目录行根");
    let home_center = bounds_of(&runtime, home_row).center();
    click_at(&mut runtime, &mut host, home_center.x, home_center.y);

    let logs = find_exact_text_node(runtime.store(), root, "logs").expect("目录行");
    let row = parent_of(runtime.store(), root, logs).expect("目录行根");
    // 箭头是行的第一个子节点（Div 容器；Chevron Icon 不参与命中）。
    let arrow = *runtime.store().children(row).first().expect("箭头容器");
    let arrow_center = bounds_of(&runtime, arrow).center();

    click_at(&mut runtime, &mut host, arrow_center.x, arrow_center.y);
    let a_log = find_exact_text_node(runtime.store(), root, "a.log").expect("子项存在");
    assert!(
        !hidden_by_display(runtime.store(), root, a_log),
        "点一次箭头应展开目录，子项可见"
    );

    click_at(&mut runtime, &mut host, arrow_center.x, arrow_center.y);
    assert!(
        hidden_by_display(runtime.store(), root, a_log),
        "再点一次应收起目录"
    );
}

/// 连接对话框提供文件夹选择：默认根目录。
#[test]
fn dialog_offers_a_folder_selector() {
    let (runtime, _) = runtime_with(Screen::Idle, "", true);
    let modal = runtime.store().overlays()[0].root;
    assert!(has_text(runtime.store(), modal, "文件夹"), "缺少文件夹标签");
    assert!(
        has_text(runtime.store(), modal, "（根目录）"),
        "默认应显示根目录选项"
    );
}

/// 在终端画面上拖选：指针坐标要换成格坐标，选中文本可复制。
#[test]
fn dragging_over_the_terminal_selects_text() {
    let shared = Arc::new(Mutex::new(Shared {
        width: 640.0,
        height: 400.0,
        ..Shared::default()
    }));
    if let Ok(mut shared) = shared.lock() {
        seed_session(&mut shared, Screen::Session, "term");
        let terminal = Arc::clone(&shared.sessions[0].terminal);
        terminal
            .lock()
            .expect("终端锁")
            .advance(b"hello world\r\nsecond line");
    }
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        Arc::clone(&shared),
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);

    let image = find_terminal_image(runtime.store(), runtime.store().root()).expect("终端画面");
    let bounds = runtime
        .store()
        .get(image)
        .expect("图像存在")
        .layout()
        .bounds();
    let cell = shared
        .lock()
        .expect("共享状态")
        .sessions
        .first()
        .map(|session| session.terminal.lock().expect("终端锁").cell_width())
        .expect("会话存在");
    let y = bounds.min_y() + 9.0;
    runtime.pointer_down(bounds.min_x() + 1.0, y);
    runtime.run_frame(&mut host, 0.016);
    runtime.pointer_move(bounds.min_x() + 4.0 * cell + 1.0, y);
    runtime.run_frame(&mut host, 0.016);
    runtime.pointer_up(bounds.min_x() + 4.0 * cell + 1.0, y);
    runtime.run_frame(&mut host, 0.016);

    let text = shared
        .lock()
        .expect("共享状态")
        .sessions
        .first()
        .expect("会话存在")
        .terminal
        .lock()
        .expect("终端锁")
        .selection_text();
    assert_eq!(text, "hello", "拖过前五格应选中 hello");
}

/// 右键菜单：有选区时「复制」可用，点选后把选区文本写入剪贴板。
#[test]
fn right_click_menu_copies_the_selected_text() {
    let (shared, mut runtime, mut host) = session_runtime(b"hello world");
    let bounds = terminal_bounds(&runtime);
    drag_select(&mut runtime, &mut host, &shared, bounds, "hello");

    runtime.secondary_down(bounds.min_x() + 20.0, bounds.min_y() + 9.0);
    runtime.secondary_up(bounds.min_x() + 20.0, bounds.min_y() + 9.0);
    runtime.run_frame(&mut host, 0.016);
    assert_eq!(runtime.store().overlays().len(), 1, "右键应打开菜单");
    let menu = runtime.store().overlays()[0].root;
    assert!(has_text(runtime.store(), menu, "复制"), "菜单缺少复制项");

    let copy_row = menu_row(&runtime, menu, "复制");
    let center = runtime
        .store()
        .get(copy_row)
        .expect("复制项存在")
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(center.x, center.y);
    runtime.pointer_up(center.x, center.y);
    runtime.run_frame(&mut host, 0.016);
    assert_eq!(host.clipboard.as_deref(), Some("hello"), "应复制选区文本");
    assert!(runtime.store().overlays().is_empty(), "选中后菜单收起");
}

/// 没有选区时右键菜单不出现「复制」，只显示「粘贴」「选择全部」。
#[test]
fn right_click_menu_hides_copy_without_a_selection() {
    let (_shared, mut runtime, mut host) = session_runtime(b"hello world");
    let bounds = terminal_bounds(&runtime);

    runtime.secondary_down(bounds.min_x() + 20.0, bounds.min_y() + 9.0);
    runtime.secondary_up(bounds.min_x() + 20.0, bounds.min_y() + 9.0);
    runtime.run_frame(&mut host, 0.016);
    assert_eq!(runtime.store().overlays().len(), 1, "右键应打开菜单");
    let menu = runtime.store().overlays()[0].root;
    assert!(
        !has_text(runtime.store(), menu, "复制"),
        "无选区不应出现复制项"
    );
    assert!(has_text(runtime.store(), menu, "粘贴"), "菜单缺少粘贴项");
    assert!(
        has_text(runtime.store(), menu, "选择全部"),
        "菜单缺少选择全部项"
    );
}

/// 右键粘贴：把剪贴板内容按换行规则写入当前会话输入；bracketed paste 模式保留原文并包裹。
#[test]
fn right_click_menu_pastes_clipboard_into_session() {
    let (shared, mut runtime, mut host) = session_runtime(b"hello world");
    let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel();
    if let Ok(mut shared) = shared.lock()
        && let Some(session) = shared.sessions.first_mut()
        && let Ok(mut slot) = session.input.lock()
    {
        *slot = Some(input_tx);
    }
    let bounds = terminal_bounds(&runtime);
    crate::terminal_view::set_test_clipboard(Some("echo hi\nthere\r\n"));

    runtime.secondary_down(bounds.min_x() + 20.0, bounds.min_y() + 9.0);
    runtime.secondary_up(bounds.min_x() + 20.0, bounds.min_y() + 9.0);
    runtime.run_frame(&mut host, 0.016);
    let paste_row = menu_row(&runtime, runtime.store().overlays()[0].root, "粘贴");
    let center = runtime
        .store()
        .get(paste_row)
        .expect("粘贴项存在")
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(center.x, center.y);
    runtime.pointer_up(center.x, center.y);
    runtime.run_frame(&mut host, 0.016);
    match input_rx.try_recv().expect("粘贴应写入会话输入") {
        crate::app::UiEvent::Input(bytes) => {
            assert_eq!(bytes, b"echo hi\rthere\r", "普通粘贴应归一化换行");
        }
        other => panic!("输入事件类型不符：{other:?}"),
    }
    assert!(runtime.store().overlays().is_empty(), "粘贴后菜单收起");

    // 终端开启 bracketed paste 后保留原文并包上 2004 起止序列。
    if let Ok(shared) = shared.lock()
        && let Some(session) = shared.sessions.first()
    {
        session
            .terminal
            .lock()
            .expect("终端锁")
            .advance(b"\x1b[?2004h");
    }
    crate::terminal_view::set_test_clipboard(Some("a\nb"));
    runtime.secondary_down(bounds.min_x() + 20.0, bounds.min_y() + 9.0);
    runtime.secondary_up(bounds.min_x() + 20.0, bounds.min_y() + 9.0);
    runtime.run_frame(&mut host, 0.016);
    let paste_row = menu_row(&runtime, runtime.store().overlays()[0].root, "粘贴");
    let center = runtime
        .store()
        .get(paste_row)
        .expect("粘贴项存在")
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(center.x, center.y);
    runtime.pointer_up(center.x, center.y);
    runtime.run_frame(&mut host, 0.016);
    match input_rx.try_recv().expect("bracketed 粘贴应写入会话输入") {
        crate::app::UiEvent::Input(bytes) => {
            assert_eq!(bytes, b"\x1b[200~a\nb\x1b[201~");
        }
        other => panic!("输入事件类型不符：{other:?}"),
    }
    crate::terminal_view::set_test_clipboard(None);
}

/// 右键「选择全部」选中终端内容；随后菜单才出现「复制」，且顺序为复制/粘贴/选择全部。
#[test]
fn right_click_menu_select_all_enables_copy() {
    let (shared, mut runtime, mut host) = session_runtime(b"hello world\r\nsecond line");
    let bounds = terminal_bounds(&runtime);

    runtime.secondary_down(bounds.min_x() + 20.0, bounds.min_y() + 9.0);
    runtime.secondary_up(bounds.min_x() + 20.0, bounds.min_y() + 9.0);
    runtime.run_frame(&mut host, 0.016);
    let select_row = menu_row(&runtime, runtime.store().overlays()[0].root, "选择全部");
    let center = runtime
        .store()
        .get(select_row)
        .expect("选择全部项存在")
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(center.x, center.y);
    runtime.pointer_up(center.x, center.y);
    runtime.run_frame(&mut host, 0.016);

    let selected = shared
        .lock()
        .expect("共享状态")
        .sessions
        .first()
        .expect("会话存在")
        .terminal
        .lock()
        .expect("终端锁")
        .selection_text();
    assert_eq!(selected, "hello world\nsecond line");

    runtime.secondary_down(bounds.min_x() + 20.0, bounds.min_y() + 9.0);
    runtime.secondary_up(bounds.min_x() + 20.0, bounds.min_y() + 9.0);
    runtime.run_frame(&mut host, 0.016);
    let menu = runtime.store().overlays()[0].root;
    let y = |label: &str| {
        runtime
            .store()
            .get(menu_row(&runtime, menu, label))
            .expect("菜单项存在")
            .layout()
            .bounds()
            .min_y()
    };
    assert!(
        has_text(runtime.store(), menu, "复制"),
        "有选区应出现复制项"
    );
    assert!(y("复制") < y("粘贴"), "复制应排在粘贴之前");
    assert!(y("粘贴") < y("选择全部"), "粘贴应排在选择全部之前");
}

/// 会话页运行时：终端里有 `bytes` 输出，已跑两帧完成布局。
fn session_runtime(bytes: &[u8]) -> (Arc<Mutex<Shared>>, Runtime, NoHost) {
    let shared = Arc::new(Mutex::new(Shared {
        width: 640.0,
        height: 400.0,
        ..Shared::default()
    }));
    if let Ok(mut shared) = shared.lock() {
        seed_session(&mut shared, Screen::Session, "term");
        let terminal = Arc::clone(&shared.sessions[0].terminal);
        terminal.lock().expect("终端锁").advance(bytes);
    }
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        Arc::clone(&shared),
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    (shared, runtime, host)
}

fn terminal_bounds(runtime: &Runtime) -> weaveui::geom::Rect {
    let image = find_terminal_image(runtime.store(), runtime.store().root()).expect("终端画面");
    runtime
        .store()
        .get(image)
        .expect("图像存在")
        .layout()
        .bounds()
}

/// 在终端首行拖过 `want` 个字符，返回选中的文本。
fn drag_select(
    runtime: &mut Runtime,
    host: &mut NoHost,
    shared: &Arc<Mutex<Shared>>,
    bounds: weaveui::geom::Rect,
    want: &str,
) -> String {
    let cell = shared
        .lock()
        .expect("共享状态")
        .sessions
        .first()
        .map(|session| session.terminal.lock().expect("终端锁").cell_width())
        .expect("会话存在");
    let y = bounds.min_y() + 9.0;
    runtime.pointer_down(bounds.min_x() + 1.0, y);
    runtime.run_frame(host, 0.016);
    let x = bounds.min_x() + (want.chars().count() as f64 - 0.5) * cell;
    runtime.pointer_move(x, y);
    runtime.run_frame(host, 0.016);
    runtime.pointer_up(x, y);
    runtime.run_frame(host, 0.016);

    let text = shared
        .lock()
        .expect("共享状态")
        .sessions
        .first()
        .expect("会话存在")
        .terminal
        .lock()
        .expect("终端锁")
        .selection_text();
    assert_eq!(text, want, "拖选文本不符");
    text
}

/// 菜单里文本为 `label` 的那一行（行根参与命中，文本本身不参与）。
fn menu_row(runtime: &Runtime, menu: Element, label: &str) -> Element {
    let text = find_exact_text_node(runtime.store(), menu, label).expect("菜单项文本");
    runtime
        .store()
        .parent_of(text)
        .expect("菜单项文本应有行父节点")
}

/// 视觉探针：设置 `LIETERM_PROBE_PNG=1` 时导出会话画面截图。
#[test]
fn terminal_probe_png() {
    if std::env::var_os("LIETERM_PROBE_PNG").is_none() {
        return;
    }
    let shared = Arc::new(Mutex::new(Shared {
        width: 640.0,
        height: 400.0,
        folders: vec!["服务器".to_owned()],
        saved: vec![
            saved_session("prod", "服务器", 1, "example.com"),
            saved_session("pwsh", "", 0, "pwsh"),
        ],

        ..Shared::default()
    }));
    {
        let mut shared = shared.lock().expect("共享状态");
        if shared.active.is_none() {
            seed_session(&mut shared, Screen::Session, "probe");
        }
        // 探针里放一点真实输出 + 一段选区，用来核对光标与高亮对齐。
        if let Some(session) = shared.sessions.first() {
            let mut terminal = session.terminal.lock().expect("终端锁");
            terminal.advance(b"$ echo hello\r\nhello\r\n$ ");
            let end = terminal.position_at(4.0 * 8.4 + 1.0, 19.0 + 9.0);
            let start = terminal.position_at(0.0, 0.0);
            terminal.begin_selection(start);
            terminal.extend_selection(end);
        }
    }
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);

    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/out");
    std::fs::create_dir_all(&dir).expect("创建目录");
    let out = dir.join("terminal_probe.png");
    std::fs::write(&out, runtime.frame().to_png()).expect("写 PNG");
    println!("wrote {}", out.display());
}

/// 视觉探针：设置 `LIETERM_PROBE_PNG=1` 时导出连接对话框截图。

#[test]
fn dialog_ssh_fields_reach_connect_options() {
    use weaveui::dom::NodeData;
    let shared = Arc::new(Mutex::new(Shared {
        width: 640.0,
        height: 400.0,
        ..Shared::default()
    }));
    let (actions, rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            dialog_open: true,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    click_ssh_tab(&mut runtime);
    runtime.run_frame(&mut host, 0.016);
    let modal = runtime.store().top_modal_root().expect("modal");
    let mut nodes = Vec::new();
    walk(runtime.store(), modal, &mut nodes);
    let inputs: Vec<Element> = nodes
        .into_iter()
        .filter(|node| {
            matches!(
                runtime.store().get(*node).map(|n| n.data()),
                Some(NodeData::TextInput { .. })
            ) && runtime
                .store()
                .get(*node)
                .unwrap()
                .layout()
                .bounds()
                .height()
                > 0.0
        })
        .collect();
    assert_eq!(inputs.len(), 9, "本地名称 + SSH 8 个输入框");
    // inputs[0] 是隐藏本地页残留布局的 local_name；SSH 页 1..=8：
    // 名称/主机/端口/跳板机/用户/密码/密钥/跳板密码。
    let ssh_inputs = &inputs[1..];
    let values = [
        "local",
        "127.0.0.1",
        "",
        "ops@bastion:2222",
        "alex",
        "pw123",
        "~/.ssh/id_ed25519",
        "jump-pw",
    ];
    for (node, value) in ssh_inputs.iter().zip(values) {
        let bounds = runtime.store().get(*node).unwrap().layout().bounds();
        let center = bounds.center();
        runtime.pointer_down(center.x, center.y);
        runtime.pointer_up(center.x, center.y);
        for ch in value.chars() {
            runtime.key(&ch.to_string(), Some(&ch.to_string()), false, false);
        }
        runtime.run_frame(&mut host, 0.016);
    }
    let label = find_exact_text_node(runtime.store(), modal, "连接").expect("连接按钮");
    let button = parent_of(runtime.store(), modal, label).expect("按钮父节点");
    let bounds = runtime
        .store()
        .get(button)
        .unwrap()
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(bounds.x, bounds.y);
    runtime.pointer_up(bounds.x, bounds.y);
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    match rx.try_recv().expect("连接动作") {
        UiAction::OpenSsh { options } => {
            assert_eq!(options.host, "127.0.0.1");
            assert_eq!(options.port, 22);
            assert_eq!(options.user, "alex");
            assert_eq!(options.password, "pw123");
            assert_eq!(options.identity.as_deref(), Some("~/.ssh/id_ed25519"));
            assert_eq!(options.jump.as_deref(), Some("ops@bastion:2222"));
            assert_eq!(options.jump_password, "jump-pw");
        }
        _ => panic!("预期 OpenSsh 动作"),
    }
}

#[test]
fn dialog_probe_png() {
    if std::env::var_os("LIETERM_PROBE_PNG").is_none() {
        return;
    }
    let shared = Arc::new(Mutex::new(Shared {
        width: 640.0,
        height: 400.0,
        ..Shared::default()
    }));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::new(shared, actions));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);

    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/out");
    std::fs::create_dir_all(&dir).expect("创建目录");
    let out = dir.join("dialog_probe.png");
    std::fs::write(&out, runtime.frame().to_png()).expect("写 PNG");
    println!("wrote {}", out.display());

    // 切到 SSH 页，检查分组标题、连接摘要与三个字段区。
    click_ssh_tab(&mut runtime);
    runtime.run_frame(&mut host, 0.016);
    let out = dir.join("dialog_ssh_probe.png");
    std::fs::write(&out, runtime.frame().to_png()).expect("写 PNG");
    println!("wrote {}", out.display());

    // 无对话框的一帧：遮罩不覆盖菜单栏，直接看标题是否占满宽度、底色是否为深色。
    let shared = Arc::new(Mutex::new(Shared {
        width: 480.0,
        height: 320.0,
        ..Shared::default()
    }));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        shared,
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    runtime.run_frame(&mut host, 0.016);
    let out = dir.join("menu_bar_probe.png");
    std::fs::write(&out, runtime.frame().to_png()).expect("写 PNG");
    println!("wrote {}", out.display());
}

#[test]
fn wheel_scrolls_the_active_terminal() {
    let mut shared = Shared {
        width: 320.0,
        height: 240.0,
        ..Shared::default()
    };
    seed_session(&mut shared, Screen::Session, "term");
    let terminal = Arc::clone(&shared.sessions[0].terminal);
    {
        let mut terminal = terminal.lock().expect("terminal");
        let mut bytes = Vec::new();
        for index in 0..200 {
            bytes.extend_from_slice(format!("line {index}\r\n").as_bytes());
        }
        terminal.advance(&bytes);
    }
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(320, 240);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        Arc::new(Mutex::new(shared)),
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    assert!(runtime.focus_passive(), "终端会话应提供被动捕获面");
    assert_eq!(terminal.lock().expect("terminal").display_offset(), 0);

    // 纵向 -24（正 = 内容上移）按 19px 行高换算成向上翻一行。
    runtime.wheel(9.0, -24.0);
    runtime.run_frame(&mut host, 0.016);
    assert_eq!(
        terminal.lock().expect("terminal").display_offset(),
        1,
        "滚轮只取纵轴，并按单元格高度换算成回滚行数"
    );
}

#[test]
fn keys_on_the_capture_are_encoded_and_sent_to_the_session() {
    let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut shared = Shared {
        width: 320.0,
        height: 240.0,
        ..Shared::default()
    };
    seed_session(&mut shared, Screen::Session, "term");
    *shared.sessions[0].input.lock().expect("input slot") = Some(input_tx);
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(320, 240);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount(Root::with_config(
        Arc::new(Mutex::new(shared)),
        actions,
        UiConfig {
            dialog_open: false,
            ..UiConfig::default()
        },
    ));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    assert!(runtime.focus_passive(), "终端会话应提供被动捕获面");

    runtime.key("ArrowUp", None, false, false);
    runtime.run_frame(&mut host, 0.016);
    // 布局后回调会先发一次 Resize，按键应排在其后。
    let mut input = None;
    while let Ok(event) = input_rx.try_recv() {
        if let crate::app::UiEvent::Input(bytes) = event {
            input = Some(bytes);
        }
    }
    assert_eq!(input.expect("按键应写进会话输入通道"), b"\x1b[A".to_vec());
}

#[test]
fn terminal_queries_are_answered_on_the_session_input_channel() {
    let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut shared = Shared::default();
    seed_session(&mut shared, Screen::Session, "fish");
    *shared.sessions[0].input.lock().expect("input slot") = Some(input_tx);

    write_terminal_output(&shared.sessions[0], b"\x1b[?u\x1b]11;?\x1b\\\x1b[0c");

    let mut replies = Vec::new();
    while let Ok(UiEvent::Input(bytes)) = input_rx.try_recv() {
        replies.extend_from_slice(&bytes);
    }
    assert!(
        replies.windows(3).any(|w| w == b"?6c"),
        "fish 的 Primary DA 查询应写回应答: {:?}",
        String::from_utf8_lossy(&replies)
    );
    assert!(
        replies.windows(7).any(|w| w == b"rgb:1c1"),
        "背景色查询也应得到 rgb 应答: {:?}",
        String::from_utf8_lossy(&replies)
    );
}

#[test]
fn dialog_uses_select_for_local_shell() {
    let (mut runtime, _) = runtime_with(Screen::Idle, "", true);
    let mut host = NoHost::default();
    let modal = runtime.store().overlays()[0].root;
    let shells = local::detect_shells();
    assert!(!shells.is_empty(), "应探测到至少一个本地 shell");
    let first = &shells[0];
    let trigger_label = find_exact_text_node(runtime.store(), modal, &first.name)
        .expect("Select 应显示探测到的默认 Shell");
    let trigger = parent_of(runtime.store(), modal, trigger_label).expect("Select 触发器存在");
    let name_label = find_exact_text_node(runtime.store(), modal, "名称").expect("名称字段存在");
    let name_box = parent_of(runtime.store(), modal, name_label).expect("标签容器存在");
    let name_row = parent_of(runtime.store(), modal, name_box).expect("字段行存在");
    let name_input = find_first_text_input(runtime.store(), name_row).expect("名称输入框存在");
    let trigger_width = runtime
        .store()
        .get(trigger)
        .unwrap()
        .layout()
        .bounds()
        .width();
    let name_width = runtime
        .store()
        .get(name_input)
        .unwrap()
        .layout()
        .bounds()
        .width();
    assert!(
        (trigger_width - name_width).abs() < 0.5,
        "Select 宽度必须与第一行输入框对齐：select={trigger_width} name={name_width}"
    );
    let center = runtime
        .store()
        .get(trigger)
        .unwrap()
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(center.x, center.y);
    runtime.pointer_up(center.x, center.y);
    runtime.run_frame(&mut host, 0.016);
    assert_eq!(runtime.store().overlays().len(), 2, "Select 应展开独立浮层");

    let menu = runtime.store().overlays()[1].root;
    let target = shells.get(1).unwrap_or(first);
    let option_label =
        find_exact_text_node(runtime.store(), menu, &target.name).expect("探测到的选项存在");
    let option = parent_of(runtime.store(), menu, option_label).expect("选项行存在");
    let center = runtime
        .store()
        .get(option)
        .unwrap()
        .layout()
        .bounds()
        .center();
    runtime.pointer_down(center.x, center.y);
    runtime.pointer_up(center.x, center.y);
    runtime.run_frame(&mut host, 0.016);

    assert_eq!(
        runtime.store().overlays().len(),
        1,
        "选中后 Select 浮层收起"
    );
    let modal = runtime.store().overlays()[0].root;
    assert!(
        has_text(
            runtime.store(),
            modal,
            &format!("当前 Shell：{}", target.name)
        ),
        "摘要应跟随 Select 的选择更新"
    );
}

#[test]
fn dialog_button_hover_changes_background() {
    let (mut runtime, _) = runtime_with(Screen::Idle, "", true);
    let mut host = NoHost::default();
    let modal = runtime.store().overlays()[0].root;
    let label = find_exact_text_node(runtime.store(), modal, "连接").expect("连接按钮存在");
    let button = parent_of(runtime.store(), modal, label).expect("按钮父节点存在");
    let background = |runtime: &Runtime| {
        runtime
            .store()
            .get(button)
            .unwrap()
            .style()
            .visual
            .background
    };
    let base = background(&runtime);
    let center = runtime
        .store()
        .get(button)
        .unwrap()
        .layout()
        .bounds()
        .center();
    runtime.pointer_move(center.x, center.y);
    runtime.run_frame(&mut host, 0.016);
    let hovered = background(&runtime);
    assert_ne!(base, hovered, "指针进入按钮后应写入 hover 样式");

    runtime.pointer_move(1.0, 1.0);
    runtime.run_frame(&mut host, 0.016);
    assert_eq!(background(&runtime), base, "指针离开后应恢复默认样式");
}
