use std::{
    net::{Ipv4Addr, TcpListener},
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use gpui::{BackgroundExecutor, Task};
use util::{
    ResultExt as _,
    command::{Child, Stdio, new_command},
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
    _relay: Option<Task<()>>,
    close: Option<CommandTemplate>,
    executor: BackgroundExecutor,
}

impl OpenPort {
    /// For a command that asks the running connection to open the port, and one to close it.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) async fn with_commands(
        open: CommandTemplate,
        close: CommandTemplate,
        executor: BackgroundExecutor,
    ) -> Result<Self> {
        run(open).await?;
        Ok(Self {
            _process: None,
            _relay: None,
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
                    _relay: None,
                    close: None,
                    executor,
                });
            }
            executor.timer(Duration::from_millis(100)).await;
        }
        bail!("the port did not open in time")
    }

    /// For a command whose standard input and output are a connection to the remote port. It runs
    /// once for each connection to the local port.
    pub(crate) async fn with_relay(
        command: CommandTemplate,
        local_port: u16,
        executor: BackgroundExecutor,
    ) -> Result<Self> {
        let listener = smol::net::TcpListener::bind((Ipv4Addr::LOCALHOST, local_port)).await?;
        let relay = executor.spawn({
            let executor = executor.clone();
            async move {
                // Dropping the task drops the connections' tasks, which stops their relays.
                let mut connections = Vec::new();
                loop {
                    let connection = match listener.accept().await {
                        Ok((connection, _)) => connection,
                        Err(error) => {
                            log::error!("the relay from port {local_port} stopped: {error}");
                            return;
                        }
                    };
                    connections.retain(|task: &Task<()>| !task.is_ready());
                    let command = command.clone();
                    connections.push(executor.spawn(async move {
                        if let Err(error) = relay_connection(connection, &command).await {
                            log::warn!("relay from port {local_port}: {error:#}");
                        }
                    }));
                }
            }
        });
        Ok(Self {
            _process: None,
            _relay: Some(relay),
            close: None,
            executor,
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn fake(executor: BackgroundExecutor) -> Self {
        Self {
            _process: None,
            _relay: None,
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

async fn relay_connection(
    connection: smol::net::TcpStream,
    command: &CommandTemplate,
) -> Result<()> {
    let mut process = new_command(&command.program)
        .args(&command.args)
        .envs(&command.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {}", command.program))?;
    let (mut input, mut output) = (
        process.stdin.take().context("no relay input")?,
        process.stdout.take().context("no relay output")?,
    );
    let (mut reader, mut writer) = (connection.clone(), connection);
    let upload = async {
        futures::io::copy(&mut reader, &mut input).await?;
        drop(input);
        anyhow::Ok(())
    };
    let download = async {
        futures::io::copy(&mut output, &mut writer).await?;
        writer.shutdown(std::net::Shutdown::Write)?;
        anyhow::Ok(())
    };
    // The page's side may stay open after the relay's output ends, and the other way round.
    futures::future::try_join(upload, download).await?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{AsyncReadExt as _, AsyncWriteExt as _};

    #[gpui::test]
    async fn test_relay_runs_the_command_for_each_connection(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let local_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        // `cat` echoes what it gets, standing in for `docker exec … relay-port`.
        let command = CommandTemplate {
            program: "cat".into(),
            args: Vec::new(),
            env: Default::default(),
        };
        let open_port = OpenPort::with_relay(command, local_port, cx.executor())
            .await
            .unwrap();
        for request in ["first", "second"] {
            let mut connection = smol::net::TcpStream::connect((Ipv4Addr::LOCALHOST, local_port))
                .await
                .unwrap();
            connection.write_all(request.as_bytes()).await.unwrap();
            connection.shutdown(std::net::Shutdown::Write).unwrap();
            let mut answer = String::new();
            connection.read_to_string(&mut answer).await.unwrap();
            assert_eq!(answer, request);
        }

        drop(open_port);
        cx.run_until_parked();
        TcpListener::bind((Ipv4Addr::LOCALHOST, local_port)).unwrap();
    }
}
