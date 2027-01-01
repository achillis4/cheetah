use std::{
    net::{Ipv4Addr, TcpListener},
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use gpui::BackgroundExecutor;
use util::{
    ResultExt as _,
    command::{Child, new_command},
};

use crate::CommandTemplate;

/// How long `ssh` may take to open the port when it runs for as long as the port is open.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// A port of this computer that leads to a port that the remote host can reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortForward {
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}

/// Keeps the port open until it is dropped.
pub struct OpenPort {
    _process: Option<Child>,
    close: Option<CommandTemplate>,
    executor: BackgroundExecutor,
}

impl OpenPort {
    /// For a command that asks the running connection to open the port, and one to close it.
    pub(crate) async fn with_commands(
        open: CommandTemplate,
        close: CommandTemplate,
        executor: BackgroundExecutor,
    ) -> Result<Self> {
        run(open).await?;
        Ok(Self {
            _process: None,
            close: Some(close),
            executor,
        })
    }

    /// For a command that runs for as long as the port is open.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) async fn with_process(
        command: CommandTemplate,
        local_port: u16,
        executor: BackgroundExecutor,
    ) -> Result<Self> {
        let mut process = new_command(&command.program)
            .args(&command.args)
            .envs(&command.env)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("starting {}", command.program))?;
        let attempts = START_TIMEOUT.as_millis() / 100;
        for _ in 0..attempts {
            if let Some(status) = process.try_status()? {
                bail!("{} ended with {status}", command.program);
            }
            // Taken, so the port is open.
            if TcpListener::bind((Ipv4Addr::LOCALHOST, local_port)).is_err() {
                return Ok(Self {
                    _process: Some(process),
                    close: None,
                    executor,
                });
            }
            executor.timer(Duration::from_millis(100)).await;
        }
        bail!("the port did not open in time")
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn fake(executor: BackgroundExecutor) -> Self {
        Self {
            _process: None,
            close: None,
            executor,
        }
    }
}

impl Drop for OpenPort {
    fn drop(&mut self) {
        if let Some(close) = self.close.take() {
            self.executor
                .spawn(async move {
                    run(close).await.context("closing a port").log_err();
                })
                .detach();
        }
    }
}

async fn run(command: CommandTemplate) -> Result<()> {
    let output = new_command(&command.program)
        .args(&command.args)
        .envs(&command.env)
        .output()
        .await
        .with_context(|| format!("running {}", command.program))?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}
