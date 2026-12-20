//! SFTP 子系统：独立 SSH 连接 + 简易目录浏览 / 上传 / 下载。
//!
//! 复用 `ssh::connect_authenticated` 的 known_hosts 与认证顺序，但不占用终端的
//! SSH 会话：在单独连接上开 `sftp` subsystem，然后把请求串行化处理。
//!
//! 事件走独立通道（[`SftpEvent`]），不借用终端会话 id：SFTP 从来没有"会话"，
//! 它只是侧栏面板的一次连接。

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use anyhow::{Context as _, Result};
use russh::Disconnect;
use russh_sftp::client::SftpSession;

use crate::{
    app::Wake,
    session::SftpEntry,
    ssh::{self, AuthOptions},
};
use std::path::{Path, PathBuf};

/// SFTP 任务 → UI 线程的事件。
#[derive(Clone, Debug)]
pub enum SftpEvent {
    /// 连接成功并拿到首屏目录（旧的目录缓存作废）。
    Ready {
        path: String,
        entries: Vec<SftpEntry>,
    },
    /// 懒加载某个目录完成（展开时用）。
    Listing {
        path: String,
        entries: Vec<SftpEntry>,
    },
    /// 树根切换（「上一层」），旧的目录缓存作废。
    Root {
        path: String,
        entries: Vec<SftpEntry>,
    },
    /// 操作提示（不改变树结构）。
    Notice(String),
    Error(String),
}

/// UI 线程手里的 SFTP 事件入口：投递事件并唤醒一次重绘。
#[derive(Clone)]
pub struct Bridge {
    events: UnboundedSender<SftpEvent>,
    wake: Wake,
}

impl Bridge {
    #[must_use]
    pub fn new(events: UnboundedSender<SftpEvent>, wake: Wake) -> Self {
        Self { events, wake }
    }

    fn notify(&self, event: SftpEvent) {
        let _ = self.events.send(event);
        self.wake.request();
    }
}

/// UI → SFTP 任务。串行处理，避免并发改写同一远端目录。
#[derive(Debug)]
pub enum SftpAction {
    /// 以该目录为树根重新浏览（旧的目录缓存作废）。
    Open(String),
    /// 懒加载某目录的子项（展开时用）。
    List(String),
    Download {
        remote: String,
        local: String,
    },
    /// 递归下载远端目录到本地目录。
    DownloadDir {
        remote: String,
        local: String,
    },
    Upload {
        local: String,
        remote: String,
    },
    /// 递归上传本地目录到远端目录（远端不需要预先存在）。
    UploadDir {
        local: String,
        remote: String,
    },
    /// 重命名 / 移动远端项（同 SFTP 会话内的 rename，可跨目录）。
    Rename {
        old_path: String,
        new_path: String,
    },
    Close,
}

pub fn spawn(
    handle: &tokio::runtime::Handle,
    options: AuthOptions,
    actions: UnboundedReceiver<SftpAction>,
    bridge: Bridge,
) {
    handle.spawn(async move {
        if let Err(err) = run(options, actions, &bridge).await {
            bridge.notify(SftpEvent::Error(format!("{err:#}")));
        }
    });
}

async fn run(
    options: AuthOptions,
    mut actions: UnboundedReceiver<SftpAction>,
    bridge: &Bridge,
) -> Result<()> {
    let auth = ssh::connect_authenticated(options).await?;
    let label = auth.label.clone();
    let channel = auth
        .handle
        .channel_open_session()
        .await
        .context("打开 SFTP 通道失败")?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .context("请求 sftp subsystem 失败")?;
    let sftp = SftpSession::new(channel.into_stream())
        .await
        .context("启动 SFTP 会话失败")?;

    let cwd = sftp
        .canonicalize(".")
        .await
        .unwrap_or_else(|_| ".".to_owned());
    bridge.notify(SftpEvent::Ready {
        path: cwd.clone(),
        entries: list(&sftp, &cwd).await?,
    });
    bridge.notify(SftpEvent::Notice(format!("SFTP 已连接：{label}")));

    while let Some(action) = actions.recv().await {
        match action {
            SftpAction::Open(path) => match list(&sftp, &path).await {
                Ok(entries) => bridge.notify(SftpEvent::Root { path, entries }),
                Err(err) => bridge.notify(SftpEvent::Error(format!("列目录 {path} 失败：{err}"))),
            },
            SftpAction::List(path) => match list(&sftp, &path).await {
                Ok(entries) => bridge.notify(SftpEvent::Listing { path, entries }),
                Err(err) => bridge.notify(SftpEvent::Error(format!("列目录 {path} 失败：{err}"))),
            },
            SftpAction::Download { remote, local } => match sftp.read(&remote).await {
                Ok(bytes) => {
                    if let Err(err) = tokio::fs::write(&local, &bytes).await {
                        bridge.notify(SftpEvent::Error(format!(
                            "写入本地文件 {local} 失败：{err}"
                        )));
                        continue;
                    }
                    bridge.notify(SftpEvent::Notice(format!(
                        "已下载 {} → {}（{} 字节）",
                        remote,
                        local,
                        bytes.len()
                    )));
                }
                Err(err) => {
                    bridge.notify(SftpEvent::Error(format!("下载 {remote} 失败：{err}")));
                }
            },
            SftpAction::DownloadDir { remote, local } => {
                match download_dir(&sftp, &remote, Path::new(&local)).await {
                    Ok((files, bytes)) => bridge.notify(SftpEvent::Notice(format!(
                        "已下载目录 {remote} → {local}（{files} 个文件，{bytes} 字节）"
                    ))),
                    Err(err) => {
                        bridge.notify(SftpEvent::Error(format!("下载目录 {remote} 失败：{err}")));
                    }
                }
            }
            SftpAction::Upload { local, remote } => match tokio::fs::read(&local).await {
                Ok(bytes) => {
                    if let Err(err) = sftp.write(&remote, &bytes).await {
                        bridge.notify(SftpEvent::Error(format!("上传 {remote} 失败：{err}")));
                        continue;
                    }
                    let parent = parent_path(&remote);
                    let notice = format!("已上传 {} → {}（{} 字节）", local, remote, bytes.len());
                    match list(&sftp, &parent).await {
                        Ok(entries) => {
                            bridge.notify(SftpEvent::Notice(notice));
                            bridge.notify(SftpEvent::Listing {
                                path: parent,
                                entries,
                            });
                        }
                        Err(err) => {
                            bridge.notify(SftpEvent::Error(format!("刷新目录失败：{err}")));
                        }
                    }
                }
                Err(err) => {
                    bridge.notify(SftpEvent::Error(format!(
                        "读取本地文件 {local} 失败：{err}"
                    )));
                }
            },
            SftpAction::UploadDir { local, remote } => {
                match upload_dir(&sftp, Path::new(&local), &remote).await {
                    Ok((files, bytes)) => {
                        let parent = parent_path(&remote);
                        let notice = format!(
                            "已上传目录 {local} → {remote}（{files} 个文件，{bytes} 字节）"
                        );
                        match list(&sftp, &parent).await {
                            Ok(entries) => {
                                bridge.notify(SftpEvent::Notice(notice));
                                bridge.notify(SftpEvent::Listing {
                                    path: parent,
                                    entries,
                                });
                            }
                            Err(err) => {
                                bridge.notify(SftpEvent::Error(format!("刷新目录失败：{err}")));
                            }
                        }
                    }
                    Err(err) => {
                        bridge.notify(SftpEvent::Error(format!("上传目录 {local} 失败：{err}")));
                    }
                }
            }
            SftpAction::Rename { old_path, new_path } => {
                match sftp.rename(&old_path, &new_path).await {
                    Ok(()) => {
                        bridge.notify(SftpEvent::Notice(format!(
                            "已重命名 {} → {}",
                            old_path, new_path
                        )));
                        // 刷新源父目录和目标父目录（两者可能相同 → 只 list 一次）
                        let old_parent = parent_path(&old_path);
                        let new_parent = parent_path(&new_path);
                        let unique_parents = if old_parent == new_parent {
                            vec![old_parent]
                        } else {
                            vec![old_parent, new_parent]
                        };
                        for parent in unique_parents {
                            match list(&sftp, &parent).await {
                                Ok(entries) => {
                                    bridge.notify(SftpEvent::Listing {
                                        path: parent,
                                        entries,
                                    });
                                }
                                Err(err) => bridge.notify(SftpEvent::Error(format!(
                                    "刷新目录 {parent} 失败：{err}"
                                ))),
                            }
                        }
                    }
                    Err(err) => bridge.notify(SftpEvent::Error(format!(
                        "重命名 {old_path} → {new_path} 失败：{err}"
                    ))),
                }
            }
            SftpAction::Close => break,
        }
    }

    let _ = sftp.close().await;
    let _ = auth
        .handle
        .disconnect(Disconnect::ByApplication, "lieterm sftp close", "zh")
        .await;
    Ok(())
}

async fn list(sftp: &SftpSession, path: &str) -> Result<Vec<SftpEntry>> {
    let mut entries = Vec::new();
    for entry in sftp
        .read_dir(path)
        .await
        .with_context(|| format!("读取 {path}"))?
    {
        entries.push(SftpEntry {
            name: entry.file_name(),
            is_dir: entry.metadata().file_type().is_dir(),
        });
    }
    sort_entries(&mut entries);
    Ok(entries)
}

/// 逐级创建远端目录；已存在的层级忽略（SFTP 的 mkdir 不能带 `-p`）。
async fn ensure_remote_dir(sftp: &SftpSession, path: &str) {
    let absolute = path.starts_with('/');
    let mut current = String::new();
    for part in path.split('/') {
        if part.is_empty() {
            continue;
        }
        if current.is_empty() {
            if absolute {
                current.push('/');
            }
        } else {
            current.push('/');
        }
        current.push_str(part);
        let _ = sftp.create_dir(current.clone()).await;
    }
}

/// 递归上传本地目录；返回（文件数, 字节数）。
async fn upload_dir(sftp: &SftpSession, local: &Path, remote: &str) -> Result<(usize, u64)> {
    ensure_remote_dir(sftp, remote).await;
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut stack: Vec<(PathBuf, String)> = vec![(local.to_path_buf(), remote.to_owned())];
    while let Some((dir, remote_dir)) = stack.pop() {
        let mut reader = tokio::fs::read_dir(&dir)
            .await
            .with_context(|| format!("读取 {}", dir.display()))?;
        while let Some(entry) = reader.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let target = join_remote(&remote_dir, &name);
            if entry.metadata().await?.is_dir() {
                ensure_remote_dir(sftp, &target).await;
                stack.push((path, target));
            } else {
                let data = tokio::fs::read(&path)
                    .await
                    .with_context(|| format!("读取 {}", path.display()))?;
                sftp.write(&target, &data)
                    .await
                    .with_context(|| format!("写入 {target}"))?;
                files += 1;
                bytes += data.len() as u64;
            }
        }
    }
    Ok((files, bytes))
}

/// 递归下载远端目录；返回（文件数, 字节数）。
async fn download_dir(sftp: &SftpSession, remote: &str, local: &Path) -> Result<(usize, u64)> {
    tokio::fs::create_dir_all(local)
        .await
        .with_context(|| format!("创建 {}", local.display()))?;
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut stack: Vec<(String, PathBuf)> = vec![(remote.to_owned(), local.to_path_buf())];
    while let Some((remote_dir, local_dir)) = stack.pop() {
        let entries = sftp
            .read_dir(&remote_dir)
            .await
            .with_context(|| format!("读取 {remote_dir}"))?;
        for entry in entries {
            let name = entry.file_name();
            let target = join_remote(&remote_dir, &name);
            let path = local_dir.join(&name);
            if entry.metadata().file_type().is_dir() {
                tokio::fs::create_dir_all(&path).await?;
                stack.push((target, path));
            } else {
                let data = sftp
                    .read(&target)
                    .await
                    .with_context(|| format!("读取 {target}"))?;
                tokio::fs::write(&path, &data)
                    .await
                    .with_context(|| format!("写入 {}", path.display()))?;
                files += 1;
                bytes += data.len() as u64;
            }
        }
    }
    Ok((files, bytes))
}

/// 目录在前，同类按名字（忽略大小写）排序。
fn sort_entries(entries: &mut [SftpEntry]) {
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

/// 远端 POSIX 路径的父目录（`/` 的父仍是 `/`）。
pub(crate) fn parent_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_owned();
    }
    match trimmed.rfind('/') {
        Some(0) => "/".to_owned(),
        Some(index) => trimmed[..index].to_owned(),
        None => ".".to_owned(),
    }
}

/// 远端路径拼接（SFTP 恒用 `/`）。
pub(crate) fn join_remote(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, is_dir: bool) -> SftpEntry {
        SftpEntry {
            name: name.to_owned(),
            is_dir,
        }
    }

    #[test]
    fn parent_path_handles_root_and_nested_paths() {
        assert_eq!(parent_path("/"), "/");
        assert_eq!(parent_path("/home/user"), "/home");
        assert_eq!(parent_path("/home/user/"), "/home");
        assert_eq!(parent_path("etc"), ".");
    }

    #[test]
    fn join_remote_uses_posix_separator() {
        assert_eq!(join_remote("/home/user", "a.txt"), "/home/user/a.txt");
        assert_eq!(join_remote("/", "a.txt"), "/a.txt");
    }

    #[test]
    fn sort_entries_puts_directories_first() {
        let mut entries = vec![
            entry("z.txt", false),
            entry("B", true),
            entry("a.txt", false),
            entry("A", true),
        ];
        sort_entries(&mut entries);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["A", "B", "a.txt", "z.txt"]);
    }
}
