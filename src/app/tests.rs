//! retained UI 的结构测试：离屏跑一帧，直接检查 DOM 与浮层。

use std::sync::{Arc, Mutex, mpsc as std_mpsc};

use zzzui::dom::{Dom, ImageFit, NodeData, NodeId};
use zzzui::id::WidgetId;
use zzzui::runtime::{NoHost, Runtime};
use zzzui::widget::UiTheme;

use super::*;

fn test_terminal() -> Arc<Mutex<Terminal>> {
    Arc::new(Mutex::new(Terminal::new(
        80,
        24,
        "monospace".to_owned(),
        8.4,
    )))
}

fn seed_session(shared: &mut Shared, screen: Screen, title: &str) {
    let input: InputSlot = Arc::new(Mutex::new(None));
    shared.sessions.push(Session {
        id: 1,
        title: title.to_owned(),
        kind: SessionKind::Local {
            shell: "pwsh".to_owned(),
        },
        terminal: test_terminal(),
        input: Arc::clone(&input),
        screen,
        dirty: true,
    });
    shared.active = Some(1);
    shared.next_session_id = 2;
    shared.screen = screen;
    shared.label = title.to_owned();
    shared.input = input;
}

fn runtime_with(screen: Screen, status: &str, dialog: bool) -> (Runtime, WidgetId) {
    let mut shared = Shared {
        screen,
        width: 320.0,
        height: 240.0,
        status: status.to_owned(),
        dialog_open: dialog,
        ..Shared::default()
    };
    if screen != Screen::Idle {
        seed_session(&mut shared, screen, status);
    }
    let shared = Arc::new(Mutex::new(shared));
    if let Ok(mut shared) = shared.lock()
        && shared.screen == Screen::Session
        && shared.active.is_none()
    {
        let (screen, title) = (shared.screen, shared.label.clone());
        seed_session(&mut shared, screen, &title);
    }
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(320, 240);
    runtime.ui_mut().set_theme(UiTheme::light());
    let id = runtime.mount_widget(Root::new(shared, actions)).id;
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    (runtime, id)
}

fn walk(store: &Dom, id: NodeId, out: &mut Vec<NodeId>) {
    out.push(id);
    for child in store.children(id) {
        walk(store, *child, out);
    }
}

fn has_passive(store: &Dom, id: NodeId) -> bool {
    let mut nodes = Vec::new();
    walk(store, id, &mut nodes);
    nodes.iter().any(|node| {
        matches!(
            store.get(*node).map(|node| node.data()),
            Some(NodeData::TextInput { passive: true, .. })
        )
    })
}

fn find_text_node(store: &Dom, id: NodeId, needle: &str) -> Option<NodeId> {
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

fn parent_of(store: &Dom, root: NodeId, target: NodeId) -> Option<NodeId> {
    if store.children(root).contains(&target) {
        return Some(root);
    }
    store
        .children(root)
        .iter()
        .find_map(|child| parent_of(store, *child, target))
}

fn has_terminal_image(store: &Dom, id: NodeId) -> bool {
    let mut nodes = Vec::new();
    walk(store, id, &mut nodes);
    nodes.iter().any(|node| {
        matches!(
            store.get(*node).map(|node| node.data()),
            Some(NodeData::Image {
                data,
                fit: ImageFit::Fill,
                ..
            }) if data.width > 1 && data.height > 1
        )
    })
}

fn has_text(store: &Dom, id: NodeId, needle: &str) -> bool {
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
    let (runtime, _) = runtime_with(Screen::Idle, "", false);
    let root = runtime.store().root();
    assert!(!has_passive(runtime.store(), root), "没有会话时没有捕获面");
    assert!(
        has_text(runtime.store(), root, "文件 > 新建连接"),
        "空页提示入口"
    );
}

#[test]
fn layout_declares_toolbar_sidebar_tabs_and_command_bar() {
    let (runtime, _) = runtime_with(Screen::Session, "lieterm | 80×24", false);
    let root = runtime.store().root();
    for label in [
        "新建连接",
        "断开",
        "清屏",
        "侧栏",
        "SFTP",
        "会话",
        "发送",
        "日期",
        "帮助",
    ] {
        assert!(has_text(runtime.store(), root, label), "布局缺少 {label}");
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
        screen: Screen::Session,
        width: 640.0,
        height: 400.0,
        status: "first | 80×24".to_owned(),
        dialog_open: false,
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
        dirty: true,
    });
    let shared = Arc::new(Mutex::new(shared));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount_widget(Root::new(shared, actions));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);
    runtime.run_frame(&mut host, 0.016);
    let root = runtime.store().root();
    assert!(has_text(runtime.store(), root, "first"), "缺少第一个标签");
    assert!(has_text(runtime.store(), root, "second"), "缺少第二个标签");
}

#[test]
fn menu_bar_declares_the_three_menus() {
    let (runtime, _) = runtime_with(Screen::Idle, "", false);
    let root = runtime.store().root();
    for label in ["文件", "会话", "帮助"] {
        assert!(has_text(runtime.store(), root, label), "菜单栏缺少 {label}");
    }
}

#[test]
fn sftp_sidebar_declares_browsing_and_transfer_controls() {
    let shared = Arc::new(Mutex::new(Shared {
        screen: Screen::Session,
        width: 320.0,
        height: 240.0,
        sidebar_tab: 1,
        sftp: SftpState {
            open: true,
            path: "/home".to_owned(),
            entries: vec![
                SftpEntry {
                    name: "..".to_owned(),
                    is_dir: true,
                    size: 0,
                },
                SftpEntry {
                    name: "demo.txt".to_owned(),
                    is_dir: false,
                    size: 12,
                },
            ],
            local_path: "C:/tmp/demo.txt".to_owned(),
            notice: "就绪".to_owned(),
            ..SftpState::default()
        },
        ..Shared::default()
    }));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(320, 240);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount_widget(Root::new(shared, actions));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);

    let root = runtime.store().root();
    for label in [
        "SFTP",
        "远端路径",
        "上传",
        "下载",
        "关闭",
        "demo.txt",
        "就绪",
    ] {
        assert!(has_text(runtime.store(), root, label), "侧边栏缺少 {label}");
    }
}

/// 视觉探针：设置 `LIETERM_PROBE_PNG=1` 时导出会话画面截图。
#[test]
fn terminal_probe_png() {
    if std::env::var_os("LIETERM_PROBE_PNG").is_none() {
        return;
    }
    let shared = Arc::new(Mutex::new(Shared {
        screen: Screen::Session,
        width: 640.0,
        height: 400.0,
        status: "probe | 80×24".to_owned(),
        dialog_open: false,
        ..Shared::default()
    }));
    if let Ok(mut shared) = shared.lock()
        && shared.screen == Screen::Session
        && shared.active.is_none()
    {
        let (screen, title) = (shared.screen, shared.label.clone());
        seed_session(&mut shared, screen, &title);
    }
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount_widget(Root::new(shared, actions));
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
fn dialog_probe_png() {
    if std::env::var_os("LIETERM_PROBE_PNG").is_none() {
        return;
    }
    let shared = Arc::new(Mutex::new(Shared {
        width: 640.0,
        height: 400.0,
        dialog_open: true,
        ..Shared::default()
    }));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount_widget(Root::new(shared, actions));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);

    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/out");
    std::fs::create_dir_all(&dir).expect("创建目录");
    let out = dir.join("dialog_probe.png");
    std::fs::write(&out, runtime.frame().to_png()).expect("写 PNG");
    println!("wrote {}", out.display());

    // 无对话框的一帧：遮罩不覆盖菜单栏，直接看标题是否占满宽度、底色是否为深色。
    let shared = Arc::new(Mutex::new(Shared {
        width: 480.0,
        height: 320.0,
        dialog_open: false,
        ..Shared::default()
    }));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(640, 400);
    runtime.ui_mut().set_theme(UiTheme::light());
    runtime.mount_widget(Root::new(shared, actions));
    runtime.run_frame(&mut host, 0.016);
    let out = dir.join("menu_bar_probe.png");
    std::fs::write(&out, runtime.frame().to_png()).expect("写 PNG");
    println!("wrote {}", out.display());
}
