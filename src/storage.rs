//! 侧栏保存记录的落盘：`~/.lieterm/sessions.tsv` 与 `folders.tsv`。
//!
//! 只负责「值 ↔ 行」的编解码与读写，不持有任何运行时状态；行内字段用反斜杠转义，
//! 因为名称里可能含制表符 / 换行。

use std::fs;
use std::path::PathBuf;

/// 侧栏里可双击快速连接的一条保存记录（不保存密码）。
#[derive(Clone, Debug, Default)]
pub struct SavedSession {
    pub name: String,
    /// 所属文件夹名；空串表示直接挂在根级。
    pub folder: String,
    pub kind: u8,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identity: String,
    /// 跳板机（ProxyJump），如 `ops@bastion:22` 或逗号分隔的多跳链。
    pub jump: String,
}

fn config_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".lieterm")
}

fn sessions_path() -> PathBuf {
    config_dir().join("sessions.tsv")
}

fn folders_path() -> PathBuf {
    config_dir().join("folders.tsv")
}

fn escape_field(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

fn unescape_field(value: &str) -> String {
    let mut out = String::new();
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

pub fn load_saved_sessions() -> Vec<SavedSession> {
    let Ok(text) = fs::read_to_string(sessions_path()) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 6 {
                return None;
            }
            Some(SavedSession {
                name: unescape_field(fields[0]),
                folder: fields
                    .get(6)
                    .map(|field| unescape_field(field))
                    .unwrap_or_default(),
                kind: fields[1].parse().unwrap_or(1),
                host: unescape_field(fields[2]),
                port: fields[3].parse().unwrap_or(22),
                user: unescape_field(fields[4]),
                identity: unescape_field(fields[5]),
                jump: fields
                    .get(7)
                    .map(|field| unescape_field(field))
                    .unwrap_or_default(),
            })
        })
        .collect()
}

/// 读取侧栏文件夹顺序；旧版本没有这个文件时返回空表。
pub fn load_saved_folders() -> Vec<String> {
    let Ok(text) = fs::read_to_string(folders_path()) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.is_empty())
        .map(unescape_field)
        .collect()
}

/// 追加一个文件夹名：空名或同名返回 `false`（落盘由调用方决定）。
pub fn add_folder(folders: &mut Vec<String>, name: &str) -> bool {
    let name = name.trim();
    if name.is_empty() || folders.iter().any(|folder| folder == name) {
        return false;
    }
    folders.push(name.to_owned());
    true
}

pub fn save_saved_folders(folders: &[String]) -> std::io::Result<()> {
    let path = folders_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut text = String::new();
    for folder in folders {
        text.push_str(&escape_field(folder));
        text.push('\n');
    }
    fs::write(path, text)
}

pub fn save_saved_sessions(sessions: &[SavedSession]) -> std::io::Result<()> {
    let path = sessions_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut text = String::new();
    for session in sessions {
        text.push_str(&escape_field(&session.name));
        text.push('\t');
        text.push_str(&session.kind.to_string());
        text.push('\t');
        text.push_str(&escape_field(&session.host));
        text.push('\t');
        text.push_str(&session.port.to_string());
        text.push('\t');
        text.push_str(&escape_field(&session.user));
        text.push('\t');
        text.push_str(&escape_field(&session.identity));
        text.push('\t');
        text.push_str(&escape_field(&session.folder));
        text.push('\t');
        text.push_str(&escape_field(&session.jump));
        text.push('\n');
    }
    fs::write(path, text)
}
