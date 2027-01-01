//! In a project on another machine over SSH, `localhost` is that machine: a tab's
//! `localhost:3000` goes through an SSH forward to the remote port 3000, as in VS Code.

use std::{collections::HashMap, net::Ipv4Addr, time::Duration};

use anyhow::{Context as _, Result};
use futures::{FutureExt as _, future::Shared};
use gpui::{App, AppContext as _, Entity, EntityId, Global, Task};
use remote::RemoteClient;
use util::command::{Child, Stdio, new_command};
use workspace::Workspace;

/// How long a new forward has to start accepting connections.
const FORWARD_TIMEOUT: Duration = Duration::from_secs(15);
const FORWARD_POLL_INTERVAL: Duration = Duration::from_millis(100);

struct Forward {
    local_port: u16,
    ready: Shared<Task<Result<(), String>>>,
    /// The `ssh -N -L` process, stopped when the forward is dropped.
    _process: Child,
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
    let started = start_forward(client, remote_port, cx);
    let (local_port, process) = match started {
        Ok(started) => started,
        Err(error) => return Task::ready(Err(error)),
    };
    let ready = wait_until_listening(local_port, cx).shared();
    store_forward(key, local_port, ready.clone(), process, client, cx);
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

fn store_forward(
    key: (EntityId, u16),
    local_port: u16,
    ready: Shared<Task<Result<(), String>>>,
    process: Child,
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
            _process: process,
        },
    );
}

/// The same port as on the remote machine when it's free here, so that addresses and origins
/// match, or else any free port.
fn free_local_port(remote_port: u16) -> Result<u16> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, remote_port))
        .or_else(|_| std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
        .context("couldn't find a free local port")?;
    Ok(listener.local_addr()?.port())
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

    #[test]
    fn test_with_port() {
        let remote = url::Url::parse("http://localhost:3000/a?b#c").unwrap();
        assert_eq!(
            with_port(&remote, 3001).as_str(),
            "http://localhost:3001/a?b#c"
        );
    }
}
