//! Browser tools for coding agents, as an MCP server inside Cheetah.
//!
//! Agents start MCP servers as child processes that talk over stdio, so each agent is given
//! `cheetah --mcp-relay <socket> <token>`, which copies its stdio to a Unix socket that this
//! server listens on, in a folder only the user can open. The token names the chat, so that
//! tool calls act on the window and tabs of that chat.

mod chat_actions;
pub mod mcp;
mod tools;

use anyhow::{Context as _, Result};
use collections::HashMap;
use futures::{
    AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, StreamExt as _,
    future::LocalBoxFuture,
};
use gpui::{App, AsyncApp, Global, Task};
use mcp::{Incoming, Tool, ToolResult};
use serde_json::Value;
use std::{path::PathBuf, rc::Rc};
use util::ResultExt as _;

pub const SERVER_NAME: &str = "cheetah-browser";

const INSTRUCTIONS: &str = "Cheetah's built-in browser. Pages you open show as tabs in the \
user's Cheetah window, next to this chat, and the user sees what you do in them. Use \
browser_read to get a page's text and the reference numbers of its links, buttons and fields, \
then act on those numbers.";

/// Starts the browser tools, and offers them to agents while the built-in browser is on.
pub fn init(cx: &mut App) {
    chat_actions::init(cx);
    if let Err(error) = ToolServer::start(Rc::new(tools::BrowserTools::new()), cx) {
        log::error!("could not start the browser tools: {error:#}");
        return;
    }
    agent_chat::set_browser_tools(
        |chat, cx| {
            if !browser::is_enabled(cx) {
                return None;
            }
            let args = ToolServer::relay_args(chat, cx)?;
            let command = std::env::current_exe().log_err()?;
            Some(agent_harness::McpServer {
                name: SERVER_NAME.into(),
                command: command.to_string_lossy().into_owned(),
                args,
            })
        },
        cx,
    );
}

/// A tool call, with the chat that made it.
pub struct ToolCall {
    pub chat: String,
    pub name: String,
    pub arguments: Value,
}

pub trait ToolHandler: 'static {
    fn tools(&self) -> &[Tool];
    fn call(&self, call: ToolCall, cx: AsyncApp) -> LocalBoxFuture<'static, ToolResult>;
}

/// Listens for relays, and hands out the command that starts one for a chat.
pub struct ToolServer {
    socket: PathBuf,
    tokens: HashMap<String, String>,
    _directory: tempfile::TempDir,
    _accept: Task<()>,
}

impl Global for ToolServer {}

impl ToolServer {
    pub fn start(handler: Rc<dyn ToolHandler>, cx: &mut App) -> Result<()> {
        // A folder that only the user can open, so that no one else can connect.
        let directory = tempfile::Builder::new()
            .prefix("cheetah-tools-")
            .tempdir()
            .context("creating the browser tools folder")?;
        let socket = directory.path().join("mcp.sock");
        let listener = net::async_net::UnixListener::bind(&socket)
            .with_context(|| format!("listening on {}", socket.display()))?;
        let accept = cx.spawn(async move |cx| {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let handler = handler.clone();
                        cx.spawn(async move |cx| serve(stream, handler, cx).await.log_err())
                            .detach();
                    }
                    Err(error) => {
                        log::error!("browser tools stopped accepting connections: {error}");
                        break;
                    }
                }
            }
        });
        cx.set_global(Self {
            socket,
            tokens: HashMap::default(),
            _directory: directory,
            _accept: accept,
        });
        Ok(())
    }

    /// The arguments for `cheetah` that connect an agent of `chat` to the tools.
    pub fn relay_args(chat: &str, cx: &mut App) -> Option<Vec<String>> {
        let server = cx.try_global::<Self>()?;
        let socket = server.socket.to_string_lossy().into_owned();
        let token = match server.tokens.iter().find(|(_, owner)| *owner == chat) {
            Some((token, _)) => token.clone(),
            None => {
                let token = uuid::Uuid::new_v4().simple().to_string();
                cx.global_mut::<Self>()
                    .tokens
                    .insert(token.clone(), chat.to_string());
                token
            }
        };
        Some(vec!["--mcp-relay".into(), socket, token])
    }
}

async fn serve<S>(stream: S, handler: Rc<dyn ToolHandler>, cx: &mut AsyncApp) -> Result<()>
where
    S: futures::AsyncRead + futures::AsyncWrite + Unpin,
{
    let (reader, mut writer) = stream.split();
    let mut lines = futures::io::BufReader::new(reader).lines();
    let token = lines.next().await.context("the relay sent no token")??;
    let chat = cx
        .update(|cx| {
            cx.try_global::<ToolServer>()
                .and_then(|server| server.tokens.get(token.trim()).cloned())
        })
        .context("the relay's token names no chat")?;
    while let Some(line) = lines.next().await {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match mcp::handle_message(&line, SERVER_NAME, INSTRUCTIONS, handler.tools()) {
            Incoming::Reply(reply) => reply,
            Incoming::Ignore => continue,
            Incoming::Call {
                id,
                name,
                arguments,
            } => {
                let call = ToolCall {
                    chat: chat.clone(),
                    name,
                    arguments,
                };
                mcp::call_result(id, handler.call(call, cx.clone()).await)
            }
        };
        let mut reply = reply.to_string();
        reply.push('\n');
        writer.write_all(reply.as_bytes()).await?;
        writer.flush().await?;
    }
    Ok(())
}

/// `cheetah --mcp-relay <socket> <token>`: copies stdio to the tools' socket until either side
/// closes. The agent that started it reads only complete lines, so each read is passed on
/// whole and flushed at once.
pub fn relay(socket: &str, token: &str) -> ! {
    use std::io::{Read as _, Write as _};

    let connected = connect(socket).and_then(|(mut reader, mut writer)| {
        writer.write_all(format!("{token}\n").as_bytes())?;
        let replies = std::thread::spawn(move || {
            let mut stdout = std::io::stdout();
            let mut buffer = [0; 64 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => std::process::exit(0),
                    Ok(read) => {
                        if stdout.write_all(&buffer[..read]).is_err() || stdout.flush().is_err() {
                            std::process::exit(0);
                        }
                    }
                }
            }
        });
        std::io::copy(&mut std::io::stdin().lock(), &mut writer)?;
        // The agent closed its side: let Cheetah answer what it has already sent, which ends
        // with Cheetah closing the connection.
        #[cfg(not(target_os = "windows"))]
        writer.shutdown(std::net::Shutdown::Write)?;
        drop(writer);
        replies.join().ok();
        Ok(())
    });
    match connected {
        Ok(()) => std::process::exit(0),
        Err(error) => {
            eprintln!("could not reach Cheetah's browser tools at {socket}: {error}");
            std::process::exit(1)
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn connect(socket: &str) -> std::io::Result<(net::UnixStream, net::UnixStream)> {
    let stream = net::UnixStream::connect(socket)?;
    Ok((stream.try_clone()?, stream))
}

#[cfg(target_os = "windows")]
fn connect(socket: &str) -> std::io::Result<(net::OwnedReadHalf, net::OwnedWriteHalf)> {
    Ok(net::UnixStream::connect(socket)?.into_split())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use mcp::Content;
    use serde_json::json;

    struct Echo(Vec<Tool>);

    impl ToolHandler for Echo {
        fn tools(&self) -> &[Tool] {
            &self.0
        }

        fn call(&self, call: ToolCall, _: AsyncApp) -> LocalBoxFuture<'static, ToolResult> {
            Box::pin(async move {
                Ok(vec![Content::Text(format!(
                    "{} {} {}",
                    call.chat, call.name, call.arguments
                ))])
            })
        }
    }

    #[gpui::test]
    async fn calls_reach_the_handler_with_their_chat(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let handler = Rc::new(Echo(vec![Tool {
            name: "browser_open",
            description: "Opens a page.",
            input_schema: json!({ "type": "object" }),
        }]));
        let args = cx.update(|cx| {
            ToolServer::start(handler, cx).unwrap();
            ToolServer::relay_args("chat-1", cx).unwrap()
        });
        assert_eq!(args[0], "--mcp-relay");
        assert_eq!(
            cx.update(|cx| ToolServer::relay_args("chat-1", cx).unwrap()),
            args,
            "a chat keeps its token"
        );

        let stream = net::async_net::UnixStream::connect(&args[1]).await.unwrap();
        let (reader, mut writer) = stream.split();
        let mut lines = futures::io::BufReader::new(reader).lines();
        let request = |line: &str| format!("{line}\n");
        writer
            .write_all(request(&args[2]).as_bytes())
            .await
            .unwrap();
        writer
            .write_all(
                request(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"browser_open","arguments":{"url":"a"}}}"#)
                    .as_bytes(),
            )
            .await
            .unwrap();
        let reply: Value = serde_json::from_str(&lines.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(reply["id"], 1);
        assert_eq!(
            reply["result"]["content"][0]["text"],
            r#"chat-1 browser_open {"url":"a"}"#
        );
    }

    #[gpui::test]
    async fn unknown_tokens_are_turned_away(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let args = cx.update(|cx| {
            ToolServer::start(Rc::new(Echo(Vec::new())), cx).unwrap();
            ToolServer::relay_args("chat-1", cx).unwrap()
        });
        let stream = net::async_net::UnixStream::connect(&args[1]).await.unwrap();
        let (reader, mut writer) = stream.split();
        writer
            .write_all(b"forged\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let mut reply = String::new();
        futures::io::BufReader::new(reader)
            .read_to_string(&mut reply)
            .await
            .unwrap();
        assert_eq!(reply, "", "the connection closes without a reply");
    }
}
