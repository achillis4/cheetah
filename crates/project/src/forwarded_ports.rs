//! Ports of the remote host that are open on this computer too.

use std::{
    io::ErrorKind,
    net::{Ipv4Addr, TcpListener},
    str::FromStr,
};

use anyhow::{Context as _, Result, anyhow};
use gpui::{AppContext as _, Context, Entity, SharedString, Subscription, Task};
use remote::{OpenPort, PortForward, RemoteClient, RemoteClientEvent, RemoteConnectionOptions};
use rpc::proto;
use url::Url;
use util::ResultExt as _;

const LOCALHOST: &str = "localhost";

pub struct ForwardedPorts {
    remote_client: Entity<RemoteClient>,
    ports: Vec<ForwardedPort>,
    listening: Vec<ListeningPort>,
    _subscription: Subscription,
}

pub struct ForwardedPort {
    pub forward: PortForward,
    pub state: PortState,
}

pub enum PortState {
    /// Belongs to the connection, and stays open for as long as it does.
    FromSettings,
    Opening,
    Open(OpenPort),
    Failed(SharedString),
}

/// A port that a program on the remote host listens on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListeningPort {
    pub port: u16,
    pub process: SharedString,
}

/// What to forward, such as `3000`, `8080:3000` or `8080:database:5432`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortRequest {
    pub local_port: Option<u16>,
    pub remote_host: String,
    pub remote_port: u16,
}

impl PortRequest {
    pub fn new(port: u16) -> Self {
        Self {
            local_port: None,
            remote_host: LOCALHOST.to_string(),
            remote_port: port,
        }
    }
}

impl FromStr for PortRequest {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let port = |text: &str| {
            text.trim()
                .parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .with_context(|| format!("{text:?} is not a port"))
        };
        let (before, remote_port) = match text.rsplit_once(':') {
            Some((before, remote_port)) => (before, port(remote_port)?),
            None => return Ok(Self::new(port(text)?)),
        };
        let (local_port, remote_host) = match before.split_once(':') {
            Some((local_port, host)) => (Some(port(local_port)?), host.trim()),
            None => match port(before) {
                Ok(local_port) => (Some(local_port), LOCALHOST),
                Err(_) => (None, before.trim()),
            },
        };
        if remote_host.is_empty() {
            return Err(anyhow!("the host is missing"));
        }
        Ok(Self {
            local_port,
            remote_host: remote_host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string(),
            remote_port,
        })
    }
}

impl ForwardedPorts {
    pub(crate) fn new(remote_client: Entity<RemoteClient>, cx: &mut Context<Self>) -> Self {
        let from_settings = match remote_client.read(cx).connection_options() {
            RemoteConnectionOptions::Ssh(options) => options.port_forwards.unwrap_or_default(),
            _ => Vec::new(),
        };
        let subscription = cx.subscribe(&remote_client, |this, _, event, cx| match event {
            RemoteClientEvent::Reconnected => this.open_again(cx),
            RemoteClientEvent::Disconnected { .. } => {}
        });
        Self {
            ports: from_settings
                .into_iter()
                .map(|option| ForwardedPort {
                    forward: PortForward {
                        local_port: option.local_port,
                        remote_host: option.remote_host.unwrap_or_else(|| LOCALHOST.to_string()),
                        remote_port: option.remote_port,
                    },
                    state: PortState::FromSettings,
                })
                .collect(),
            listening: Vec::new(),
            remote_client,
            _subscription: subscription,
        }
    }

    pub fn ports(&self) -> &[ForwardedPort] {
        &self.ports
    }

    /// The ports that programs listen on and that aren't forwarded yet.
    pub fn listening(&self) -> impl Iterator<Item = &ListeningPort> {
        self.listening.iter().filter(|listening| {
            !self
                .ports
                .iter()
                .any(|port| port.leads_to(LOCALHOST, listening.port))
        })
    }

    pub fn process_for(&self, forward: &PortForward) -> Option<SharedString> {
        if forward.remote_host != LOCALHOST {
            return None;
        }
        self.listening
            .iter()
            .find(|listening| listening.port == forward.remote_port)
            .map(|listening| listening.process.clone())
    }

    /// Opens a port and returns its number on this computer. That is the same as on the remote
    /// host if it is free.
    pub fn forward(&mut self, request: PortRequest, cx: &mut Context<Self>) -> Task<Result<u16>> {
        let existing = self.ports.iter().position(|port| {
            port.leads_to(&request.remote_host, request.remote_port)
                && request
                    .local_port
                    .is_none_or(|local_port| local_port == port.forward.local_port)
        });
        if let Some(index) = existing
            && let Some(port) = self.ports.get(index)
        {
            if !matches!(port.state, PortState::Failed(_)) {
                return Task::ready(Ok(port.forward.local_port));
            }
            self.ports.remove(index);
        }

        let local_port = match request.local_port {
            Some(local_port) => local_port,
            None => match unused_port(request.remote_port) {
                Ok(local_port) => local_port,
                Err(error) => return Task::ready(Err(error)),
            },
        };
        let forward = PortForward {
            local_port,
            remote_host: request.remote_host,
            remote_port: request.remote_port,
        };
        self.ports.push(ForwardedPort {
            forward: forward.clone(),
            state: PortState::Opening,
        });
        cx.notify();
        let opened = self.open(forward, cx);
        cx.background_spawn(async move {
            opened.await?;
            Ok(local_port)
        })
    }

    fn open(&mut self, forward: PortForward, cx: &mut Context<Self>) -> Task<Result<()>> {
        // Checked here because `ssh` doesn't say what went wrong.
        let opened = match TcpListener::bind((Ipv4Addr::LOCALHOST, forward.local_port)) {
            Ok(listener) => {
                drop(listener);
                self.remote_client.read(cx).open_port(&forward, cx)
            }
            Err(error) => Task::ready(Err(anyhow!(
                "can't open port {} on this computer: {}",
                forward.local_port,
                match error.kind() {
                    ErrorKind::AddrInUse => "it is already in use".to_string(),
                    _ => error.to_string(),
                }
            ))),
        };
        cx.spawn(async move |this, cx| {
            let opened = opened.await;
            this.update(cx, |this, cx| {
                // It can have been closed in the meantime.
                let Some(port) = this
                    .ports
                    .iter_mut()
                    .find(|port| port.forward == forward)
                    .filter(|port| !matches!(port.state, PortState::FromSettings))
                else {
                    return Ok(());
                };
                cx.notify();
                match opened {
                    Ok(open_port) => {
                        port.state = PortState::Open(open_port);
                        Ok(())
                    }
                    Err(error) => {
                        port.state = PortState::Failed(format!("{error:#}").into());
                        Err(error)
                    }
                }
            })?
        })
    }

    pub fn stop(&mut self, forward: &PortForward, cx: &mut Context<Self>) {
        self.ports.retain(|port| {
            port.forward != *forward || matches!(port.state, PortState::FromSettings)
        });
        cx.notify();
    }

    fn open_again(&mut self, cx: &mut Context<Self>) {
        let mut forwards = Vec::new();
        for port in &mut self.ports {
            if !matches!(port.state, PortState::FromSettings) {
                port.state = PortState::Opening;
                forwards.push(port.forward.clone());
            }
        }
        for forward in forwards {
            let opened = self.open(forward, cx);
            cx.background_spawn(async move {
                opened.await.context("opening a port again").log_err();
            })
            .detach();
        }
        cx.notify();
    }

    /// Asks the remote host which ports its programs listen on.
    pub fn refresh_listening(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let request =
            self.remote_client
                .read(cx)
                .proto_client()
                .request(proto::GetListeningPorts {
                    project_id: proto::REMOTE_SERVER_PROJECT_ID,
                });
        cx.spawn(async move |this, cx| {
            let response = request.await?;
            let listening = response
                .ports
                .into_iter()
                .filter_map(|port| {
                    Some(ListeningPort {
                        port: u16::try_from(port.port).ok()?,
                        process: port.process.into(),
                    })
                })
                .collect::<Vec<_>>();
            this.update(cx, |this, cx| {
                if this.listening != listening {
                    this.listening = listening;
                    cx.notify();
                }
            })
        })
    }

    /// For a link to the remote host itself, forwards the port and returns the link to open here.
    pub fn local_link(
        &mut self,
        link: &str,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<String>>> {
        let mut url = Url::parse(link)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))?;
        if !matches!(
            url.host_str()?,
            LOCALHOST | "127.0.0.1" | "0.0.0.0" | "[::1]" | "[::]"
        ) {
            return None;
        }
        let port = self.forward(PortRequest::new(url.port_or_known_default()?), cx);
        Some(cx.background_spawn(async move {
            let port = port.await?;
            url.set_host(Some(LOCALHOST))?;
            url.set_port(Some(port))
                .map_err(|()| anyhow!("the link can't have a port"))?;
            Ok(url.to_string())
        }))
    }
}

impl ForwardedPort {
    fn leads_to(&self, host: &str, port: u16) -> bool {
        self.forward.remote_port == port && self.forward.remote_host == host
    }
}

fn unused_port(preferred: u16) -> Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, preferred))
        .or_else(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
        .context("finding an unused port")?;
    Ok(listener.local_addr()?.port())
}
