//! In a project on another machine or in a container, `localhost` is that machine: a tab's
//! `localhost:3000` goes through a forward to the remote port 3000, as in VS Code.

use std::{net::Ipv4Addr, time::Duration};

use anyhow::Result;
use gpui::{App, AppContext as _, BackgroundExecutor, Entity, Task};
use project::forwarded_ports::{ForwardedPorts, PortRequest};

/// How long a port that is still being forwarded has to start accepting connections.
const FORWARD_TIMEOUT: Duration = Duration::from_secs(15);
const FORWARD_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The local port that reaches `remote_port` on the project's machine, forwarding it when it
/// isn't yet, once the forward accepts connections.
pub(crate) fn forward(
    ports: &Entity<ForwardedPorts>,
    remote_port: u16,
    cx: &mut App,
) -> Task<Result<u16>> {
    let forwarded = ports.update(cx, |ports, cx| {
        ports.forward(PortRequest::new(remote_port), cx)
    });
    let executor = cx.background_executor().clone();
    cx.background_spawn(async move {
        let local_port = forwarded.await?;
        wait_until_listening(local_port, &executor).await?;
        Ok(local_port)
    })
}

async fn wait_until_listening(local_port: u16, executor: &BackgroundExecutor) -> Result<()> {
    let start = std::time::Instant::now();
    while smol::net::TcpStream::connect((Ipv4Addr::LOCALHOST, local_port))
        .await
        .is_err()
    {
        anyhow::ensure!(
            start.elapsed() < FORWARD_TIMEOUT,
            "the forward to local port {local_port} didn't start"
        );
        executor.timer(FORWARD_POLL_INTERVAL).await;
    }
    Ok(())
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
    fn test_with_port() {
        let remote = url::Url::parse("http://localhost:3000/a?b#c").unwrap();
        assert_eq!(
            with_port(&remote, 3001).as_str(),
            "http://localhost:3001/a?b#c"
        );
    }
}
