//! ZMODEM（`rz` / `sz`）文件传输：扫描远端输出里的起始帧，驱动协议状态机。
//!
//! 角色固定按本机视角：
//! - 远端跑 `sz`：本机接收（下载），落盘到选定目录；
//! - 远端跑 `rz`：本机发送（上传），发送原生文件选择框选中的文件。
//!
//! 协议细节由 `zmodem2` 的 `Sender` / `Receiver` 状态机负责；本模块只做四件事：
//! 从终端输出里认出起始帧、喂线缆字节、读写本地文件、把要回写的字节交给调用方。

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use zmodem2::{Action, Event, FileInfo, Position, Receiver, Sender};

const ZDLE: u8 = 0x18;
/// 单次 `poll` 最多攒多少字节回写给对端（避免大文件一次性堆满内存）。
const MAX_OUT: usize = 64 * 1024;
/// 协议应答超时：调用方在空闲这么久后调 [`Transfer::timeout`] 触发重发。
pub const TIMEOUT_SECONDS: u64 = 3;
/// 取消序列，与 lrzsz 的 `canit()` 一致：10 个 CAN + 10 个退格。
pub const CANCEL: [u8; 20] = [
    ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08,
    0x08, 0x08, 0x08, 0x08,
];

/// 本机在传输里的角色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// 远端 `sz`：本机接收（下载）。
    Download,
    /// 远端 `rz`：本机发送（上传）。
    Upload,
}

/// 在远端输出里检测到的 ZMODEM 起始。
#[derive(Debug)]
pub struct Detection {
    pub role: Role,
    /// 从起始帧 `**` 起的线上字节，交给状态机。
    pub wire: Vec<u8>,
}

/// 终端输出扫描器：普通文本照常上屏，遇到 `**\x18B00` / `**\x18B01` 就截住。
#[derive(Default)]
pub struct Scanner {
    buf: Vec<u8>,
}

impl Scanner {
    /// 推入一段远端输出；返回（可直接上屏的文本，检测到的起始帧）。
    pub fn push(&mut self, data: &[u8]) -> (Vec<u8>, Option<Detection>) {
        self.buf.extend_from_slice(data);
        let Some(pos) = find_marker(&self.buf) else {
            // 末尾可能只是起始帧的前半截，先留着；其余立刻上屏。
            let keep = marker_suffix(&self.buf);
            let display = self.buf.drain(..self.buf.len() - keep).collect();
            return (display, None);
        };
        let rest = &self.buf[pos + 4..];
        // 起始帧的帧类型还没到齐。
        if rest.is_empty() || (rest[0] == b'0' && rest.len() < 2) {
            let display = self.buf[..pos].to_vec();
            self.buf.drain(..pos);
            return (display, None);
        }
        match role_of(rest) {
            Some(role) => {
                let display = self.buf[..pos].to_vec();
                let wire = self.buf[pos..].to_vec();
                self.buf.clear();
                (display, Some(Detection { role, wire }))
            }
            None => {
                // 只是普通输出里恰好出现的 `**\x18`：先上屏一个 `*`。
                let display = self.buf[..pos + 1].to_vec();
                self.buf.drain(..pos + 1);
                (display, None)
            }
        }
    }
}

/// 只保留线上的第一帧：等待用户选择期间对端会重发握手帧，喂重复帧会扰乱状态机。
#[must_use]
pub fn first_frame(wire: &[u8]) -> &[u8] {
    let Some(pos) = wire.windows(2).position(|window| window == b"\r\n") else {
        return wire;
    };
    let mut end = pos + 2;
    if wire.get(end) == Some(&0x11) {
        end += 1;
    }
    &wire[..end.min(wire.len())]
}

fn find_marker(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|window| window == [b'*', b'*', ZDLE, b'B'])
}

/// 末尾最多保留起始帧前缀的几个字节。
fn marker_suffix(buf: &[u8]) -> usize {
    const PATTERN: [u8; 4] = [b'*', b'*', ZDLE, b'B'];
    for len in (1..PATTERN.len()).rev() {
        if buf.len() >= len && buf[buf.len() - len..] == PATTERN[..len] {
            return len;
        }
    }
    0
}

/// 十六进制起始帧的类型："00" = ZRQINIT（远端发送），"01" = ZRINIT（远端接收）。
fn role_of(rest: &[u8]) -> Option<Role> {
    match (rest.first().copied()?, rest.get(1).copied()) {
        (b'0', Some(b'0')) => Some(Role::Download),
        (b'0', Some(b'1')) => Some(Role::Upload),
        _ => None,
    }
}

/// 一次传输的驱动：喂入远端字节，返回需要写回远端的字节。
pub struct Transfer {
    kind: Kind,
    /// 下载目录。
    dir: PathBuf,
    /// 正在写入的下载文件。
    sink: Option<File>,
    /// 上传文件列表（按顺序发送）。
    files: Vec<PathBuf>,
    index: usize,
    /// 正在读取的上传文件。
    source: Option<File>,
    /// 状态机暂时吃不下的剩余输入。
    pending: Vec<u8>,
    completed: usize,
    failure: Option<String>,
    done: bool,
}

enum Kind {
    Receive(Receiver),
    Send(Sender),
}

/// 从一个动作里抽出、脱离借用后再执行的内容。
enum Step {
    Wire(usize),
    Read { offset: u32, max_len: usize },
    File(Vec<u8>),
    Event(OwnedEvent),
    Idle,
}

enum OwnedEvent {
    Started { name: Vec<u8> },
    Completed,
    Session,
    Aborted,
    Other,
}

impl Transfer {
    /// 接收（远端 `sz`）：文件写入 `dir`。
    pub fn download(dir: impl Into<PathBuf>) -> Result<Self> {
        let receiver = Receiver::with_flow_control(0, true)
            .map_err(|err| anyhow::anyhow!("创建 ZMODEM 接收端失败：{err:?}"))?;
        Ok(Self {
            kind: Kind::Receive(receiver),
            dir: dir.into(),
            sink: None,
            files: Vec::new(),
            index: 0,
            source: None,
            pending: Vec::new(),
            completed: 0,
            failure: None,
            done: false,
        })
    }

    /// 发送（远端 `rz`）：按顺序发送 `files`。
    pub fn upload(files: Vec<PathBuf>) -> Result<Self> {
        if files.is_empty() {
            bail!("没有要发送的文件");
        }
        let mut sender =
            Sender::new().map_err(|err| anyhow::anyhow!("创建 ZMODEM 发送端失败：{err:?}"))?;
        sender.set_streaming_window(usize::MAX);
        let mut transfer = Self {
            kind: Kind::Send(sender),
            dir: PathBuf::new(),
            sink: None,
            files,
            index: 0,
            source: None,
            pending: Vec::new(),
            completed: 0,
            failure: None,
            done: false,
        };
        if let Err(err) = transfer.offer_next() {
            transfer.fail(format!("{err:#}"));
        }
        Ok(transfer)
    }

    /// 喂入远端线上字节，返回要写回远端的字节。
    pub fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        self.pending.extend_from_slice(data);
        self.run()
    }

    /// 没有新输入时继续推进（写文件 / 发下一块），返回要写回的字节。
    pub fn poll(&mut self) -> Vec<u8> {
        self.run()
    }

    /// 空闲超时：让状态机重发握手帧。
    pub fn timeout(&mut self) -> Vec<u8> {
        match &mut self.kind {
            Kind::Receive(receiver) => {
                let _ = receiver.timeout();
            }
            Kind::Send(sender) => {
                let _ = sender.timeout();
            }
        }
        self.run()
    }

    /// 主动中止并排队取消序列。
    pub fn abort(&mut self) -> Vec<u8> {
        self.abort_machine();
        self.run()
    }

    #[must_use]
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// 结束提示（成功给文件数，失败给原因）。
    #[must_use]
    pub fn summary(&self) -> String {
        if let Some(failure) = &self.failure {
            return format!("ZMODEM 传输失败：{failure}");
        }
        let action = if matches!(self.kind, Kind::Send(_)) {
            "上传"
        } else {
            "下载"
        };
        format!("ZMODEM {action}完成：{} 个文件", self.completed)
    }

    /// 队列输入 / 文件动作，直到空闲或攒满一包输出。
    fn run(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            if self.done || out.len() >= MAX_OUT {
                break;
            }
            let mut progressed = false;
            if !self.pending.is_empty() {
                let input = std::mem::take(&mut self.pending);
                let consumed = match &mut self.kind {
                    Kind::Receive(receiver) => receiver.submit_wire(&input),
                    Kind::Send(sender) => sender.submit_wire(&input),
                };
                match consumed {
                    Ok(0) => self.pending = input,
                    Ok(n) => {
                        progressed = n > 0;
                        if n < input.len() {
                            self.pending = input[n..].to_vec();
                        }
                    }
                    Err(err) => self.fail(format!("{err:?}")),
                }
            }
            let before = out.len();
            out.extend(self.pump());
            if self.done || out.len() >= MAX_OUT {
                break;
            }
            if out.len() == before && !progressed {
                break;
            }
        }
        out
    }

    fn pump(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            if self.done || out.len() >= MAX_OUT {
                break;
            }
            match self.step(&mut out) {
                Step::Wire(n) => match &mut self.kind {
                    Kind::Receive(receiver) => receiver.wire_written(n),
                    Kind::Send(sender) => sender.wire_written(n),
                },
                Step::Read { offset, max_len } => self.read_source(offset, max_len),
                Step::File(bytes) => self.write_sink(&bytes),
                Step::Event(event) => self.handle_event(event),
                Step::Idle => break,
            }
        }
        out
    }

    fn step(&mut self, out: &mut Vec<u8>) -> Step {
        match &mut self.kind {
            Kind::Receive(receiver) => match receiver.poll() {
                Action::WriteWire(bytes) => Step::Wire(push_bytes(bytes, out)),
                Action::WriteFile(bytes) => Step::File(bytes.to_vec()),
                Action::Event(event) => Step::Event(own_event(event)),
                _ => Step::Idle,
            },
            Kind::Send(sender) => match sender.poll() {
                Action::WriteWire(bytes) => Step::Wire(push_bytes(bytes, out)),
                Action::ReadFile { offset, max_len } => Step::Read {
                    offset: offset.get(),
                    max_len,
                },
                Action::Event(event) => Step::Event(own_event(event)),
                _ => Step::Idle,
            },
        }
    }

    fn read_source(&mut self, offset: u32, max_len: usize) {
        let read = {
            let Some(file) = &mut self.source else {
                self.fail("协议请求文件数据，但没有打开中的源文件");
                return;
            };
            (|| -> std::io::Result<Vec<u8>> {
                file.seek(SeekFrom::Start(u64::from(offset)))?;
                let mut buf = vec![0u8; max_len];
                let n = file.read(&mut buf)?;
                buf.truncate(n);
                Ok(buf)
            })()
        };
        match read {
            Ok(buf) if !buf.is_empty() => {
                if let Kind::Send(sender) = &mut self.kind
                    && let Err(err) = sender.submit_file(&buf)
                {
                    self.fail(format!("提交文件数据失败：{err:?}"));
                }
            }
            Ok(_) => self.fail("源文件已读完，但对端仍请求数据"),
            Err(err) => self.fail(format!("读取源文件失败：{err}")),
        }
    }

    fn write_sink(&mut self, bytes: &[u8]) {
        let written = {
            let Some(file) = &mut self.sink else {
                self.fail("收到文件数据，但没有打开中的接收文件");
                return;
            };
            file.write_all(bytes)
        };
        if let Err(err) = written {
            self.fail(format!("写入下载文件失败：{err}"));
            return;
        }
        if let Kind::Receive(receiver) = &mut self.kind
            && let Err(err) = receiver.file_written(bytes.len())
        {
            self.fail(format!("确认接收数据失败：{err:?}"));
        }
    }

    fn handle_event(&mut self, event: OwnedEvent) {
        match event {
            OwnedEvent::Started { name } => {
                let Some(name) = clean_name(&name) else {
                    self.fail("对端给出的文件名不合法");
                    return;
                };
                let path = unique_path(&self.dir, &name);
                match OpenOptions::new().create_new(true).write(true).open(&path) {
                    Ok(file) => self.sink = Some(file),
                    Err(err) => self.fail(format!("创建 {} 失败：{err}", path.display())),
                }
            }
            OwnedEvent::Completed => {
                if let Some(mut file) = self.sink.take() {
                    let _ = file.flush();
                }
                self.completed += 1;
                if matches!(self.kind, Kind::Send(_)) {
                    self.index += 1;
                    if let Err(err) = self.offer_next() {
                        self.fail(format!("{err:#}"));
                    }
                }
            }
            OwnedEvent::Session | OwnedEvent::Aborted => self.done = true,
            OwnedEvent::Other => {}
        }
    }

    /// 上传：把当前下标的文件交给状态机；全部发完则请求收尾。
    fn offer_next(&mut self) -> Result<()> {
        let Some(path) = self.files.get(self.index).cloned() else {
            if let Kind::Send(sender) = &mut self.kind {
                sender
                    .finish()
                    .map_err(|err| anyhow::anyhow!("结束 ZMODEM 会话失败：{err:?}"))?;
            }
            return Ok(());
        };
        let meta = std::fs::metadata(&path)
            .with_context(|| format!("读取上传文件 {} 失败", path.display()))?;
        if !meta.is_file() {
            bail!("{} 不是普通文件", path.display());
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_owned());
        let size = u32::try_from(meta.len()).map_err(|_| {
            anyhow::anyhow!(
                "{} 超过 ZMODEM 的 4GB 上限（{} 字节）",
                path.display(),
                meta.len()
            )
        })?;
        self.source = Some(
            File::open(&path).with_context(|| format!("打开上传文件 {} 失败", path.display()))?,
        );
        if let Kind::Send(sender) = &mut self.kind {
            sender
                .start_file(FileInfo::new(name.as_bytes(), Some(Position::new(size))))
                .map_err(|err| anyhow::anyhow!("开始发送 {} 失败：{err:?}", path.display()))?;
        }
        Ok(())
    }

    fn fail(&mut self, message: impl Into<String>) {
        if self.failure.is_none() {
            self.failure = Some(message.into());
        }
        self.abort_machine();
    }

    fn abort_machine(&mut self) {
        match &mut self.kind {
            Kind::Receive(receiver) => {
                let _ = receiver.abort();
            }
            Kind::Send(sender) => sender.abort(),
        }
    }
}

fn push_bytes(bytes: &[u8], out: &mut Vec<u8>) -> usize {
    out.extend_from_slice(bytes);
    bytes.len()
}

fn own_event(event: Event<'_>) -> OwnedEvent {
    match event {
        Event::FileStarted(info) => OwnedEvent::Started {
            name: info.name.to_vec(),
        },
        Event::FileCompleted => OwnedEvent::Completed,
        Event::SessionCompleted => OwnedEvent::Session,
        Event::Aborted => OwnedEvent::Aborted,
        _ => OwnedEvent::Other,
    }
}

/// 只保留文件名部分并清掉 Windows 非法字符。
fn clean_name(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let name = text.rsplit(['/', '\\']).next()?.trim();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            }
        })
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// 目标目录里不覆盖已有文件：重名时追加 ` (1)`、` (2)`……
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(name);
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    for index in 1u32.. {
        let candidate = dir.join(format!("{stem} ({index}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("重名后缀取之不尽")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanner_passes_text_and_detects_remote_send() {
        let mut scanner = Scanner::default();
        let (display, detection) = scanner.push(b"sz: sending file\r\n**\x18B00");
        assert_eq!(display, b"sz: sending file\r\n");
        let detection = detection.expect("应识别出远端发送");
        assert_eq!(detection.role, Role::Download);
        assert_eq!(detection.wire, b"**\x18B00");
    }

    #[test]
    fn scanner_detects_marker_split_across_chunks() {
        let mut scanner = Scanner::default();
        let (display, detection) = scanner.push(b"waiting**\x18");
        assert_eq!(display, b"waiting");
        assert!(detection.is_none());
        let (display, detection) = scanner.push(b"B01rest");
        assert!(display.is_empty());
        let detection = detection.expect("跨批次的起始帧也要识别");
        assert_eq!(detection.role, Role::Upload);
        assert_eq!(detection.wire, b"**\x18B01rest");
    }

    #[test]
    fn scanner_keeps_plain_text_without_marker() {
        let mut scanner = Scanner::default();
        let (display, detection) = scanner.push(b"hello");
        assert_eq!(display, b"hello");
        assert!(detection.is_none());
        let (display, _) = scanner.push(b" world");
        assert_eq!(display, b" world");
    }

    #[test]
    fn first_frame_keeps_only_the_handshake() {
        let one: &[u8] = b"**\x18B0100000023be50\r\n\x11";
        let mut wire = one.to_vec();
        wire.extend_from_slice(one);
        assert_eq!(first_frame(&wire), one);
        // 帧还没收全时原样返回，等后续字节补齐。
        assert_eq!(first_frame(b"**\x18B01"), b"**\x18B01".as_slice());
    }

    #[test]
    fn clean_name_strips_paths_and_illegal_chars() {
        assert_eq!(clean_name(b"../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(clean_name(b"a:b?.txt").as_deref(), Some("a_b_.txt"));
        assert_eq!(clean_name(b".."), None);
    }

    #[test]
    fn unique_path_avoids_overwriting() {
        let dir = std::env::temp_dir().join(format!("lieterm-zmodem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("临时目录");
        let first = unique_path(&dir, "a.txt");
        std::fs::write(&first, b"x").expect("写文件");
        let second = unique_path(&dir, "a.txt");
        assert_eq!(
            second
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            Some("a (1).txt".to_owned())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 远端发送端的测试替身：按 `Action` 读本地源文件并给出线缆字节。
    struct RemoteSender {
        sender: Sender,
        file: File,
        file_done: bool,
        finish_queued: bool,
    }

    impl RemoteSender {
        fn new(path: &Path, name: &str) -> Self {
            let mut sender = Sender::new().expect("远端发送端");
            sender.set_streaming_window(usize::MAX);
            let meta = std::fs::metadata(path).expect("源文件元数据");
            let size = u32::try_from(meta.len()).expect("测试文件应小于 4GB");
            sender
                .start_file(FileInfo::new(name.as_bytes(), Some(Position::new(size))))
                .expect("远端开始发送");
            let file = File::open(path).expect("打开源文件");
            Self {
                sender,
                file,
                file_done: false,
                finish_queued: false,
            }
        }

        fn drain(&mut self) -> Vec<u8> {
            let mut out = Vec::new();
            loop {
                match self.sender.poll() {
                    Action::WriteWire(bytes) => {
                        let n = push_bytes(bytes, &mut out);
                        self.sender.wire_written(n);
                    }
                    Action::ReadFile { offset, max_len } => {
                        self.file
                            .seek(SeekFrom::Start(u64::from(offset.get())))
                            .expect("定位源文件");
                        let mut buf = vec![0u8; max_len];
                        let n = self.file.read(&mut buf).expect("读源文件");
                        buf.truncate(n);
                        self.sender.submit_file(&buf).expect("提交源文件数据");
                    }
                    Action::Event(Event::FileCompleted) => self.file_done = true,
                    Action::Idle => {
                        if self.file_done && !self.finish_queued {
                            match self.sender.finish() {
                                Ok(()) => self.finish_queued = true,
                                Err(zmodem2::Error::Backpressure) => {}
                                Err(err) => panic!("远端收尾失败：{err:?}"),
                            }
                            continue;
                        }
                        break;
                    }
                    _ => break,
                }
            }
            out
        }
    }

    /// 接收端构造后只应排一个 ZRINIT。
    #[test]
    fn download_starts_with_a_single_zrinit() {
        let dir = std::env::temp_dir().join(format!("lieterm-zmodem-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("临时目录");
        let mut transfer = Transfer::download(&dir).expect("本地接收端");
        let reply = transfer.poll();
        assert_eq!(
            reply.windows(2).filter(|window| *window == b"**").count(),
            1,
            "首次应答应只有一个 ZRINIT：{:?}",
            String::from_utf8_lossy(&reply)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本地作接收端：远端 `Sender` 发一个文件，驱动 `Transfer` 直到落盘。
    #[test]
    fn download_receives_a_file_through_the_state_machine() {
        let dir = std::env::temp_dir().join(format!("lieterm-zmodem-rx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("临时目录");
        let content = b"hello from sz";
        let source = dir.join("source.bin");
        std::fs::write(&source, content).expect("写源文件");

        let mut remote = RemoteSender::new(&source, "demo.bin");
        let mut transfer = Transfer::download(&dir).expect("本地接收端");
        // 接收端先发 ZRINIT（远端在等它），远端随后回 ZFILE。
        let mut to_remote = transfer.poll();
        let mut wire: Vec<u8> = Vec::new();
        let mut idle = 0;
        while !transfer.is_done() {
            if !wire.is_empty() {
                to_remote.extend_from_slice(&transfer.feed(&wire));
                wire.clear();
            }
            if !to_remote.is_empty() {
                let consumed = remote.sender.submit_wire(&to_remote).expect("远端收字节");
                to_remote.drain(..consumed);
                wire.extend_from_slice(&remote.drain());
                continue;
            }
            let out = transfer.poll();
            if !out.is_empty() {
                to_remote.extend_from_slice(&out);
                continue;
            }
            wire.extend_from_slice(&remote.drain());
            if wire.is_empty() {
                idle += 1;
                assert!(
                    idle < 20,
                    "下载驱动没有收敛：done={} completed={} failure={:?} pending={} to_remote={}",
                    transfer.done,
                    transfer.completed,
                    transfer.failure,
                    transfer.pending.len(),
                    to_remote.len()
                );
            } else {
                idle = 0;
            }
        }
        assert_eq!(transfer.completed, 1, "应完成一个文件");
        assert_eq!(
            std::fs::read(dir.join("demo.bin")).expect("读取下载文件"),
            content
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本地作发送端：把文件发给内存里的远端 `Receiver`。
    #[test]
    fn upload_sends_a_file_through_the_state_machine() {
        let dir = std::env::temp_dir().join(format!("lieterm-zmodem-tx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("临时目录");
        let source = dir.join("up.txt");
        let content = b"hello from rz";
        std::fs::write(&source, content).expect("写源文件");

        let mut remote = Receiver::new().expect("远端接收端");
        let mut transfer = Transfer::upload(vec![source.clone()]).expect("本地发送端");
        let mut wire = transfer.poll();
        let mut received = Vec::new();
        let mut guard = 0;
        while !transfer.is_done() {
            guard += 1;
            assert!(guard < 800, "上传驱动没有收敛");
            let _ = remote.submit_wire(&wire);
            let reply = drain_receiver(&mut remote, &mut received);
            wire = transfer.feed(&reply);
            if wire.is_empty() {
                wire = transfer.poll();
            }
        }
        assert_eq!(received, content, "远端应还原出文件内容");
        assert_eq!(transfer.completed, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn drain_receiver(receiver: &mut Receiver, received: &mut Vec<u8>) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let step = match receiver.poll() {
                Action::WriteWire(bytes) => Step::Wire(push_bytes(bytes, &mut out)),
                Action::WriteFile(bytes) => Step::File(bytes.to_vec()),
                _ => Step::Idle,
            };
            match step {
                Step::Wire(n) => receiver.wire_written(n),
                Step::File(bytes) => {
                    received.extend_from_slice(&bytes);
                    receiver.file_written(bytes.len()).expect("确认写入");
                }
                _ => break,
            }
        }
        out
    }
}
