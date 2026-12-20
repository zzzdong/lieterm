//! 本地 shell 会话：Windows 走 ConPTY（`conpty`），Unix 走 pty（`portable-pty`）。
//!
//! 与 `ssh.rs` 共用同一套 `UiEvent` / `SshEvent`：UI 只认"连上了 / 收到字节 / 关了"，
//! 因而终端渲染、键盘编码、resize 都能在没有 SSH 服务器的环境下真实验证。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context as _, Result};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::app::{Bridge, SshEvent, UiEvent};

/// 探测到的本地 shell：显示名 + 可执行文件路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOption {
    pub name: String,
    pub command: String,
}

static DETECTED_SHELLS: OnceLock<Vec<ShellOption>> = OnceLock::new();

/// 探测本机实际可用的本地 shell（结果缓存）。
///
/// 下拉里只出现磁盘上真实存在且可执行的文件，不再列出硬编码的 Windows 路径。
#[must_use]
pub fn detect_shells() -> &'static [ShellOption] {
    DETECTED_SHELLS.get_or_init(detect_shells_uncached)
}

/// 默认 shell：取探测列表第一项（Unix 优先 `$SHELL`，Windows 优先 PowerShell 7）。
#[must_use]
pub fn default_shell() -> String {
    detect_shells()
        .first()
        .map(|shell| shell.command.clone())
        .unwrap_or_else(fallback_shell)
}

fn fallback_shell() -> String {
    if cfg!(windows) {
        "cmd.exe".to_owned()
    } else {
        "/bin/sh".to_owned()
    }
}

fn detect_shells_uncached() -> Vec<ShellOption> {
    #[cfg(windows)]
    {
        detect_windows()
    }
    #[cfg(unix)]
    {
        detect_unix()
    }
    #[cfg(not(any(unix, windows)))]
    {
        vec![ShellOption {
            name: "系统 Shell".to_owned(),
            command: fallback_shell(),
        }]
    }
}

#[cfg(unix)]
fn detect_unix() -> Vec<ShellOption> {
    let mut shells = Vec::new();
    let mut seen = Vec::new();

    // 1. 当前用户的登录 shell 优先。
    if let Some(shell) = std::env::var_os("SHELL") {
        let shell = PathBuf::from(shell);
        if is_executable(&shell) {
            push_shell(
                &mut shells,
                &mut seen,
                friendly_name(&shell),
                absolute(shell),
            );
        }
    }

    // 2. 系统登记的合法登录 shell（如 /etc/shells）。
    if let Ok(registry) = std::fs::read_to_string("/etc/shells") {
        for line in registry.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let path = PathBuf::from(line);
            if is_executable(&path) && !is_non_shell(&path) {
                push_shell(&mut shells, &mut seen, friendly_name(&path), absolute(path));
            }
        }
    }

    // 3. PATH 中常见 shell（有些环境安装后不会写入 /etc/shells）。
    for (label, names) in [
        ("Bash", &["bash"][..]),
        ("Zsh", &["zsh"][..]),
        ("Fish", &["fish"][..]),
        ("Nushell", &["nu"][..]),
        ("POSIX sh", &["sh"][..]),
        ("Ksh", &["ksh"][..]),
        ("Tcsh", &["tcsh"][..]),
        ("Dash", &["dash"][..]),
    ] {
        if let Some(path) = names.iter().find_map(|name| which(name)) {
            let path = absolute(path);
            if is_executable(&path) {
                push_shell(&mut shells, &mut seen, label.to_owned(), path);
            }
        }
    }

    if shells.is_empty() {
        let command = std::env::var("SHELL")
            .ok()
            .filter(|shell| is_executable(Path::new(shell)))
            .unwrap_or_else(fallback_shell);
        shells.push(ShellOption {
            name: friendly_name(Path::new(&command)),
            command,
        });
    }
    shells
}

#[cfg(windows)]
fn detect_windows() -> Vec<ShellOption> {
    let mut shells = Vec::new();
    let mut seen = Vec::new();
    let program_files = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let program_files_x86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let system_root = std::env::var_os("SystemRoot").map(PathBuf::from);

    let mut push_named = |name: &str, path: Option<PathBuf>| {
        if let Some(path) = path.filter(|path| is_executable(path)) {
            push_shell(&mut shells, &mut seen, name.to_owned(), absolute(path));
        }
    };

    // PowerShell 7：PATH 优先，其次标准安装目录。
    push_named(
        "PowerShell 7",
        which("pwsh.exe")
            .or_else(|| which("pwsh"))
            .or_else(|| {
                program_files
                    .as_ref()
                    .map(|dir| dir.join(r"PowerShell\7\pwsh.exe"))
            })
            .or_else(|| {
                local_app_data
                    .as_ref()
                    .map(|dir| dir.join(r"Microsoft\WindowsApps\pwsh.exe"))
            }),
    );
    // Windows PowerShell 5.1。
    push_named(
        "Windows PowerShell",
        which("powershell.exe").or_else(|| {
            system_root
                .as_ref()
                .map(|dir| dir.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        }),
    );
    // 命令提示符：PATH 或 ComSpec。
    push_named(
        "命令提示符",
        which("cmd.exe")
            .or_else(|| std::env::var_os("ComSpec").map(PathBuf::from))
            .or_else(|| {
                system_root
                    .as_ref()
                    .map(|dir| dir.join(r"System32\cmd.exe"))
            }),
    );
    // Git Bash：常见安装目录 + PATH 里的 bash.exe（若与上面不重复）。
    for dir in [&program_files, &program_files_x86] {
        if let Some(dir) = dir {
            push_named("Git Bash", Some(dir.join(r"Git\bin\bash.exe")));
        }
    }
    if let Some(dir) = &local_app_data {
        push_named("Git Bash", Some(dir.join(r"Programs\Git\bin\bash.exe")));
    }
    push_named("Bash", which("bash.exe"));
    push_named("Nushell", which("nu.exe"));

    if shells.is_empty() {
        shells.push(ShellOption {
            name: "命令提示符".to_owned(),
            command: fallback_shell(),
        });
    }
    shells
}

fn push_shell(shells: &mut Vec<ShellOption>, seen: &mut Vec<PathBuf>, name: String, path: PathBuf) {
    let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    if seen.iter().any(|existing| existing == &key) {
        return;
    }
    seen.push(key);
    shells.push(ShellOption {
        name,
        command: path.to_string_lossy().into_owned(),
    });
}

fn absolute(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|dir| dir.join(&path))
            .unwrap_or(path)
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    true
}

fn is_non_shell(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    name.contains("nologin") || name == "false"
}

fn friendly_name(path: &Path) -> String {
    let raw = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("shell");
    let stem = raw.strip_suffix(".exe").unwrap_or(raw);
    match stem.to_ascii_lowercase().as_str() {
        "bash" => "Bash".to_owned(),
        "zsh" => "Zsh".to_owned(),
        "fish" => "Fish".to_owned(),
        "sh" => "POSIX sh".to_owned(),
        "dash" => "Dash".to_owned(),
        "ksh" => "Ksh".to_owned(),
        "tcsh" | "csh" => "Csh".to_owned(),
        "nu" => "Nushell".to_owned(),
        "pwsh" => "PowerShell 7".to_owned(),
        "powershell" => "Windows PowerShell".to_owned(),
        "cmd" => "命令提示符".to_owned(),
        _ => stem.to_owned(),
    }
}

/// 解析 `LIETERM_LOCAL`：空 / 未设 ⇒ `None`；`1` / `on` ⇒ 默认 shell；
/// 其它值既可以是命令名（`cmd`、`bash`）也可以是绝对路径。
#[must_use]
pub fn shell_from_env() -> Option<String> {
    let value = std::env::var("LIETERM_LOCAL").ok()?;
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("on") {
        return Some(default_shell());
    }
    Some(which(value).map_or_else(
        || value.to_owned(),
        |path| path.to_string_lossy().into_owned(),
    ))
}

fn which(name: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(name);
    if direct.components().count() > 1 && is_executable(&direct) {
        return Some(absolute(direct));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
        .map(absolute)
}

/// 在后台线程里跑一个本地 shell；`input` 与 SSH 会话同一条通道（输入 / resize）。
pub fn spawn(shell: &str, cols: u16, rows: u16, input: UnboundedReceiver<UiEvent>, bridge: Bridge) {
    let shell = shell.to_owned();
    let error_bridge = bridge.clone();
    let spawned = std::thread::Builder::new()
        .name("lieterm-local".to_owned())
        .spawn(move || {
            let mut input = input;
            if let Err(err) = run(&shell, cols, rows, &mut input, &bridge) {
                bridge.notify(SshEvent::Error(format!("{err:#}")));
                bridge.notify(SshEvent::Closed);
            }
        });
    if spawned.is_err() {
        error_bridge.notify(SshEvent::Error("无法启动本地 shell 线程".to_owned()));
    }
}

/// 读端 → UI 事件；进程退出（读 0 / 出错）时补一条 `Closed`。
fn relay<R: Read + Send + 'static>(mut reader: R, bridge: Bridge) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("lieterm-local-read".to_owned())
        .spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => bridge.notify(SshEvent::Data(buf[..n].to_vec())),
                }
            }
            bridge.notify(SshEvent::Closed);
        })
        .expect("启动读线程失败")
}

#[cfg(windows)]
fn run(
    shell: &str,
    cols: u16,
    rows: u16,
    input: &mut UnboundedReceiver<UiEvent>,
    bridge: &Bridge,
) -> Result<()> {
    // Windows 不用 portable-pty：它以 `PSEUDOCONSOLE_WIN32_INPUT_MODE` 建 ConPTY，
    // 写入的 VT 输入不会被 shell 解释（表现为"只收到 4 字节初始化、命令没反应"）。
    let mut command = std::process::Command::new(shell);
    command.env("TERM", "xterm-256color");
    if let Ok(cwd) = std::env::current_dir() {
        command.current_dir(cwd);
    }
    let mut options = conpty::ProcessOptions::default();
    options.set_console_size(Some((
        i16::try_from(cols).unwrap_or(i16::MAX),
        i16::try_from(rows).unwrap_or(i16::MAX),
    )));
    let mut process = options.spawn(command).context("启动本地 shell 失败")?;

    // `PipeReader` 不是 `Send`；转成 `std::fs::File` 交给读线程（`From` 会转移句柄所有权）。
    let reader: std::fs::File = process.output().context("取 PTY 读端失败")?.into();
    let mut writer = process.input().context("取 PTY 写端失败")?;

    bridge.notify(SshEvent::Connected(format!("本地 {shell}")));
    let relay_handle = relay(reader, bridge.clone());

    while let Some(event) = input.blocking_recv() {
        match event {
            UiEvent::Input(bytes) if bytes.is_empty() => {}
            UiEvent::Input(bytes) => {
                writer.write_all(&bytes).context("发送终端输入失败")?;
                let _ = writer.flush();
            }
            UiEvent::Resize { cols, rows, .. } => {
                let _ = process.resize(
                    i16::try_from(cols).unwrap_or(i16::MAX),
                    i16::try_from(rows).unwrap_or(i16::MAX),
                );
            }
            // 本地 shell 不做 ZMODEM，忽略对话框结果。
            UiEvent::ZmodemFiles(_) | UiEvent::ZmodemTarget(_) => {}
        }
    }

    let _ = process.exit(0);
    let _ = relay_handle.join();
    Ok(())
}

#[cfg(unix)]
fn run(
    shell: &str,
    cols: u16,
    rows: u16,
    input: &mut UnboundedReceiver<UiEvent>,
    bridge: &Bridge,
) -> Result<()> {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let pty = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("创建 PTY 失败")?;

    let mut command = CommandBuilder::new(shell);
    command.env("TERM", "xterm-256color");
    if let Ok(cwd) = std::env::current_dir() {
        command.cwd(cwd);
    }
    let mut child = pty
        .slave
        .spawn_command(command)
        .context("启动本地 shell 失败")?;
    drop(pty.slave);

    let reader = pty.master.try_clone_reader().context("取 PTY 读端失败")?;
    let mut writer = pty.master.take_writer().context("取 PTY 写端失败")?;

    bridge.notify(SshEvent::Connected(format!("本地 {shell}")));
    let relay_handle = relay(reader, bridge.clone());

    while let Some(event) = input.blocking_recv() {
        match event {
            UiEvent::Input(bytes) if bytes.is_empty() => {}
            UiEvent::Input(bytes) => {
                writer.write_all(&bytes).context("发送终端输入失败")?;
                let _ = writer.flush();
            }
            UiEvent::Resize { cols, rows, .. } => {
                let _ = pty.master.resize(PtySize {
                    rows: u16::try_from(rows).unwrap_or(u16::MAX),
                    cols: u16::try_from(cols).unwrap_or(u16::MAX),
                    pixel_width: 0,
                    pixel_height: 0,
                });
            }
            // 本地 shell 不做 ZMODEM，忽略对话框结果。
            UiEvent::ZmodemFiles(_) | UiEvent::ZmodemTarget(_) => {}
        }
    }

    drop(writer);
    let _ = child.kill();
    let _ = child.wait();
    let _ = relay_handle.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_shell_resolves_to_an_executable() {
        let shell = default_shell();
        assert!(!shell.is_empty());
        assert!(
            is_executable(Path::new(&shell)),
            "默认 shell 应是可执行文件: {shell}"
        );
    }

    /// 真实 fish 启动联调：`LIETERM_FISH_TEST=1` 时用 PTY 跑 fish，终端应答需写回。
    #[cfg(unix)]
    #[test]
    fn fish_startup_accepts_terminal_replies() {
        use std::io::Write as _;
        use std::time::{Duration, Instant};

        if std::env::var_os("LIETERM_FISH_TEST").is_none() {
            return;
        }
        let Some(fish) = which("fish") else {
            return;
        };
        let pty = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut command = portable_pty::CommandBuilder::new(fish);
        command.env("TERM", "xterm-256color");
        command.arg("--no-config");
        command.arg("-i");
        let mut child = pty.slave.spawn_command(command).expect("spawn fish");
        drop(pty.slave);
        let mut reader = pty.master.try_clone_reader().expect("reader");
        let mut writer = pty.master.take_writer().expect("writer");

        let (tx, rx) = std::sync::mpsc::channel();
        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let mut terminal = crate::term::Terminal::new(
            80,
            24,
            crate::term::FontConfig {
                family: "monospace".to_owned(),
                cell_width: 8.0,
                font_size: crate::term::DEFAULT_FONT_SIZE,
                cell_height: crate::term::DEFAULT_CELL_HEIGHT,
            },
        );
        let started = Instant::now();
        let mut output = Vec::new();
        while started.elapsed() < Duration::from_secs(3) {
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(100)) {
                let replies = terminal.advance(&chunk);
                if !replies.is_empty() {
                    writer.write_all(&replies).expect("write reply");
                    writer.flush().expect("flush reply");
                }
                output.extend_from_slice(&chunk);
                if String::from_utf8_lossy(&output).contains("> ") {
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&output).into_owned();
        let _ = writer.write_all(b"exit\r");
        let _ = writer.flush();
        let _ = child.kill();
        let _ = child.wait();
        let _ = reader_thread.join();

        assert!(
            !text.contains("Primary Device Attribute"),
            "fish 不应再报 DA1 超时警告：{text:?}"
        );
        assert!(
            text.contains("> "),
            "fish 应在超时前拿到 DA1 应答并输出提示符：{text:?}"
        );
    }

    #[test]
    fn detected_shells_are_real_executables() {
        let shells = detect_shells();
        assert!(!shells.is_empty(), "至少应探测到一个本地 shell");
        for shell in shells {
            assert!(!shell.name.is_empty());
            assert!(
                is_executable(Path::new(&shell.command)),
                "下拉里的 shell 必须真实存在且可执行: {} ({})",
                shell.name,
                shell.command
            );
        }
        #[cfg(unix)]
        {
            if let Some(shell) = std::env::var_os("SHELL") {
                let shell = PathBuf::from(shell);
                if is_executable(&shell) {
                    let shell = shell.to_string_lossy();
                    assert!(
                        shells.iter().any(|option| option.command == shell),
                        "当前登录 shell 应出现在探测结果中: {shell}"
                    );
                }
            }
        }
    }
}
