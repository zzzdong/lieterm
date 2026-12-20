//! Podman 集成测试：用真实 OpenSSH 服务端验证 SSH 认证、终端交互与 SFTP 操作。
//!
//! 需要本机有 podman；默认跳过，设置 `LIETERM_PODMAN_IT=1` 后运行：
//!
//! ```text
//! LIETERM_PODMAN_IT=1 cargo test podman_ -- --nocapture
//! ```
//!
//! 镜像默认复用 `localhost/lieterm-sshd-test:latest`，不存在时按
//! `tests/podman/Containerfile` 构建；可用 `LIETERM_PODMAN_IMAGE` 覆盖镜像名。

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::app::{Bridge, SessionEvent, SshEvent, UiEvent, Wake};
use crate::sftp::{self, SftpAction, SftpEvent};
use crate::ssh::{self, AuthOptions, ConnectOptions, SshConnection};

const DEFAULT_IMAGE: &str = "localhost/lieterm-sshd-test:latest";

fn it_enabled() -> bool {
    if std::env::var_os("LIETERM_PODMAN_IT").is_none() {
        return false;
    }
    let ok = Command::new("podman")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    assert!(ok, "已设置 LIETERM_PODMAN_IT，但本机找不到可用的 podman");
    true
}

fn image_name() -> String {
    std::env::var("LIETERM_PODMAN_IMAGE").unwrap_or_else(|_| DEFAULT_IMAGE.to_owned())
}

/// 并发测试可能同时首次调用；镜像构建串行化，避免两个 `podman build` 抢同一 tag。
static IMAGE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 确保测试镜像存在；不存在时按仓库里的 Containerfile 构建。
fn ensure_image(image: &str) {
    let _guard = IMAGE_LOCK.lock().expect("镜像锁");
    let exists = Command::new("podman")
        .args(["image", "exists", image])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if exists {
        return;
    }
    let context = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/podman");
    let output = Command::new("podman")
        .arg("build")
        .arg("-t")
        .arg(image)
        .arg("-f")
        .arg(context.join("Containerfile"))
        .arg(&context)
        .output()
        .expect("执行 podman build");
    assert!(
        output.status.success(),
        "构建 sshd 测试镜像失败：\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn free_ports() -> [u16; 3] {
    let listeners: Vec<TcpListener> = (0..3)
        .map(|_| TcpListener::bind("127.0.0.1:0").expect("分配空闲端口"))
        .collect();
    let ports: Vec<u16> = listeners
        .iter()
        .map(|listener| listener.local_addr().expect("本地地址").port())
        .collect();
    drop(listeners);
    [ports[0], ports[1], ports[2]]
}

/// 一个运行三个 sshd 实例的测试容器：端口 2222 / 2223 / 2224。
struct SshdContainer {
    name: String,
    /// `[full, kbd, empty-password]` 映射到本机端口。
    ports: [u16; 3],
    dir: PathBuf,
}

impl SshdContainer {
    fn start(label: &str) -> Self {
        let name = format!("lieterm-it-{}-{label}", std::process::id());
        Self::start_named(label, &name, None)
    }

    /// 启动到指定 Podman 网络，并指定容器名（同网络内可用容器名做跳板转发目标）。
    fn start_on_network(label: &str, network: &str, name: &str) -> Self {
        Self::start_named(label, name, Some(network))
    }

    fn start_named(label: &str, name: &str, network: Option<&str>) -> Self {
        let image = image_name();
        ensure_image(&image);
        let _ = Command::new("podman")
            .args(["rm", "-f", name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let ports = free_ports();
        let mut args: Vec<String> = vec![
            "run".into(),
            "-d".into(),
            "--rm".into(),
            "--name".into(),
            name.to_owned(),
        ];
        if let Some(network) = network {
            args.push("--network".into());
            args.push(network.to_owned());
        }
        args.extend([
            "-p".into(),
            format!("127.0.0.1:{}:2222", ports[0]),
            "-p".into(),
            format!("127.0.0.1:{}:2223", ports[1]),
            "-p".into(),
            format!("127.0.0.1:{}:2224", ports[2]),
            image,
        ]);
        let output = Command::new("podman")
            .args(&args)
            .output()
            .expect("启动 podman 容器");
        assert!(
            output.status.success(),
            "启动 sshd 容器失败：\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let dir =
            std::env::temp_dir().join(format!("lieterm-podman-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建测试临时目录");
        let container = Self {
            name: name.to_owned(),
            ports,
            dir,
        };
        container.wait_ready();
        container
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let all_ready = self.ports.iter().all(|port| {
                let address = SocketAddr::from(([127, 0, 0, 1], *port));
                TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok()
            });
            if all_ready {
                return;
            }
            if Instant::now() >= deadline {
                let logs = Command::new("podman")
                    .args(["logs", &self.name])
                    .output()
                    .map(|output| String::from_utf8_lossy(&output.stderr).into_owned())
                    .unwrap_or_default();
                panic!(
                    "sshd 容器在 30s 内未就绪（端口 {:?}）：\n{logs}",
                    self.ports
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// 从容器里取出公钥认证用的客户端私钥（密钥在镜像构建时生成）。
    fn identity_key(&self) -> PathBuf {
        let output = Command::new("podman")
            .args(["exec", &self.name, "cat", "/etc/ssh/testkeys/id_ed25519"])
            .output()
            .expect("导出测试私钥");
        assert!(
            output.status.success(),
            "读取测试私钥失败：{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let path = self.dir.join("id_ed25519");
        std::fs::write(&path, &output.stdout).expect("写入测试私钥");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("设置私钥权限");
        }
        path
    }
}

impl Drop for SshdContainer {
    fn drop(&mut self) {
        let _ = Command::new("podman")
            .args(["rm", "-f", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 一条隔离的 Podman 网络，保证跳板机与目标容器只能用容器名互访。
struct PodmanNetwork {
    name: String,
}

impl PodmanNetwork {
    fn create(label: &str) -> Self {
        let name = format!("lieterm-it-net-{}-{label}", std::process::id());
        let _ = Command::new("podman")
            .args(["network", "rm", "-f", &name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let output = Command::new("podman")
            .args(["network", "create", &name])
            .output()
            .expect("创建 podman 网络");
        assert!(
            output.status.success(),
            "创建 podman 网络失败：\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Self { name }
    }
}

impl Drop for PodmanNetwork {
    fn drop(&mut self) {
        let _ = Command::new("podman")
            .args(["network", "rm", "-f", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// 一条走真实 `ssh::spawn` 的终端会话：收 SshEvent、发 UiEvent。
struct ShellSession {
    input: mpsc::UnboundedSender<UiEvent>,
    events: mpsc::UnboundedReceiver<SessionEvent>,
    connection: Option<Arc<SshConnection>>,
    output: Vec<u8>,
}

impl ShellSession {
    async fn connect(
        port: u16,
        user: &str,
        password: &str,
        identity: &Path,
        known_hosts: &Path,
    ) -> Self {
        let options = ConnectOptions {
            host: "127.0.0.1".to_owned(),
            port,
            user: user.to_owned(),
            password: password.to_owned(),
            identity: Some(identity.to_string_lossy().into_owned()),
            jump: None,
            jump_password: String::new(),
            known_hosts: Some(known_hosts.to_path_buf()),
            cols: 100,
            rows: 30,
        };
        Self::connect_options(options).await
    }

    async fn connect_options(options: ConnectOptions) -> Self {
        let expected = format!("{}@{}:{}", options.user, options.host, options.port);
        let (conn_tx, mut conn_rx) = mpsc::unbounded_channel();
        let mut session = Self::start_with(options, move |connection| {
            let _ = conn_tx.send(connection);
        });
        let label = session.wait_connected().await;
        assert!(label.contains(&expected), "连接标签不符：{label}");
        if let Ok(Some(connection)) =
            tokio::time::timeout(Duration::from_secs(5), conn_rx.recv()).await
        {
            session.connection = Some(connection);
        }
        session
    }

    /// 发起连接但不等待结果，供认证阶段需要交互的用例驱动。
    fn start_options(options: ConnectOptions) -> Self {
        Self::start_with(options, |_| {})
    }

    fn start_with(
        options: ConnectOptions,
        on_ready: impl FnOnce(Arc<SshConnection>) + Send + 'static,
    ) -> Self {
        let (event_tx, events) = mpsc::unbounded_channel();
        let bridge = Bridge::new(event_tx, Wake::new(), 1);
        let (input, input_rx) = mpsc::unbounded_channel();
        ssh::spawn(
            &tokio::runtime::Handle::current(),
            options,
            input_rx,
            bridge,
            on_ready,
        );
        Self {
            input,
            events,
            connection: None,
            output: Vec::new(),
        }
    }

    async fn wait_connected(&mut self) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "等待 SSH Connected 超时：{}",
                String::from_utf8_lossy(&self.output)
            );
            match tokio::time::timeout(remaining, self.events.recv()).await {
                Ok(Some(SessionEvent {
                    event: SshEvent::Connected(label),
                    ..
                })) => return label,
                Ok(Some(SessionEvent {
                    event: SshEvent::Data(bytes),
                    ..
                })) => self.output.extend_from_slice(&bytes),
                Ok(Some(SessionEvent {
                    event: SshEvent::Error(err),
                    ..
                })) => panic!("SSH 错误：{err}"),
                Ok(Some(_)) => {}
                Ok(None) => panic!("SSH 事件通道提前关闭"),
                Err(_) => {}
            }
        }
    }

    async fn wait_output(&mut self, needle: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if String::from_utf8_lossy(&self.output).contains(needle) {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "等待输出 {needle:?} 超时，已收到：{:?}",
                String::from_utf8_lossy(&self.output)
            );
            match tokio::time::timeout(remaining, self.events.recv()).await {
                Ok(Some(SessionEvent {
                    event: SshEvent::Data(bytes),
                    ..
                })) => self.output.extend_from_slice(&bytes),
                Ok(Some(SessionEvent {
                    event: SshEvent::Error(err),
                    ..
                })) => panic!("SSH 错误：{err}"),
                Ok(Some(_)) => {}
                Ok(None) => panic!("SSH 事件通道提前关闭"),
                Err(_) => {}
            }
        }
    }

    fn send(&self, bytes: &[u8]) {
        self.input
            .send(UiEvent::Input(bytes.to_vec()))
            .expect("写入会话输入");
    }

    fn send_resize(&self, cols: u32, rows: u32) {
        self.input
            .send(UiEvent::Resize {
                cols,
                rows,
                px_width: cols * 8,
                px_height: rows * 19,
            })
            .expect("写入 resize");
    }

    /// 复用已有 SSH 连接再开一个 shell channel（对应「复制 Channel」）。
    fn open_channel(&self, cols: u32, rows: u32) -> Self {
        let connection = self.connection.clone().expect("应已拿到 SshConnection");
        let (event_tx, events) = mpsc::unbounded_channel();
        let bridge = Bridge::new(event_tx, Wake::new(), 1);
        let (input, input_rx) = mpsc::unbounded_channel();
        connection.spawn_channel(
            &tokio::runtime::Handle::current(),
            cols,
            rows,
            input_rx,
            bridge,
        );
        Self {
            input,
            events,
            connection: Some(connection),
            output: Vec::new(),
        }
    }
}

async fn wait_sftp<F>(
    events: &mut mpsc::UnboundedReceiver<SftpEvent>,
    label: &str,
    mut predicate: F,
) -> SftpEvent
where
    F: FnMut(&SftpEvent) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "等待 SFTP 事件超时：{label}");
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Some(SftpEvent::Error(err))) => panic!("SFTP 错误（{label}）：{err}"),
            Ok(Some(event)) if predicate(&event) => return event,
            Ok(Some(_)) => {}
            Ok(None) => panic!("SFTP 事件通道提前关闭"),
            Err(_) => {}
        }
    }
}

/// 等待认证阶段输出；`predicate(text, saw_auth_prompt)` 返回 true 即结束。
async fn wait_prompt_output(
    session: &mut ShellSession,
    label: &str,
    mut predicate: impl FnMut(&str, bool) -> bool,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut prompted = false;
    loop {
        let snapshot = String::from_utf8_lossy(&session.output).into_owned();
        if predicate(&snapshot, prompted) {
            return;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "等待 {label} 超时：{snapshot:?}");
        match tokio::time::timeout(remaining, session.events.recv()).await {
            Ok(Some(SessionEvent {
                event: SshEvent::AuthPrompt,
                ..
            })) => prompted = true,
            Ok(Some(SessionEvent {
                event: SshEvent::Data(bytes),
                ..
            })) => session.output.extend_from_slice(&bytes),
            Ok(Some(SessionEvent {
                event: SshEvent::Error(err),
                ..
            })) => panic!("SSH 错误（{label}）：{err}"),
            Ok(Some(_)) => {}
            Ok(None) => panic!("SSH 事件通道提前关闭"),
            Err(_) => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn podman_ssh_prompts_for_password_in_terminal() {
    if !it_enabled() {
        return;
    }
    let container = SshdContainer::start("prompt");
    let key = container.identity_key();
    let known = container.dir.join("known_hosts");
    let options = || ConnectOptions {
        host: "127.0.0.1".to_owned(),
        port: container.ports[0],
        user: "tester".to_owned(),
        password: String::new(),
        identity: Some(key.to_string_lossy().into_owned()),
        jump: None,
        jump_password: String::new(),
        known_hosts: Some(known.clone()),
        cols: 90,
        rows: 24,
    };

    // 密码为空：不预先发送空密码，先在终端提示，错误一次后重试成功。
    let mut session = ShellSession::start_options(options());
    wait_prompt_output(&mut session, "首次密码提示", |text, prompted| {
        prompted && text.contains("tester@127.0.0.1's password: ")
    })
    .await;
    session.send(b"wrong-password\r");
    wait_prompt_output(&mut session, "密码重试提示", |text, _| {
        text.contains("Permission denied, please try again.")
            && text.matches("tester@127.0.0.1's password: ").count() >= 2
    })
    .await;
    assert!(
        !String::from_utf8_lossy(&session.output).contains("wrong-password"),
        "密码不应回显：{:?}",
        String::from_utf8_lossy(&session.output)
    );
    session.send(b"secret\r");
    let label = session.wait_connected().await;
    assert!(label.contains("tester@127.0.0.1"), "连接标签不符：{label}");
    assert!(
        !String::from_utf8_lossy(&session.output).contains("secret"),
        "密码不应回显：{:?}",
        String::from_utf8_lossy(&session.output)
    );
    session.send(b"printf 'LIE%s\\n' TERM_PROMPT_OK\r");
    session.wait_output("LIETERM_PROMPT_OK").await;
    drop(session);

    // Ctrl+C 取消认证提示。
    let mut cancel = ShellSession::start_options(options());
    wait_prompt_output(&mut cancel, "取消前密码提示", |text, prompted| {
        prompted && text.contains("tester@127.0.0.1's password: ")
    })
    .await;
    cancel.send(b"\x03");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut canceled = false;
    while !canceled {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "等待认证取消事件超时");
        if let Ok(Some(SessionEvent {
            event: SshEvent::Error(err),
            ..
        })) = tokio::time::timeout(remaining, cancel.events.recv()).await
        {
            assert!(err.contains("认证已取消"), "取消原因不符：{err}");
            canceled = true;
        }
    }
    drop(cancel);
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn podman_ssh_auth_matrix_and_shell_operations() {
    if !it_enabled() {
        return;
    }
    let container = SshdContainer::start("auth");
    let key = container.identity_key();
    let no_key = container.dir.join("no-key");
    let known = container.dir.join("known_hosts");
    let [full, kbd, empty] = container.ports;

    // 1. 密码认证 + shell 命令 + PTY resize + 同连接复制 Channel。
    let mut password = ShellSession::connect(full, "tester", "secret", &no_key, &known).await;
    password.send(b"printf 'LIE%s\\n' TERM_PWD_OK\r");
    password.wait_output("LIETERM_PWD_OK").await;

    password.send_resize(120, 40);
    password.send(b"stty size\r");
    password.wait_output("40 120").await;

    let mut second = password.open_channel(80, 24);
    let channel_label = second.wait_connected().await;
    assert!(
        channel_label.contains("tester@127.0.0.1"),
        "复制 Channel 也应发出 Connected：{channel_label}"
    );
    second.send(b"printf 'LIE%s\\n' TERM_CHAN2_OK\r");
    second.wait_output("LIETERM_CHAN2_OK").await;
    drop(second);
    drop(password);

    let hosts = std::fs::read_to_string(&known).expect("known_hosts 应已写入");
    assert!(
        hosts.contains(&format!("[127.0.0.1]:{full}")),
        "首次连接应写入 TOFU 主机记录：{hosts}"
    );

    // 2. 公钥认证（keyuser 只能公钥登录）。
    let mut pubkey = ShellSession::connect(full, "keyuser", "", &key, &known).await;
    pubkey.send(b"printf 'LIE%s\\n' TERM_KEY_OK\r");
    pubkey.wait_output("LIETERM_KEY_OK").await;
    drop(pubkey);

    // 3. 仅 keyboard-interactive（服务端禁用 password / pubkey）。
    let mut kbd_session = ShellSession::connect(kbd, "kbduser", "kbdsecret", &no_key, &known).await;
    kbd_session.send(b"printf 'LIE%s\\n' TERM_KBD_OK\r");
    kbd_session.wait_output("LIETERM_KBD_OK").await;
    drop(kbd_session);

    // 4. 空密码账号（PermitEmptyPasswords yes）：密码留空先走终端提示，直接回车提交空密码。
    let mut empty_session = ShellSession::start_options(ConnectOptions {
        host: "127.0.0.1".to_owned(),
        port: empty,
        user: "emptyuser".to_owned(),
        password: String::new(),
        identity: Some(no_key.to_string_lossy().into_owned()),
        jump: None,
        jump_password: String::new(),
        known_hosts: Some(known.clone()),
        cols: 100,
        rows: 30,
    });
    wait_prompt_output(&mut empty_session, "空密码提示", |text, prompted| {
        prompted && text.contains("emptyuser@127.0.0.1's password: ")
    })
    .await;
    empty_session.send(b"\r");
    let label = empty_session.wait_connected().await;
    assert!(
        label.contains("emptyuser@127.0.0.1"),
        "连接标签不符：{label}"
    );
    empty_session.send(b"printf 'LIE%s\\n' TERM_EMPTY_OK\r");
    empty_session.wait_output("LIETERM_EMPTY_OK").await;
    drop(empty_session);

    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn podman_sftp_upload_download_and_rename() {
    if !it_enabled() {
        return;
    }
    let container = SshdContainer::start("sftp");
    let key = container.identity_key();
    let known = container.dir.join("known_hosts");
    let full = container.ports[0];

    let (event_tx, mut events) = mpsc::unbounded_channel();
    let (actions_tx, actions_rx) = mpsc::unbounded_channel();
    sftp::spawn(
        &tokio::runtime::Handle::current(),
        AuthOptions {
            host: "127.0.0.1".to_owned(),
            port: full,
            user: "keyuser".to_owned(),
            password: String::new(),
            identity: Some(key.to_string_lossy().into_owned()),
            jump: None,
            jump_password: String::new(),
            known_hosts: Some(known),
        },
        actions_rx,
        sftp::Bridge::new(event_tx, Wake::new()),
    );

    let root = match wait_sftp(&mut events, "Ready", |event| {
        matches!(event, SftpEvent::Ready { .. })
    })
    .await
    {
        SftpEvent::Ready { path, .. } => path,
        _ => unreachable!(),
    };
    let root = root.trim_end_matches('/').to_owned();
    let pid = std::process::id();
    let remote = format!("{root}/lieterm-it-{pid}.txt");
    let renamed = format!("{root}/lieterm-it-{pid}-renamed.txt");
    let file_name = format!("lieterm-it-{pid}.txt");
    let renamed_name = format!("lieterm-it-{pid}-renamed.txt");

    let content = format!("lieterm podman sftp integration test {pid}\n");
    let local_upload = container.dir.join("upload.txt");
    let local_download = container.dir.join("download.txt");
    std::fs::write(&local_upload, &content).expect("写本地上传文件");

    actions_tx
        .send(SftpAction::Upload {
            local: local_upload.to_string_lossy().into_owned(),
            remote: remote.clone(),
        })
        .expect("发送上传");
    wait_sftp(
        &mut events,
        "上传完成",
        |event| matches!(event, SftpEvent::Notice(message) if message.contains("已上传")),
    )
    .await;
    wait_sftp(&mut events, "上传后目录刷新", |event| {
        matches!(event, SftpEvent::Listing { path, entries }
            if path.trim_end_matches('/') == root
                && entries.iter().any(|entry| entry.name == file_name))
    })
    .await;

    actions_tx
        .send(SftpAction::Download {
            remote: remote.clone(),
            local: local_download.to_string_lossy().into_owned(),
        })
        .expect("发送下载");
    wait_sftp(
        &mut events,
        "下载完成",
        |event| matches!(event, SftpEvent::Notice(message) if message.contains("已下载")),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(&local_download).expect("读回下载文件"),
        content,
        "SFTP 下载内容应与上传一致"
    );

    actions_tx
        .send(SftpAction::Rename {
            old_path: remote,
            new_path: renamed,
        })
        .expect("发送重命名");
    wait_sftp(
        &mut events,
        "重命名完成",
        |event| matches!(event, SftpEvent::Notice(message) if message.contains("已重命名")),
    )
    .await;
    wait_sftp(&mut events, "重命名后目录刷新", |event| {
        matches!(event, SftpEvent::Listing { path, entries }
            if path.trim_end_matches('/') == root
                && entries.iter().any(|entry| entry.name == renamed_name)
                && !entries.iter().any(|entry| entry.name == file_name))
    })
    .await;

    let _ = actions_tx.send(SftpAction::Close);
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn podman_ssh_jump_host_shell_and_sftp() {
    if !it_enabled() {
        return;
    }
    let network = PodmanNetwork::create("jump");
    let pid = std::process::id();
    let bastion_name = format!("lieterm-bastion-{pid}");
    let target_name = format!("lieterm-target-{pid}");
    let bastion = SshdContainer::start_on_network("jump-bastion", &network.name, &bastion_name);
    let target = SshdContainer::start_on_network("jump-target", &network.name, &target_name);
    let key = bastion.identity_key();
    let no_key = bastion.dir.join("no-key");
    let known = bastion.dir.join("known_hosts");
    // 跳板机端口发布在宿主机上；目标容器名只在跳板机所在的 Podman 网络内可解析。
    let jump_spec = format!("tester@127.0.0.1:{}", bastion.ports[0]);

    // 1. 跳板机用独立密码 + 目标用公钥：验证两跳凭据不会串用。
    let mut pubkey = ShellSession::connect_options(ConnectOptions {
        host: target_name.clone(),
        port: 2222,
        user: "keyuser".to_owned(),
        password: String::new(),
        identity: Some(key.to_string_lossy().into_owned()),
        jump: Some(jump_spec.clone()),
        jump_password: "secret".to_owned(),
        known_hosts: Some(known.clone()),
        cols: 100,
        rows: 30,
    })
    .await;
    pubkey.send(b"printf 'LIE%s\\n' TERM_JUMP_KEY_OK\r");
    pubkey.wait_output("LIETERM_JUMP_KEY_OK").await;
    drop(pubkey);

    let hosts = std::fs::read_to_string(&known).expect("known_hosts 应已写入");
    assert!(
        hosts.contains(&format!("[127.0.0.1]:{}", bastion.ports[0])),
        "跳板机主机密钥应记录到 known_hosts：{hosts}"
    );
    assert!(
        hosts.contains(&format!("[{target_name}]:2222")),
        "目标主机密钥应记录到 known_hosts：{hosts}"
    );

    // 2. 跳板密码留空时沿用目标密码（两端都是 tester/secret）。
    let mut fallback = ShellSession::connect_options(ConnectOptions {
        host: target_name.clone(),
        port: 2222,
        user: "tester".to_owned(),
        password: "secret".to_owned(),
        identity: Some(no_key.to_string_lossy().into_owned()),
        jump: Some(jump_spec.clone()),
        jump_password: String::new(),
        known_hosts: Some(known.clone()),
        cols: 80,
        rows: 24,
    })
    .await;
    fallback.send(b"printf 'LIE%s\\n' TERM_JUMP_PWD_OK\r");
    fallback.wait_output("LIETERM_JUMP_PWD_OK").await;
    drop(fallback);

    // 3. SFTP 经跳板机上传 / 下载：目标主机名只在跳板机所在的容器网络内可解析。
    let (event_tx, mut events) = mpsc::unbounded_channel();
    let (actions_tx, actions_rx) = mpsc::unbounded_channel();
    sftp::spawn(
        &tokio::runtime::Handle::current(),
        AuthOptions {
            host: target_name.clone(),
            port: 2222,
            user: "keyuser".to_owned(),
            password: String::new(),
            identity: Some(key.to_string_lossy().into_owned()),
            jump: Some(jump_spec),
            jump_password: "secret".to_owned(),
            known_hosts: Some(known),
        },
        actions_rx,
        sftp::Bridge::new(event_tx, Wake::new()),
    );
    let root = match wait_sftp(&mut events, "Ready", |event| {
        matches!(event, SftpEvent::Ready { .. })
    })
    .await
    {
        SftpEvent::Ready { path, .. } => path,
        _ => unreachable!(),
    };
    let root = root.trim_end_matches('/').to_owned();
    let remote = format!("{root}/lieterm-jump-{pid}.txt");
    let file_name = format!("lieterm-jump-{pid}.txt");
    let content = format!("lieterm sftp via jump host {pid}\n");
    let local_upload = target.dir.join("jump-upload.txt");
    let local_download = target.dir.join("jump-download.txt");
    std::fs::write(&local_upload, &content).expect("写本地上传文件");

    actions_tx
        .send(SftpAction::Upload {
            local: local_upload.to_string_lossy().into_owned(),
            remote: remote.clone(),
        })
        .expect("发送上传");
    wait_sftp(
        &mut events,
        "经跳板上传完成",
        |event| matches!(event, SftpEvent::Notice(message) if message.contains("已上传")),
    )
    .await;
    wait_sftp(&mut events, "经跳板上传后目录刷新", |event| {
        matches!(event, SftpEvent::Listing { path, entries }
            if path.trim_end_matches('/') == root
                && entries.iter().any(|entry| entry.name == file_name))
    })
    .await;

    actions_tx
        .send(SftpAction::Download {
            remote,
            local: local_download.to_string_lossy().into_owned(),
        })
        .expect("发送下载");
    wait_sftp(
        &mut events,
        "经跳板下载完成",
        |event| matches!(event, SftpEvent::Notice(message) if message.contains("已下载")),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(&local_download).expect("读回经跳板下载的文件"),
        content
    );

    let _ = actions_tx.send(SftpAction::Close);
    tokio::time::sleep(Duration::from_millis(100)).await;
}
