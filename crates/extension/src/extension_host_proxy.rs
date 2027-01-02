use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use fs::Fs;
use gpui::{App, EntityId, Global, ReadGlobal, SharedString, Task};
use language::{BinaryStatus, LanguageLoader, LanguageMatcher, LanguageName};
use lsp::LanguageServerName;
use parking_lot::RwLock;

use crate::Extension;

#[derive(Default)]
struct GlobalExtensionHostProxy(Arc<ExtensionHostProxy>);

impl Global for GlobalExtensionHostProxy {}

/// A proxy for interacting with the extension host.
///
/// This object implements each of the individual proxy types so that their
/// methods can be called directly on it.
/// Registration function for language model providers.
pub type LanguageModelProviderRegistration = Box<dyn FnOnce(&mut App) + Send>;

#[derive(Default)]
pub struct ExtensionHostProxy {
    theme_proxy: RwLock<Option<Arc<dyn ExtensionThemeProxy>>>,
    grammar_proxy: RwLock<Option<Arc<dyn ExtensionGrammarProxy>>>,
    language_proxy: RwLock<Option<Arc<dyn ExtensionLanguageProxy>>>,
    language_server_proxy: RwLock<Option<Arc<dyn ExtensionLanguageServerProxy>>>,
    snippet_proxy: RwLock<Option<Arc<dyn ExtensionSnippetProxy>>>,
    debug_adapter_provider_proxy: RwLock<Option<Arc<dyn ExtensionDebugAdapterProviderProxy>>>,
    language_model_provider_proxy: RwLock<Option<Arc<dyn ExtensionLanguageModelProviderProxy>>>,
    ui_proxy: RwLock<Option<Arc<dyn ExtensionUiProxy>>>,
}

impl ExtensionHostProxy {
    /// Returns the global [`ExtensionHostProxy`].
    pub fn global(cx: &App) -> Arc<Self> {
        GlobalExtensionHostProxy::global(cx).0.clone()
    }

    /// Returns the global [`ExtensionHostProxy`].
    ///
    /// Inserts a default [`ExtensionHostProxy`] if one does not yet exist.
    pub fn default_global(cx: &mut App) -> Arc<Self> {
        cx.default_global::<GlobalExtensionHostProxy>().0.clone()
    }

    pub fn new() -> Self {
        Self {
            theme_proxy: RwLock::default(),
            grammar_proxy: RwLock::default(),
            language_proxy: RwLock::default(),
            language_server_proxy: RwLock::default(),
            snippet_proxy: RwLock::default(),
            debug_adapter_provider_proxy: RwLock::default(),
            language_model_provider_proxy: RwLock::default(),
            ui_proxy: RwLock::default(),
        }
    }

    pub fn register_theme_proxy(&self, proxy: impl ExtensionThemeProxy) {
        self.theme_proxy.write().replace(Arc::new(proxy));
    }

    pub fn register_grammar_proxy(&self, proxy: impl ExtensionGrammarProxy) {
        self.grammar_proxy.write().replace(Arc::new(proxy));
    }

    pub fn register_language_proxy(&self, proxy: impl ExtensionLanguageProxy) {
        self.language_proxy.write().replace(Arc::new(proxy));
    }

    pub fn register_language_server_proxy(&self, proxy: impl ExtensionLanguageServerProxy) {
        self.language_server_proxy.write().replace(Arc::new(proxy));
    }

    pub fn register_snippet_proxy(&self, proxy: impl ExtensionSnippetProxy) {
        self.snippet_proxy.write().replace(Arc::new(proxy));
    }

    pub fn register_debug_adapter_proxy(&self, proxy: impl ExtensionDebugAdapterProviderProxy) {
        self.debug_adapter_provider_proxy
            .write()
            .replace(Arc::new(proxy));
    }

    pub fn register_ui_proxy(&self, proxy: impl ExtensionUiProxy) {
        self.ui_proxy.write().replace(Arc::new(proxy));
    }

    pub fn register_language_model_provider_proxy(
        &self,
        proxy: impl ExtensionLanguageModelProviderProxy,
    ) {
        self.language_model_provider_proxy
            .write()
            .replace(Arc::new(proxy));
    }
}

pub trait ExtensionThemeProxy: Send + Sync + 'static {
    fn set_extensions_loaded(&self);

    fn list_theme_names(&self, theme_path: PathBuf, fs: Arc<dyn Fs>) -> Task<Result<Vec<String>>>;

    fn remove_user_themes(&self, themes: Vec<SharedString>);

    fn load_user_theme(&self, theme_path: PathBuf, fs: Arc<dyn Fs>) -> Task<Result<()>>;

    fn reload_current_theme(&self, cx: &mut App);

    fn list_icon_theme_names(
        &self,
        icon_theme_path: PathBuf,
        fs: Arc<dyn Fs>,
    ) -> Task<Result<Vec<String>>>;

    fn remove_icon_themes(&self, icon_themes: Vec<SharedString>);

    fn load_icon_theme(
        &self,
        icon_theme_path: PathBuf,
        icons_root_dir: PathBuf,
        fs: Arc<dyn Fs>,
    ) -> Task<Result<()>>;

    fn reload_current_icon_theme(&self, cx: &mut App);
}

impl ExtensionThemeProxy for ExtensionHostProxy {
    fn set_extensions_loaded(&self) {
        let Some(proxy) = self.theme_proxy.read().clone() else {
            return;
        };

        proxy.set_extensions_loaded()
    }

    fn list_theme_names(&self, theme_path: PathBuf, fs: Arc<dyn Fs>) -> Task<Result<Vec<String>>> {
        let Some(proxy) = self.theme_proxy.read().clone() else {
            return Task::ready(Ok(Vec::new()));
        };

        proxy.list_theme_names(theme_path, fs)
    }

    fn remove_user_themes(&self, themes: Vec<SharedString>) {
        let Some(proxy) = self.theme_proxy.read().clone() else {
            return;
        };

        proxy.remove_user_themes(themes)
    }

    fn load_user_theme(&self, theme_path: PathBuf, fs: Arc<dyn Fs>) -> Task<Result<()>> {
        let Some(proxy) = self.theme_proxy.read().clone() else {
            return Task::ready(Ok(()));
        };

        proxy.load_user_theme(theme_path, fs)
    }

    fn reload_current_theme(&self, cx: &mut App) {
        let Some(proxy) = self.theme_proxy.read().clone() else {
            return;
        };

        proxy.reload_current_theme(cx)
    }

    fn list_icon_theme_names(
        &self,
        icon_theme_path: PathBuf,
        fs: Arc<dyn Fs>,
    ) -> Task<Result<Vec<String>>> {
        let Some(proxy) = self.theme_proxy.read().clone() else {
            return Task::ready(Ok(Vec::new()));
        };

        proxy.list_icon_theme_names(icon_theme_path, fs)
    }

    fn remove_icon_themes(&self, icon_themes: Vec<SharedString>) {
        let Some(proxy) = self.theme_proxy.read().clone() else {
            return;
        };

        proxy.remove_icon_themes(icon_themes)
    }

    fn load_icon_theme(
        &self,
        icon_theme_path: PathBuf,
        icons_root_dir: PathBuf,
        fs: Arc<dyn Fs>,
    ) -> Task<Result<()>> {
        let Some(proxy) = self.theme_proxy.read().clone() else {
            return Task::ready(Ok(()));
        };

        proxy.load_icon_theme(icon_theme_path, icons_root_dir, fs)
    }

    fn reload_current_icon_theme(&self, cx: &mut App) {
        let Some(proxy) = self.theme_proxy.read().clone() else {
            return;
        };

        proxy.reload_current_icon_theme(cx)
    }
}

pub trait ExtensionGrammarProxy: Send + Sync + 'static {
    fn register_grammars(&self, grammars: Vec<(Arc<str>, PathBuf)>);
}

impl ExtensionGrammarProxy for ExtensionHostProxy {
    #[ztracing::instrument(skip_all)]
    fn register_grammars(&self, grammars: Vec<(Arc<str>, PathBuf)>) {
        let Some(proxy) = self.grammar_proxy.read().clone() else {
            return;
        };

        proxy.register_grammars(grammars)
    }
}

pub trait ExtensionLanguageProxy: Send + Sync + 'static {
    fn register_language(
        &self,
        language: LanguageName,
        grammar: Option<Arc<str>>,
        matcher: Arc<LanguageMatcher>,
        hidden: bool,
        load: LanguageLoader,
    ) -> bool;

    fn is_language_registered(&self, language: &LanguageName) -> bool;

    fn remove_languages(
        &self,
        languages_to_remove: &[LanguageName],
        grammars_to_remove: &[Arc<str>],
    );
}

impl ExtensionLanguageProxy for ExtensionHostProxy {
    #[ztracing::instrument(skip_all, fields(lang = language.0.as_str()))]
    fn register_language(
        &self,
        language: LanguageName,
        grammar: Option<Arc<str>>,
        matcher: Arc<LanguageMatcher>,
        hidden: bool,
        load: LanguageLoader,
    ) -> bool {
        let Some(proxy) = self.language_proxy.read().clone() else {
            return false;
        };

        proxy.register_language(language, grammar, matcher, hidden, load)
    }

    fn is_language_registered(&self, language: &LanguageName) -> bool {
        let Some(proxy) = self.language_proxy.read().clone() else {
            return false;
        };

        proxy.is_language_registered(language)
    }

    fn remove_languages(
        &self,
        languages_to_remove: &[LanguageName],
        grammars_to_remove: &[Arc<str>],
    ) {
        let Some(proxy) = self.language_proxy.read().clone() else {
            return;
        };

        proxy.remove_languages(languages_to_remove, grammars_to_remove)
    }
}

pub trait ExtensionLanguageServerProxy: Send + Sync + 'static {
    fn register_language_server(
        &self,
        extension: Arc<dyn Extension>,
        language_server_id: LanguageServerName,
        language: LanguageName,
    );

    fn remove_language_server(
        &self,
        language: &LanguageName,
        language_server_id: &LanguageServerName,
        cx: &mut App,
    ) -> Task<Result<()>>;

    fn update_language_server_status(
        &self,
        source: Option<EntityId>,
        language_server_id: LanguageServerName,
        status: BinaryStatus,
    );
}

impl ExtensionLanguageServerProxy for ExtensionHostProxy {
    fn register_language_server(
        &self,
        extension: Arc<dyn Extension>,
        language_server_id: LanguageServerName,
        language: LanguageName,
    ) {
        let Some(proxy) = self.language_server_proxy.read().clone() else {
            return;
        };

        proxy.register_language_server(extension, language_server_id, language)
    }

    fn remove_language_server(
        &self,
        language: &LanguageName,
        language_server_id: &LanguageServerName,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let Some(proxy) = self.language_server_proxy.read().clone() else {
            return Task::ready(Ok(()));
        };

        proxy.remove_language_server(language, language_server_id, cx)
    }

    fn update_language_server_status(
        &self,
        source: Option<EntityId>,
        language_server_id: LanguageServerName,
        status: BinaryStatus,
    ) {
        let Some(proxy) = self.language_server_proxy.read().clone() else {
            return;
        };

        proxy.update_language_server_status(source, language_server_id, status)
    }
}

pub trait ExtensionSnippetProxy: Send + Sync + 'static {
    fn register_snippet(&self, path: &PathBuf, snippet_contents: &str) -> Result<()>;
}

impl ExtensionSnippetProxy for ExtensionHostProxy {
    fn register_snippet(&self, path: &PathBuf, snippet_contents: &str) -> Result<()> {
        let Some(proxy) = self.snippet_proxy.read().clone() else {
            return Ok(());
        };

        proxy.register_snippet(path, snippet_contents)
    }
}

pub trait ExtensionDebugAdapterProviderProxy: Send + Sync + 'static {
    fn register_debug_adapter(
        &self,
        extension: Arc<dyn Extension>,
        debug_adapter_name: Arc<str>,
        schema_path: &Path,
    );
    fn register_debug_locator(&self, extension: Arc<dyn Extension>, locator_name: Arc<str>);
    fn unregister_debug_adapter(&self, debug_adapter_name: Arc<str>);
    fn unregister_debug_locator(&self, locator_name: Arc<str>);
}

impl ExtensionDebugAdapterProviderProxy for ExtensionHostProxy {
    fn register_debug_adapter(
        &self,
        extension: Arc<dyn Extension>,
        debug_adapter_name: Arc<str>,
        schema_path: &Path,
    ) {
        let Some(proxy) = self.debug_adapter_provider_proxy.read().clone() else {
            return;
        };

        proxy.register_debug_adapter(extension, debug_adapter_name, schema_path)
    }

    fn register_debug_locator(&self, extension: Arc<dyn Extension>, locator_name: Arc<str>) {
        let Some(proxy) = self.debug_adapter_provider_proxy.read().clone() else {
            return;
        };

        proxy.register_debug_locator(extension, locator_name)
    }
    fn unregister_debug_adapter(&self, debug_adapter_name: Arc<str>) {
        let Some(proxy) = self.debug_adapter_provider_proxy.read().clone() else {
            return;
        };

        proxy.unregister_debug_adapter(debug_adapter_name)
    }
    fn unregister_debug_locator(&self, locator_name: Arc<str>) {
        let Some(proxy) = self.debug_adapter_provider_proxy.read().clone() else {
            return;
        };

        proxy.unregister_debug_locator(locator_name)
    }
}

pub trait ExtensionLanguageModelProviderProxy: Send + Sync + 'static {
    fn register_language_model_provider(
        &self,
        provider_id: Arc<str>,
        register_fn: LanguageModelProviderRegistration,
        cx: &mut App,
    );

    fn unregister_language_model_provider(&self, provider_id: Arc<str>, cx: &mut App);
}

impl ExtensionLanguageModelProviderProxy for ExtensionHostProxy {
    fn register_language_model_provider(
        &self,
        provider_id: Arc<str>,
        register_fn: LanguageModelProviderRegistration,
        cx: &mut App,
    ) {
        let Some(proxy) = self.language_model_provider_proxy.read().clone() else {
            return;
        };

        proxy.register_language_model_provider(provider_id, register_fn, cx)
    }

    fn unregister_language_model_provider(&self, provider_id: Arc<str>, cx: &mut App) {
        let Some(proxy) = self.language_model_provider_proxy.read().clone() else {
            return;
        };

        proxy.unregister_language_model_provider(provider_id, cx)
    }
}

/// A web view an extension asks to open, through Cheetah's API.
#[derive(Clone, Debug)]
pub struct WebviewRequest {
    /// For a tab, a name of the extension's choosing; for a panel, its id in the manifest.
    pub id: String,
    pub title: String,
    /// Whether it is one of the manifest's `webview_panels`, rather than a tab.
    pub panel: bool,
    /// The page, relative to the extension's `webview` folder.
    pub entry: Option<String>,
    pub enable_scripts: bool,
    pub retain_when_hidden: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MessageLevel {
    Information,
    Warning,
    Error,
}

/// A call of the extension API that the user interface answers.
#[derive(Clone, Debug, PartialEq)]
pub enum UiRequest {
    SetStatusItem {
        id: String,
        text: String,
        tooltip: Option<String>,
        command: Option<String>,
    },
    RemoveStatusItem {
        id: String,
    },
    QuickPick {
        items: Vec<String>,
        placeholder: String,
    },
    InputBox {
        prompt: String,
        value: String,
    },
    Message {
        level: MessageLevel,
        message: String,
        actions: Vec<String>,
    },
    ActivePath,
    EditorText,
    Selections,
    Insert {
        text: String,
    },
    OpenFile {
        path: String,
        line: u32,
        column: u32,
    },
    ProjectFolders,
    ReadProjectFile {
        path: String,
    },
    AppendOutput {
        channel: String,
        text: String,
    },
    ClearOutput {
        channel: String,
    },
    ShowOutput {
        channel: String,
    },
    GetSecret {
        key: String,
    },
    SetSecret {
        key: String,
        value: String,
    },
    DeleteSecret {
        key: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum UiResponse {
    Done,
    Choice(Option<u32>),
    Text(Option<String>),
    Texts(Vec<String>),
}

/// What extensions ask of Cheetah's UI through Cheetah's API: commands, web view panels and
/// web views.
pub trait ExtensionUiProxy: Send + Sync + 'static {
    /// Adds the commands and web view panels an extension's manifest declares.
    fn register_extension_ui(&self, extension: Arc<dyn Extension>, cx: &mut App);

    /// Removes an extension's commands, panels and web views.
    fn unregister_extension_ui(&self, extension_id: Arc<str>, cx: &mut App);

    /// Opens a web view, or shows the open one with the same id, and returns its handle.
    fn open_webview(
        &self,
        extension_id: Arc<str>,
        request: WebviewRequest,
        cx: &mut App,
    ) -> Result<u32>;

    fn post_webview_message(
        &self,
        extension_id: Arc<str>,
        webview: u32,
        message: String,
        cx: &mut App,
    ) -> Result<()>;

    fn set_webview_title(
        &self,
        extension_id: Arc<str>,
        webview: u32,
        title: String,
        cx: &mut App,
    ) -> Result<()>;

    fn close_webview(&self, extension_id: Arc<str>, webview: u32, cx: &mut App);

    /// The path, in its project folder, of the file a custom editor shows.
    fn document_path(&self, extension_id: Arc<str>, webview: u32, cx: &mut App) -> Result<String>;

    /// The text of the file a custom editor shows, with unsaved changes.
    fn document_text(&self, extension_id: Arc<str>, webview: u32, cx: &mut App) -> Result<String>;

    /// Replaces a byte range of a custom editor's file, or all of it when `range` is `None`.
    fn edit_document(
        &self,
        extension_id: Arc<str>,
        webview: u32,
        range: Option<Range<usize>>,
        text: String,
        cx: &mut App,
    ) -> Result<()>;

    /// The bytes of the file a binary custom editor shows.
    fn document_bytes(
        &self,
        extension_id: Arc<str>,
        webview: u32,
        cx: &mut App,
    ) -> Task<Result<Vec<u8>>>;

    /// Does what one of the window, editor or workspace functions of the extension API asks.
    fn ui_request(
        &self,
        extension_id: Arc<str>,
        request: UiRequest,
        cx: &mut App,
    ) -> Task<Result<UiResponse>>;
}

impl ExtensionUiProxy for ExtensionHostProxy {
    fn register_extension_ui(&self, extension: Arc<dyn Extension>, cx: &mut App) {
        let Some(proxy) = self.ui_proxy.read().clone() else {
            return;
        };
        proxy.register_extension_ui(extension, cx)
    }

    fn unregister_extension_ui(&self, extension_id: Arc<str>, cx: &mut App) {
        let Some(proxy) = self.ui_proxy.read().clone() else {
            return;
        };
        proxy.unregister_extension_ui(extension_id, cx)
    }

    fn ui_request(
        &self,
        extension_id: Arc<str>,
        request: UiRequest,
        cx: &mut App,
    ) -> Task<Result<UiResponse>> {
        let Some(proxy) = self.ui_proxy.read().clone() else {
            return Task::ready(Err(anyhow::anyhow!("there is no user interface")));
        };
        proxy.ui_request(extension_id, request, cx)
    }

    fn open_webview(
        &self,
        extension_id: Arc<str>,
        request: WebviewRequest,
        cx: &mut App,
    ) -> Result<u32> {
        let Some(proxy) = self.ui_proxy.read().clone() else {
            anyhow::bail!("web views aren't available");
        };
        proxy.open_webview(extension_id, request, cx)
    }

    fn post_webview_message(
        &self,
        extension_id: Arc<str>,
        webview: u32,
        message: String,
        cx: &mut App,
    ) -> Result<()> {
        let Some(proxy) = self.ui_proxy.read().clone() else {
            anyhow::bail!("web views aren't available");
        };
        proxy.post_webview_message(extension_id, webview, message, cx)
    }

    fn set_webview_title(
        &self,
        extension_id: Arc<str>,
        webview: u32,
        title: String,
        cx: &mut App,
    ) -> Result<()> {
        let Some(proxy) = self.ui_proxy.read().clone() else {
            anyhow::bail!("web views aren't available");
        };
        proxy.set_webview_title(extension_id, webview, title, cx)
    }

    fn close_webview(&self, extension_id: Arc<str>, webview: u32, cx: &mut App) {
        let Some(proxy) = self.ui_proxy.read().clone() else {
            return;
        };
        proxy.close_webview(extension_id, webview, cx)
    }

    fn document_path(&self, extension_id: Arc<str>, webview: u32, cx: &mut App) -> Result<String> {
        let Some(proxy) = self.ui_proxy.read().clone() else {
            anyhow::bail!("custom editors aren't available");
        };
        proxy.document_path(extension_id, webview, cx)
    }

    fn document_text(&self, extension_id: Arc<str>, webview: u32, cx: &mut App) -> Result<String> {
        let Some(proxy) = self.ui_proxy.read().clone() else {
            anyhow::bail!("custom editors aren't available");
        };
        proxy.document_text(extension_id, webview, cx)
    }

    fn edit_document(
        &self,
        extension_id: Arc<str>,
        webview: u32,
        range: Option<Range<usize>>,
        text: String,
        cx: &mut App,
    ) -> Result<()> {
        let Some(proxy) = self.ui_proxy.read().clone() else {
            anyhow::bail!("custom editors aren't available");
        };
        proxy.edit_document(extension_id, webview, range, text, cx)
    }

    fn document_bytes(
        &self,
        extension_id: Arc<str>,
        webview: u32,
        cx: &mut App,
    ) -> Task<Result<Vec<u8>>> {
        let Some(proxy) = self.ui_proxy.read().clone() else {
            return Task::ready(Err(anyhow::anyhow!("custom editors aren't available")));
        };
        proxy.document_bytes(extension_id, webview, cx)
    }
}
