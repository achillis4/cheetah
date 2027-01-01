//! In a project on another machine over SSH, `localhost` is that machine: a tab's
//! `localhost:3000` goes through an SSH forward to the remote port 3000, as in VS Code.
//! In a container, which can't forward ports, each connection to the local port runs a relay
//! command in the container instead.

use std::{collections::HashMap, net::Ipv4Addr, time::Duration};

use anyhow::{Context as _, Result};
use futures::{FutureExt as _, future::Shared};
use gpui::{App, AppContext as _, Entity, EntityId, Global, Task};
use remote::CommandTemplate;
use remote::RemoteClient;
use util::command::{Child, Stdio, new_command};
use workspace::Workspace;

/// How long a new forward has to start accepting connections.
const FORWARD_TIMEOUT: Duration = Duration::from_secs(15);
const FORWARD_POLL_INTERVAL: Duration = Duration::from_millis(100);

struct Forward {
    local_port: u16,
    ready: Shared<Task<Result<(), String>>>,
    /// Stopped when the forward is dropped.
    _forwarder: Forwarder,
}

enum Forwarder {
    /// The `ssh -N -L` process.
    Process { _process: Child },
    /// The local listener, which runs a relay for each connection.
    Relay { _listener: Task<()> },
}

#[derive(Default)]
struct RemotePorts {
    /// Forwards by remote client and remote port.
    forwards: HashMap<(EntityId, u16), Forward>,
}

impl Global for RemotePorts {}

/// The remote client whose `localhost` a tab in `workspace` means: set for projects on another
/// machine that doesn't share this one's network, such as over SSH (WSL shares it).
pub(crate) fn forwarding_client(workspace: &Workspace, cx: &App) -> Option<Entity<RemoteClient>> {
    let client = workspace.project().read(cx).remote_client()?;
    (!client.read(cx).shares_network_interface()).then_some(client)
}

/// The local port that reaches `remote_port` on `client`'s machine, forwarding it when it
/// isn't yet, once the forward accepts connections.
pub(crate) fn forward(
    client: &Entity<RemoteClient>,
    remote_port: u16,
    cx: &mut App,
) -> Task<Result<u16>> {
    let key = (client.entity_id(), remote_port);
    let store = cx.default_global::<RemotePorts>();
    if let Some(forward) = store.forwards.get(&key) {
        let (local_port, ready) = (forward.local_port, forward.ready.clone());
        return cx.background_spawn(async move {
            ready.await.map_err(|error| anyhow::anyhow!(error))?;
            Ok(local_port)
        });
    }
    let relay_command = client.read(cx).build_port_relay_command(remote_port);
    let started = match relay_command {
        Some(relay_command) => start_relay(relay_command, remote_port, cx).map(|(port, task)| {
            let forwarder = Forwarder::Relay { _listener: task };
            (port, forwarder, Task::ready(Ok(())))
        }),
        None => start_forward(client, remote_port, cx).map(|(port, process)| {
            (
                port,
                Forwarder::Process { _process: process },
                wait_until_listening(port, cx),
            )
        }),
    };
    let (local_port, forwarder, ready) = match started {
        Ok(started) => started,
        Err(error) => return Task::ready(Err(error)),
    };
    let ready = ready.shared();
    store_forward(key, local_port, ready.clone(), forwarder, client, cx);
    cx.spawn(async move |cx| {
        let result = ready.await;
        if result.is_err() {
            // Tried again the next time the page loads.
            cx.update(|cx| {
                cx.default_global::<RemotePorts>().forwards.remove(&key);
            });
        }
        result.map_err(|error| anyhow::anyhow!(error))?;
        Ok(local_port)
    })
}

fn start_forward(
    client: &Entity<RemoteClient>,
    remote_port: u16,
    cx: &App,
) -> Result<(u16, Child)> {
    let local_port = free_local_port(remote_port)?;
    let command = client.read(cx).build_forward_ports_command(vec![(
        local_port,
        "localhost".into(),
        remote_port,
    )])?;
    let process = new_command(command.program)
        .args(command.args)
        .envs(command.env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("couldn't start ssh")?;
    Ok((local_port, process))
}

/// Listens on a local port and relays each connection through a new `command`.
fn start_relay(command: CommandTemplate, remote_port: u16, cx: &App) -> Result<(u16, Task<()>)> {
    let listener = bind_local_port(remote_port)?;
    let local_port = listener.local_addr()?.port();
    let listener = smol::net::TcpListener::try_from(listener)?;
    let executor = cx.background_executor().clone();
    let task = cx.background_spawn(async move {
        // Dropping the task drops the connections' tasks, which stops their relays.
        let mut connections = Vec::new();
        loop {
            let connection = match listener.accept().await {
                Ok((connection, _)) => connection,
                Err(error) => {
                    log::error!("the relay to port {remote_port} stopped: {error}");
                    return;
                }
            };
            connections.retain(|task: &Task<()>| !task.is_ready());
            let command = command.clone();
            connections.push(executor.spawn(async move {
                if let Err(error) = relay_connection(connection, &command).await {
                    log::warn!("relay to port {remote_port}: {error:#}");
                }
            }));
        }
    });
    Ok((local_port, task))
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
        .with_context(|| format!("couldn't start {}", command.program))?;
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

fn store_forward(
    key: (EntityId, u16),
    local_port: u16,
    ready: Shared<Task<Result<(), String>>>,
    forwarder: Forwarder,
    client: &Entity<RemoteClient>,
    cx: &mut App,
) {
    let client_id = client.entity_id();
    let is_first_forward = !cx
        .default_global::<RemotePorts>()
        .forwards
        .keys()
        .any(|(id, _)| *id == client_id);
    if is_first_forward {
        // The forwards stop with the connection.
        cx.observe_release(client, move |_, cx| {
            cx.default_global::<RemotePorts>()
                .forwards
                .retain(|(id, _), _| *id != client_id);
        })
        .detach();
    }
    cx.default_global::<RemotePorts>().forwards.insert(
        key,
        Forward {
            local_port,
            ready,
            _forwarder: forwarder,
        },
    );
}

/// The same port as on the remote machine when it's free here, so that addresses and origins
/// match, or else any free port.
fn free_local_port(remote_port: u16) -> Result<u16> {
    Ok(bind_local_port(remote_port)?.local_addr()?.port())
}

fn bind_local_port(remote_port: u16) -> Result<std::net::TcpListener> {
    std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, remote_port))
        .or_else(|_| std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
        .context("couldn't find a free local port")
}

fn wait_until_listening(local_port: u16, cx: &App) -> Task<Result<(), String>> {
    let executor = cx.background_executor().clone();
    cx.background_spawn(async move {
        let start = std::time::Instant::now();
        loop {
            if smol::net::TcpStream::connect((Ipv4Addr::LOCALHOST, local_port))
                .await
                .is_ok()
            {
                return Ok(());
            }
            if start.elapsed() > FORWARD_TIMEOUT {
                return Err(format!(
                    "the SSH forward to local port {local_port} didn't start"
                ));
            }
            executor.timer(FORWARD_POLL_INTERVAL).await;
        }
    })
}

/// The origin of a page on local port `local_port` for one whose address is `remote`.
pub(crate) fn with_port(remote: &url::Url, local_port: u16) -> url::Url {
    let mut local = remote.clone();
    local.set_port(Some(local_port)).ok();
    local
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_free_local_port_prefers_the_remote_port() {
        let taken = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let taken_port = taken.local_addr().unwrap().port();
        let port = free_local_port(taken_port).unwrap();
        assert_ne!(port, taken_port);
        drop(taken);
        assert_eq!(free_local_port(taken_port).unwrap(), taken_port);
    }

    #[gpui::test]
    async fn test_relay_runs_the_command_for_each_connection(cx: &mut gpui::TestAppContext) {
        use futures::{AsyncReadExt as _, AsyncWriteExt as _};
        cx.executor().allow_parking();
        // `cat` echoes what it gets, standing in for `docker exec … relay-port`.
        let command = CommandTemplate {
            program: "cat".into(),
            args: Vec::new(),
            env: Default::default(),
        };
        let (local_port, _listener) = cx.update(|cx| start_relay(command, 0, cx)).unwrap();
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
    }

    #[test]
    fn test_with_port() {
        let remote = url::Url::parse("http://localhost:3000/a?b#c").unwrap();
        assert_eq!(
            with_port(&remote, 3001).as_str(),
            "http://localhost:3001/a?b#c"
        );
    }
}
