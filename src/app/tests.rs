//! retained UI 的结构测试：离屏跑一帧，直接检查 DOM 与浮层。

use std::sync::{Arc, Mutex, mpsc as std_mpsc};

use zzzui::dom::{Dom, NodeData, NodeId};
use zzzui::id::WidgetId;
use zzzui::runtime::{NoHost, Runtime};

use super::*;

fn runtime_with(screen: Screen, status: &str, dialog: bool) -> (Runtime, WidgetId) {
    let shared = Arc::new(Mutex::new(Shared {
        screen,
        width: 320.0,
        height: 240.0,
        status: status.to_owned(),
        dialog_open: dialog,
        ..Shared::default()
    }));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(320, 240);
    let id = runtime.mount_widget(Root::new(shared, actions)).id;
    let mut host = NoHost::default();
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

/// 视觉探针：设置 `LIETERM_PROBE_PNG=1` 时导出连接对话框截图。
#[test]
fn dialog_probe_png() {
    if std::env::var_os("LIETERM_PROBE_PNG").is_none() {
        return;
    }
    let shared = Arc::new(Mutex::new(Shared {
        width: 480.0,
        height: 320.0,
        dialog_open: true,
        ..Shared::default()
    }));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(480, 320);
    runtime.mount_widget(Root::new(shared, actions));
    let mut host = NoHost::default();
    runtime.run_frame(&mut host, 0.016);

    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/out");
    std::fs::create_dir_all(&dir).expect("创建目录");
    let out = dir.join("dialog_probe.png");
    std::fs::write(&out, runtime.frame().to_png()).expect("写 PNG");
    println!("wrote {}", out.display());

    // 无对话框的一帧：遮罩不覆盖菜单栏，直接看标题是否占满宽度、底色是否白色。
    let shared = Arc::new(Mutex::new(Shared {
        width: 480.0,
        height: 320.0,
        dialog_open: false,
        ..Shared::default()
    }));
    let (actions, _rx) = std_mpsc::channel();
    let mut runtime = Runtime::new(480, 320);
    runtime.mount_widget(Root::new(shared, actions));
    runtime.run_frame(&mut host, 0.016);
    let out = dir.join("menu_bar_probe.png");
    std::fs::write(&out, runtime.frame().to_png()).expect("写 PNG");
    println!("wrote {}", out.display());
}
