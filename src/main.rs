mod app;
mod keys;
mod known_hosts;
mod local;
mod session;
mod sftp;
mod ssh;
mod ssh_config;
#[cfg(test)]
mod ssh_podman_tests;
mod storage;
mod term;
mod terminal_view;
mod ui;
mod zmodem;

use anyhow::Result;
use weaveui::platform::{WindowOptions, run};

use crate::{app::LietermApp, term::Terminal};

fn main() -> Result<()> {
    let font = term::init_font();
    let runtime = tokio::runtime::Runtime::new()?;
    let terminal = Terminal::new(80, 24, font);
    // `LIETERM_LOCAL=pwsh`（或 cmd / bash）时跳过登录页，直接跑本地 shell。
    // 用于没有 SSH 服务器时的真实终端试验。
    let app = LietermApp::new(terminal, runtime.handle().clone(), local::shell_from_env());
    run(app, WindowOptions::new("lieterm").size(960, 640))?;
    Ok(())
}
