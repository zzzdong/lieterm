//! russh SSH 会话：连接 / 主机密钥校验 / 公钥 + 密码 + 键盘交互认证 / PTY / shell。
//!
//! 安全默认值：
//! - `known_hosts` 按 TOFU 记录首次见到的密钥（等同 `StrictHostKeyChecking=accept-new`），
//!   之后同一主机密钥变化即**拒绝连接**（防中间人）；
//! - 连接 15s 超时；keepalive 20s × 3；
//! - 认证顺序：指定的私钥（或 `~/.ssh/id_*`）→ 密码 → 键盘交互（密码回填）；
//!   未填写密码时，若终端会话可交互就在终端里提示输入（最多 3 次）；
//! - `~/.ssh/config` 的 `HostName` / `Port` / `User` / `IdentityFile` / `ProxyJump` 作为兜底；
//! - 跳板机（ProxyJump）：支持 `[user@]host[:port]` 与逗号分隔的多跳链，经 `direct-tcpip` 转发。

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use russh::keys::PublicKeyOrCertificate;
use russh::keys::key::PrivateKeyWithHashAlg;
use russh::{ChannelMsg, Disconnect, client};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::app::{Bridge, SshEvent, UiEvent};
use crate::known_hosts::{HostKeyStatus, KnownHosts};
use crate::ssh_config;
use crate::zmodem;

#[derive(Debug, Clone)]
pub struct ConnectOptions {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    /// 私钥路径（可空：为空时用 `~/.ssh/config` 或自动扫描 `~/.ssh/id_*`）。
    pub identity: Option<String>,
    /// 跳板机（ProxyJump）：`[user@]host[:port]`，多跳用逗号分隔；空则读 `~/.ssh/config`。
    pub jump: Option<String>,
    /// 跳板机密码；为空时沿用目标连接密码。
    pub jump_password: String,
    /// 测试用：覆盖 known_hosts 路径（生产为 `None`，走 `~/.ssh/known_hosts`）。
    pub(crate) known_hosts: Option<PathBuf>,
    pub cols: u32,
    pub rows: u32,
}

pub(crate) struct ClientHandler {
    /// `host` 或 `[host]:port`。
    host_token: String,
    known: Arc<Mutex<KnownHosts>>,
    /// 被拒绝的主机密钥指纹（中间人告警用）。
    rejected: Arc<Mutex<Option<String>>>,
}

/// 连接 + 认证参数（终端与 SFTP 共用，避免两边各写一遍 known_hosts / 认证顺序）。
#[derive(Debug, Clone)]
pub(crate) struct AuthOptions {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub identity: Option<String>,
    pub jump: Option<String>,
    pub jump_password: String,
    pub known_hosts: Option<PathBuf>,
}

/// 已认证连接：目标会话、状态栏标签，以及保持存活的跳板机连接句柄。
pub(crate) struct AuthSession {
    pub handle: client::Handle<ClientHandler>,
    pub label: String,
    pub jumps: Vec<client::Handle<ClientHandler>>,
}

/// 认证阶段的终端交互：把提示写入终端，并从会话输入通道读取用户输入。
struct AuthPrompt<'a> {
    input: &'a mut UnboundedReceiver<UiEvent>,
    bridge: &'a Bridge,
    /// 认证期间到达的终端尺寸，认证成功后作为 PTY 初始尺寸。
    last_size: Option<(u32, u32)>,
    /// 是否已通知界面切到认证提示态。
    active: bool,
}

impl<'a> AuthPrompt<'a> {
    fn new(input: &'a mut UnboundedReceiver<UiEvent>, bridge: &'a Bridge) -> Self {
        Self {
            input,
            bridge,
            last_size: None,
            active: false,
        }
    }

    fn write(&self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.bridge.notify(SshEvent::Data(bytes.to_vec()));
        }
    }

    fn write_text(&self, text: &str) {
        self.write(text.as_bytes());
    }

    /// 在终端显示提示并读取一行输入；返回 `None` 表示用户取消（Ctrl+C / Ctrl+D）。
    async fn read_line(&mut self, prompt: &str, echo: bool) -> Result<Option<String>> {
        if !self.active {
            self.active = true;
            self.bridge.notify(SshEvent::AuthPrompt);
        }
        self.write_text(prompt);
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let Some(event) = self.input.recv().await else {
                bail!("终端输入通道已关闭");
            };
            match event {
                UiEvent::Input(bytes) => {
                    for byte in bytes {
                        match byte {
                            0x03 => {
                                self.write_text("^C\r\n");
                                return Ok(None);
                            }
                            0x04 if buf.is_empty() => {
                                self.write_text("\r\n");
                                return Ok(None);
                            }
                            b'\r' | b'\n' => {
                                self.write_text("\r\n");
                                return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
                            }
                            0x7f | 0x08 => {
                                let removed = buf.pop();
                                if removed.is_some_and(|b| (b & 0xc0) == 0x80) {
                                    while buf.last().is_some_and(|b| (b & 0xc0) == 0x80) {
                                        buf.pop();
                                    }
                                    buf.pop();
                                }
                                if removed.is_some() && echo {
                                    self.write_text("\x08 \x08");
                                }
                            }
                            0x15 => {
                                while buf.pop().is_some() {
                                    if echo {
                                        self.write_text("\x08 \x08");
                                    }
                                }
                            }
                            b if b >= 0x20 && b != 0x7f => {
                                buf.push(b);
                                if echo {
                                    self.write(&[b]);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                UiEvent::Resize { cols, rows, .. } => {
                    self.last_size = Some((cols, rows));
                }
                _ => {}
            }
        }
    }
}

#[derive(Debug, Clone)]
struct JumpEndpoint {
    host: String,
    port: Option<u16>,
    user: Option<String>,
}

#[derive(Debug, Clone)]
struct JumpHop {
    host: String,
    port: u16,
    user: String,
    password: String,
    identity: Option<PathBuf>,
}

/// 解析 ProxyJump 值：`[user@]host[:port]`，逗号分隔；`none` 视为无跳板机。
fn parse_proxy_jump(raw: &str) -> Vec<JumpEndpoint> {
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty() && !item.eq_ignore_ascii_case("none"))
        .filter_map(|item| {
            let item = item
                .strip_prefix("ssh://")
                .unwrap_or(item)
                .trim_end_matches('/');
            let (user, rest) = match item.rsplit_once('@') {
                Some((user, rest)) if !user.is_empty() && !rest.is_empty() => {
                    (Some(user.to_owned()), rest)
                }
                _ => (None, item),
            };
            let (host, port) = if let Some(rest) = rest.strip_prefix('[') {
                let end = rest.find(']')?;
                let host = rest[..end].to_owned();
                let tail = &rest[end + 1..];
                let port = if tail.is_empty() {
                    None
                } else {
                    Some(tail.strip_prefix(':')?.parse::<u16>().ok()?)
                };
                (host, port)
            } else {
                match rest.rsplit_once(':') {
                    Some((host, port)) if !host.is_empty() && !port.is_empty() => {
                        (host.to_owned(), Some(port.parse::<u16>().ok()?))
                    }
                    _ => (rest.to_owned(), None),
                }
            };
            (!host.is_empty()).then_some(JumpEndpoint { host, port, user })
        })
        .collect()
}

fn local_username(fallback: &str) -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|user| !user.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

/// 解析每一跳的地址、用户、密钥与密码：跳板机凭据优先独立填写，否则复用目标凭据或 ssh config。
fn resolve_jump_hops(
    raw: &str,
    target_password: &str,
    jump_password: &str,
    target_identity: Option<&Path>,
    target_user: &str,
) -> Vec<JumpHop> {
    parse_proxy_jump(raw)
        .into_iter()
        .map(|endpoint| {
            let resolved = if endpoint.host.parse::<IpAddr>().is_ok() {
                ssh_config::Resolved::default()
            } else {
                ssh_config::resolve(&endpoint.host)
            };
            let host = resolved.hostname.unwrap_or(endpoint.host);
            let port = endpoint.port.or(resolved.port).unwrap_or(22);
            let user = endpoint
                .user
                .or(resolved.user)
                .unwrap_or_else(|| local_username(target_user));
            let identity = resolved
                .identity
                .or_else(|| target_identity.map(Path::to_path_buf));
            let password = if jump_password.is_empty() {
                target_password.to_owned()
            } else {
                jump_password.to_owned()
            };
            JumpHop {
                host,
                port,
                user,
                password,
                identity,
            }
        })
        .collect()
}

async fn establish_tcp(
    config: Arc<client::Config>,
    host: &str,
    port: u16,
    known: Arc<Mutex<KnownHosts>>,
    label: String,
) -> Result<client::Handle<ClientHandler>> {
    let stream = match tokio::time::timeout(
        Duration::from_secs(15),
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => bail!("连接 {label} 失败：{err}"),
        Err(_) => bail!("连接 {label} 超时（15s）"),
    };
    let _ = stream.set_nodelay(true);
    establish_stream(config, stream, host, port, known, label).await
}

async fn establish_stream<R>(
    config: Arc<client::Config>,
    stream: R,
    host: &str,
    port: u16,
    known: Arc<Mutex<KnownHosts>>,
    label: String,
) -> Result<client::Handle<ClientHandler>>
where
    R: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let rejected = Arc::new(Mutex::new(None));
    let handler = ClientHandler {
        host_token: KnownHosts::host_token(host, port),
        known,
        rejected: Arc::clone(&rejected),
    };
    match tokio::time::timeout(
        Duration::from_secs(15),
        client::connect_stream(config, stream, handler),
    )
    .await
    {
        Ok(Ok(session)) => Ok(session),
        Ok(Err(err)) => {
            let fingerprint = rejected.lock().ok().and_then(|slot| slot.clone());
            if let Some(fingerprint) = fingerprint {
                bail!("主机密钥不匹配（{fingerprint}）：可能存在中间人攻击，已拒绝连接");
            }
            bail!("连接 {label} 失败：{err}");
        }
        Err(_) => bail!("连接 {label} 超时（15s）"),
    }
}

/// 按「指定私钥 / 自动扫描 → 密码 → 键盘交互」的顺序认证一个已握手的连接。
///
/// 密码为空且提供了终端交互入口时，公钥失败后会在终端提示输入密码（最多 3 次），
/// 再按服务端允许的方式回退到交互式 keyboard-interactive。
async fn authenticate_session(
    session: &mut client::Handle<ClientHandler>,
    user: &str,
    password: &str,
    identity: Option<PathBuf>,
    host: &str,
    prompt: Option<&mut AuthPrompt<'_>>,
) -> Result<()> {
    let mut authenticated = false;
    if let Some(path) = identity.or_else(scan_identity) {
        match load_private_key(&path, password) {
            Ok(key) => {
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), None);
                match session.authenticate_publickey(user, key).await {
                    Ok(auth) if auth.success() => authenticated = true,
                    Ok(_) => eprintln!("[lieterm] 公钥认证被拒绝：{}", path.display()),
                    Err(err) => eprintln!("[lieterm] 公钥认证失败：{err}"),
                }
            }
            Err(err) => eprintln!("[lieterm] 读取私钥 {} 失败：{err}", path.display()),
        }
    }
    let interactive = prompt.is_some() && password.is_empty();
    if !authenticated && password.is_empty() {
        if let Some(prompt) = prompt {
            authenticated = authenticate_interactive(session, user, host, prompt).await?;
        } else {
            // 没有终端可交互（SFTP / 测试）：保留空密码尝试，兼容 PermitEmptyPasswords。
            let auth = session
                .authenticate_password(user, password)
                .await
                .context("密码认证失败")?;
            authenticated = auth.success();
        }
    } else if !authenticated {
        let auth = session
            .authenticate_password(user, password)
            .await
            .context("密码认证失败")?;
        authenticated = auth.success();
        if !authenticated {
            authenticated = keyboard_interactive(session, user, password).await?;
        }
    }
    if !authenticated {
        if interactive {
            bail!("认证失败：密码认证被拒绝");
        }
        if password.is_empty() {
            bail!("认证失败：公钥认证未通过，且没有填写密码；请填写密码或指定私钥");
        }
        bail!("认证失败：公钥、密码与键盘交互均被拒绝");
    }
    Ok(())
}

/// 终端交互认证：先最多 3 次密码提示，服务端仍提供 keyboard-interactive 时再逐项提示。
async fn authenticate_interactive(
    session: &mut client::Handle<ClientHandler>,
    user: &str,
    host: &str,
    prompt: &mut AuthPrompt<'_>,
) -> Result<bool> {
    use russh::MethodKind;
    use russh::client::AuthResult;

    let prompt_text = format!("{user}@{host}'s password: ");
    let mut allow_password = true;
    let mut allow_keyboard = false;
    for attempt in 0..3 {
        if !allow_password {
            break;
        }
        let Some(entered) = prompt.read_line(&prompt_text, false).await? else {
            bail!("认证已取消");
        };
        match session
            .authenticate_password(user, entered)
            .await
            .context("密码认证失败")?
        {
            AuthResult::Success => return Ok(true),
            AuthResult::Failure {
                remaining_methods, ..
            } => {
                allow_password = remaining_methods.contains(&MethodKind::Password);
                allow_keyboard = remaining_methods.contains(&MethodKind::KeyboardInteractive);
                if allow_password && attempt < 2 {
                    prompt.write_text("Permission denied, please try again.\r\n");
                }
            }
        }
    }
    if allow_keyboard {
        return keyboard_interactive_prompt(session, user, prompt).await;
    }
    Ok(false)
}

/// 交互式 keyboard-interactive：把服务端每个提问/说明原样展示在终端里。
async fn keyboard_interactive_prompt(
    session: &mut client::Handle<ClientHandler>,
    user: &str,
    prompt: &mut AuthPrompt<'_>,
) -> Result<bool> {
    use client::KeyboardInteractiveAuthResponse;

    let mut response = session
        .authenticate_keyboard_interactive_start(user, None::<String>)
        .await
        .context("键盘交互认证失败")?;
    loop {
        match response {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                if !name.is_empty() {
                    prompt.write_text(&format!("{name}\r\n"));
                }
                if !instructions.is_empty() {
                    prompt.write_text(&format!("{instructions}\r\n"));
                }
                let mut answers = Vec::with_capacity(prompts.len());
                for item in prompts {
                    let Some(answer) = prompt.read_line(&item.prompt, item.echo).await? else {
                        bail!("认证已取消");
                    };
                    answers.push(answer);
                }
                response = session
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                    .context("键盘交互回答失败")?;
            }
        }
    }
}

/// 建立已认证的 SSH 会话；返回句柄、状态栏标签与跳板机连接。
///
/// SFTP 与测试没有终端交互入口，密码为空时按非交互流程处理。
pub(crate) async fn connect_authenticated(options: AuthOptions) -> Result<AuthSession> {
    connect_authenticated_inner(options, None).await
}

async fn connect_authenticated_inner(
    options: AuthOptions,
    mut prompt: Option<&mut AuthPrompt<'_>>,
) -> Result<AuthSession> {
    let resolved = if options.host.parse::<IpAddr>().is_ok() {
        ssh_config::Resolved::default()
    } else {
        ssh_config::resolve(&options.host)
    };
    let configured_jump = resolved.proxy_jump;
    let host = resolved.hostname.unwrap_or_else(|| options.host.clone());
    let port = if options.port == 22 {
        resolved.port.unwrap_or(options.port)
    } else {
        options.port
    };
    // 与 OpenSSH 一致：未填用户名时先用 ssh config 的 User，再回退到当前系统用户。
    let user = if options.user.trim().is_empty() {
        resolved.user.unwrap_or_else(|| local_username(""))
    } else {
        options.user.trim().to_owned()
    };
    if user.is_empty() {
        bail!("没有用户名：请在连接对话框填写，或在 ~/.ssh/config 里配置 User");
    }
    let identity = options
        .identity
        .as_deref()
        .map(|path| PathBuf::from(shellexpand(path)))
        .or(resolved.identity);

    let known = Arc::new(Mutex::new(KnownHosts::load(
        options
            .known_hosts
            .clone()
            .unwrap_or_else(crate::known_hosts::default_path),
    )));
    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(20)),
        keepalive_max: 3,
        ..Default::default()
    });

    let explicit_jump = options
        .jump
        .as_deref()
        .map(str::trim)
        .filter(|jump| !jump.is_empty());
    let jump_raw = explicit_jump.or(configured_jump.as_deref()).unwrap_or("");
    let hops = resolve_jump_hops(
        jump_raw,
        &options.password,
        &options.jump_password,
        identity.as_deref(),
        &user,
    );

    let mut jump_handles: Vec<client::Handle<ClientHandler>> = Vec::new();
    for (index, hop) in hops.iter().enumerate() {
        let label = format!("跳板机 {}@{}:{}", hop.user, hop.host, hop.port);
        let mut session = if index == 0 {
            establish_tcp(
                config.clone(),
                &hop.host,
                hop.port,
                Arc::clone(&known),
                label,
            )
            .await?
        } else {
            let previous = jump_handles.last().expect("上一跳连接存在");
            let channel = tokio::time::timeout(
                Duration::from_secs(15),
                previous.channel_open_direct_tcpip(
                    hop.host.clone(),
                    u32::from(hop.port),
                    "127.0.0.1",
                    0,
                ),
            )
            .await
            .with_context(|| format!("经上一跳连接 {}:{} 超时", hop.host, hop.port))?
            .with_context(|| format!("经上一跳打不开到 {}:{} 的转发通道", hop.host, hop.port))?;
            establish_stream(
                config.clone(),
                channel.into_stream(),
                &hop.host,
                hop.port,
                Arc::clone(&known),
                label,
            )
            .await?
        };
        authenticate_session(
            &mut session,
            &hop.user,
            &hop.password,
            hop.identity.clone(),
            &hop.host,
            prompt.as_deref_mut(),
        )
        .await
        .with_context(|| format!("跳板机 {}@{}:{}", hop.user, hop.host, hop.port))?;
        jump_handles.push(session);
    }

    let target_label = format!("{host}:{port}");
    let mut session = if let Some(previous) = jump_handles.last() {
        let channel = tokio::time::timeout(
            Duration::from_secs(15),
            previous.channel_open_direct_tcpip(host.clone(), u32::from(port), "127.0.0.1", 0),
        )
        .await
        .with_context(|| format!("经跳板机连接 {target_label} 超时"))?
        .with_context(|| format!("经跳板机打不开到 {target_label} 的转发通道"))?;
        establish_stream(
            config,
            channel.into_stream(),
            &host,
            port,
            Arc::clone(&known),
            target_label,
        )
        .await?
    } else {
        establish_tcp(config, &host, port, known, target_label).await?
    };
    authenticate_session(
        &mut session,
        &user,
        &options.password,
        identity,
        &host,
        prompt,
    )
    .await?;

    let label = if hops.is_empty() {
        format!("{user}@{host}:{port}")
    } else {
        let chain: Vec<String> = hops
            .iter()
            .map(|hop| format!("{}@{}:{}", hop.user, hop.host, hop.port))
            .collect();
        format!("{user}@{host}:{port} via {}", chain.join(" → "))
    };
    Ok(AuthSession {
        handle: session,
        label,
        jumps: jump_handles,
    })
}
impl client::Handler for ClientHandler {
    type Error = anyhow::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool> {
        let public = match server_public_key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(certificate) => {
                russh::keys::PublicKey::from(certificate.public_key().clone())
            }
        };
        let openssh = public.to_openssh().context("编码主机密钥失败")?;
        let status = {
            let known = self.known.lock().expect("known_hosts");
            known.check(&self.host_token, &openssh)
        };
        match status {
            HostKeyStatus::Match => Ok(true),
            HostKeyStatus::Unknown => {
                let fingerprint = public.fingerprint(russh::keys::HashAlg::Sha256);
                let mut known = self.known.lock().expect("known_hosts");
                if let Err(err) = known.append(&self.host_token, &openssh) {
                    eprintln!("[lieterm] 写入 known_hosts 失败：{err}");
                } else {
                    eprintln!("[lieterm] 首次连接 {fingerprint}，已记录到 known_hosts");
                }
                Ok(true)
            }
            HostKeyStatus::Mismatch => {
                let fingerprint = public.fingerprint(russh::keys::HashAlg::Sha256).to_string();
                eprintln!(
                    "[lieterm] 主机密钥不匹配 {}：{fingerprint}",
                    self.host_token
                );
                if let Ok(mut rejected) = self.rejected.lock() {
                    *rejected = Some(fingerprint);
                }
                Ok(false)
            }
        }
    }
}

/// 一条已认证的 SSH 连接；可承载多个 shell channel。
#[derive(Clone)]
pub struct SshConnection {
    handle: Arc<AsyncMutex<client::Handle<ClientHandler>>>,
    /// 跳板机连接句柄：随所有 channel 的生命周期保持存活，最后一个引用释放后关闭。
    _jumps: Arc<Vec<client::Handle<ClientHandler>>>,
    label: String,
    channels: Arc<AtomicUsize>,
}

impl SshConnection {
    fn new(
        handle: client::Handle<ClientHandler>,
        label: String,
        jumps: Vec<client::Handle<ClientHandler>>,
    ) -> Self {
        Self {
            handle: Arc::new(AsyncMutex::new(handle)),
            _jumps: Arc::new(jumps),
            label: label.clone(),
            channels: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// 在同一连接上开一个新的 PTY shell channel。
    pub fn spawn_channel(
        &self,
        handle: &tokio::runtime::Handle,
        cols: u32,
        rows: u32,
        input: UnboundedReceiver<UiEvent>,
        bridge: Bridge,
    ) {
        let connection = self.clone();
        handle.spawn(async move {
            // 复用连接上的新 channel 也需要通知界面切到会话态，否则标签会一直停在“正在连接…”。
            bridge.notify(SshEvent::Connected(connection.label().to_owned()));
            if let Err(err) = connection.run_channel(cols, rows, input, &bridge).await {
                eprintln!("[lieterm] SSH channel 错误：{err:#}");
                bridge.notify(SshEvent::Error(format!("{err:#}")));
            }
        });
    }

    async fn run_channel(
        &self,
        cols: u32,
        rows: u32,
        mut input: UnboundedReceiver<UiEvent>,
        bridge: &Bridge,
    ) -> Result<()> {
        self.channels.fetch_add(1, Ordering::SeqCst);
        let mut channel = {
            let handle = self.handle.lock().await;
            handle
                .channel_open_session()
                .await
                .context("打开会话通道失败")?
        };
        channel
            .request_pty(true, "xterm-256color", cols, rows, 0, 0, &[])
            .await
            .context("申请 PTY 失败")?;
        channel
            .request_shell(true)
            .await
            .context("启动 shell 失败")?;

        let mut scanner = zmodem::Scanner::default();
        let mut state: Option<Zmodem> = None;

        loop {
            tokio::select! {
                message = channel.wait() => {
                    match message {
                        Some(ChannelMsg::Data { data }) => {
                            receive(&mut channel, bridge, &mut scanner, &mut state, &data).await?;
                        }
                        Some(ChannelMsg::ExtendedData { data, ext: 1 }) => {
                            receive(&mut channel, bridge, &mut scanner, &mut state, &data).await?;
                        }
                        Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                        Some(_) => {}
                    }
                }
                event = input.recv() => {
                    match event {
                        Some(UiEvent::Input(bytes)) if bytes.is_empty() => {}
                        Some(UiEvent::Input(bytes)) if state.is_some() => {
                            // 传输期间输入只认 Ctrl+C：中止并交还终端。
                            if bytes.contains(&0x03) {
                                cancel(&mut channel, &mut state, bridge, "已中止 ZMODEM 传输").await?;
                            }
                        }
                        Some(UiEvent::Input(bytes)) => {
                            channel.data_bytes(bytes).await.context("发送终端输入失败")?;
                        }
                        Some(UiEvent::Resize { cols, rows, px_width, px_height }) => {
                            channel.window_change(cols, rows, px_width, px_height).await?;
                        }
                        Some(UiEvent::ZmodemFiles(files)) => {
                            if let Some(Zmodem::Awaiting { role: zmodem::Role::Upload, .. }) = state {
                                choose_upload(&mut channel, bridge, &mut state, files).await?;
                            }
                        }
                        Some(UiEvent::ZmodemTarget(dir)) => {
                            if let Some(Zmodem::Awaiting { role: zmodem::Role::Download, .. }) = state {
                                choose_download(&mut channel, bridge, &mut state, dir).await?;
                            }
                        }
                        None => break,
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(zmodem::TIMEOUT_SECONDS)), if matches!(state, Some(Zmodem::Active(_, _))) => {
                    if let Some(Zmodem::Active(transfer, transferred)) = state.as_mut() {
                        let out = transfer.timeout();
                        *transferred += out.len() as u64;
                        bridge.notify(SshEvent::ZmodemTransferProgress {
                            transferred: *transferred,
                            total: None,
                        });
                        write(&mut channel, out).await?;
                        settle(&mut channel, bridge, &mut state).await?;
                    }
                }
            }
        }

        let remaining = self
            .channels
            .fetch_sub(1, Ordering::SeqCst)
            .saturating_sub(1);
        if remaining == 0 {
            let handle = self.handle.lock().await;
            let _ = handle
                .disconnect(Disconnect::ByApplication, "lieterm exit", "zh")
                .await;
            bridge.notify(SshEvent::Closed);
        }
        Ok(())
    }
}

type SshChannel = russh::Channel<client::Msg>;

/// 终端里进行中的 ZMODEM：等用户选文件 / 目录，或正在传。
enum Zmodem {
    Awaiting { role: zmodem::Role, wire: Vec<u8> },
    Active(Box<zmodem::Transfer>, u64),
}

async fn write(channel: &mut SshChannel, bytes: Vec<u8>) -> Result<()> {
    if !bytes.is_empty() {
        channel
            .data_bytes(bytes)
            .await
            .context("发送 ZMODEM 数据失败")?;
    }
    Ok(())
}

/// 远端输出到达：普通文本上屏，ZMODEM 起始帧转入协议处理。
async fn receive(
    channel: &mut SshChannel,
    bridge: &Bridge,
    scanner: &mut zmodem::Scanner,
    state: &mut Option<Zmodem>,
    data: &[u8],
) -> Result<()> {
    if let Some(Zmodem::Awaiting { wire, .. }) = state {
        // 用户还在选择：远端会反复重发起始帧，先攒着（上限防失控）。
        if wire.len() < 64 * 1024 {
            wire.extend_from_slice(data);
        }
        return Ok(());
    }
    if let Some(Zmodem::Active(transfer, transferred)) = state.as_mut() {
        let out = transfer.feed(data);
        *transferred += out.len() as u64;
        bridge.notify(SshEvent::ZmodemTransferProgress {
            transferred: *transferred,
            total: None,
        });
        drive(channel, transfer, out).await?;
        return settle(channel, bridge, state).await;
    }
    let (display, detected) = scanner.push(data);
    if !display.is_empty() {
        bridge.notify(SshEvent::Data(display));
    }
    if let Some(detection) = detected {
        bridge.notify(SshEvent::ZmodemRequest {
            upload: detection.role == zmodem::Role::Upload,
        });
        *state = Some(Zmodem::Awaiting {
            role: detection.role,
            wire: detection.wire,
        });
    }
    Ok(())
}

/// 用户选好了上传文件（空 = 取消）。
async fn choose_upload(
    channel: &mut SshChannel,
    bridge: &Bridge,
    state: &mut Option<Zmodem>,
    files: Vec<PathBuf>,
) -> Result<()> {
    let Some(Zmodem::Awaiting {
        role: zmodem::Role::Upload,
        wire,
    }) = state.take()
    else {
        return Ok(());
    };
    if files.is_empty() {
        write(channel, zmodem::CANCEL.to_vec()).await?;
        bridge.notify(SshEvent::ZmodemNotice("已取消 ZMODEM 上传".to_owned()));
        return Ok(());
    }
    let upload_name = files
        .first()
        .map(|p| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_default();
    match zmodem::Transfer::upload(files) {
        Ok(mut transfer) => {
            // 等待选择期间对端可能重发多次 ZRINIT，只喂第一帧。
            let out = transfer.feed(zmodem::first_frame(&wire));
            let transferred = out.len() as u64;
            drive(channel, &mut transfer, out).await?;
            bridge.notify(SshEvent::ZmodemTransferProgress {
                transferred,
                total: None,
            });
            if transfer.is_done() {
                bridge.notify(SshEvent::ZmodemTransferFinished);
                bridge.notify(SshEvent::ZmodemNotice(transfer.summary()));
            } else {
                bridge.notify(SshEvent::ZmodemTransferStarted {
                    name: upload_name,
                    download: false,
                });
                *state = Some(Zmodem::Active(Box::new(transfer), transferred));
            }
        }
        Err(err) => {
            write(channel, zmodem::CANCEL.to_vec()).await?;
            bridge.notify(SshEvent::ZmodemNotice(format!("ZMODEM 上传失败：{err:#}")));
        }
    }
    Ok(())
}

/// 用户选好了下载目录（`None` = 取消）。
async fn choose_download(
    channel: &mut SshChannel,
    bridge: &Bridge,
    state: &mut Option<Zmodem>,
    dir: Option<PathBuf>,
) -> Result<()> {
    let Some(Zmodem::Awaiting {
        role: zmodem::Role::Download,
        wire: _,
    }) = state.take()
    else {
        return Ok(());
    };
    let Some(dir) = dir else {
        write(channel, zmodem::CANCEL.to_vec()).await?;
        bridge.notify(SshEvent::ZmodemNotice("已取消 ZMODEM 下载".to_owned()));
        return Ok(());
    };
    match zmodem::Transfer::download(dir) {
        Ok(mut transfer) => {
            // 接收端在构造时就排好了 ZRINIT；触发检测的 ZRQINIT 直接丢掉，
            // 否则会再回一个 ZRINIT，让对端重复发 ZFILE。
            let out = transfer.poll();
            let transferred = out.len() as u64;
            drive(channel, &mut transfer, out).await?;
            bridge.notify(SshEvent::ZmodemTransferProgress {
                transferred,
                total: None,
            });
            if transfer.is_done() {
                bridge.notify(SshEvent::ZmodemTransferFinished);
                bridge.notify(SshEvent::ZmodemNotice(transfer.summary()));
            } else {
                bridge.notify(SshEvent::ZmodemTransferStarted {
                    name: "下载中".to_owned(),
                    download: true,
                });
                *state = Some(Zmodem::Active(Box::new(transfer), transferred));
            }
        }
        Err(err) => {
            write(channel, zmodem::CANCEL.to_vec()).await?;
            bridge.notify(SshEvent::ZmodemNotice(format!("ZMODEM 下载失败：{err:#}")));
        }
    }
    Ok(())
}

/// 用户取消 / Ctrl+C：中止并通知对端。
async fn cancel(
    channel: &mut SshChannel,
    state: &mut Option<Zmodem>,
    bridge: &Bridge,
    message: &str,
) -> Result<()> {
    let bytes = match state.take() {
        Some(Zmodem::Active(mut transfer, _)) => transfer.abort(),
        Some(Zmodem::Awaiting { .. }) => zmodem::CANCEL.to_vec(),
        None => Vec::new(),
    };
    write(channel, bytes).await?;
    bridge.notify(SshEvent::ZmodemTransferFinished);
    bridge.notify(SshEvent::ZmodemNotice(message.to_owned()));
    Ok(())
}

/// 不断把状态机产出的字节写回远端，直到空闲或结束。
async fn drive(
    channel: &mut SshChannel,
    transfer: &mut zmodem::Transfer,
    mut out: Vec<u8>,
) -> Result<()> {
    loop {
        write(channel, std::mem::take(&mut out)).await?;
        if transfer.is_done() {
            break;
        }
        out = transfer.poll();
        if out.is_empty() {
            break;
        }
    }
    Ok(())
}

/// 传输结束就收口并给出提示。
async fn settle(
    channel: &mut SshChannel,
    bridge: &Bridge,
    state: &mut Option<Zmodem>,
) -> Result<()> {
    let (done, summary) = if let Some(Zmodem::Active(transfer, _)) = state.as_mut() {
        drive(channel, transfer, Vec::new()).await?;
        let done = transfer.is_done();
        let summary = transfer.summary().to_owned();
        (done, Some(summary))
    } else {
        (false, None)
    };
    if done {
        if let Some(Zmodem::Active(_, _)) = state.take() {
            bridge.notify(SshEvent::ZmodemTransferFinished);
        }
        if let Some(summary) = summary {
            bridge.notify(SshEvent::ZmodemNotice(summary));
        }
    }
    Ok(())
}

pub fn spawn(
    handle: &tokio::runtime::Handle,
    mut options: ConnectOptions,
    mut input: UnboundedReceiver<UiEvent>,
    bridge: Bridge,
    on_ready: impl FnOnce(Arc<SshConnection>) + Send + 'static,
) {
    handle.spawn(async move {
        let auth_options = AuthOptions {
            host: options.host.clone(),
            port: options.port,
            user: options.user.clone(),
            password: options.password.clone(),
            identity: options.identity.clone(),
            jump: options.jump.clone(),
            jump_password: options.jump_password.clone(),
            known_hosts: options.known_hosts.clone(),
        };
        let result = {
            let mut prompt = AuthPrompt::new(&mut input, &bridge);
            let result = connect_authenticated_inner(auth_options, Some(&mut prompt)).await;
            if let Some((cols, rows)) = prompt.last_size {
                options.cols = cols;
                options.rows = rows;
            }
            result
        };
        match result {
            Ok(auth) => {
                let connection = Arc::new(SshConnection::new(auth.handle, auth.label, auth.jumps));
                on_ready(Arc::clone(&connection));
                bridge.notify(SshEvent::Connected(connection.label().to_owned()));
                if let Err(err) = connection
                    .run_channel(options.cols, options.rows, input, &bridge)
                    .await
                {
                    eprintln!("[lieterm] SSH 会话错误：{err:#}");
                    bridge.notify(SshEvent::Error(format!("{err:#}")));
                    bridge.notify(SshEvent::Closed);
                }
            }
            Err(err) => {
                eprintln!("[lieterm] SSH 会话错误：{err:#}");
                bridge.notify(SshEvent::Error(format!("{err:#}")));
                bridge.notify(SshEvent::Closed);
            }
        }
    });
}

/// 密码认证之外，服务器可能只支持 keyboard-interactive：把密码回填到每个提问。
async fn keyboard_interactive(
    session: &mut client::Handle<ClientHandler>,
    user: &str,
    password: &str,
) -> Result<bool> {
    use client::KeyboardInteractiveAuthResponse;

    if password.is_empty() {
        return Ok(false);
    }
    let mut response = session
        .authenticate_keyboard_interactive_start(user, None::<String>)
        .await
        .context("键盘交互认证失败")?;
    loop {
        match response {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let answers = prompts.iter().map(|_| password.to_owned()).collect();
                response = session
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                    .context("键盘交互回答失败")?;
            }
        }
    }
}

/// 优先用指定私钥；加密私钥用对话框里的密码尝试解锁一次。
fn load_private_key(path: &Path, password: &str) -> Result<russh::keys::PrivateKey> {
    if let Ok(key) = russh::keys::load_secret_key(path, None) {
        return Ok(key);
    }
    if password.is_empty() {
        bail!("私钥已加密，且没有可用的密码");
    }
    russh::keys::load_secret_key(path, Some(password)).map_err(Into::into)
}

/// 没有指定私钥时，扫描 `~/.ssh/id_*` 的常见默认密钥。
fn scan_identity() -> Option<PathBuf> {
    let home = crate::known_hosts::home_dir()?;
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .into_iter()
        .map(|name| home.join(".ssh").join(name))
        .find(|path| path.is_file())
}

/// 展开 `~`（对话框里可能手写 `~/.ssh/id_ed25519`）。
fn shellexpand(value: &str) -> String {
    if let Some(rest) = value.strip_prefix("~/")
        && let Some(home) = crate::known_hosts::home_dir()
    {
        return home.join(rest).to_string_lossy().into_owned();
    }
    value.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::SessionEvent;
    use russh::client::Handler as _;
    use russh::keys::PrivateKey;
    use russh::server;
    use std::time::Duration;
    use tokio::sync::mpsc;

    #[test]
    fn proxy_jump_spec_parses_user_port_ipv6_and_chain() {
        let hops = parse_proxy_jump("ops@bastion:2222, jump2");
        assert_eq!(hops.len(), 2);
        assert_eq!(hops[0].user.as_deref(), Some("ops"));
        assert_eq!(hops[0].host, "bastion");
        assert_eq!(hops[0].port, Some(2222));
        assert_eq!(hops[1].user, None);
        assert_eq!(hops[1].host, "jump2");
        assert_eq!(hops[1].port, None);

        let uri = parse_proxy_jump("ssh://alice@[2001:db8::1]:2200/");
        assert_eq!(uri.len(), 1);
        assert_eq!(uri[0].user.as_deref(), Some("alice"));
        assert_eq!(uri[0].host, "2001:db8::1");
        assert_eq!(uri[0].port, Some(2200));

        assert!(parse_proxy_jump("").is_empty());
        assert!(parse_proxy_jump("none").is_empty());
    }

    /// 内存 SSH 服务器：接受 tester/secret，开 PTY + shell 后发 banner 并回显输入。
    struct TestServer;

    impl server::Handler for TestServer {
        type Error = anyhow::Error;

        async fn auth_password(&mut self, user: &str, password: &str) -> Result<server::Auth> {
            if user == "tester" && password == "secret" {
                Ok(server::Auth::Accept)
            } else {
                Ok(server::Auth::reject())
            }
        }

        async fn channel_open_session(
            &mut self,
            _channel: russh::Channel<russh::server::Msg>,
            reply: server::ChannelOpenHandle,
            _session: &mut server::Session,
        ) -> Result<()> {
            reply.accept().await;
            Ok(())
        }

        async fn pty_request(
            &mut self,
            channel: russh::ChannelId,
            _term: &str,
            _cols: u32,
            _rows: u32,
            _px_width: u32,
            _px_height: u32,
            _modes: &[(russh::Pty, u32)],
            session: &mut server::Session,
        ) -> Result<()> {
            session.channel_success(channel)?;
            Ok(())
        }

        async fn shell_request(
            &mut self,
            channel: russh::ChannelId,
            session: &mut server::Session,
        ) -> Result<()> {
            session.channel_success(channel)?;
            session.data(channel, b"hello from ssh\r\n".to_vec())?;
            Ok(())
        }

        async fn data(
            &mut self,
            channel: russh::ChannelId,
            data: &[u8],
            session: &mut server::Session,
        ) -> Result<()> {
            session.data(channel, data.to_vec())?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn ssh_password_auth_and_data_relay_work_end_to_end() {
        let temp = std::env::temp_dir().join(format!("lieterm-ssh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("临时目录");
        let known = temp.join("known_hosts");

        let mut server_config = server::Config {
            inactivity_timeout: None,
            auth_rejection_time: Duration::from_millis(1),
            ..Default::default()
        };
        server_config.keys.push(
            PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .expect("主机密钥"),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server_join = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept");
            server::run_stream(Arc::new(server_config), socket, TestServer)
                .await
                .expect("server");
        });

        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let bridge = crate::app::Bridge::new(event_tx, crate::app::Wake::new(), 1);
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let options = ConnectOptions {
            host: "127.0.0.1".to_owned(),
            port,
            user: "tester".to_owned(),
            password: "secret".to_owned(),
            identity: Some(temp.join("no-key").to_string_lossy().into_owned()),
            jump: None,
            jump_password: String::new(),
            known_hosts: Some(known.clone()),
            cols: 80,
            rows: 24,
        };
        spawn(
            &tokio::runtime::Handle::current(),
            options,
            input_rx,
            bridge,
            |_| {},
        );

        input_tx
            .send(UiEvent::Input(b"ping\r\n".to_vec()))
            .expect("输入");

        let (mut connected, mut banner, mut echo) = (false, false, false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && !(connected && banner && echo) {
            match tokio::time::timeout(Duration::from_millis(200), event_rx.recv()).await {
                Ok(Some(SessionEvent {
                    event: SshEvent::Connected(label),
                    ..
                })) => {
                    assert!(label.contains("tester@127.0.0.1"), "{label}");
                    connected = true;
                }
                Ok(Some(SessionEvent {
                    event: SshEvent::Data(bytes),
                    ..
                })) => {
                    let text = String::from_utf8_lossy(&bytes);
                    banner |= text.contains("hello from ssh");
                    echo |= text.contains("ping");
                }
                Ok(Some(SessionEvent {
                    event: SshEvent::Error(err),
                    ..
                })) => panic!("SSH 错误：{err}"),
                Ok(Some(SessionEvent {
                    event:
                        SshEvent::AuthPrompt
                        | SshEvent::ZmodemRequest { .. }
                        | SshEvent::ZmodemNotice(_)
                        | SshEvent::ZmodemTransferStarted { .. }
                        | SshEvent::ZmodemTransferProgress { .. }
                        | SshEvent::ZmodemTransferFinished
                        | SshEvent::Closed,
                    ..
                }))
                | Ok(None)
                | Err(_) => {}
            }
        }
        assert!(connected, "未收到 Connected");
        assert!(banner, "未收到服务器 banner");
        assert!(echo, "未收到输入回显");

        drop(input_tx);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), server_join).await;
        assert!(known.exists(), "known_hosts 应记录主机密钥");
    }
    #[tokio::test]
    async fn changed_host_key_is_rejected() {
        let temp = std::env::temp_dir().join(format!("lieterm-hostkey-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).expect("临时目录");
        let path = temp.join("known_hosts");

        let key_a =
            PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).expect("key A");
        let key_b =
            PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).expect("key B");
        let token = KnownHosts::host_token("example.com", 2222);
        let mut known = KnownHosts::load(path);
        known
            .append(
                &token,
                &key_a.public_key().to_openssh().expect("openssh key A"),
            )
            .expect("append");

        let rejected = Arc::new(Mutex::new(None));
        let mut handler = ClientHandler {
            host_token: token,
            known: Arc::new(Mutex::new(known)),
            rejected: Arc::clone(&rejected),
        };
        let offer = PublicKeyOrCertificate::PublicKey {
            key: key_b.public_key().clone(),
            hash_alg: None,
        };
        assert!(
            !handler.check_server_key(&offer).await.expect("check"),
            "主机密钥变化必须拒绝"
        );
        assert!(
            rejected.lock().expect("rejected").is_some(),
            "应记录被拒指纹"
        );
    }
}
