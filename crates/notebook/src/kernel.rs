//! A running kernel, through `bridge.py`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use futures::{
    AsyncBufReadExt as _, AsyncWriteExt as _, StreamExt as _, channel::mpsc, io::BufReader,
};
use gpui::{App, AppContext as _, Task};
use serde::{Deserialize, Serialize};
use util::command::{Stdio, new_command};

#[derive(Serialize, Debug)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Request {
    Execute { id: u64, code: String },
    Interrupt,
    Restart,
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Event {
    Ready,
    /// The Python has no `ipykernel`.
    Missing,
    Count {
        id: u64,
        count: u64,
    },
    Output {
        id: u64,
        output: serde_json::Value,
    },
    Clear {
        id: u64,
    },
    Done {
        id: u64,
    },
    Error {
        message: String,
    },
}

pub struct Kernel {
    requests: mpsc::UnboundedSender<Request>,
    _process: Task<()>,
}

/// The project's virtual environment, if it has one.
pub fn python(root: &Path) -> PathBuf {
    let local = root.join(if cfg!(windows) {
        ".venv/Scripts/python.exe"
    } else {
        ".venv/bin/python"
    });
    if local.exists() {
        local
    } else if cfg!(windows) {
        "python".into()
    } else {
        "python3".into()
    }
}

impl Kernel {
    /// Starts a kernel in `directory`. Its events end when it does.
    pub fn start(
        python: &Path,
        directory: &Path,
        cx: &App,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Event>)> {
        let mut child = new_command(python)
            .args(["-u", "-c", include_str!("bridge.py")])
            .arg(directory)
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("couldn't run {}", python.display()))?;
        let mut stdin = child.stdin.take().context("no input for the kernel")?;
        let stdout = child.stdout.take().context("no output from the kernel")?;
        let mut stderr = child.stderr.take().context("no errors from the kernel")?;
        let (requests, mut incoming) = mpsc::unbounded::<Request>();
        let (events, outgoing) = mpsc::unbounded();
        let process = cx.background_spawn(async move {
            let write = async {
                while let Some(request) = incoming.next().await {
                    let mut line = serde_json::to_string(&request)?;
                    line.push('\n');
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.flush().await?;
                }
                anyhow::Ok(())
            };
            let read = async {
                let mut lines = BufReader::new(stdout).lines();
                while let Some(line) = lines.next().await {
                    // Anything else printed to the bridge's output isn't for us.
                    if let Ok(event) = serde_json::from_str(&line?) {
                        events.unbounded_send(event)?;
                    }
                }
                anyhow::Ok(())
            };
            let errors = async {
                let mut text = String::new();
                futures::AsyncReadExt::read_to_string(&mut stderr, &mut text).await?;
                anyhow::Ok(text)
            };
            let write = std::pin::pin!(write);
            let read_all = std::pin::pin!(futures::future::join(read, errors));
            let ended = futures::future::select(write, read_all).await;
            if let futures::future::Either::Right(((read, errors), _)) = ended {
                let message = match (read, errors) {
                    (Err(error), _) => Some(error.to_string()),
                    (_, Ok(errors)) => errors.trim().lines().last().map(str::to_string),
                    (_, Err(error)) => Some(error.to_string()),
                };
                if let Some(message) = message {
                    // Nobody is listening if the notebook was closed.
                    events.unbounded_send(Event::Error { message }).ok();
                }
            }
            drop(child);
        });
        Ok((
            Self {
                requests,
                _process: process,
            },
            outgoing,
        ))
    }

    pub fn send(&self, request: Request) -> Result<()> {
        self.requests
            .unbounded_send(request)
            .context("the kernel has stopped")
    }
}
