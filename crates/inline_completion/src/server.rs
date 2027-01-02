//! The one language server that suggestions come from, and the documents it has been told of.

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use collections::HashMap;
use futures::{FutureExt as _, future::Shared};
use gpui::{App, AppContext as _, Context, Entity, Global, Task};
use lsp::{LanguageServer, LanguageServerBinary, LanguageServerId, LanguageServerName};
use settings::Settings as _;

use crate::InlineCompletionSettings;

/// The package that the Copilot language server comes in.
const COPILOT_PACKAGE: &str = "@github/copilot-language-server";

type Starting = Shared<Task<Result<Arc<LanguageServer>, Arc<anyhow::Error>>>>;

#[derive(Default)]
pub struct Server {
    starting: Option<Starting>,
    /// For each document the server has: its version and text.
    documents: HashMap<lsp::Uri, (i32, Arc<str>)>,
    /// Why suggestions don't work, for the status bar.
    pub error: Option<String>,
}

struct GlobalServer(Entity<Server>);
impl Global for GlobalServer {}

impl Server {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(server) = cx.try_global::<GlobalServer>() {
            return server.0.clone();
        }
        let server = cx.new(|_| Server::default());
        cx.set_global(GlobalServer(server.clone()));
        server
    }

    /// Uses this server instead of starting one.
    #[cfg(test)]
    pub fn set(&mut self, server: Arc<LanguageServer>) {
        self.starting = Some(Task::ready(Ok(server)).shared());
    }

    /// Forgets the server, which stops it. The next suggestion starts another.
    pub fn stop(&mut self) {
        self.starting = None;
        self.documents.clear();
        self.error = None;
    }

    pub fn running(&mut self, cx: &mut Context<Self>) -> Starting {
        if let Some(starting) = &self.starting {
            return starting.clone();
        }
        let command = InlineCompletionSettings::get_global(cx).command.clone();
        let node = workspace::AppState::try_global(cx).map(|state| state.node_runtime.clone());
        let starting = cx
            .spawn(async move |this, cx| {
                let started = async {
                    let directory = paths::data_dir().join("copilot");
                    let binary = match command.split_first() {
                        Some((program, arguments)) => LanguageServerBinary {
                            path: PathBuf::from(program),
                            arguments: arguments.iter().map(Into::into).collect(),
                            env: None,
                        },
                        None => {
                            let node = node.context("Node.js is not available")?;
                            let script = directory
                                .join("node_modules")
                                .join(COPILOT_PACKAGE)
                                .join("dist/language-server.js");
                            std::fs::create_dir_all(&directory)?;
                            if !script.exists() {
                                node.npm_install_latest_packages(&directory, &[COPILOT_PACKAGE])
                                    .await
                                    .context("installing the Copilot language server")?;
                            }
                            LanguageServerBinary {
                                path: node.binary_path().await?,
                                arguments: vec![script.into(), "--stdio".into()],
                                env: None,
                            }
                        }
                    };
                    let root = if directory.is_dir() {
                        directory
                    } else {
                        paths::home_dir().clone()
                    };
                    let server = LanguageServer::new(
                        Arc::new(parking_lot::Mutex::new(None)),
                        LanguageServerId(usize::MAX),
                        LanguageServerName("inline-completion".into()),
                        binary,
                        &root,
                        None,
                        Default::default(),
                        cx,
                    )?;
                    // Copilot's server waits for these to be answered before it answers anything.
                    server
                        .on_request::<lsp::request::RegisterCapability, _, _>(|_, _| async {
                            Ok(())
                        })
                        .detach();
                    server
                        .on_request::<lsp::request::WorkspaceConfiguration, _, _>(
                            |params, _| async move {
                                Ok(vec![serde_json::Value::Null; params.items.len()])
                            },
                        )
                        .detach();
                    let initialize = cx.update(|cx| {
                        let mut params = server.default_initialize_params(false, false, cx);
                        let editor = serde_json::json!({
                            "name": "Cheetah",
                            "version": env!("CARGO_PKG_VERSION"),
                        });
                        params.initialization_options = Some(serde_json::json!({
                            "editorInfo": editor,
                            "editorPluginInfo": editor,
                        }));
                        let configuration = lsp::DidChangeConfigurationParams {
                            settings: serde_json::json!({}),
                        };
                        server.initialize(
                            params,
                            Arc::new(configuration),
                            Duration::from_secs(60),
                            cx,
                        )
                    });
                    initialize.await
                }
                .await
                .map_err(Arc::new);
                if let Err(error) = &started {
                    log::error!("inline completion: {error:#}");
                    this.update(cx, |this, cx| {
                        this.error = Some(format!("{error:#}"));
                        cx.notify();
                    })
                    .ok();
                }
                started
            })
            .shared();
        self.starting = Some(starting.clone());
        starting
    }

    /// Tells the server what is in a document, and returns its version.
    pub fn sync(
        &mut self,
        server: &LanguageServer,
        uri: lsp::Uri,
        language_id: String,
        text: Arc<str>,
    ) -> Result<i32> {
        match self.documents.get_mut(&uri) {
            Some((version, known)) => {
                if *known != text {
                    *version += 1;
                    *known = text.clone();
                    server.notify::<lsp::notification::DidChangeTextDocument>(
                        lsp::DidChangeTextDocumentParams {
                            text_document: lsp::VersionedTextDocumentIdentifier {
                                uri,
                                version: *version,
                            },
                            content_changes: vec![lsp::TextDocumentContentChangeEvent {
                                range: None,
                                range_length: None,
                                text: text.to_string(),
                            }],
                        },
                    )?;
                }
                Ok(*version)
            }
            None => {
                server.notify::<lsp::notification::DidOpenTextDocument>(
                    lsp::DidOpenTextDocumentParams {
                        text_document: lsp::TextDocumentItem {
                            uri: uri.clone(),
                            language_id,
                            version: 1,
                            text: text.to_string(),
                        },
                    },
                )?;
                self.documents.insert(uri, (1, text));
                Ok(1)
            }
        }
    }
}
