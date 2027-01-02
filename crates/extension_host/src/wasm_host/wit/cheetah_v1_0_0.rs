//! Cheetah's own extension API, linked into the same instance as Zed's newest one.

use super::since_v0_8_0;
use crate::wasm_host::WasmState;
use anyhow::{Context as _, Result};
use extension::{ExtensionUiProxy as _, UiRequest, UiResponse, WebviewRequest};
use futures::FutureExt as _;
use gpui::BackgroundExecutor;
use semver::Version;
use std::sync::OnceLock;
use wasmtime::{
    Store,
    component::{Component, Linker},
};

pub const MIN_VERSION: Version = Version::new(1, 0, 0);
pub const MAX_VERSION: Version = Version::new(1, 2, 0);

wasmtime::component::bindgen!({
    imports: {
        default: async | trappable,
    },
    exports: {
        default: async,
    },
    path: "../extension_api/wit/cheetah_v1.0.0",
    world: "cheetah",
});

use self::cheetah::extension::{document, editor, output, secrets, webview, window, workspace};

/// Zed's newest API and Cheetah's, for extensions built with both.
fn linker(executor: &BackgroundExecutor) -> &'static Linker<WasmState> {
    static LINKER: OnceLock<Linker<WasmState>> = OnceLock::new();
    LINKER.get_or_init(|| {
        super::new_linker(executor, |linker| {
            since_v0_8_0::Extension::add_to_linker::<_, WasmState>(linker, |state| state)?;
            Cheetah::add_to_linker::<_, WasmState>(linker, |state| state)
        })
    })
}

/// Instantiates an extension built with Zed's newest API and Cheetah's, giving the exports of
/// each.
pub async fn instantiate(
    executor: &BackgroundExecutor,
    store: &mut Store<WasmState>,
    component: &Component,
) -> Result<(since_v0_8_0::Extension, Cheetah)> {
    let instance = linker(executor)
        .instantiate_async(&mut *store, component)
        .await
        .map_err(anyhow::Error::from)
        .context("failed to instantiate wasm extension")?;
    let extension = since_v0_8_0::Extension::new(&mut *store, &instance)
        .map_err(anyhow::Error::from)
        .context("the extension lacks Zed's exports")?;
    let cheetah = Cheetah::new(&mut *store, &instance)
        .map_err(anyhow::Error::from)
        .context("the extension lacks Cheetah's exports")?;
    Ok((extension, cheetah))
}

impl WasmState {
    /// Passes a window, editor or workspace call to the user interface. The answer is awaited
    /// off the main thread's queue, which a picker waiting for the user would otherwise block.
    async fn ui_request(
        &mut self,
        request: UiRequest,
    ) -> wasmtime::Result<Result<UiResponse, String>> {
        let task = self
            .on_ui(move |proxy, extension_id, cx| Ok(proxy.ui_request(extension_id, request, cx)))
            .await?;
        Ok(match task {
            Ok(task) => task.await.map_err(|error| format!("{error:#}")),
            Err(error) => Err(error),
        })
    }

    async fn ui_done(&mut self, request: UiRequest) -> wasmtime::Result<Result<(), String>> {
        Ok(self.ui_request(request).await?.map(|_| ()))
    }

    async fn ui_choice(
        &mut self,
        request: UiRequest,
    ) -> wasmtime::Result<Result<Option<u32>, String>> {
        Ok(self
            .ui_request(request)
            .await?
            .map(|response| match response {
                UiResponse::Choice(choice) => choice,
                _ => None,
            }))
    }

    async fn ui_text(
        &mut self,
        request: UiRequest,
    ) -> wasmtime::Result<Result<Option<String>, String>> {
        Ok(self
            .ui_request(request)
            .await?
            .map(|response| match response {
                UiResponse::Text(text) => text,
                _ => None,
            }))
    }

    async fn ui_texts(
        &mut self,
        request: UiRequest,
    ) -> wasmtime::Result<Result<Vec<String>, String>> {
        Ok(self
            .ui_request(request)
            .await?
            .map(|response| match response {
                UiResponse::Texts(texts) => texts,
                _ => Vec::new(),
            }))
    }
}

impl window::Host for WasmState {
    async fn set_status_item(
        &mut self,
        item: window::StatusItem,
    ) -> wasmtime::Result<Result<(), String>> {
        self.ui_done(UiRequest::SetStatusItem {
            id: item.id,
            text: item.text,
            tooltip: item.tooltip,
            command: item.command,
        })
        .await
    }

    async fn remove_status_item(&mut self, id: String) -> wasmtime::Result<Result<(), String>> {
        self.ui_done(UiRequest::RemoveStatusItem { id }).await
    }

    async fn show_quick_pick(
        &mut self,
        items: Vec<String>,
        placeholder: String,
    ) -> wasmtime::Result<Result<Option<u32>, String>> {
        self.ui_choice(UiRequest::QuickPick { items, placeholder })
            .await
    }

    async fn show_input_box(
        &mut self,
        prompt: String,
        value: String,
    ) -> wasmtime::Result<Result<Option<String>, String>> {
        self.ui_text(UiRequest::InputBox { prompt, value }).await
    }

    async fn show_message(
        &mut self,
        level: window::MessageLevel,
        message: String,
        actions: Vec<String>,
    ) -> wasmtime::Result<Result<Option<u32>, String>> {
        let level = match level {
            window::MessageLevel::Information => extension::MessageLevel::Information,
            window::MessageLevel::Warning => extension::MessageLevel::Warning,
            window::MessageLevel::Error => extension::MessageLevel::Error,
        };
        self.ui_choice(UiRequest::Message {
            level,
            message,
            actions,
        })
        .await
    }
}

impl editor::Host for WasmState {
    async fn active_path(&mut self) -> wasmtime::Result<Result<Option<String>, String>> {
        self.ui_text(UiRequest::ActivePath).await
    }

    async fn text(&mut self) -> wasmtime::Result<Result<String, String>> {
        Ok(self
            .ui_text(UiRequest::EditorText)
            .await?
            .map(Option::unwrap_or_default))
    }

    async fn selections(&mut self) -> wasmtime::Result<Result<Vec<String>, String>> {
        self.ui_texts(UiRequest::Selections).await
    }

    async fn insert(&mut self, text: String) -> wasmtime::Result<Result<(), String>> {
        self.ui_done(UiRequest::Insert { text }).await
    }

    async fn open(
        &mut self,
        path: String,
        line: u32,
        column: u32,
    ) -> wasmtime::Result<Result<(), String>> {
        self.ui_done(UiRequest::OpenFile { path, line, column })
            .await
    }
}

impl workspace::Host for WasmState {
    async fn folders(&mut self) -> wasmtime::Result<Result<Vec<String>, String>> {
        self.ui_texts(UiRequest::ProjectFolders).await
    }

    async fn read_file(&mut self, path: String) -> wasmtime::Result<Result<String, String>> {
        Ok(self
            .ui_text(UiRequest::ReadProjectFile { path })
            .await?
            .map(Option::unwrap_or_default))
    }
}

impl output::Host for WasmState {
    async fn append(
        &mut self,
        channel: String,
        text: String,
    ) -> wasmtime::Result<Result<(), String>> {
        self.ui_done(UiRequest::AppendOutput { channel, text })
            .await
    }

    async fn clear(&mut self, channel: String) -> wasmtime::Result<Result<(), String>> {
        self.ui_done(UiRequest::ClearOutput { channel }).await
    }

    async fn show(&mut self, channel: String) -> wasmtime::Result<Result<(), String>> {
        self.ui_done(UiRequest::ShowOutput { channel }).await
    }
}

impl secrets::Host for WasmState {
    async fn get(&mut self, key: String) -> wasmtime::Result<Result<Option<String>, String>> {
        self.ui_text(UiRequest::GetSecret { key }).await
    }

    async fn set(&mut self, key: String, value: String) -> wasmtime::Result<Result<(), String>> {
        self.ui_done(UiRequest::SetSecret { key, value }).await
    }

    async fn delete(&mut self, key: String) -> wasmtime::Result<Result<(), String>> {
        self.ui_done(UiRequest::DeleteSecret { key }).await
    }
}

impl webview::Host for WasmState {
    async fn open(
        &mut self,
        options: webview::WebviewOptions,
    ) -> wasmtime::Result<Result<u32, String>> {
        let request = WebviewRequest {
            id: options.id,
            title: options.title,
            panel: options.location == webview::Location::Panel,
            entry: options.entry,
            enable_scripts: options.enable_scripts,
            retain_when_hidden: options.retain_when_hidden,
        };
        self.on_ui(move |proxy, extension_id, cx| proxy.open_webview(extension_id, request, cx))
            .await
    }

    async fn post_message(
        &mut self,
        webview: u32,
        message: String,
    ) -> wasmtime::Result<Result<(), String>> {
        self.on_ui(move |proxy, extension_id, cx| {
            proxy.post_webview_message(extension_id, webview, message, cx)
        })
        .await
    }

    async fn set_title(
        &mut self,
        webview: u32,
        title: String,
    ) -> wasmtime::Result<Result<(), String>> {
        self.on_ui(move |proxy, extension_id, cx| {
            proxy.set_webview_title(extension_id, webview, title, cx)
        })
        .await
    }

    async fn close(&mut self, webview: u32) -> wasmtime::Result<()> {
        self.on_ui(move |proxy, extension_id, cx| {
            proxy.close_webview(extension_id, webview, cx);
            Ok(())
        })
        .await
        .map(|_| ())
    }
}

impl document::Host for WasmState {
    async fn path(&mut self, webview: u32) -> wasmtime::Result<Result<String, String>> {
        self.on_ui(move |proxy, extension_id, cx| proxy.document_path(extension_id, webview, cx))
            .await
    }

    async fn text(&mut self, webview: u32) -> wasmtime::Result<Result<String, String>> {
        self.on_ui(move |proxy, extension_id, cx| proxy.document_text(extension_id, webview, cx))
            .await
    }

    async fn edit(
        &mut self,
        webview: u32,
        start: u32,
        end: u32,
        text: String,
    ) -> wasmtime::Result<Result<(), String>> {
        let range = Some(start as usize..end as usize);
        self.on_ui(move |proxy, extension_id, cx| {
            proxy.edit_document(extension_id, webview, range, text, cx)
        })
        .await
    }

    async fn replace(
        &mut self,
        webview: u32,
        text: String,
    ) -> wasmtime::Result<Result<(), String>> {
        self.on_ui(move |proxy, extension_id, cx| {
            proxy.edit_document(extension_id, webview, None, text, cx)
        })
        .await
    }

    async fn bytes(&mut self, webview: u32) -> wasmtime::Result<Result<Vec<u8>, String>> {
        let proxy = self.host.proxy.clone();
        let extension_id = self.manifest.id.clone();
        let result: futures::future::BoxFuture<'static, Result<Vec<u8>>> = self
            .on_main_thread(move |cx| {
                async move {
                    let task = cx.update(|cx| proxy.document_bytes(extension_id, webview, cx));
                    task.await
                }
                .boxed_local()
            })
            .boxed();
        Ok(result.await.map_err(|error| format!("{error:#}")))
    }
}

impl WasmState {
    /// Runs `f` with the UI proxy on the main thread. The UI must not call back into the
    /// extension while it runs, since the extension is waiting on this call: it queues such
    /// calls instead.
    fn on_ui<T, F>(
        &self,
        f: F,
    ) -> impl Future<Output = wasmtime::Result<Result<T, String>>> + use<T, F>
    where
        T: Send + 'static,
        F: 'static
            + Send
            + FnOnce(&extension::ExtensionHostProxy, std::sync::Arc<str>, &mut gpui::App) -> Result<T>,
    {
        let proxy = self.host.proxy.clone();
        let extension_id = self.manifest.id.clone();
        // Boxed to drop the borrow of `self` that the opaque type names, though it's 'static.
        let result: futures::future::BoxFuture<'static, Result<T>> = self
            .on_main_thread(move |cx| {
                async move { cx.update(|cx| f(&proxy, extension_id, cx)) }.boxed_local()
            })
            .boxed();
        async move { Ok(result.await.map_err(|error| format!("{error:#}"))) }
    }
}
