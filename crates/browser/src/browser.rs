//! A web browser workspace item. The engine that loads and draws pages is supplied by another
//! crate through [`set_engine_provider`]; this crate holds what every engine shares: the item,
//! its address bar and navigation buttons, and the two ways an engine can show a page.
//!
//! - A native view (WKWebView, a CEF browser view) placed over the content area. See
//!   [`native_view`].
//! - Frames the engine renders offscreen, which the content area draws as a surface and to
//!   which it forwards input. See [`BrowserEngine::frame`] and [`BrowserEngine::handle_input`].

mod dev_tools;
mod downloads;
mod element_comments;
mod emulation;
mod favorites;
mod find_bar;
mod history;
mod matroska;
#[cfg(target_os = "macos")]
pub mod native_view;
mod page_dialog;
mod page_menu;
mod previewed_file;
mod remote_ports;
mod site_permissions;
mod tabs_picker;
mod transcode;
mod webview;

pub use previewed_file::{MEDIA_SCHEME, respond_to_media_request};
pub use webview::*;

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    future,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

pub use downloads::{Download, DownloadState};
pub use element_comments::{ELEMENT_PICKER, ElementComment};
pub use page_dialog::{ScriptDialog, ScriptDialogKind};
pub use page_menu::{PageEdit, PageMenu};

use anyhow::{Context as _, Result};
use command_palette_hooks::CommandPaletteFilter;
use editor::{Editor, EditorEvent};
use find_bar::FindBar;
use futures::{
    StreamExt as _,
    channel::{mpsc, oneshot},
};
use gpui::{
    Action, Anchor, AnyElement, AnyEntity, App, Bounds, Context, CursorStyle, ElementInputHandler,
    Entity, EntityId, EntityInputHandler, EventEmitter, FocusHandle, Focusable, FontWeight, Global,
    HitboxBehavior, KeyDownEvent, KeyUpEvent, Keystroke, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PathPromptOptions, Pixels, Point, Render, ScrollWheelEvent,
    SharedUri, Subscription, Task, UTF16Selection, WeakEntity, Window, actions, anchored, canvas,
    deferred, img, size,
};
use i18n::t;
use notifications::status_toast::StatusToast;
use page_dialog::OpenDialog;
use previewed_file::PreviewedFile;
use project::DirectoryLister;
use schemars::JsonSchema;
use serde::Deserialize;
use settings::{
    BrowserAutoReload, BrowserColorScheme, BrowserDataStorage, BrowserLinks, RegisterSetting,
    Settings, SettingsStore,
};
use ui::{
    ContextMenu, Headline, HeadlineSize, IconButton, IconName, ListItem, ListItemSpacing,
    PopoverMenu, Tooltip, prelude::*,
};
use util::ResultExt as _;
use workspace::{
    ItemId, Pane, SaveIntent, SplitDirection, Workspace, WorkspaceId,
    item::{
        Item, ItemBufferKind, ItemEvent, SerializableItem, TabContentParams, WindowTransfer,
        file_tab_title,
    },
    searchable::{
        Direction, SearchEvent, SearchOptions, SearchToken, SearchableItem, SearchableItemHandle,
    },
};

use crate::persistence::BrowserDb;

actions!(
    browser,
    [
        /// Opens a new browser tab.
        Open,
        /// Goes back to the previous page.
        GoBack,
        /// Goes forward to the next page.
        GoForward,
        /// Reloads the page.
        Reload,
        /// Reloads the page and everything it uses, bypassing the cache.
        HardReload,
        /// Opens the page in the system's default browser.
        OpenInDefaultBrowser,
        /// Turns reloading the page when files change on or off for this tab.
        ToggleAutoReload,
        /// Moves focus to the address bar.
        FocusAddressBar,
        /// Finds text in the page.
        Find,
        /// Goes to the next match in the page.
        FindNext,
        /// Goes to the previous match in the page.
        FindPrevious,
        /// Makes the page larger.
        ZoomIn,
        /// Makes the page smaller.
        ZoomOut,
        /// Shows the page at its normal size.
        ResetZoom,
        /// Opens or closes the developer tools for the page.
        ToggleDevTools,
        /// Attaches a screenshot of the page to the chat.
        AddScreenshotToChat,
        /// Lets you drag a rectangle over the page, and attaches a screenshot of it to the chat.
        AddAreaScreenshotToChat,
        /// Turns on or off the mode where clicking an element of the page, or pressing Enter on
        /// the focused one, adds a comment on it, marked by a numbered pin.
        CommentOnElements,
        /// Adds the comments on the page's elements to the chat, and clears them.
        AddCommentsToChat,
        /// Lets you pick an element of the page, and adds its markup to the chat.
        AddElementToChat,
        /// Adds the console messages an agent's page has logged to the chat.
        AddConsoleLogsToChat,
        /// Lists the pages browser tabs visited. Enter opens one in the active tab, and
        /// Cmd-Enter in a new tab.
        ShowHistory,
        /// Forgets every page browser tabs visited.
        ClearHistory,
        /// Lists the pages in `browser.favorites`. Enter opens one in the active tab, and
        /// Cmd-Enter in a new tab.
        ShowFavorites,
        /// Adds the page to the favorites, or removes it when it's one.
        ToggleFavorite,
        /// Shows the page as a phone or tablet would: at its viewport size and with its
        /// browser's user agent.
        EmulateDevice,
        /// Removes the cookies, caches and site data of this tab's storage, which the tabs
        /// that share it lose too, and reloads the page.
        ClearBrowsingData,
        /// Lists the sites you allowed or blocked from using the camera or microphone, and
        /// the untrusted certificates you accepted, to forget them.
        ManageSitePermissions,
        /// Opens a new tab beside this one at the same address, with the same storage, zoom
        /// and emulated device. An agent's tab is duplicated as a tab of your own.
        DuplicateTab,
        /// Closes the browser tabs in this pane. Agents' tabs stay open, since closing them
        /// would cut off the agent using them.
        CloseAllTabsInPane,
        /// Closes the browser tabs in every pane. Agents' tabs stay open, since closing them
        /// would cut off the agent using them.
        CloseAllTabs,
        /// Lists the open browser tabs, to switch to one. Enter shows it, and Cmd-Enter closes
        /// it.
        ShowTabs,
    ]
);

/// Marks that something handles the actions that add a page to a chat, so that the page menu
/// offers them.
struct ChatActions;

impl Global for ChatActions {}

/// Offers the actions that add a page to a chat, which the caller handles.
pub fn enable_chat_actions(cx: &mut App) {
    cx.set_global(ChatActions);
}

/// The zoom levels the zoom actions step through, as Chrome's.
const ZOOM_LEVELS: [f32; 17] = [
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1., 1.1, 1.25, 1.5, 1.75, 2., 2.5, 3., 4., 5.,
];

fn zoom_percent(zoom: f32) -> u32 {
    (zoom * 100.).round() as u32
}

fn next_zoom_level(zoom: f32, larger: bool) -> f32 {
    if larger {
        ZOOM_LEVELS
            .iter()
            .copied()
            .find(|level| *level > zoom + 0.001)
            .unwrap_or(zoom)
    } else {
        ZOOM_LEVELS
            .iter()
            .rev()
            .copied()
            .find(|level| *level < zoom - 0.001)
            .unwrap_or(zoom)
    }
}

/// Opens a URL in a new browser tab.
#[derive(Clone, Debug, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = browser)]
#[serde(deny_unknown_fields)]
pub struct OpenUrl {
    pub url: String,
}

/// What an engine reports about its page.
#[derive(Clone, Debug, PartialEq)]
pub enum BrowserEvent {
    TitleChanged(String),
    UrlChanged(String),
    /// Load progress from 0 to 1.
    LoadProgress(f32),
    LoadingChanged(bool),
    NavigationChanged {
        can_go_back: bool,
        can_go_forward: bool,
    },
    /// A frames-mode engine has a new frame to draw.
    FrameReady,
    /// The engine or its content process stopped.
    Crashed(String),
    /// A page could not be loaded: the server was unreachable, the address did not resolve, the
    /// connection dropped. Not sent for loads the user or the page stopped.
    LoadFailed {
        url: String,
        description: String,
    },
    /// The page took keyboard focus, as a native view does when clicked.
    PageFocused,
    /// The mouse pointer the page of a frames-mode engine asks for.
    CursorChanged(CursorStyle),
    /// The tooltip of what is under the mouse in a frames-mode engine, or nothing.
    TooltipChanged(String),
    /// The page asks something, and waits for [`BrowserEngine::answer_dialog`].
    DialogRequested(ScriptDialog),
    /// The page no longer waits for an answer.
    DialogClosed,
    /// The user opened the menu of a page in a frames-mode engine.
    MenuRequested(PageMenu),
    /// The page or the user opens a link in a tab of its own.
    TabRequested {
        url: String,
        in_background: bool,
    },
    /// What [`BrowserEngine::find`] found so far. The selected match is counted from 1.
    MatchesFound {
        selected: usize,
        count: usize,
    },
    /// The size pages of this site are shown at, in percent.
    ZoomChanged(u32),
    /// Where the page shows the text an input method composes, relative to the content area.
    CompositionMoved(Bounds<Pixels>),
    /// The engine has nothing to show anymore, like developer tools whose page was closed.
    Closed,
    /// A download started or got further.
    DownloadChanged(Download),
    /// The page waits for files, through [`BrowserEngine::choose_files`].
    FilesRequested(FileRequest),
    /// The page called `window.close()`.
    CloseRequested,
    /// The page started downloading a file to `path`.
    DownloadStarted {
        path: PathBuf,
    },
    /// A download ended, with an error if it failed.
    DownloadFinished {
        path: PathBuf,
        error: Option<String>,
    },
    /// A web view's page sent its owner a message through `acquireCheetahApi().postMessage`.
    WebviewMessage(serde_json::Value),
    /// A web view's page saved its state through `acquireCheetahApi().setState`.
    WebviewStateChanged(serde_json::Value),
}

/// Where a download is saved: the Downloads folder, under the name the server suggested, made
/// unique so that nothing is overwritten.
pub fn download_path(suggested_name: &str) -> PathBuf {
    let directory = dirs::download_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
        .unwrap_or_else(std::env::temp_dir);
    unique_path_in(&directory, suggested_name)
}

fn unique_path_in(directory: &Path, suggested_name: &str) -> PathBuf {
    // The name comes from the server, so keep only its last path component.
    let name = Path::new(suggested_name)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.starts_with('.'))
        .unwrap_or("download");
    let path = directory.join(name);
    if !path.exists() {
        return path;
    }
    let stem = Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name);
    let extension = Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str());
    (1..)
        .map(|number| {
            let name = match extension {
                Some(extension) => format!("{stem} ({number}).{extension}"),
                None => format!("{stem} ({number})"),
            };
            directory.join(name)
        })
        .find(|path| !path.exists())
        .unwrap_or(path)
}

#[derive(Clone, Debug, PartialEq)]
pub enum FileRequest {
    Open { multiple: bool },
    OpenFolder,
    Save { suggested_name: Option<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoomChange {
    In,
    Out,
    Reset,
}

/// What an engine needs the app to act on or answer, in the order the page asked.
pub enum BrowserRequest {
    /// The page opened a page of its own, through a `target="_blank"` link or `window.open`.
    /// The engine has already created it, because engines hand the new page to its opener at
    /// once, so the opener can script it.
    NewPage { page: EnginePage, background: bool },
    /// The user opened a link in a new tab, with Cmd+click or a middle click.
    OpenInNewTab { url: String, background: bool },
    /// `alert()`. The page waits until it is answered, and a dropped sender answers it.
    Alert {
        origin: String,
        message: String,
        done: oneshot::Sender<()>,
    },
    /// `confirm()`. A dropped sender answers "Cancel".
    Confirm {
        origin: String,
        message: String,
        done: oneshot::Sender<bool>,
    },
    /// `prompt()`. A dropped sender answers "Cancel".
    Prompt {
        origin: String,
        message: String,
        default_text: String,
        done: oneshot::Sender<Option<String>>,
    },
    /// The server asked for a user name and password (HTTP Basic or Digest). `None`, or a
    /// dropped sender, goes on without them, which shows the server's refusal.
    Credentials {
        host: String,
        realm: Option<String>,
        /// Whether a user name and password given for this page were just refused.
        retry: bool,
        done: oneshot::Sender<Option<(String, String)>>,
    },
    /// The server's certificate isn't trusted. `true` loads the page anyway; `false`, or a
    /// dropped sender, stops loading it.
    UntrustedCertificate {
        host: String,
        /// The certificate's SHA-256 fingerprint, in hex, by which an answer is remembered.
        fingerprint: String,
        reason: String,
        done: oneshot::Sender<bool>,
    },
    /// The page asked to use a device. `false`, or a dropped sender, refuses.
    Permission {
        origin: String,
        kind: PermissionKind,
        done: oneshot::Sender<bool>,
    },
    /// The user clicked a file input. `None`, or a dropped sender, chooses nothing.
    ChooseFiles {
        multiple: bool,
        directories: bool,
        done: oneshot::Sender<Option<Vec<PathBuf>>>,
    },
}

/// What a page can ask permission to use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PermissionKind {
    Camera,
    Microphone,
    CameraAndMicrophone,
    Clipboard,
}

/// A page an engine created, with the streams of what it reports.
pub struct EnginePage {
    pub engine: Box<dyn BrowserEngine>,
    pub streams: EngineStreams,
}

/// Where an engine sends what it reports about its page.
#[derive(Clone)]
pub struct EngineChannels {
    pub events: mpsc::UnboundedSender<BrowserEvent>,
    pub requests: mpsc::UnboundedSender<BrowserRequest>,
}

/// The item's end of [`EngineChannels`].
pub struct EngineStreams {
    events: mpsc::UnboundedReceiver<BrowserEvent>,
    requests: mpsc::UnboundedReceiver<BrowserRequest>,
}

pub fn engine_channels() -> (EngineChannels, EngineStreams) {
    let (events, event_stream) = mpsc::unbounded();
    let (requests, request_stream) = mpsc::unbounded();
    (
        EngineChannels { events, requests },
        EngineStreams {
            events: event_stream,
            requests: request_stream,
        },
    )
}

/// Input for frames-mode engines. Positions are in logical pixels from the top left of the
/// content area.
#[derive(Clone, Debug, PartialEq)]
pub enum BrowserInput {
    MouseMove {
        position: Point<Pixels>,
    },
    MouseDown {
        position: Point<Pixels>,
        button: MouseButton,
        click_count: usize,
    },
    MouseUp {
        position: Point<Pixels>,
        button: MouseButton,
    },
    Scroll {
        position: Point<Pixels>,
        delta: Point<Pixels>,
    },
    KeyDown {
        keystroke: Keystroke,
    },
    KeyUp {
        keystroke: Keystroke,
    },
}

/// One page, driven by an engine.
pub trait BrowserEngine {
    /// Whether the engine can still show pages. The item replaces one that can't when the user
    /// reloads the page or opens another.
    fn is_running(&self) -> bool {
        true
    }
    fn navigate(&mut self, url: &str);
    fn go_back(&mut self);
    fn go_forward(&mut self);
    fn reload(&mut self);
    fn stop(&mut self);
    /// The content area, in window coordinates, after every layout that changed it.
    fn set_bounds(&mut self, bounds: Bounds<Pixels>, window: &mut Window);
    /// Whether the content area is on screen: a native view must hide when its tab is not shown.
    fn set_visible(&mut self, visible: bool);
    /// Whether the engine shows a native view below the window's GPUI view, through a hole the
    /// item paints over the content area. GPUI content painted later, such as menus and modals,
    /// is then drawn over the page.
    fn shows_native_view(&self) -> bool {
        false
    }
    fn focus(&mut self, window: &mut Window);
    /// GPUI focus left the page, for a modal, a menu or the address bar. A native view hands the
    /// keyboard back to GPUI's view, or keys meant for GPUI would still reach the page.
    fn blur(&mut self) {}
    /// Answers the page's last [`BrowserEvent::DialogRequested`]. `text` is what was typed when
    /// a [`ScriptDialogKind::Prompt`] is accepted.
    fn answer_dialog(&mut self, _accept: bool, _text: Option<String>) {}
    /// Answers the page's last [`BrowserEvent::FilesRequested`]. No paths means that the user
    /// chose nothing.
    fn choose_files(&mut self, _paths: Vec<PathBuf>) {}
    fn cancel_download(&mut self, _id: u32) {}
    fn download(&mut self, _url: &str) {}
    /// Shows text that an input method is still composing, instead of what it had before. The
    /// range within it is selected, in UTF-16.
    fn compose_text(&mut self, _text: &str, _selection: Range<usize>) {}
    /// Types text that an input method finished, instead of what it composed.
    fn commit_text(&mut self, _text: &str) {}
    /// Keeps the text as it was composed so far.
    fn finish_composing(&mut self) {}
    fn can_open_dev_tools(&self) -> bool {
        false
    }
    /// Developer tools for this page, in an engine of their own. They select what is at a
    /// position in the content area.
    fn open_dev_tools(
        &mut self,
        _inspect_at: Option<Point<Pixels>>,
        _channels: EngineChannels,
    ) -> Option<Box<dyn BrowserEngine>> {
        None
    }
    /// Selects what is at a position in the developer tools that are open.
    fn inspect(&mut self, _position: Point<Pixels>) {}
    /// Whether the engine has developer tools in a window of its own, as WebKit's Web
    /// Inspector, instead of an engine for a tab.
    fn has_inspector_window(&self) -> bool {
        false
    }
    /// Shows or closes the engine's inspector window.
    fn toggle_inspector_window(&mut self) {}
    /// Shows the engine's inspector window, picking the element the user clicks next.
    fn inspect_in_window(&mut self) {}
    fn can_zoom(&self) -> bool {
        false
    }
    fn zoom(&mut self, _change: ZoomChange) {}
    fn can_find(&self) -> bool {
        false
    }
    /// Selects a match in the page, the first or the one next to the selected match, and reports
    /// it with [`BrowserEvent::MatchesFound`].
    fn find(&mut self, _text: &str, _from_match: bool, _forward: bool) {}
    fn stop_finding(&mut self) {}
    /// Acts on the page's selection or focused field.
    fn edit(&mut self, _edit: PageEdit) {}
    fn replace_misspelling(&mut self, _replacement: &str) {}
    fn add_to_dictionary(&mut self, _word: &str) {}
    /// The latest frame of a frames-mode engine.
    #[cfg(target_os = "macos")]
    fn frame(&mut self) -> Option<core_video::pixel_buffer::CVPixelBuffer> {
        None
    }
    /// The latest frame of a frames-mode engine.
    #[cfg(not(target_os = "macos"))]
    fn frame(&mut self) -> Option<gpui::SurfaceFrame> {
        None
    }
    fn handle_input(&mut self, _input: BrowserInput) {}
    /// Reloads the page without using cached copies of what it loads.
    fn reload_from_origin(&mut self) {
        self.reload();
    }
    /// Scales the page's content, 1 being its own size.
    fn set_zoom(&mut self, _zoom: f32) {}
    /// Sends `user_agent` instead of the engine's own from the next request on; `None` goes
    /// back to the engine's own.
    fn set_user_agent(&mut self, _user_agent: Option<&str>) {}
    /// Whether [`Self::set_zoom`] and [`Self::set_user_agent`] work, which showing a page as a
    /// phone or tablet would needs.
    fn can_emulate_devices(&self) -> bool {
        false
    }
    /// Whether pages that have light and dark styles show their dark one; `None` follows the
    /// system.
    fn set_dark_mode(&mut self, _dark: Option<bool>) {}
    /// Runs `script` in the page's own world at the start of every later page of the main
    /// frame, before the page's scripts.
    fn add_startup_script(&mut self, _script: &str) {}
    /// Removes the cookies, caches and site data of the store the page keeps its data in, which
    /// other pages may share.
    fn clear_storage(&mut self) -> oneshot::Receiver<Result<()>> {
        let (done, result) = oneshot::channel();
        done.send(Err(anyhow::anyhow!(
            "this browser engine can't clear its storage"
        )))
        .ok();
        result
    }
    /// The visible part of the page, or the part of it within `area` (in the page's CSS pixels,
    /// from the top left of the viewport), as PNG.
    fn snapshot(&mut self, _area: Option<Bounds<f32>>) -> SnapshotResult {
        let (done, result) = oneshot::channel();
        done.send(Err(anyhow::anyhow!(
            "this browser engine can't take screenshots"
        )))
        .ok();
        result
    }
    /// Runs `script` in the page's main frame as the body of an async function, and answers
    /// with what it returns, as JSON.
    fn evaluate(&mut self, _script: &str, _world: ScriptWorld) -> ScriptResult {
        let (done, result) = oneshot::channel();
        done.send(Err(anyhow::anyhow!(
            "this browser engine can't run scripts"
        )))
        .ok();
        result
    }
}

/// Where a script runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptWorld {
    /// Among the page's own scripts, sharing their globals.
    Page,
    /// In a world of Cheetah's own, which shares the page's DOM but not its globals, so the page
    /// can neither see the script nor change what it relies on.
    Isolated,
}

/// What a script returned, once it finishes.
pub type ScriptResult = oneshot::Receiver<Result<serde_json::Value>>;

/// A screenshot as PNG, once the engine has taken it.
pub type SnapshotResult = oneshot::Receiver<Result<Vec<u8>>>;

const FIND_IN_PAGE_SCRIPT: &str = include_str!("find_in_page.js");

/// Finds the page's icon: of those it lists, the one closest to the 32 pixels a tab draws on a
/// Retina display, preferring vector icons; or the site's /favicon.ico.
const FAVICON_SCRIPT: &str = r#"
const size = (link) => {
  if (link.type === "image/svg+xml" || /\.svg(\?|$)/i.test(link.href)) return 32;
  if (link.sizes && link.sizes.value.toLowerCase() === "any") return 32;
  const match = link.sizes && link.sizes.value.match(/(\d+)x\d+/i);
  return match ? Number(match[1]) : 16;
};
const distance = (link) => {
  const pixels = size(link);
  return pixels >= 32 ? pixels - 32 : 1000 + 32 - pixels;
};
const icons = [...document.querySelectorAll('link[rel~="icon" i][href]')]
  .filter((link) => /^https?:/.test(link.href))
  .sort((a, b) => distance(a) - distance(b));
if (icons.length > 0) return icons[0].href;
return /^https?:$/.test(location.protocol) ? new URL("/favicon.ico", location.href).href : null;
"#;

/// Creates engines. Registered once by the crate that brings the engine.
pub trait BrowserEngineProvider {
    fn name(&self) -> &'static str;
    fn create(
        &self,
        channels: EngineChannels,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>>;
    /// An engine for a web view: it serves `options.root` from `cheetah-webview://<owner>/`
    /// with `options.content_security_policy()`, runs `bootstrap`'s script at the start of
    /// every page and sends what the page posts as `BrowserEvent::Webview*`, keeps the owner's
    /// storage apart, and opens links that leave the web view as `BrowserRequest::OpenInNewTab`.
    fn create_webview(
        &self,
        _channels: EngineChannels,
        _options: &WebviewOptions,
        _bootstrap: &WebviewBootstrap,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        anyhow::bail!("The {} engine can't show web views.", self.name())
    }
    /// An engine whose cookies and storage are kept in memory, apart from other tabs, and
    /// shared only with engines of the same `partition`. Agents' tabs use these, so that agents
    /// never act with the user's logins.
    fn create_private(
        &self,
        _channels: EngineChannels,
        _partition: &str,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        anyhow::bail!("The {} engine can't open private pages.", self.name())
    }
    /// An engine that keeps its cookies, caches and site data in `storage`.
    fn create_with_storage(
        &self,
        channels: EngineChannels,
        storage: &PageStorage,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        match storage {
            PageStorage::Shared => self.create(channels, window, cx),
            PageStorage::Ephemeral(partition) => {
                self.create_private(channels, partition, window, cx)
            }
            PageStorage::Named(_) => anyhow::bail!(
                "The {} engine can't keep storage apart for each workspace.",
                self.name()
            ),
            PageStorage::Debugging => {
                anyhow::bail!("The {} engine has no debugging protocol.", self.name())
            }
        }
    }
    /// The port of the DevTools protocol that pages in [`PageStorage::Debugging`] listen on.
    fn debugging_port(&self) -> Result<u16> {
        anyhow::bail!(
            "The {} engine has no debugging protocol. Use \"type\": \"pwa-chrome\" to debug \
             the page in Chrome.",
            self.name()
        )
    }
    /// Whether the engine shows PDF files and plays media from `file://` URLs.
    fn shows_files(&self) -> bool {
        false
    }
    /// Whether the engine serves [`MEDIA_SCHEME`] with [`respond_to_media_request`], so that
    /// Matroska and WebM files, and formats it can't play, are played through Media Source
    /// Extensions.
    fn streams_media(&self) -> bool {
        false
    }
    /// Whether a `file://` page may read only the files in its own folder, so that a file it
    /// plays must be copied beside it.
    fn reads_only_the_page_folder(&self) -> bool {
        false
    }
    /// Whether `clear_storage` is used in place of [`BrowserEngine::clear_storage`].
    fn stops_to_clear_storage(&self) -> bool {
        false
    }
    /// Removes the cookies, caches and site data of all tabs. There is no engine until it is done.
    fn clear_storage(&self, _cx: &mut App) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }
}

/// How many times storage is being cleared right now, without any engine.
#[derive(Default)]
struct StorageClearing(usize);

impl Global for StorageClearing {}

impl StorageClearing {
    fn is_running(cx: &App) -> bool {
        cx.try_global::<Self>()
            .is_some_and(|clearing| clearing.0 > 0)
    }
}

fn clear_storage_without_engines(
    provider: Rc<dyn BrowserEngineProvider>,
    cx: &mut App,
) -> Task<Result<()>> {
    cx.default_global::<StorageClearing>().0 += 1;
    // By the time this runs, the tabs have given up their engines.
    cx.spawn(async move |cx| {
        let cleared = cx.update(|cx| provider.clear_storage(cx));
        let result = cleared.await;
        cx.update(|cx| cx.default_global::<StorageClearing>().0 -= 1);
        result
    })
}

/// Where a tab keeps its cookies, caches and site data.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PageStorage {
    /// The store all tabs share by default, kept between runs.
    Shared,
    /// A store kept between runs, apart from other names' stores.
    Named(String),
    /// A store kept in memory until Cheetah quits, shared by pages of the same partition.
    Ephemeral(String),
    /// A store kept between runs for pages being debugged, whose engine listens for a
    /// debugger. It is apart from the others so that nothing else can be reached that way.
    Debugging,
}

/// A port of this machine that nothing listens on yet, for an engine's debugger.
pub fn free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

impl PageStorage {
    /// Where a new tab in a workspace keeps its data, as `browser.data_storage` says. Takes
    /// the workspace's parts rather than the workspace, which is being updated when tabs open.
    pub fn for_workspace(database_id: Option<WorkspaceId>, workspace: EntityId, cx: &App) -> Self {
        match BrowserSettings::get_global(cx).data_storage {
            BrowserDataStorage::Global => PageStorage::Shared,
            BrowserDataStorage::Ephemeral => PageStorage::Ephemeral("ephemeral".into()),
            BrowserDataStorage::Workspace => match database_id {
                Some(id) => PageStorage::Named(format!("workspace:{}", i64::from(id))),
                // A workspace that isn't saved keeps its pages' data until Cheetah quits.
                None => PageStorage::Ephemeral(format!("workspace:{workspace}")),
            },
        }
    }
}

#[derive(Clone, Debug, RegisterSetting)]
pub struct BrowserSettings {
    pub enabled: bool,
    pub open_links: BrowserLinks,
    pub default_zoom: f32,
    pub color_scheme: BrowserColorScheme,
    pub search_url: String,
    pub auto_reload: BrowserAutoReload,
    pub data_storage: BrowserDataStorage,
    pub max_history_entries: u32,
    pub favorites: Vec<settings::BrowserFavorite>,
    pub new_tab_placement: settings::BrowserNewTabPlacement,
    pub show_in_title_bar: settings::BrowserShowInTitleBar,
    pub software_webgl: bool,
}

const DEFAULT_SEARCH_URL: &str = "https://duckduckgo.com/?q={query}";

impl Settings for BrowserSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let browser = content.browser.clone().unwrap_or_default();
        Self {
            enabled: browser.enabled.unwrap_or_default(),
            open_links: browser.open_links.unwrap_or_default(),
            default_zoom: browser.default_zoom.unwrap_or(1.).clamp(0.25, 5.),
            color_scheme: browser.color_scheme.unwrap_or_default(),
            search_url: browser
                .search_url
                .filter(|url| url.contains("{query}"))
                .unwrap_or_else(|| DEFAULT_SEARCH_URL.to_string()),
            auto_reload: browser.auto_reload.unwrap_or_default(),
            data_storage: browser.data_storage.unwrap_or_default(),
            max_history_entries: browser.max_history_entries.unwrap_or(10_000),
            favorites: browser.favorites.unwrap_or_default(),
            new_tab_placement: browser.new_tab_placement.unwrap_or_default(),
            show_in_title_bar: browser.show_in_title_bar.unwrap_or_default(),
            software_webgl: browser.software_webgl.unwrap_or_default(),
        }
    }
}

struct WebviewMode {
    options: WebviewOptions,
    /// What renders the page, kept for as long as the view.
    owner: Option<AnyEntity>,
    /// Whether the page was closed while hidden, to be opened again when shown.
    released: bool,
    release_task: Task<()>,
    title: SharedString,
    icon: IconName,
    state: Option<serde_json::Value>,
    /// The theme last sent to the page.
    theme: serde_json::Value,
    /// Whether the page has loaded, and so has its listeners for messages.
    page_loaded: bool,
    /// Messages for the page sent before it loaded, which it would miss.
    pending_messages: Vec<serde_json::Value>,
}

/// How long file changes have to stop for before an automatic reload.
const AUTO_RELOAD_DELAY: Duration = Duration::from_millis(300);

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReloadTrigger {
    /// A change in the folder of a page opened from a file.
    Folder(PathBuf),
    /// A change in the project, for a page served from this computer.
    ProjectFiles,
}

/// Kept for as long as the page should reload.
enum AutoReloadWatch {
    Folder { _watch: Task<()> },
    Project { _subscription: Subscription },
}

fn same_origin(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => a.origin() == b.origin(),
        _ => false,
    }
}

/// Whether pages should show their dark style, by the `color_scheme` setting; `None` follows
/// the system.
fn dark_mode(cx: &App) -> Option<bool> {
    match BrowserSettings::get_global(cx).color_scheme {
        BrowserColorScheme::Theme => Some(!cx.theme().appearance().is_light()),
        BrowserColorScheme::System => None,
        BrowserColorScheme::Light => Some(false),
        BrowserColorScheme::Dark => Some(true),
    }
}

/// Whether the browser is turned on in settings and a browser engine is built in.
pub fn is_enabled(cx: &App) -> bool {
    BrowserSettings::get_global(cx).enabled && cx.has_global::<GlobalEngineProvider>()
}

struct GlobalEngineProvider(Rc<dyn BrowserEngineProvider>);

impl Global for GlobalEngineProvider {}

pub fn set_engine_provider(provider: impl BrowserEngineProvider + 'static, cx: &mut App) {
    cx.set_global(GlobalEngineProvider(Rc::new(provider)));
}

pub fn engine_name(cx: &App) -> Option<&'static str> {
    cx.try_global::<GlobalEngineProvider>()
        .map(|provider| provider.0.name())
}

/// Shows a page beside the active tab without focusing it, unless a tab shows it already.
/// `shown_url` is where `url` leads.
pub fn open_beside(
    workspace: &mut Workspace,
    url: String,
    shown_url: &str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let existing = workspace
        .items_of_type::<BrowserView>(cx)
        .find(|view| view.read(cx).url == shown_url);
    if let Some(view) = existing {
        workspace.activate_item(&view, false, false, window, cx);
        return;
    }
    let focused = window.focused(cx);
    let weak_workspace = cx.weak_entity();
    let storage = PageStorage::for_workspace(workspace.database_id(), cx.entity_id(), cx);
    let view = cx.new(|cx| BrowserView::new(Some(url), storage, weak_workspace, window, cx));
    let pane = workspace.adjacent_pane(window, cx);
    pane.update(cx, |pane, cx| {
        pane.add_item(Box::new(view), false, false, None, window, cx)
    });
    if let Some(focused) = focused {
        window.focus(&focused, cx);
    }
}

pub fn init(cx: &mut App) {
    workspace::set_link_opener(open_link, cx);
    workspace::set_page_opener(open_page, cx);
    workspace::set_debug_page_opener(open_debug_page, cx);
    workspace::register_serializable_item::<BrowserView>(cx);
    workspace::register_project_item::<BrowserView>(cx);
    site_permissions::init(cx);
    update_command_palette(cx);
    cx.observe_global::<SettingsStore>(update_command_palette)
        .detach();

    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace
            .register_action(|workspace, _: &Open, window, cx| {
                if is_enabled(cx) {
                    open(workspace, None, window, cx);
                }
            })
            .register_action(|workspace, _: &ShowHistory, window, cx| {
                history::toggle_modal(workspace, window, cx);
            })
            .register_action(|_, _: &ClearHistory, _, cx| history::clear(cx))
            .register_action(|workspace, _: &ShowFavorites, window, cx| {
                favorites::toggle_modal(workspace, window, cx);
            })
            .register_action(|workspace, _: &ManageSitePermissions, window, cx| {
                site_permissions::toggle_modal(workspace, window, cx);
            })
            .register_action(|workspace, _: &ShowTabs, window, cx| {
                tabs_picker::toggle_modal(workspace, window, cx);
            })
            .register_action(|workspace, _: &CloseAllTabs, window, cx| {
                for pane in workspace.panes().to_vec() {
                    close_browsing_tabs(&pane, window, cx);
                }
            })
            .register_action(|workspace, action: &OpenUrl, window, cx| {
                if is_enabled(cx) {
                    open(workspace, Some(action.url.clone()), window, cx);
                } else {
                    let search_url = &BrowserSettings::get_global(cx).search_url;
                    cx.open_url(&url_from_input(&action.url, search_url));
                }
            });
    })
    .detach();
}

/// Whether the workspace has a tab the browser tab picker lists.
fn has_open_tabs(workspace: &Workspace, cx: &App) -> bool {
    workspace.items_of_type::<BrowserView>(cx).any(|view| {
        let view = view.read(cx);
        !view.is_dev_tools && (view.is_browsing_tab() || view.agent.is_some())
    })
}

/// Whether the title bar shows the button for browser tabs, as `browser.show_in_title_bar`
/// says.
pub fn shows_title_bar_button(workspace: &Workspace, cx: &App) -> bool {
    is_enabled(cx)
        && match BrowserSettings::get_global(cx).show_in_title_bar {
            settings::BrowserShowInTitleBar::Always(shown) => shown,
            settings::BrowserShowInTitleBar::WhenOpen(_) => has_open_tabs(workspace, cx),
        }
}

/// What the title bar's browser button does: opens a tab when none is open, as VS Code's
/// does, and otherwise lists them.
pub fn open_or_list_tabs(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if !is_enabled(cx) {
        return;
    }
    if has_open_tabs(workspace, cx) {
        tabs_picker::toggle_modal(workspace, window, cx);
    } else {
        open(workspace, None, window, cx);
    }
}

fn update_command_palette(cx: &mut App) {
    let enabled = is_enabled(cx);
    CommandPaletteFilter::update_global(cx, |filter, _| {
        if enabled {
            filter.show_namespace("browser");
        } else {
            filter.hide_namespace("browser");
        }
    });
}

fn open(
    workspace: &mut Workspace,
    url: Option<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let has_url = url.is_some();
    let weak_workspace = cx.weak_entity();
    let storage = PageStorage::for_workspace(workspace.database_id(), cx.entity_id(), cx);
    let view = cx.new(|cx| BrowserView::new(url, storage, weak_workspace, window, cx));
    match BrowserSettings::get_global(cx).new_tab_placement {
        settings::BrowserNewTabPlacement::ActivePane => {
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
        }
        settings::BrowserNewTabPlacement::SidePane => {
            let pane = side_pane(workspace, window, cx);
            workspace.add_item(pane, Box::new(view.clone()), None, true, true, window, cx);
        }
    }
    if !has_url {
        view.update(cx, |view, cx| {
            view.focus_address_bar(&FocusAddressBar, window, cx)
        });
    }
}

/// The pane beside the active one that browser tabs open in with `side_pane` placement, which
/// each workspace keeps while the pane is open.
#[derive(Default)]
struct SidePanes(HashMap<EntityId, WeakEntity<Pane>>);

impl Global for SidePanes {}

fn side_pane(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<Pane> {
    let workspace_id = cx.entity_id();
    let existing = cx
        .try_global::<SidePanes>()
        .and_then(|side_panes| side_panes.0.get(&workspace_id))
        .and_then(|pane| pane.upgrade())
        .filter(|pane| workspace.panes().contains(pane));
    if let Some(pane) = existing {
        return pane;
    }
    let pane = workspace.split_pane(
        workspace.active_pane().clone(),
        SplitDirection::Right,
        window,
        cx,
    );
    let side_panes = &mut cx.default_global::<SidePanes>().0;
    side_panes.retain(|_, pane| pane.upgrade().is_some());
    side_panes.insert(workspace_id, pane.downgrade());
    pane
}

/// Closes the tabs in `pane` that browse the web: not agents' tabs, web views or developer
/// tools.
fn close_browsing_tabs(pane: &Entity<Pane>, window: &mut Window, cx: &mut App) {
    let ids = pane
        .read(cx)
        .items_of_type::<BrowserView>()
        .filter(|view| {
            let view = view.read(cx);
            view.is_browsing_tab() && !view.is_dev_tools
        })
        .map(|view| view.entity_id())
        .collect::<HashSet<_>>();
    if ids.is_empty() {
        return;
    }
    pane.update(cx, |pane, cx| {
        pane.close_items(window, cx, SaveIntent::Close, &|id| ids.contains(&id))
            .detach_and_log_err(cx);
    });
}

fn open_link(url: &str, window: &mut Window, cx: &mut App) -> bool {
    opens_here(url, cx) && open_in_tab(url, window, cx)
}

fn open_page(url: &str, window: &mut Window, cx: &mut App) -> bool {
    is_enabled(cx) && is_web_page(url) && open_in_tab(url, window, cx)
}

fn open_debug_page(url: &str, window: &mut Window, cx: &mut App) -> Result<u16> {
    anyhow::ensure!(
        is_enabled(cx),
        "turn on `browser.enabled` to debug pages in Cheetah"
    );
    let port = cx
        .try_global::<GlobalEngineProvider>()
        .context("this build has no browser engine")?
        .0
        .debugging_port()?;
    let workspace =
        Workspace::for_window(window, cx).context("there is no workspace in this window")?;
    let url = url.to_string();
    window.defer(cx, move |window, cx| {
        workspace.update(cx, |workspace, cx| {
            let view = cx.new(|cx| {
                BrowserView::new(
                    Some(url),
                    PageStorage::Debugging,
                    workspace.weak_handle(),
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(Box::new(view), None, false, window, cx);
        });
    });
    Ok(port)
}

fn open_in_tab(url: &str, window: &mut Window, cx: &mut App) -> bool {
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return false;
    };
    let url = url.to_string();
    // The link may have been followed while the workspace is being updated.
    window.defer(cx, move |window, cx| {
        workspace.update(cx, |workspace, cx| {
            open_or_activate(workspace, &url, window, cx)
        });
    });
    true
}

fn is_web_page(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

fn is_local_page(url: &str) -> bool {
    is_web_page(url)
        && url::Url::parse(url).is_ok_and(|url| match url.host() {
            Some(url::Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
            // Servers often print the address they listen on, which stands for every one.
            Some(url::Host::Ipv4(address)) => address.is_loopback() || address.is_unspecified(),
            Some(url::Host::Ipv6(address)) => address.is_loopback() || address.is_unspecified(),
            None => false,
        })
}

/// Whether a link opens in a browser tab rather than in the system's browser.
fn opens_here(url: &str, cx: &App) -> bool {
    is_enabled(cx)
        && match BrowserSettings::get_global(cx).open_links {
            BrowserLinks::Never => false,
            BrowserLinks::Local => is_local_page(url),
            BrowserLinks::Always => is_web_page(url),
        }
}

/// Whether a page at `url` would be on the remote machine in a remote project.
fn opens_through_forward(url: &url::Url) -> bool {
    is_local_page(url.as_str())
}

/// Shows the tab already showing `url` in the workspace, so that opening a link again doesn't
/// add another tab, or else opens one.
fn open_or_activate(
    workspace: &mut Workspace,
    url: &str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let existing = workspace
        .items_of_type::<BrowserView>(cx)
        .find(|view| same_url(&view.read(cx).url, url));
    let activated =
        existing.is_some_and(|view| workspace.activate_item(&view, true, true, window, cx));
    if !activated {
        open(workspace, Some(url.to_string()), window, cx);
    }
}

fn same_url(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Opens a page that `opener` asked for in a tab next to it.
fn open_requested_page(
    workspace: &mut Workspace,
    opener: &Entity<BrowserView>,
    request: BrowserRequest,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let weak_workspace = cx.weak_entity();
    // An agent's tab opens its pages as the agent's too, in the same storage. A popup shares
    // its opener's configuration, and so its startup scripts, already.
    let agent = opener.read(cx).agent.clone();
    let storage = opener.read(cx).storage.clone();
    let startup_scripts = opener.read(cx).startup_scripts.clone();
    let (view, background) = match request {
        BrowserRequest::NewPage { page, background } => (
            cx.new(|cx| {
                let mut view = BrowserView::for_page(page, weak_workspace, window, cx);
                view.agent = agent;
                view.storage = storage;
                view
            }),
            background,
        ),
        BrowserRequest::OpenInNewTab { url, background } => (
            cx.new(|cx| match agent {
                Some(chat) => {
                    let mut view = BrowserView::for_agent(None, chat, weak_workspace, window, cx);
                    for script in &startup_scripts {
                        view.add_startup_script(script);
                    }
                    view.navigate(&url, window, cx);
                    view
                }
                None => {
                    let storage = PageStorage::for_workspace(
                        workspace.database_id(),
                        weak_workspace.entity_id(),
                        cx,
                    );
                    BrowserView::new(Some(url), storage, weak_workspace, window, cx)
                }
            }),
            background,
        ),
        BrowserRequest::Alert { .. }
        | BrowserRequest::Confirm { .. }
        | BrowserRequest::Prompt { .. }
        | BrowserRequest::Credentials { .. }
        | BrowserRequest::UntrustedCertificate { .. }
        | BrowserRequest::Permission { .. }
        | BrowserRequest::ChooseFiles { .. } => return,
    };
    let pane = workspace
        .pane_for(opener)
        .unwrap_or_else(|| workspace.active_pane().clone());
    let index = pane.read(cx).index_for_item(opener).map(|index| index + 1);
    pane.update(cx, |pane, cx| {
        pane.add_item_inner(
            Box::new(view),
            !background,
            !background,
            !background,
            index,
            window,
            cx,
        );
    });
}

/// A one-line text field for a page dialog.
fn text_input(
    text: &str,
    placeholder: Option<SharedString>,
    masked: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        if let Some(placeholder) = placeholder {
            editor.set_placeholder_text(&placeholder, window, cx);
        }
        editor.set_masked(masked, cx);
        editor.set_text(text, window, cx);
        editor.select_all(&editor::actions::SelectAll, window, cx);
        editor
    })
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Turns what was typed in the address bar into a URL, searching for it with `search_url` when
/// it isn't one.
pub fn url_from_input(input: &str, search_url: &str) -> String {
    let input = input.trim();
    if input.contains("://") || input.starts_with("about:") || input.starts_with("data:") {
        return input.to_string();
    }
    if input.starts_with('/') {
        return format!("file://{input}");
    }
    // Such as `C:\site\index.html` on Windows.
    if Path::new(input).is_absolute()
        && let Ok(url) = url::Url::from_file_path(input)
    {
        return url.into();
    }
    let host = input.split(['/', '?', '#']).next().unwrap_or_default();
    let host_name = host.split(':').next().unwrap_or_default();
    if host_name == "localhost" || host_name.parse::<std::net::Ipv4Addr>().is_ok() {
        return format!("http://{input}");
    }
    if !input.contains(' ') && host.contains('.') {
        return format!("https://{input}");
    }
    let query = url::form_urlencoded::byte_serialize(input.as_bytes()).collect::<String>();
    search_url.replace("{query}", &query)
}

pub enum BrowserViewEvent {
    TitleChanged,
    Closed,
    /// A web view's page sent its owner a message.
    WebviewMessage(serde_json::Value),
}

/// A question the page is waiting on, drawn over the page while its tab is shown.
struct PageDialog {
    title: SharedString,
    message: SharedString,
    inputs: Vec<Entity<Editor>>,
    kind: PageDialogKind,
}

enum PageDialogKind {
    Alert(oneshot::Sender<()>),
    Confirm(oneshot::Sender<bool>),
    Prompt(oneshot::Sender<Option<String>>),
    Credentials(oneshot::Sender<Option<(String, String)>>),
    Certificate {
        done: oneshot::Sender<bool>,
        host: String,
        fingerprint: String,
    },
    Permission {
        done: oneshot::Sender<bool>,
        origin: String,
        kind: PermissionKind,
    },
}

impl PageDialog {
    /// What Enter answers. Going ahead to an untrusted site, or letting a page use a device,
    /// takes a click.
    fn enter_accepts(&self) -> bool {
        !matches!(
            self.kind,
            PageDialogKind::Certificate { .. } | PageDialogKind::Permission { .. }
        )
    }
}

struct LoadError {
    url: String,
    description: SharedString,
}

pub struct BrowserView {
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    address_bar: Entity<Editor>,
    engine: Option<Box<dyn BrowserEngine>>,
    engine_error: Option<SharedString>,
    title: SharedString,
    url: SharedString,
    loading: bool,
    progress: f32,
    can_go_back: bool,
    can_go_forward: bool,
    crash: Option<SharedString>,
    cursor: CursorStyle,
    tooltip: SharedString,
    /// A new tooltip gets its own element, because one on screen keeps its text.
    tooltip_generation: usize,
    script_dialog: Option<OpenDialog>,
    /// The text an input method is composing, in UTF-16 units.
    composition_length: Option<usize>,
    /// Where input methods show their candidates.
    composition_bounds: Bounds<Pixels>,
    /// Whether this shows the developer tools of another tab.
    is_dev_tools: bool,
    dev_tools: Option<WeakEntity<Self>>,
    /// The tab that these developer tools are for.
    inspected_page: Option<WeakEntity<Self>>,
    zoom_percent: u32,
    find_bar: Option<FindBar>,
    page_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    /// The latest first.
    downloads: Vec<Download>,
    dismissed_downloads: HashSet<u32>,
    load_error: Option<LoadError>,
    dialogs: VecDeque<PageDialog>,
    dialog_focus_handle: FocusHandle,
    content_bounds: Option<Bounds<Pixels>>,
    /// The window's zoom when the content bounds were last given to the engine.
    window_zoom: f32,
    area_selection: Option<AreaSelection>,
    element_comments: element_comments::ElementComments,
    /// Whether the content area was drawn since the tab was last hidden.
    shown: bool,
    zoom: f32,
    /// The device whose viewport the page takes, if any.
    device: Option<&'static emulation::Device>,
    /// How much the device's viewport is shrunk to fit the tab, on top of `zoom`.
    device_scale: f32,
    dark_mode: Option<bool>,
    favicon: Option<SharedUri>,
    _favicon_task: Task<()>,
    /// This tab's choice of reloading when files change, over the `auto_reload` setting.
    auto_reload_override: Option<bool>,
    auto_reload: Option<(ReloadTrigger, AutoReloadWatch)>,
    pending_reload: Task<()>,
    /// Set for a web view: a page from its owner's files instead of a browsing tab.
    webview: Option<WebviewMode>,
    /// The chat whose agent drives this tab, in storage apart from the user's.
    agent: Option<SharedString>,
    /// Where the page keeps its cookies, caches and site data, and a restarted engine too.
    storage: PageStorage,
    /// Whether the search bar is searching this page.
    search_bar_shown: bool,
    /// Pages offered under the address bar for what's typed in it.
    suggestions: Vec<history::Suggestion>,
    selected_suggestion: Option<usize>,
    _suggestions_task: Task<()>,
    /// Origins the page loads from in place of a remote project's `localhost` ones, as
    /// (local, remote), so that the tab shows the remote addresses.
    forwarded_origins: Vec<(String, String)>,
    pending_forward: Task<()>,
    /// Scripts added with `add_startup_script`, which tabs this one opens get too.
    startup_scripts: Vec<SharedString>,
    /// A restored tab's address, loaded when the tab is first shown so that restoring many
    /// tabs doesn't start a page process for each.
    deferred_url: Option<String>,
    /// The file this tab is for, in place of a page.
    file: Option<(Entity<PreviewedFile>, Subscription)>,
    /// Shared, so that a view in another window can go on with the same page.
    streams: Rc<RefCell<EngineStreams>>,
    _event_task: Task<()>,
    _request_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl BrowserView {
    pub fn new(
        url: Option<String>,
        storage: PageStorage,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (engine, streams) = Self::start_engine(&storage, window, cx);
        let mut this = Self::with_engine(engine, streams, workspace, window, cx);
        this.storage = storage;
        if let Some(url) = url {
            this.navigate(&url, window, cx);
        }
        this
    }

    /// A tab for the agent of `chat`, whose cookies and storage are kept in memory, shared with
    /// the chat's other tabs and apart from the user's logins.
    pub fn for_agent(
        url: Option<String>,
        chat: SharedString,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let storage = PageStorage::Ephemeral(format!("agent:{chat}"));
        let (engine, streams) = Self::start_engine(&storage, window, cx);
        let mut this = Self::with_engine(engine, streams, workspace, window, cx);
        this.storage = storage;
        this.agent = Some(chat);
        if let Some(url) = url {
            this.navigate(&url, window, cx);
        }
        this
    }

    /// The chat whose agent drives this tab.
    pub fn agent_chat(&self) -> Option<&SharedString> {
        self.agent.as_ref()
    }

    /// Takes the tab from its agent, which no longer sees it. It keeps its private storage.
    pub fn take_over(&mut self, cx: &mut Context<Self>) {
        if self.agent.take().is_some() {
            cx.notify();
        }
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn history_back(&mut self) {
        if let Some(engine) = self.engine.as_mut() {
            engine.go_back();
        }
    }

    pub fn history_forward(&mut self) {
        if let Some(engine) = self.engine.as_mut() {
            engine.go_forward();
        }
    }

    pub fn reload_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload(&Reload, window, cx);
    }

    /// Runs `script` in the page's own world at the start of every later page, before the
    /// page's scripts.
    pub fn add_startup_script(&mut self, script: &str) {
        self.startup_scripts.push(script.to_string().into());
        if let Some(engine) = self.engine.as_mut() {
            engine.add_startup_script(script);
        }
    }

    /// Runs `script` in the page's own world, as the body of an async function, and answers
    /// with what it returns.
    pub fn evaluate_in_page(&mut self, script: &str) -> Option<ScriptResult> {
        let engine = self.engine.as_mut()?;
        Some(engine.evaluate(script, ScriptWorld::Page))
    }

    /// The page's open alert, confirm or prompt, which an agent may answer, as its kind and
    /// message. Logins, certificates and device permissions are left to the user.
    pub fn agent_dialog(&self) -> Option<(&'static str, SharedString)> {
        let dialog = self.dialogs.front()?;
        let kind = match dialog.kind {
            PageDialogKind::Alert(_) => "alert",
            PageDialogKind::Confirm(_) => "confirm",
            PageDialogKind::Prompt(_) => "prompt",
            PageDialogKind::Credentials(_)
            | PageDialogKind::Certificate { .. }
            | PageDialogKind::Permission { .. } => return None,
        };
        Some((kind, dialog.message.clone()))
    }

    /// Answers `agent_dialog`, with `text` for a prompt.
    pub fn answer_agent_dialog(
        &mut self,
        accept: bool,
        text: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.agent_dialog().is_none() {
            return false;
        }
        if let (Some(text), Some(input)) = (
            text,
            self.dialogs
                .front()
                .and_then(|dialog| dialog.inputs.first())
                .cloned(),
        ) {
            input.update(cx, |input, cx| input.set_text(text, window, cx));
        }
        self.answer_dialog(accept, window, cx);
        true
    }

    /// The visible part of the page, or the part of it within `area` (in the page's CSS pixels),
    /// as PNG.
    pub fn snapshot(&mut self, area: Option<Bounds<f32>>) -> Option<SnapshotResult> {
        Some(self.engine.as_mut()?.snapshot(area))
    }

    /// Runs `script` in the page's main frame, in a world of its own apart from the page's
    /// scripts, as the body of an async function, and answers with what it returns.
    pub fn evaluate_isolated(&mut self, script: &str) -> Option<ScriptResult> {
        let engine = self.engine.as_mut()?;
        Some(engine.evaluate(script, ScriptWorld::Isolated))
    }

    /// A web view showing `options.entry` from its owner's folder. `state` is what its page
    /// saved last time, from `webview_state`, for an owner that recreates the view.
    pub fn webview(
        options: WebviewOptions,
        title: SharedString,
        icon: IconName,
        state: Option<serde_json::Value>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (channels, streams) = engine_channels();
        let bootstrap = WebviewBootstrap {
            state: state.clone(),
            theme: webview::theme(cx),
        };
        let engine = options
            .validate()
            .and_then(|()| {
                let provider = cx
                    .try_global::<GlobalEngineProvider>()
                    .context("Cheetah was built without a browser engine.")?
                    .0
                    .clone();
                provider.create_webview(channels, &options, &bootstrap, window, cx)
            })
            .map_err(|error| {
                log::error!(
                    "could not start a web view for {}: {error:#}",
                    options.owner
                );
                SharedString::from(format!("{error:#}"))
            });
        let mut this = Self::with_engine(engine, streams, workspace, window, cx);
        let url = options.url(&options.entry);
        if let Some(engine) = this.engine.as_mut() {
            engine.navigate(&url);
        }
        this.url = url.into();
        this.webview = Some(WebviewMode {
            options,
            owner: None,
            released: false,
            release_task: Task::ready(()),
            title,
            icon,
            state,
            theme: bootstrap.theme,
            page_loaded: false,
            pending_messages: Vec::new(),
        });
        this
    }

    /// Sends a web view's page a message, which it receives as a `message` event on `window`.
    /// Until the page has loaded, messages wait for it.
    pub fn post_message(&mut self, message: &serde_json::Value) {
        let Some(webview) = self.webview.as_mut() else {
            return;
        };
        if !webview.page_loaded {
            webview.pending_messages.push(message.clone());
            return;
        }
        if let Some(engine) = self.engine.as_mut() {
            let result = engine.evaluate(&webview::receive_script(message), ScriptWorld::Page);
            drop(result);
        }
    }

    fn set_webview_page_loaded(&mut self, loaded: bool) {
        let Some(webview) = self.webview.as_mut() else {
            return;
        };
        webview.page_loaded = loaded;
        if !loaded {
            return;
        }
        for message in std::mem::take(&mut webview.pending_messages) {
            self.post_message(&message);
        }
    }

    /// Keeps what renders a web view's page, and holds the view only weakly, for as long as
    /// the view.
    pub fn set_webview_owner(&mut self, owner: AnyEntity) {
        if let Some(webview) = self.webview.as_mut() {
            webview.owner = Some(owner);
        }
    }

    /// What a web view's page saved last through `setState`.
    pub fn webview_state(&self) -> Option<&serde_json::Value> {
        self.webview.as_ref()?.state.as_ref()
    }

    pub fn set_webview_title(&mut self, title: SharedString, cx: &mut Context<Self>) {
        if let Some(webview) = self.webview.as_mut() {
            webview.title = title;
            cx.emit(BrowserViewEvent::TitleChanged);
        }
    }

    pub fn is_webview(&self) -> bool {
        self.webview.is_some()
    }

    /// Closes a hidden web view's page after a while, if its owner doesn't keep it.
    /// Hides the page of a view shown inside something other than a pane, such as a panel,
    /// which must call this when it stops showing the view: only a tab's pane tells the view
    /// itself.
    pub fn hide_embedded(&mut self, cx: &mut Context<Self>) {
        self.hide();
        self.schedule_webview_release(cx);
    }

    fn schedule_webview_release(&mut self, cx: &mut Context<Self>) {
        let Some(webview) = self.webview.as_mut() else {
            return;
        };
        if webview.options.retain_when_hidden {
            return;
        }
        webview.release_task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(WEBVIEW_RELEASE_DELAY).await;
            this.update(cx, |this, cx| {
                if this.shown {
                    return;
                }
                if let Some(webview) = this.webview.as_mut() {
                    webview.released = true;
                    webview.page_loaded = false;
                    this.engine = None;
                    this.content_bounds = None;
                    this.loading = false;
                    cx.notify();
                }
            })
            .ok();
        });
    }

    /// Opens a released web view's page again, at the page it was on, with its saved state.
    fn restore_webview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(webview) = self.webview.as_mut() else {
            return;
        };
        webview.release_task = Task::ready(());
        if !webview.released {
            return;
        }
        webview.released = false;
        let bootstrap = WebviewBootstrap {
            state: webview.state.clone(),
            theme: webview::theme(cx),
        };
        webview.theme = bootstrap.theme.clone();
        let Some(provider) = cx
            .try_global::<GlobalEngineProvider>()
            .map(|provider| provider.0.clone())
        else {
            return;
        };
        let options = webview.options.clone();
        let (channels, streams) = engine_channels();
        match provider.create_webview(channels, &options, &bootstrap, window, cx) {
            Ok(mut engine) => {
                if self.zoom != 1. {
                    engine.set_zoom(self.zoom);
                }
                engine.set_dark_mode(self.dark_mode);
                engine.navigate(&self.url);
                self.engine = Some(engine);
                self.streams = Rc::new(RefCell::new(streams));
                let (event_task, request_task) = Self::listen(self.streams.clone(), window, cx);
                self._event_task = event_task;
                self._request_task = request_task;
            }
            Err(error) => {
                log::error!(
                    "could not reopen a web view for {}: {error:#}",
                    options.owner
                );
                self.engine_error = Some(format!("{error:#}").into());
            }
        }
    }

    fn update_webview_theme(&mut self, cx: &mut Context<Self>) {
        let Some(webview) = self.webview.as_mut() else {
            return;
        };
        let theme = webview::theme(cx);
        if theme == webview.theme {
            return;
        }
        if let Some(engine) = self.engine.as_mut() {
            drop(engine.evaluate(&webview::set_theme_script(&theme), ScriptWorld::Page));
        }
        webview.theme = theme;
    }

    /// A tab for a page the engine already created, such as a popup.
    pub fn for_page(
        page: EnginePage,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_engine(Ok(page.engine), page.streams, workspace, window, cx)
    }

    fn with_engine(
        engine: Result<Box<dyn BrowserEngine>, SharedString>,
        streams: EngineStreams,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let address_bar = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(&t!("Enter a URL or search"), window, cx);
            editor
        });
        let (mut engine, engine_error) = match engine {
            Ok(engine) => (Some(engine), None),
            Err(error) => (None, Some(error)),
        };
        let streams = Rc::new(RefCell::new(streams));
        let (event_task, request_task) = Self::listen(streams.clone(), window, cx);
        let zoom = BrowserSettings::get_global(cx).default_zoom;
        let zoom_percent = if let Some(engine) = engine.as_mut()
            && !engine.can_zoom()
        {
            if zoom != 1. {
                engine.set_zoom(zoom);
            }
            zoom_percent(zoom)
        } else {
            100
        };
        let dark_mode = dark_mode(cx);
        if let Some(engine) = engine.as_mut() {
            engine.set_dark_mode(dark_mode);
        }

        let subscriptions = vec![
            cx.on_blur(&focus_handle, window, |this, _, _| {
                if let Some(engine) = this.engine.as_mut() {
                    engine.blur();
                }
            }),
            // Gives the page the keyboard back when the tab regains focus, for example after the
            // command palette closes: a native view only takes it itself when clicked.
            cx.on_focus(&focus_handle, window, |this, window, _| {
                if let Some(engine) = this.engine.as_mut() {
                    engine.focus(window);
                }
            }),
            cx.subscribe_in(
                &address_bar,
                window,
                |this, editor, event, window, cx| match event {
                    EditorEvent::BufferEdited if editor.focus_handle(cx).is_focused(window) => {
                        this.update_suggestions(cx)
                    }
                    EditorEvent::Blurred => this.clear_suggestions(cx),
                    _ => {}
                },
            ),
            cx.observe_global_in::<StorageClearing>(window, Self::storage_clearing_changed),
            cx.observe_global::<SettingsStore>(Self::update_dark_mode),
            cx.observe_global::<SettingsStore>(Self::update_auto_reload),
            cx.observe_global::<SettingsStore>(Self::update_webview_theme),
            cx.observe_global::<theme::GlobalTheme>(Self::update_webview_theme),
            cx.observe_global::<theme::GlobalTheme>(Self::update_dark_mode),
        ];

        Self {
            workspace,
            focus_handle,
            address_bar,
            engine,
            engine_error,
            title: SharedString::default(),
            url: SharedString::default(),
            loading: false,
            progress: 0.,
            can_go_back: false,
            can_go_forward: false,
            crash: None,
            cursor: CursorStyle::default(),
            tooltip: SharedString::default(),
            tooltip_generation: 0,
            script_dialog: None,
            composition_length: None,
            composition_bounds: Bounds::default(),
            is_dev_tools: false,
            dev_tools: None,
            inspected_page: None,
            zoom_percent,
            find_bar: None,
            page_menu: None,
            downloads: Vec::new(),
            dismissed_downloads: HashSet::default(),
            load_error: None,
            dialogs: VecDeque::new(),
            dialog_focus_handle: cx.focus_handle(),
            content_bounds: None,
            window_zoom: 1.,
            area_selection: None,
            element_comments: Default::default(),
            shown: false,
            zoom,
            device: None,
            device_scale: 1.,
            dark_mode,
            favicon: None,
            _favicon_task: Task::ready(()),
            auto_reload_override: None,
            auto_reload: None,
            pending_reload: Task::ready(()),
            webview: None,
            agent: None,
            storage: PageStorage::Shared,
            search_bar_shown: false,
            suggestions: Vec::new(),
            selected_suggestion: None,
            _suggestions_task: Task::ready(()),
            forwarded_origins: Vec::new(),
            pending_forward: Task::ready(()),
            startup_scripts: Vec::new(),
            deferred_url: None,
            file: None,
            streams,
            _event_task: event_task,
            _request_task: request_task,
            _subscriptions: subscriptions,
        }
    }

    fn start_engine(
        storage: &PageStorage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Result<Box<dyn BrowserEngine>, SharedString>, EngineStreams) {
        let (channels, streams) = engine_channels();
        if StorageClearing::is_running(cx) {
            return (Err(t!("Clearing browsing data…")), streams);
        }
        let engine = match cx.try_global::<GlobalEngineProvider>() {
            Some(provider) => {
                let provider = provider.0.clone();
                let engine = provider.create_with_storage(channels, storage, window, cx);
                engine.map_err(|error| {
                    log::error!("could not start the {} engine: {error:#}", provider.name());
                    SharedString::from(format!("{error:#}"))
                })
            }
            None => Err(t!("This build has no browser engine.")),
        };
        (engine, streams)
    }

    fn listen(
        streams: Rc<RefCell<EngineStreams>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Task<()>, Task<()>) {
        let event_streams = streams.clone();
        let event_task = cx.spawn_in(window, async move |this, cx| {
            while let Some(event) =
                future::poll_fn(|cx| event_streams.borrow_mut().events.poll_next_unpin(cx)).await
            {
                if this
                    .update_in(cx, |this, window, cx| this.handle_event(event, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        // Requests that open tabs are handled outside of this view's update: adding a tab
        // deactivates this one, which updates it.
        let request_task = cx.spawn_in(window, async move |this, cx| {
            while let Some(request) =
                future::poll_fn(|cx| streams.borrow_mut().requests.poll_next_unpin(cx)).await
            {
                let opens_page = matches!(
                    request,
                    BrowserRequest::NewPage { .. } | BrowserRequest::OpenInNewTab { .. }
                );
                if !opens_page {
                    if this
                        .update_in(cx, |this, window, cx| {
                            this.handle_request(request, window, cx)
                        })
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                let Ok(workspace) = this.read_with(cx, |this, _| this.workspace.clone()) else {
                    break;
                };
                let Some(opener) = this.upgrade() else {
                    break;
                };
                workspace
                    .update_in(cx, |workspace, window, cx| {
                        open_requested_page(workspace, &opener, request, window, cx);
                    })
                    .ok();
            }
        });
        (event_task, request_task)
    }

    /// Replaces an engine that stopped or never started. The new one has no page yet.
    fn restart_stopped_engine(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self
            .engine
            .as_ref()
            .is_some_and(|engine| engine.is_running())
        {
            return false;
        }
        let storage = self.storage.clone();
        let (engine, streams) = Self::start_engine(&storage, window, cx);
        (self.engine, self.engine_error) = match engine {
            Ok(engine) => (Some(engine), None),
            Err(error) => (None, Some(error)),
        };
        let page_zoom = self.page_zoom();
        let user_agent = self.device.and_then(|device| device.user_agent);
        if let Some(engine) = self.engine.as_mut() {
            if !engine.can_zoom() && page_zoom != 1. {
                engine.set_zoom(page_zoom);
            }
            if user_agent.is_some() {
                engine.set_user_agent(user_agent);
            }
            engine.set_dark_mode(self.dark_mode);
            for script in &self.startup_scripts {
                engine.add_startup_script(script);
            }
        }
        self.streams = Rc::new(RefCell::new(streams));
        (self._event_task, self._request_task) = Self::listen(self.streams.clone(), window, cx);
        self.loading = false;
        self.can_go_back = false;
        self.can_go_forward = false;
        self.cursor = CursorStyle::default();
        self.tooltip = SharedString::default();
        self.close_script_dialog(window, cx);
        self.fail_downloads();
        self.dismissed_downloads.clear();
        self.content_bounds = None;
        self.shown = false;
        true
    }

    pub fn url(&self) -> &SharedString {
        &self.url
    }

    pub fn title(&self) -> &SharedString {
        &self.title
    }

    pub fn navigate(&mut self, input: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_suggestions(cx);
        self.restart_stopped_engine(window, cx);
        let url = url_from_input(input, &BrowserSettings::get_global(cx).search_url);
        self.url = url.clone().into();
        self.crash = None;
        self.load_error = None;
        self.address_bar
            .update(cx, |editor, cx| editor.set_text(url.as_str(), window, cx));
        self.pending_forward = Task::ready(());
        let local_address = url::Url::parse(&url)
            .ok()
            .filter(|address| self.webview.is_none() && opens_through_forward(address));
        if let Some(engine) = self.engine.as_mut() {
            match local_address {
                // Whether the project is remote is checked once the workspace isn't being
                // updated, as it is when a tab opens.
                Some(address) => {
                    let url = url.clone();
                    cx.defer_in(window, move |this, window, cx| {
                        this.load_local_address(url, address, window, cx)
                    });
                }
                None => engine.navigate(&url),
            }
            engine.focus(window);
        }
        // Deferred, since a new tab navigates while the workspace that owns the project is
        // being updated.
        cx.defer_in(window, |this, _, cx| this.update_auto_reload(cx));
        cx.notify();
    }

    fn handle_event(&mut self, event: BrowserEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            BrowserEvent::TitleChanged(title) => {
                if self.records_history() {
                    history::set_title(&self.url, &title, cx);
                }
                self.title = title.into();
                cx.emit(BrowserViewEvent::TitleChanged);
            }
            BrowserEvent::UrlChanged(url) => {
                let url = self.shown_address(url);
                // Comments are on elements of the page they were made on. A page that changes
                // its address without loading, as single-page apps do, counts as another page.
                if self
                    .element_comments
                    .url
                    .as_ref()
                    .is_some_and(|commented| *commented != url)
                {
                    self.clear_element_comments(cx);
                }
                if !same_origin(&self.url, &url) {
                    self.favicon = None;
                    self._favicon_task = Task::ready(());
                }
                self.show_url(url, window, cx);
                if self.records_history() {
                    // The title comes with its own event, once the page has one.
                    history::record_visit(&self.url, "", cx);
                }
                self.update_auto_reload(cx);
            }
            BrowserEvent::LoadProgress(progress) => self.progress = progress.clamp(0., 1.),
            BrowserEvent::LoadingChanged(loading) => {
                self.loading = loading;
                self.set_webview_page_loaded(!loading);
                if loading {
                    self.progress = 0.;
                    self.load_error = None;
                    // A new document has none of the elements that were commented on.
                    self.clear_element_comments(cx);
                } else {
                    if self.find_bar.is_some() {
                        self.find(false, true, cx);
                    }
                    // A new page has none of the old page's matches. Only while searching: the
                    // search bar searches again on this even once it is closed.
                    if self.search_bar_shown {
                        cx.emit(SearchEvent::MatchesInvalidated);
                    }
                    self.find_favicon(cx);
                }
            }
            BrowserEvent::NavigationChanged {
                can_go_back,
                can_go_forward,
            } => {
                self.can_go_back = can_go_back;
                self.can_go_forward = can_go_forward;
            }
            BrowserEvent::FrameReady => {}
            BrowserEvent::CursorChanged(cursor) => self.cursor = cursor,
            // Chromium repeats it with every mouse move.
            BrowserEvent::TooltipChanged(tooltip) if self.tooltip == tooltip => return,
            BrowserEvent::TooltipChanged(tooltip) => {
                self.tooltip = tooltip.into();
                self.tooltip_generation += 1;
            }
            BrowserEvent::DialogRequested(dialog) => self.show_script_dialog(dialog, window, cx),
            BrowserEvent::DialogClosed => {
                self.close_script_dialog(window, cx);
            }
            BrowserEvent::MenuRequested(menu) => self.show_page_menu(menu, window, cx),
            BrowserEvent::TabRequested { url, in_background } => {
                self.open_tab(url, in_background, window, cx)
            }
            BrowserEvent::MatchesFound { selected, count } => self.show_matches(selected, count),
            BrowserEvent::ZoomChanged(percent) => self.zoom_percent = percent,
            BrowserEvent::CompositionMoved(bounds) => {
                self.composition_bounds = bounds;
                window.invalidate_character_coordinates();
            }
            BrowserEvent::Closed => cx.emit(BrowserViewEvent::Closed),
            // Reloading would give a page of its own to a tab without an address bar.
            BrowserEvent::Crashed(_) if self.is_dev_tools => cx.emit(BrowserViewEvent::Closed),
            BrowserEvent::DownloadChanged(download) => self.update_download(download),
            BrowserEvent::FilesRequested(request) => self.ask_for_files(request, window, cx),
            BrowserEvent::PageFocused => window.focus(&self.focus_handle, cx),
            BrowserEvent::Crashed(reason) => {
                self.close_script_dialog(window, cx);
                if self
                    .engine
                    .as_ref()
                    .is_none_or(|engine| !engine.is_running())
                {
                    self.fail_downloads();
                }
                self.loading = false;
                self.crash = Some(reason.into());
            }
            BrowserEvent::CloseRequested => cx.emit(BrowserViewEvent::Closed),
            BrowserEvent::DownloadStarted { path } => {
                let name = file_name(&path);
                self.show_toast(t!("Downloading {name}…", name = name), None, None, cx);
            }
            BrowserEvent::DownloadFinished { path, error } => {
                let name = file_name(&path);
                match error {
                    None => self.show_toast(
                        t!("Downloaded {name}", name = name),
                        Some(IconName::Check),
                        Some(path),
                        cx,
                    ),
                    Some(error) => self.show_toast(
                        t!(
                            "Couldn't download {name}: {error}",
                            name = name,
                            error = error
                        ),
                        Some(IconName::XCircle),
                        None,
                        cx,
                    ),
                }
            }
            BrowserEvent::WebviewMessage(message) => {
                if self.webview.is_some() {
                    cx.emit(BrowserViewEvent::WebviewMessage(message));
                }
            }
            BrowserEvent::WebviewStateChanged(state) => {
                if let Some(webview) = self.webview.as_mut() {
                    webview.state = Some(state);
                }
            }
            BrowserEvent::LoadFailed { url, description } => {
                self.loading = false;
                let url = if url.is_empty() {
                    self.url.to_string()
                } else {
                    self.shown_address(url)
                };
                self.load_error = Some(LoadError {
                    url,
                    description: description.into(),
                });
            }
        }
        cx.notify();
    }

    fn ask_for_files(&mut self, request: FileRequest, window: &mut Window, cx: &mut Context<Self>) {
        let paths = self.workspace.upgrade().map(|workspace| {
            workspace.update(cx, |workspace, cx| {
                let lister = DirectoryLister::Local(
                    workspace.project().clone(),
                    workspace.app_state().fs.clone(),
                );
                match request {
                    FileRequest::Save { suggested_name } => {
                        workspace.prompt_for_new_path(lister, suggested_name, window, cx)
                    }
                    FileRequest::Open { .. } | FileRequest::OpenFolder => {
                        let directories = request == FileRequest::OpenFolder;
                        let options = PathPromptOptions {
                            files: !directories,
                            directories,
                            multiple: request == FileRequest::Open { multiple: true },
                            prompt: None,
                        };
                        workspace.prompt_for_open_path(options, lister, window, cx)
                    }
                }
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let paths = match paths {
                Some(paths) => paths.await.ok().flatten().unwrap_or_default(),
                None => Vec::new(),
            };
            this.update(cx, |this, _| {
                if let Some(engine) = this.engine.as_mut() {
                    engine.choose_files(paths);
                }
            })
        })
        .detach_and_log_err(cx);
    }

    fn open_tab(
        &mut self,
        url: String,
        in_background: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        // The new tab keeps this one's storage, so an agent's tabs stay apart from the user's.
        let agent = self.agent.clone();
        let storage = self.storage.clone();
        // Showing the new tab hides this one, which is being updated here.
        window.defer(cx, move |window, cx| {
            let weak_workspace = workspace.downgrade();
            let view = cx.new(|cx| match agent {
                Some(chat) => BrowserView::for_agent(Some(url), chat, weak_workspace, window, cx),
                None => BrowserView::new(Some(url), storage, weak_workspace, window, cx),
            });
            let pane = workspace.read(cx).active_pane().clone();
            pane.update(cx, |pane, cx| {
                let shows_view = !in_background;
                pane.add_item_inner(
                    Box::new(view),
                    shows_view,
                    shows_view,
                    shows_view,
                    None,
                    window,
                    cx,
                );
            });
        });
    }

    fn duplicate_tab(&mut self, _: &DuplicateTab, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_browsing_tab() && self.agent.is_none() {
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(pane) = workspace.read(cx).pane_for(&cx.entity()) else {
            return;
        };
        let url = self.url.to_string();
        let zoom = self.zoom;
        let device = self.device;
        // A duplicate of an agent's tab is the user's, so it doesn't share the agent's pages.
        let storage = if self.agent.is_some() {
            PageStorage::for_workspace(workspace.read(cx).database_id(), workspace.entity_id(), cx)
        } else {
            self.storage.clone()
        };
        // Showing the new tab hides this one, which is being updated here.
        window.defer(cx, move |window, cx| {
            let weak_workspace = workspace.downgrade();
            let url = (!url.is_empty()).then_some(url);
            let view = cx.new(|cx| BrowserView::new(url, storage, weak_workspace, window, cx));
            view.update(cx, |view, cx| {
                if view.zoom != zoom {
                    view.set_zoom(zoom, cx);
                }
                if device.is_some() {
                    view.emulate(device, window, cx);
                }
            });
            pane.update(cx, |pane, cx| {
                pane.add_item_inner(Box::new(view), true, true, true, None, window, cx);
            });
        });
    }

    fn close_all_tabs_in_pane(
        &mut self,
        _: &CloseAllTabsInPane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).pane_for(&cx.entity()))
        else {
            return;
        };
        // Closing this tab releases it, and it is being updated here.
        window.defer(cx, move |window, cx| close_browsing_tabs(&pane, window, cx));
    }

    fn show_url(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.address_bar.focus_handle(cx).is_focused(window) {
            self.address_bar
                .update(cx, |editor, cx| editor.set_text(url.as_str(), window, cx));
        }
        self.url = url.into();
        cx.emit(BrowserViewEvent::TitleChanged);
    }

    fn handle_request(
        &mut self,
        request: BrowserRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dialog = match request {
            BrowserRequest::NewPage { .. } | BrowserRequest::OpenInNewTab { .. } => return,
            BrowserRequest::ChooseFiles {
                multiple,
                directories,
                done,
            } => {
                let paths = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories,
                    multiple,
                    prompt: None,
                });
                cx.background_spawn(async move {
                    let paths = match paths.await {
                        Ok(Ok(paths)) => paths,
                        Ok(Err(error)) => {
                            log::error!("could not choose files for the page: {error:#}");
                            None
                        }
                        Err(_) => None,
                    };
                    done.send(paths).ok();
                })
                .detach();
                return;
            }
            BrowserRequest::Alert {
                origin,
                message,
                done,
            } => PageDialog {
                title: t!("{origin} says", origin = origin),
                message: message.into(),
                inputs: Vec::new(),
                kind: PageDialogKind::Alert(done),
            },
            BrowserRequest::Confirm {
                origin,
                message,
                done,
            } => PageDialog {
                title: t!("{origin} says", origin = origin),
                message: message.into(),
                inputs: Vec::new(),
                kind: PageDialogKind::Confirm(done),
            },
            BrowserRequest::Prompt {
                origin,
                message,
                default_text,
                done,
            } => PageDialog {
                title: t!("{origin} says", origin = origin),
                message: message.into(),
                inputs: vec![text_input(&default_text, None, false, window, cx)],
                kind: PageDialogKind::Prompt(done),
            },
            BrowserRequest::Credentials {
                host,
                realm,
                retry,
                done,
            } => {
                let mut message = match realm.filter(|realm| !realm.is_empty()) {
                    Some(realm) => t!("The site says: “{realm}”", realm = realm).to_string(),
                    None => String::new(),
                };
                if retry {
                    if !message.is_empty() {
                        message.push(' ');
                    }
                    message.push_str(&t!("The user name or password was wrong."));
                }
                PageDialog {
                    title: t!("Sign in to {host}", host = host),
                    message: message.into(),
                    inputs: vec![
                        text_input("", Some(t!("User name")), false, window, cx),
                        text_input("", Some(t!("Password")), true, window, cx),
                    ],
                    kind: PageDialogKind::Credentials(done),
                }
            }
            BrowserRequest::Permission { origin, kind, done }
                if let Some(allowed) = site_permissions::device_decision(&origin, kind, cx) =>
            {
                done.send(allowed).ok();
                return;
            }
            BrowserRequest::UntrustedCertificate {
                host,
                fingerprint,
                done,
                ..
            } if site_permissions::certificate_accepted(&host, &fingerprint, cx) => {
                done.send(true).ok();
                return;
            }
            BrowserRequest::Permission { origin, kind, done } => PageDialog {
                title: match kind {
                    PermissionKind::Camera => {
                        t!("{origin} wants to use your camera", origin = origin)
                    }
                    PermissionKind::Microphone => {
                        t!("{origin} wants to use your microphone", origin = origin)
                    }
                    PermissionKind::CameraAndMicrophone => t!(
                        "{origin} wants to use your camera and microphone",
                        origin = origin
                    ),
                    PermissionKind::Clipboard => {
                        t!("{origin} wants to read your clipboard", origin = origin)
                    }
                },
                message: t!(
                    "Cheetah remembers your answer. “browser: manage site permissions” lists your answers, to forget them."
                ),
                inputs: Vec::new(),
                kind: PageDialogKind::Permission { done, origin, kind },
            },
            BrowserRequest::UntrustedCertificate {
                host,
                fingerprint,
                reason,
                done,
            } => PageDialog {
                title: t!("This connection isn't private"),
                message: t!(
                    "The certificate of {host} isn't trusted: {reason} Someone could be pretending to be this site to read what you send it.",
                    host = host,
                    reason = reason
                ),
                inputs: Vec::new(),
                kind: PageDialogKind::Certificate {
                    done,
                    host,
                    fingerprint,
                },
            },
        };
        self.dialogs.push_back(dialog);
        if self.dialogs.len() == 1 && self.shown {
            self.focus_dialog(window, cx);
        }
        cx.notify();
    }

    /// Reports a download in the status bar, with a button that shows `reveal` in Finder.
    fn show_toast(
        &self,
        message: SharedString,
        icon: Option<IconName>,
        reveal: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let toast = StatusToast::new(message, cx, |mut toast, _| {
            if let Some(icon) = icon {
                toast = toast.icon(Icon::new(icon).size(IconSize::Small).color(Color::Muted));
            }
            if let Some(path) = reveal {
                toast = toast.action(t!("Show in Finder"), move |_, cx| cx.reveal_path(&path));
            }
            toast.dismiss_button(true)
        });
        self.workspace
            .update(cx, |workspace, cx| workspace.toggle_status_toast(toast, cx))
            .ok();
    }

    fn focus_dialog(&self, window: &mut Window, cx: &mut App) {
        let Some(dialog) = self.dialogs.front() else {
            return;
        };
        match dialog.inputs.first() {
            Some(input) => window.focus(&input.focus_handle(cx), cx),
            None => window.focus(&self.dialog_focus_handle, cx),
        }
    }

    fn answer_dialog(&mut self, accept: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.dialogs.pop_front() else {
            return;
        };
        let mut texts = dialog
            .inputs
            .iter()
            .map(|input| input.read(cx).text(cx))
            .collect::<Vec<_>>()
            .into_iter();
        match dialog.kind {
            PageDialogKind::Alert(done) => done.send(()).ok(),
            PageDialogKind::Confirm(done) => done.send(accept).ok(),
            PageDialogKind::Certificate {
                done,
                host,
                fingerprint,
            } => {
                if accept {
                    site_permissions::accept_certificate(host, fingerprint, cx);
                }
                done.send(accept).ok()
            }
            PageDialogKind::Permission { done, origin, kind } => {
                site_permissions::remember_device(origin, kind, accept, cx);
                done.send(accept).ok()
            }
            PageDialogKind::Prompt(done) => done.send(texts.next().filter(|_| accept)).ok(),
            PageDialogKind::Credentials(done) => {
                let credentials = texts.next().zip(texts.next()).filter(|_| accept);
                done.send(credentials).ok()
            }
        };
        if self.dialogs.is_empty() {
            window.focus(&self.focus_handle, cx);
            if let Some(engine) = self.engine.as_mut() {
                engine.focus(window);
            }
        } else {
            self.focus_dialog(window, cx);
        }
        cx.notify();
    }

    fn render_dialog(&self, dialog: &PageDialog, cx: &mut Context<Self>) -> impl IntoElement {
        let (cancel_label, accept_label) = match dialog.kind {
            PageDialogKind::Alert(_) => (None, t!("OK")),
            PageDialogKind::Confirm(_) | PageDialogKind::Prompt(_) => {
                (Some(t!("Cancel")), t!("OK"))
            }
            PageDialogKind::Credentials(_) => (Some(t!("Cancel")), t!("Sign In")),
            PageDialogKind::Certificate { .. } => (Some(t!("Go Back")), t!("Proceed Anyway")),
            PageDialogKind::Permission { .. } => (Some(t!("Block")), t!("Allow")),
        };
        let enter_accepts = dialog.enter_accepts();
        // A transparent layer over the whole page keeps it from being clicked while it waits.
        div()
            .id("browser-dialog-layer")
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .justify_center()
            .items_start()
            .child(
                v_flex()
                    .id("browser-dialog")
                    .track_focus(&self.dialog_focus_handle)
                    .key_context("BrowserDialog")
                    .on_action(cx.listener(move |this, _: &menu::Confirm, window, cx| {
                        this.answer_dialog(enter_accepts, window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                        this.answer_dialog(false, window, cx)
                    }))
                    .mt_4()
                    .w(px(420.))
                    .max_h(relative(0.8))
                    .gap_2()
                    .p_3()
                    .elevation_3(cx)
                    .child(Label::new(dialog.title.clone()).weight(FontWeight::SEMIBOLD))
                    .when(!dialog.message.is_empty(), |this| {
                        this.child(
                            div()
                                .id("browser-dialog-message")
                                .overflow_y_scroll()
                                .child(Label::new(dialog.message.clone())),
                        )
                    })
                    .children(dialog.inputs.iter().map(|input| {
                        div()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(cx.theme().colors().border)
                            .bg(cx.theme().colors().editor_background)
                            .child(input.clone())
                    }))
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_1()
                            .when_some(cancel_label, |this, label| {
                                this.child(
                                    Button::new("browser-dialog-cancel", label)
                                        .when(!enter_accepts, |button| {
                                            button.style(ButtonStyle::Filled)
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.answer_dialog(false, window, cx)
                                        })),
                                )
                            })
                            .child(
                                Button::new("browser-dialog-ok", accept_label)
                                    .when(enter_accepts, |button| button.style(ButtonStyle::Filled))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.answer_dialog(true, window, cx)
                                    })),
                            ),
                    ),
            )
    }

    fn go_back(&mut self, _: &GoBack, _: &mut Window, _: &mut Context<Self>) {
        if let Some(engine) = self.engine.as_mut() {
            engine.go_back();
        }
    }

    fn go_forward(&mut self, _: &GoForward, _: &mut Window, _: &mut Context<Self>) {
        if let Some(engine) = self.engine.as_mut() {
            engine.go_forward();
        }
    }

    fn reload(&mut self, _: &Reload, window: &mut Window, cx: &mut Context<Self>) {
        // After a failed load the engine may still be on the page before it, so retry the
        // address that failed.
        if let Some(error) = self.load_error.take() {
            self.navigate(&error.url, window, cx);
            return;
        }
        self.crash = None;
        cx.notify();
        if self.restart_stopped_engine(window, cx) {
            if !self.url.is_empty()
                && let Some(engine) = self.engine.as_mut()
            {
                engine.navigate(&self.url);
                engine.focus(window);
            }
        } else if let Some(engine) = self.engine.as_mut() {
            if self.loading {
                engine.stop();
            } else {
                engine.reload();
            }
        }
    }

    /// Zooms with the engine's own levels when it has them. Otherwise the tab keeps the level,
    /// starting at `browser.default_zoom`.
    fn zoom(&mut self, change: ZoomChange, cx: &mut Context<Self>) {
        match self.engine.as_mut() {
            Some(engine) if engine.can_zoom() => engine.zoom(change),
            Some(_) => {
                let zoom = match change {
                    ZoomChange::In => next_zoom_level(self.zoom, true),
                    ZoomChange::Out => next_zoom_level(self.zoom, false),
                    ZoomChange::Reset => BrowserSettings::get_global(cx).default_zoom,
                };
                self.set_zoom(zoom, cx);
            }
            None => cx.propagate(),
        }
    }

    /// Runs a call to the find script in the page, defining the script first if needed.
    fn run_find_script(&mut self, call: &str) -> Option<ScriptResult> {
        let engine = self.engine.as_mut()?;
        let script = format!("{FIND_IN_PAGE_SCRIPT}\nreturn __cheetahFind.{call};");
        Some(engine.evaluate(&script, ScriptWorld::Isolated))
    }

    fn clear_browsing_data(
        &mut self,
        _: &ClearBrowsingData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.engine.as_mut() else {
            return;
        };
        let provider = cx
            .try_global::<GlobalEngineProvider>()
            .map(|provider| provider.0.clone())
            .filter(|provider| provider.stops_to_clear_storage());
        let reloads = provider.is_none();
        let cleared = match provider {
            Some(provider) => clear_storage_without_engines(provider, cx),
            None => {
                let cleared = engine.clear_storage();
                cx.background_spawn(async move {
                    cleared
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("the page closed")))
                })
            }
        };
        cx.spawn_in(window, async move |this, cx| {
            let result = cleared.await;
            this.update_in(cx, |this, window, cx| {
                let message = match result {
                    Ok(()) => {
                        if reloads {
                            this.reload(&Reload, window, cx);
                        }
                        t!("Cleared the cookies, caches and site data this tab's storage held.")
                    }
                    Err(error) => t!(
                        "Couldn't clear browsing data: {error}",
                        error = format!("{error:#}")
                    ),
                };
                this.show_toast(message, None, None, cx);
            })
        })
        .detach_and_log_err(cx);
    }

    fn storage_clearing_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if StorageClearing::is_running(cx) {
            self.engine = None;
            self.engine_error = Some(t!("Clearing browsing data…"));
            if self.is_dev_tools {
                cx.emit(BrowserViewEvent::Closed);
            }
        } else if !self.is_dev_tools && self.restart_stopped_engine(window, cx) {
            self.crash = None;
            self.load_error = None;
            if self.deferred_url.is_none() && !self.url.is_empty() {
                self.deferred_url = Some(self.url.to_string());
            }
        }
        cx.notify();
    }

    fn hard_reload(&mut self, _: &HardReload, window: &mut Window, cx: &mut Context<Self>) {
        if self.load_error.is_some() || self.crash.is_some() {
            self.reload(&Reload, window, cx);
        } else if let Some(engine) = self.engine.as_mut() {
            engine.reload_from_origin();
        }
    }

    fn open_in_default_browser(
        &mut self,
        _: &OpenInDefaultBrowser,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.url.is_empty() {
            cx.open_url(&self.url);
        }
    }

    fn find_favicon(&mut self, cx: &mut Context<Self>) {
        if self.load_error.is_some() || self.crash.is_some() {
            return;
        }
        let Some(result) = self
            .engine
            .as_mut()
            .map(|engine| engine.evaluate(FAVICON_SCRIPT, ScriptWorld::Isolated))
        else {
            return;
        };
        self._favicon_task = cx.spawn(async move |this, cx| {
            let favicon = match result.await {
                Ok(Ok(serde_json::Value::String(url)))
                    if url.starts_with("https://") || url.starts_with("http://") =>
                {
                    Some(SharedUri::from(url))
                }
                Ok(Ok(_)) | Err(_) => None,
                Ok(Err(error)) => {
                    log::debug!("could not find the page's icon: {error:#}");
                    None
                }
            };
            this.update(cx, |this, cx| {
                if this.favicon != favicon {
                    this.favicon = favicon;
                    cx.notify();
                }
            })
            .ok();
        });
    }

    /// What makes the page reload, if it should reload when files change.
    fn reload_trigger(&self, cx: &App) -> Option<ReloadTrigger> {
        if self.shows_file(cx) {
            return None;
        }
        let url = url::Url::parse(&self.url).ok()?;
        let from_file = url.scheme() == "file";
        let from_this_computer = is_local_page(&self.url);
        let by_default = match BrowserSettings::get_global(cx).auto_reload {
            BrowserAutoReload::Off => false,
            BrowserAutoReload::Files => from_file,
            BrowserAutoReload::FilesAndLocalhost => from_file || from_this_computer,
        };
        if !(from_file || from_this_computer) || !self.auto_reload_override.unwrap_or(by_default) {
            return None;
        }
        if from_file {
            let path = url.to_file_path().ok()?;
            Some(ReloadTrigger::Folder(path.parent()?.to_path_buf()))
        } else {
            Some(ReloadTrigger::ProjectFiles)
        }
    }

    fn update_auto_reload(&mut self, cx: &mut Context<Self>) {
        let trigger = self.reload_trigger(cx);
        if trigger.as_ref() == self.auto_reload.as_ref().map(|(trigger, _)| trigger) {
            return;
        }
        self.pending_reload = Task::ready(());
        self.auto_reload = None;
        let Some(trigger) = trigger else {
            return;
        };
        let Some(project) = self
            .workspace
            .upgrade()
            .map(|workspace| workspace.read(cx).project().clone())
        else {
            return;
        };
        let watch = match &trigger {
            ReloadTrigger::Folder(folder) => {
                let fs = project.read(cx).fs().clone();
                let folder = folder.clone();
                let watch = cx.spawn(async move |this, cx| {
                    let (mut events, _watcher) = fs.watch(&folder, AUTO_RELOAD_DELAY).await;
                    while events.next().await.is_some() {
                        if this
                            .update(cx, |this, cx| this.schedule_reload(cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                });
                AutoReloadWatch::Folder { _watch: watch }
            }
            ReloadTrigger::ProjectFiles => {
                let subscription = cx.subscribe(&project, |this, _, event, cx| {
                    if let project::Event::WorktreeUpdatedEntries(..) = event {
                        this.schedule_reload(cx);
                    }
                });
                AutoReloadWatch::Project {
                    _subscription: subscription,
                }
            }
        };
        self.auto_reload = Some((trigger, watch));
    }

    /// Reloads once changes stop for a moment, so that saving several files reloads once.
    fn schedule_reload(&mut self, cx: &mut Context<Self>) {
        self.pending_reload = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AUTO_RELOAD_DELAY).await;
            this.update(cx, |this, cx| {
                if this.crash.is_some() {
                    return;
                }
                let failed_url = this.load_error.as_ref().map(|error| error.url.clone());
                if let Some(engine) = this.engine.as_mut() {
                    match failed_url {
                        Some(url) => engine.navigate(&url),
                        None => engine.reload(),
                    }
                }
                cx.notify();
            })
            .ok();
        });
    }

    fn toggle_auto_reload(&mut self, _: &ToggleAutoReload, _: &mut Window, cx: &mut Context<Self>) {
        let enabled = self.auto_reload.is_some();
        self.auto_reload_override = Some(!enabled);
        self.update_auto_reload(cx);
        cx.notify();
    }

    fn update_dark_mode(&mut self, cx: &mut Context<Self>) {
        let dark_mode = dark_mode(cx);
        if dark_mode != self.dark_mode {
            self.dark_mode = dark_mode;
            if let Some(engine) = self.engine.as_mut() {
                engine.set_dark_mode(dark_mode);
            }
        }
    }

    fn set_zoom(&mut self, zoom: f32, cx: &mut Context<Self>) {
        self.zoom = zoom;
        self.zoom_percent = zoom_percent(zoom);
        let page_zoom = self.page_zoom();
        if let Some(engine) = self.engine.as_mut() {
            engine.set_zoom(page_zoom);
        }
        cx.notify();
    }

    /// The level a reset goes back to. Engines with their own levels start at 100%.
    fn default_zoom_percent(&self, cx: &App) -> u32 {
        match self.engine.as_ref() {
            Some(engine) if engine.can_zoom() => 100,
            _ => zoom_percent(BrowserSettings::get_global(cx).default_zoom),
        }
    }

    /// Whether this is a tab the user browses in: not a web view or an agent's tab.
    pub fn is_browsing_tab(&self) -> bool {
        self.webview.is_none() && self.agent.is_none() && self.file.is_none()
    }

    /// Whether the pages this tab visits go in the history: not in ephemeral storage.
    fn keeps_history(&self) -> bool {
        !matches!(self.storage, PageStorage::Ephemeral(_))
    }

    fn records_history(&self) -> bool {
        self.keeps_history() && self.is_browsing_tab()
    }

    /// Lets the user drag a rectangle over the page. Answers with the rectangle in the page's
    /// CSS pixels, from the top left of the viewport, or `None` when the user cancels with
    /// Escape or the tab goes away.
    pub fn select_area(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<Option<Bounds<f32>>> {
        let (done, selected) = oneshot::channel();
        // A selection already under way ends, as cancelled.
        self.finish_area_selection(None, cx);
        if self.engine.is_some() && self.content_bounds.is_some() {
            self.area_selection = Some(AreaSelection {
                start: None,
                end: None,
                done,
            });
            self.focus_handle.focus(window, cx);
        } else {
            done.send(None).ok();
        }
        cx.notify();
        selected
    }

    fn finish_area_selection(&mut self, area: Option<Bounds<f32>>, cx: &mut Context<Self>) {
        if let Some(selection) = self.area_selection.take() {
            selection.done.send(area).ok();
            cx.notify();
        }
    }

    /// The rectangle between two points in the window, within the page, in the page's CSS
    /// pixels. `None` when it's too small to be meant as an area rather than a click.
    fn page_area(&self, start: Point<Pixels>, end: Point<Pixels>) -> Option<Bounds<f32>> {
        let content = self.content_bounds?;
        let clamp = |point: Point<Pixels>| point.max(&content.origin).min(&content.bottom_right());
        let (start, end) = (clamp(start), clamp(end));
        let top_left = start.min(&end) - content.origin;
        let bottom_right = start.max(&end) - content.origin;
        let extent = bottom_right - top_left;
        if extent.x < px(4.) || extent.y < px(4.) {
            return None;
        }
        let page_zoom = self.page_zoom();
        let to_page = |value: Pixels| f32::from(value) / page_zoom;
        Some(Bounds::new(
            gpui::point(to_page(top_left.x), to_page(top_left.y)),
            size(to_page(extent.x), to_page(extent.y)),
        ))
    }

    fn render_area_selection(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let selection = self.area_selection.as_ref()?;
        let content = self.content_bounds?;
        let rectangle = selection.start.zip(selection.end).map(|(start, end)| {
            let top_left = start.min(&end).max(&content.origin);
            let bottom_right = start.max(&end).min(&content.bottom_right());
            Bounds::from_corners(top_left, bottom_right.max(&top_left))
        });
        let accent = cx.theme().colors().text_accent;
        Some(
            div()
                .id("browser-area-selection")
                .absolute()
                .inset_0()
                .cursor(CursorStyle::Crosshair)
                // Keeps the page drawn below the window from getting the mouse.
                .occlude()
                .when(rectangle.is_none(), |this| this.bg(gpui::black().opacity(0.15)))
                .child(
                    div()
                        .absolute()
                        .top_2()
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .bg(cx.theme().colors().elevated_surface_background)
                                .border_1()
                                .border_color(cx.theme().colors().border)
                                .child(
                                    Label::new(t!(
                                        "Drag to select an area of the page. Press Escape to cancel."
                                    ))
                                    .size(LabelSize::Small),
                                ),
                        ),
                )
                .children(rectangle.map(|rectangle| {
                    // The rectangle is in window coordinates, which painting uses.
                    canvas(
                        |_, _, _| {},
                        move |_, _, window, _| {
                            window.paint_quad(gpui::quad(
                                rectangle,
                                px(0.),
                                accent.opacity(0.1),
                                px(1.),
                                accent,
                                gpui::BorderStyle::Solid,
                            ));
                        },
                    )
                    .absolute()
                    .size_full()
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &MouseDownEvent, _, cx| {
                        if let Some(selection) = this.area_selection.as_mut() {
                            selection.start = Some(event.position);
                            selection.end = Some(event.position);
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                    if let Some(selection) = this.area_selection.as_mut()
                        && selection.start.is_some()
                    {
                        selection.end = Some(event.position);
                        cx.notify();
                    }
                    cx.stop_propagation();
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, event: &MouseUpEvent, _, cx| {
                        this.end_area_drag(event.position, cx);
                        cx.stop_propagation();
                    }),
                )
                // The drag can end past the page, outside this layer.
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|this, event: &MouseUpEvent, _, cx| {
                        this.end_area_drag(event.position, cx)
                    }),
                )
                .into_any_element(),
        )
    }

    fn end_area_drag(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(start) = self
            .area_selection
            .as_ref()
            .and_then(|selection| selection.start)
        else {
            return;
        };
        match self.page_area(start, position) {
            Some(area) => self.finish_area_selection(Some(area), cx),
            // A click rather than a drag starts over.
            None => {
                if let Some(selection) = self.area_selection.as_mut() {
                    selection.start = None;
                    selection.end = None;
                }
                cx.notify();
            }
        }
    }

    /// The engine's zoom: the tab's, times how much an emulated device is shrunk to fit.
    fn page_zoom(&self) -> f32 {
        self.zoom * self.device_scale
    }

    /// The device whose viewport the page takes, if any.
    pub fn device(&self) -> Option<&'static str> {
        self.device.map(|device| device.name)
    }

    /// Shows the page at `device`'s viewport size and with its browser's user agent, or at the
    /// tab's own size with the engine's user agent. Reloads the page when the user agent
    /// changes, so that the server sees the new one.
    pub(crate) fn emulate(
        &mut self,
        device: Option<&'static emulation::Device>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.device == device {
            return;
        }
        let user_agent_changed = self.device.and_then(|device| device.user_agent)
            != device.and_then(|device| device.user_agent);
        self.device = device;
        self.device_scale = 1.;
        // The frame is laid out again at the next paint.
        self.content_bounds = None;
        let page_zoom = self.page_zoom();
        if let Some(engine) = self.engine.as_mut() {
            engine.set_zoom(page_zoom);
            if user_agent_changed {
                engine.set_user_agent(device.and_then(|device| device.user_agent));
            }
        }
        if user_agent_changed && !self.url.is_empty() {
            self.reload(&Reload, window, cx);
        }
        cx.notify();
    }

    fn toggle_favorite(&mut self, _: &ToggleFavorite, _: &mut Window, cx: &mut Context<Self>) {
        if !self.is_browsing_tab() || self.url.is_empty() {
            return;
        }
        let added = favorites::toggle(self.url.to_string(), self.title.to_string(), cx);
        let message = if added {
            t!("Added to favorites.")
        } else {
            t!("Removed from favorites.")
        };
        self.show_toast(message, None, None, cx);
    }

    fn can_emulate_devices(&self) -> bool {
        self.engine
            .as_ref()
            .is_some_and(|engine| engine.can_emulate_devices())
    }

    fn emulate_device(&mut self, _: &EmulateDevice, window: &mut Window, cx: &mut Context<Self>) {
        if self.webview.is_some() || !self.can_emulate_devices() {
            return;
        }
        let view = cx.weak_entity();
        let current = self.device;
        self.workspace
            .update(cx, |workspace, cx| {
                emulation::toggle_modal(view, current, workspace, window, cx)
            })
            .log_err();
    }

    fn focus_address_bar(&mut self, _: &FocusAddressBar, window: &mut Window, cx: &mut App) {
        if self.webview.is_some() {
            return;
        }
        self.address_bar.update(cx, |editor, cx| {
            editor.select_all(&editor::actions::SelectAll, window, cx);
        });
        window.focus(&self.address_bar.focus_handle(cx), cx);
    }

    /// Loads a `localhost` address: in a project on another machine, through a forward of its
    /// port from there.
    fn load_local_address(
        &mut self,
        url: String,
        address: url::Url,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ports = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).project().read(cx).forwarded_ports(cx));
        let (Some(ports), Some(remote_port)) = (ports, address.port_or_known_default()) else {
            if let Some(engine) = self.engine.as_mut() {
                engine.navigate(&url);
            }
            return;
        };
        let forward = remote_ports::forward(&ports, remote_port, cx);
        self.loading = true;
        self.progress = 0.;
        cx.notify();
        self.pending_forward = cx.spawn_in(window, async move |this, cx| {
            let result = forward.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(local_port) => {
                        let local = remote_ports::with_port(&address, local_port);
                        let (local_origin, remote_origin) = (
                            local.origin().ascii_serialization(),
                            address.origin().ascii_serialization(),
                        );
                        if local_origin != remote_origin
                            && !this
                                .forwarded_origins
                                .iter()
                                .any(|(local, _)| *local == local_origin)
                        {
                            this.forwarded_origins.push((local_origin, remote_origin));
                        }
                        if let Some(engine) = this.engine.as_mut() {
                            engine.navigate(local.as_str());
                        }
                    }
                    Err(error) => {
                        this.loading = false;
                        this.load_error = Some(LoadError {
                            url: address.to_string(),
                            description: t!(
                                "Couldn't reach port {port} on the remote machine: {error}",
                                port = remote_port,
                                error = format!("{error:#}")
                            ),
                        });
                    }
                }
                cx.notify();
            })
            .log_err();
        });
    }

    /// The address the tab shows for one the page loaded: the remote one, for a page loaded
    /// through a forward.
    fn shown_address(&self, url: String) -> String {
        for (local, remote) in &self.forwarded_origins {
            if let Some(rest) = url.strip_prefix(local.as_str())
                && (rest.is_empty() || rest.starts_with(['/', '?', '#']))
            {
                return format!("{remote}{rest}");
            }
        }
        url
    }

    fn update_suggestions(&mut self, cx: &mut Context<Self>) {
        if !self.is_browsing_tab() {
            return;
        }
        let query = self.address_bar.read(cx).text(cx);
        let suggestions = history::suggestions(&query, cx);
        self._suggestions_task = cx.spawn(async move |this, cx| {
            let suggestions = suggestions.await;
            this.update(cx, |this, cx| {
                this.suggestions = suggestions;
                this.selected_suggestion = None;
                cx.notify();
            })
            .log_err();
        });
    }

    fn clear_suggestions(&mut self, cx: &mut Context<Self>) {
        self._suggestions_task = Task::ready(());
        if !self.suggestions.is_empty() {
            self.suggestions.clear();
            self.selected_suggestion = None;
            cx.notify();
        }
    }

    /// Moves the selection through the suggestions, when there are any, in place of the
    /// address bar's own handling of the key.
    fn select_suggestion(&mut self, next: bool, cx: &mut Context<Self>) {
        let count = self.suggestions.len();
        if count == 0 {
            return;
        }
        cx.stop_propagation();
        self.selected_suggestion = Some(match (self.selected_suggestion, next) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(index), true) => (index + 1) % count,
            (Some(index), false) => (index + count - 1) % count,
        });
        cx.notify();
    }

    fn open_suggestion(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(suggestion) = self.suggestions.get(index) {
            let url = suggestion.url.clone();
            window.focus(&self.focus_handle, cx);
            self.navigate(&url, window, cx);
        }
    }

    fn render_suggestions(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.suggestions.is_empty() {
            return None;
        }
        let items = self
            .suggestions
            .iter()
            .enumerate()
            .map(|(index, suggestion)| {
                let title = if suggestion.title.is_empty() {
                    suggestion.url.clone()
                } else {
                    suggestion.title.clone()
                };
                ListItem::new(("browser-suggestion", index))
                    .inset(true)
                    .spacing(ListItemSpacing::Sparse)
                    .toggle_state(self.selected_suggestion == Some(index))
                    .start_slot(
                        Icon::new(if suggestion.favorite {
                            IconName::Star
                        } else {
                            IconName::HistoryRerun
                        })
                        .color(Color::Muted)
                        .size(IconSize::Small),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .overflow_hidden()
                            .child(Label::new(title).truncate())
                            .child(
                                Label::new(suggestion.url.clone())
                                    .color(Color::Muted)
                                    .size(LabelSize::Small)
                                    .truncate(),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_suggestion(index, window, cx)
                    }))
            })
            .collect::<Vec<_>>();
        Some(deferred(
            anchored().snap_to_window().child(
                v_flex()
                    .id("browser-suggestions")
                    .occlude()
                    .mt_1()
                    .min_w(rems(24.))
                    .max_w(rems(48.))
                    .p_1()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .bg(cx.theme().colors().elevated_surface_background)
                    .shadow_md()
                    .children(items),
            ),
        ))
    }

    fn confirm_address(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.selected_suggestion {
            self.open_suggestion(index, window, cx);
            return;
        }
        let input = self.address_bar.read(cx).text(cx);
        if input.trim().is_empty() {
            return;
        }
        window.focus(&self.focus_handle, cx);
        self.navigate(&input, window, cx);
    }

    fn content_painted(
        &mut self,
        bounds: Bounds<Pixels>,
        device_scale: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.shown {
            self.restore_webview(window, cx);
        }
        let page_zoom = self.zoom * device_scale;
        let Some(engine) = self.engine.as_mut() else {
            return;
        };
        if self.device_scale != device_scale {
            self.device_scale = device_scale;
            engine.set_zoom(page_zoom);
        }
        // A window zoom changes where the engine's view goes even if the logical bounds stay.
        if self.content_bounds != Some(bounds) || self.window_zoom != window.zoom() {
            self.content_bounds = Some(bounds);
            self.window_zoom = window.zoom();
            engine.set_bounds(bounds, window);
        }
        if !self.shown {
            self.shown = true;
            engine.set_visible(true);
            if let Some(url) = self.deferred_url.take() {
                cx.defer_in(window, move |this, window, cx| {
                    this.navigate(&url, window, cx)
                });
            }
            // A dialog that arrived while the tab was hidden takes the keyboard once it shows.
            if !self.dialogs.is_empty() {
                cx.defer_in(window, |this, window, cx| this.focus_dialog(window, cx));
            }
        }
    }

    /// Goes on with the page in a tab for another window, which leaves this one without a page.
    fn move_to_window(
        &mut self,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Self> {
        let file = self.file.take().map(|(file, _)| file);
        // The engine put its view in this window, so there the page has to load again.
        if self.shows_native_view() {
            let url = self.url.to_string();
            return cx.new(|cx| {
                let mut moved = Self::new(None, self.storage.clone(), workspace, window, cx);
                moved.auto_reload_override = self.auto_reload_override;
                for script in &self.startup_scripts {
                    moved.add_startup_script(script);
                }
                moved.set_zoom(self.zoom, cx);
                if !url.is_empty() {
                    moved.navigate(&url, window, cx);
                }
                if let Some(file) = file {
                    moved.show_file(file, cx);
                }
                moved
            });
        }

        self._event_task = Task::ready(());
        self._request_task = Task::ready(());
        self.hide();
        // Dropping what the page asks answers it.
        self.dialogs.clear();
        let mut engine = self.engine.take();
        if let Some(engine) = engine.as_mut() {
            if self.script_dialog.take().is_some() {
                engine.answer_dialog(false, None);
            }
            if self.find_bar.take().is_some() {
                engine.stop_finding();
            }
        }
        let engine = engine.ok_or_else(|| self.engine_error.take().unwrap_or_default());
        let moved = cx.new(|cx| {
            let (_, no_streams) = engine_channels();
            let mut moved = Self::with_engine(engine, no_streams, workspace, window, cx);
            moved.streams = self.streams.clone();
            (moved._event_task, moved._request_task) =
                Self::listen(moved.streams.clone(), window, cx);
            moved.title = self.title.clone();
            moved.url = self.url.clone();
            moved.loading = self.loading;
            moved.progress = self.progress;
            moved.can_go_back = self.can_go_back;
            moved.can_go_forward = self.can_go_forward;
            moved.crash = self.crash.take();
            moved.load_error = self.load_error.take();
            moved.zoom = self.zoom;
            moved.zoom_percent = self.zoom_percent;
            moved.device = self.device;
            moved.device_scale = self.device_scale;
            moved.favicon = self.favicon.clone();
            moved.auto_reload_override = self.auto_reload_override;
            moved.storage = self.storage.clone();
            moved.forwarded_origins = std::mem::take(&mut self.forwarded_origins);
            moved.startup_scripts = std::mem::take(&mut self.startup_scripts);
            moved.deferred_url = self.deferred_url.take();
            moved.downloads = std::mem::take(&mut self.downloads);
            moved.dismissed_downloads = std::mem::take(&mut self.dismissed_downloads);
            moved.is_dev_tools = self.is_dev_tools;
            moved.dev_tools = self.dev_tools.take();
            moved.inspected_page = self.inspected_page.take();
            moved.address_bar.update(cx, |editor, cx| {
                editor.set_text(self.url.clone(), window, cx)
            });
            if let Some(file) = file {
                moved.show_file(file, cx);
            }
            cx.defer_in(window, |moved, _, cx| moved.update_auto_reload(cx));
            moved
        });
        let (dev_tools, inspected_page) = {
            let moved = moved.read(cx);
            (moved.dev_tools.clone(), moved.inspected_page.clone())
        };
        if let Some(tools) = dev_tools.and_then(|tools| tools.upgrade()) {
            tools.update(cx, |tools, _| {
                tools.inspected_page = Some(moved.downgrade())
            });
        }
        if let Some(page) = inspected_page.and_then(|page| page.upgrade()) {
            page.update(cx, |page, _| page.dev_tools = Some(moved.downgrade()));
        }
        moved
    }

    fn hide(&mut self) {
        self.shown = false;
        if let Some(engine) = self.engine.as_mut() {
            engine.set_visible(false);
        }
    }

    fn shows_native_view(&self) -> bool {
        self.engine
            .as_ref()
            .is_some_and(|engine| engine.shows_native_view())
    }

    fn send_input(&mut self, input: BrowserInput) {
        if let Some(engine) = self.engine.as_mut() {
            engine.handle_input(input);
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.send_input(BrowserInput::MouseUp {
            position: self.content_position(event.position),
            button: event.button,
        });
    }

    fn content_position(&self, position: Point<Pixels>) -> Point<Pixels> {
        self.content_bounds
            .map_or(position, |bounds| position - bounds.origin)
    }

    fn render_agent_banner(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .bg(cx.theme().colors().element_background)
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Icon::new(IconName::Sparkle)
                    .size(IconSize::Small)
                    .color(Color::Accent),
            )
            .child(
                Label::new(t!(
                    "An agent is using this page, in storage apart from your logins."
                ))
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .child(div().flex_1())
            .child(
                Button::new("browser-take-over", t!("Take Over"))
                    .label_size(LabelSize::Small)
                    .tooltip(Tooltip::text(t!("Stop the agent from using this page.")))
                    .on_click(cx.listener(|this, _, _, cx| this.take_over(cx))),
            )
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let reload = if self.loading {
            IconButton::new("browser-stop", IconName::Close).tooltip(Tooltip::text(t!("Stop")))
        } else {
            IconButton::new("browser-reload", IconName::RotateCw)
                .tooltip(Tooltip::text(t!("Reload")))
        };
        h_flex()
            .gap_1()
            .px_1()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                IconButton::new("browser-back", IconName::ArrowLeft)
                    .disabled(!self.can_go_back)
                    .tooltip(Tooltip::text(t!("Back")))
                    .on_click(cx.listener(|this, _, window, cx| this.go_back(&GoBack, window, cx))),
            )
            .child(
                IconButton::new("browser-forward", IconName::ArrowRight)
                    .disabled(!self.can_go_forward)
                    .tooltip(Tooltip::text(t!("Forward")))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.go_forward(&GoForward, window, cx)),
                    ),
            )
            .child(
                reload
                    .on_click(cx.listener(|this, _, window, cx| this.reload(&Reload, window, cx))),
            )
            .child(
                div()
                    .flex_1()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .bg(cx.theme().colors().editor_background)
                    .on_action(cx.listener(Self::confirm_address))
                    .capture_action(
                        cx.listener(|this, _: &wu_actions::editor::MoveDown, _, cx| {
                            this.select_suggestion(true, cx)
                        }),
                    )
                    .capture_action(cx.listener(|this, _: &wu_actions::editor::MoveUp, _, cx| {
                        this.select_suggestion(false, cx)
                    }))
                    .capture_action(cx.listener(|this, _: &editor::actions::Cancel, _, cx| {
                        if !this.suggestions.is_empty() {
                            cx.stop_propagation();
                            this.clear_suggestions(cx);
                        }
                    }))
                    .child(self.address_bar.clone())
                    .children(self.render_suggestions(cx)),
            )
            .when(is_web_page(&self.url), |this| {
                this.child(
                    IconButton::new("browser-open-externally", IconName::ArrowUpRight)
                        .tooltip(Tooltip::text(t!("Open in System Browser")))
                        .on_click(cx.listener(|this, _, _, cx| cx.open_url(&this.url))),
                )
            })
            .when_some(self.device, |this, device| {
                this.child(
                    Button::new("browser-device", device.name)
                        .start_icon(Icon::new(IconName::Close).size(IconSize::XSmall))
                        .tooltip(Tooltip::text(t!("Show at the Tab's Own Size")))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.emulate(None, window, cx)),
                        ),
                )
            })
            .when(self.zoom_percent != self.default_zoom_percent(cx), |this| {
                this.child(
                    Button::new("browser-zoom", format!("{}%", self.zoom_percent))
                        .label_size(LabelSize::Small)
                        .tooltip(Tooltip::for_action_title(t!("Reset Zoom"), &ResetZoom))
                        .on_click(cx.listener(|this, _, _, cx| this.zoom(ZoomChange::Reset, cx))),
                )
            })
            .when(self.is_browsing_tab() && !self.url.is_empty(), |this| {
                let favorite = favorites::is_favorite(&self.url, cx);
                this.child(
                    IconButton::new("browser-favorite", IconName::Star)
                        .toggle_state(favorite)
                        .selected_icon_color(Color::Accent)
                        .tooltip(Tooltip::text(if favorite {
                            t!("Remove from Favorites")
                        } else {
                            t!("Add to Favorites")
                        }))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_favorite(&ToggleFavorite, window, cx)
                        })),
                )
            })
            .child(self.render_menu())
    }

    fn render_menu(&self) -> impl IntoElement {
        let focus_handle = self.focus_handle.clone();
        let auto_reload = self.auto_reload.is_some();
        let agent_page = self.agent.is_some();
        let can_emulate_devices = self.can_emulate_devices();
        PopoverMenu::new("browser-menu")
            .trigger(
                IconButton::new("browser-menu-button", IconName::Ellipsis)
                    .tooltip(Tooltip::text(t!("More"))),
            )
            .menu(move |window, cx| {
                let focus_handle = focus_handle.clone();
                let chat_actions = cx.has_global::<ChatActions>();
                Some(ContextMenu::build(window, cx, |menu, _, _| {
                    menu.context(focus_handle)
                        .action(t!("Hard Reload"), Box::new(HardReload))
                        .action(
                            t!("Open in Default Browser"),
                            Box::new(OpenInDefaultBrowser),
                        )
                        .when(can_emulate_devices, |menu| {
                            menu.action(t!("Emulate Device…"), Box::new(EmulateDevice))
                        })
                        .when(!agent_page, |menu| {
                            menu.action(t!("Clear Browsing Data"), Box::new(ClearBrowsingData))
                        })
                        .toggleable_entry(
                            t!("Reload When Files Change"),
                            auto_reload,
                            IconPosition::Start,
                            Some(Box::new(ToggleAutoReload)),
                            |window, cx| window.dispatch_action(Box::new(ToggleAutoReload), cx),
                        )
                        .when(chat_actions, |menu| {
                            menu.separator()
                                .action(t!("Add Screenshot to Chat"), Box::new(AddScreenshotToChat))
                                .action(
                                    t!("Add Area Screenshot to Chat"),
                                    Box::new(AddAreaScreenshotToChat),
                                )
                                .action(t!("Comment on Elements"), Box::new(CommentOnElements))
                                .action(t!("Add Element to Chat"), Box::new(AddElementToChat))
                                .when(agent_page, |menu| {
                                    menu.action(
                                        t!("Add Console Logs to Chat"),
                                        Box::new(AddConsoleLogsToChat),
                                    )
                                })
                        })
                        .separator()
                        .action(t!("Zoom In"), Box::new(ZoomIn))
                        .action(t!("Zoom Out"), Box::new(ZoomOut))
                        .action(t!("Reset Zoom"), Box::new(ResetZoom))
                }))
            })
            .anchor(gpui::Anchor::TopRight)
    }

    fn render_message(&self, message: SharedString) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(Label::new(message).color(Color::Muted))
    }

    /// A page in place of one that failed to load or whose process stopped, with a button that
    /// tries again.
    fn render_error_page(
        &self,
        title: SharedString,
        details: Vec<SharedString>,
        button_label: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                v_flex()
                    .max_w(px(480.))
                    .gap_2()
                    .p_4()
                    .child(Headline::new(title).size(HeadlineSize::Small))
                    .children(
                        details
                            .into_iter()
                            .map(|detail| Label::new(detail).color(Color::Muted)),
                    )
                    .child(
                        h_flex().pt_2().child(
                            Button::new("browser-try-again", button_label)
                                .style(ButtonStyle::Filled)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reload(&Reload, window, cx)
                                })),
                        ),
                    ),
            )
    }
}

impl BrowserView {
    /// What covers the page, if it can't be shown.
    fn overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if let Some(error) = &self.engine_error {
            return Some(self.render_message(error.clone()).into_any_element());
        }
        if let Some(reason) = &self.crash {
            return Some(
                self.render_error_page(
                    t!("This page stopped working"),
                    vec![reason.clone()],
                    t!("Reload"),
                    cx,
                )
                .into_any_element(),
            );
        }
        if self.shows_welcome_page() {
            return Some(self.render_welcome_page(cx).into_any_element());
        }
        let error = self.load_error.as_ref()?;
        Some(
            self.render_error_page(
                t!("Can't open this page"),
                vec![error.description.clone(), error.url.clone().into()],
                t!("Try Again"),
                cx,
            )
            .into_any_element(),
        )
    }
}

impl BrowserView {
    /// Whether the tab shows the welcome page: it's a browsing tab with no page yet.
    fn shows_welcome_page(&self) -> bool {
        self.is_browsing_tab()
            && !self.is_dev_tools
            && self.url.is_empty()
            && !self.loading
            && self.load_error.is_none()
    }

    fn render_welcome_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let chat_actions = cx.has_global::<ChatActions>();
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                v_flex()
                    .max_w(px(480.))
                    .gap_2()
                    .p_4()
                    .items_center()
                    .child(
                        Icon::new(IconName::Public)
                            .size(IconSize::XLarge)
                            .color(Color::Muted),
                    )
                    .child(Headline::new(t!("Browser")).size(HeadlineSize::Small))
                    .child(Label::new(t!("Enter a URL above to get started.")).color(Color::Muted))
                    .when(chat_actions, |this| {
                        this.child(
                            Label::new(t!(
                                "Use Add Element to Chat to reference UI elements in chat prompts."
                            ))
                            .color(Color::Muted),
                        )
                    }),
            )
    }
}

/// A rectangle the user is dragging over the page, for an area screenshot.
struct AreaSelection {
    start: Option<Point<Pixels>>,
    end: Option<Point<Pixels>>,
    done: oneshot::Sender<Option<Bounds<f32>>>,
}

impl Drop for BrowserView {
    fn drop(&mut self) {
        self.hide();
    }
}

impl Render for BrowserView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let frame = self.engine.as_mut().and_then(|engine| engine.frame());
        let shows_native_view = self.shows_native_view();
        let this = cx.weak_entity();
        let view = cx.entity();
        let focus_handle = self.focus_handle.clone();
        let device = self.device;
        let content = canvas(
            move |bounds, window, _| {
                let (bounds, _) = emulation::device_frame(bounds, device);
                shows_native_view
                    .then(|| window.insert_hitbox(bounds, HitboxBehavior::NativeViewHole))
            },
            move |bounds,
                  #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] hole,
                  window,
                  cx| {
                let (bounds, device_scale) = emulation::device_frame(bounds, device);
                #[cfg(target_os = "macos")]
                if let Some(frame) = frame {
                    window.paint_surface(bounds, frame);
                }
                #[cfg(not(target_os = "macos"))]
                if let Some(frame) = frame {
                    window.paint_surface_frame(bounds, frame);
                }
                if let Some(hole) = &hole {
                    window.paint_native_view_hole(hole);
                }
                if !shows_native_view {
                    window.handle_input(&focus_handle, ElementInputHandler::new(bounds, view), cx);
                }
                this.update(cx, |this, cx| {
                    this.content_painted(bounds, device_scale, window, cx)
                })
                .log_err();
            },
        )
        .size_full();

        let progress = (self.loading).then(|| {
            div()
                .h(px(2.))
                .w(relative(self.progress.max(0.05)))
                .bg(cx.theme().colors().text_accent)
        });

        v_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .key_context("Browser")
            .on_action(cx.listener(Self::go_back))
            .on_action(cx.listener(Self::go_forward))
            .on_action(cx.listener(Self::reload))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| this.zoom(ZoomChange::In, cx)))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| this.zoom(ZoomChange::Out, cx)))
            .on_action(cx.listener(|this, _: &ResetZoom, _, cx| this.zoom(ZoomChange::Reset, cx)))
            .on_action(cx.listener(Self::toggle_dev_tools))
            .on_action(cx.listener(Self::open_find_bar))
            .on_action(cx.listener(Self::find_next))
            .on_action(cx.listener(Self::find_previous))
            .on_action(cx.listener(Self::hard_reload))
            .on_action(cx.listener(Self::clear_browsing_data))
            .on_action(cx.listener(Self::emulate_device))
            .on_action(cx.listener(Self::toggle_favorite))
            .on_action(cx.listener(Self::toggle_auto_reload))
            .on_action(cx.listener(Self::open_in_default_browser))
            .on_action(cx.listener(Self::duplicate_tab))
            .on_action(cx.listener(Self::toggle_commenting))
            .on_action(cx.listener(Self::close_all_tabs_in_pane))
            .on_action(
                cx.listener(|this, action, window, cx| this.focus_address_bar(action, window, cx)),
            )
            // Keys go to the focused element and those around it, which includes the address bar's.
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.area_selection.is_some() {
                    if event.keystroke.key == "escape" {
                        this.finish_area_selection(None, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                // A key that ends a composition, such as the one after a dead key, comes as
                // committed text too.
                let commits =
                    this.composition_length.is_some() && event.keystroke.key_char.is_some();
                if this.focus_handle.is_focused(window) && !commits {
                    this.send_input(BrowserInput::KeyDown {
                        keystroke: event.keystroke.clone(),
                    });
                    // Or the platform would hand over the key's text again.
                    if !this.shows_native_view() {
                        cx.stop_propagation();
                    }
                }
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, window, _| {
                if this.focus_handle.is_focused(window) {
                    this.send_input(BrowserInput::KeyUp {
                        keystroke: event.keystroke.clone(),
                    });
                }
            }))
            .when(
                !self.is_dev_tools && self.webview.is_none() && !self.shows_file(cx),
                |this| this.child(self.render_toolbar(cx)),
            )
            .children(self.render_find_bar(cx))
            .children(self.render_unplayable_file(cx))
            .when(self.webview.is_none(), |this| {
                this.child(div().h(px(2.)).w_full().children(progress))
            })
            .when(self.agent.is_some(), |this| {
                this.child(self.render_agent_banner(cx))
            })
            .child(
                div()
                    .id("browser-content")
                    .flex_1()
                    .w_full()
                    .relative()
                    // A web view follows the theme, so it starts in the editor's color rather
                    // than flashing white.
                    .map(|this| match &self.webview {
                        Some(_) => this.bg(cx.theme().colors().editor_background),
                        None if self.device.is_some() => {
                            this.bg(cx.theme().colors().panel_background)
                        }
                        None => this.bg(gpui::white()),
                    })
                    .cursor(self.cursor)
                    .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        if let Some(engine) = this.engine.as_mut() {
                            engine.focus(window);
                        }
                        this.composition_bounds = Bounds::new(
                            this.content_position(event.position),
                            size(px(1.), window.line_height()),
                        );
                        this.send_input(BrowserInput::MouseDown {
                            position: this.content_position(event.position),
                            button: event.button,
                            click_count: event.click_count,
                        });
                    }))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
                    .on_mouse_up(MouseButton::Middle, cx.listener(Self::mouse_up))
                    .on_mouse_up(MouseButton::Right, cx.listener(Self::mouse_up))
                    .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, _| {
                        this.send_input(BrowserInput::MouseMove {
                            position: this.content_position(event.position),
                        });
                    }))
                    .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, window, _| {
                        this.send_input(BrowserInput::Scroll {
                            position: this.content_position(event.position),
                            delta: event.delta.pixel_delta(window.line_height()),
                        });
                    }))
                    .child(content)
                    .when(!self.tooltip.is_empty(), |this| {
                        this.child(
                            div()
                                .id(("browser-tooltip", self.tooltip_generation))
                                .absolute()
                                .inset_0()
                                .tooltip(Tooltip::text(self.tooltip.clone())),
                        )
                    })
                    .children(self.render_script_dialog(cx))
                    .when_some(self.dialogs.front(), |this, dialog| {
                        this.child(self.render_dialog(dialog, cx))
                    })
                    .children(self.render_area_selection(cx))
                    .children(self.render_element_comments(cx))
                    .when_some(self.overlay(cx), |this, overlay| {
                        this.child(
                            div()
                                .id("browser-overlay")
                                .absolute()
                                .inset_0()
                                .bg(cx.theme().colors().editor_background)
                                // Only hitboxes that block the mouse keep clicks from the page
                                // drawn below the window.
                                .occlude()
                                .child(overlay),
                        )
                    }),
            )
            .children(self.render_downloads(cx))
            .children(self.page_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

/// Text from input methods, for engines that draw frames. Keys go to the engine themselves, and
/// what the page's fields contain isn't known here.
impl EntityInputHandler for BrowserView {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.composition_length.unwrap_or_default();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.composition_length.map(|length| 0..length)
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        if self.composition_length.take().is_some()
            && let Some(engine) = self.engine.as_mut()
        {
            engine.finish_composing();
        }
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        let was_composing = self.composition_length.take().is_some();
        if (was_composing || !text.is_empty())
            && let Some(engine) = self.engine.as_mut()
        {
            engine.commit_text(text);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        let length = text.encode_utf16().count();
        self.composition_length = (length > 0).then_some(length);
        if let Some(engine) = self.engine.as_mut() {
            engine.compose_text(text, selection.unwrap_or(length..length));
        }
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(self.composition_bounds + element_bounds.origin)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl EventEmitter<BrowserViewEvent> for BrowserView {}

impl EventEmitter<SearchEvent> for BrowserView {}

/// Matches are kept by the find script in the page; the item only knows their number.
impl SearchableItem for BrowserView {
    type Match = usize;

    fn supported_options(&self) -> SearchOptions {
        SearchOptions {
            case: true,
            word: true,
            regex: true,
            replacement: false,
            selection: false,
            select_all: false,
            find_in_results: false,
        }
    }

    fn search_bar_visibility_changed(
        &mut self,
        visible: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.search_bar_shown = visible;
        if !visible {
            self.clear_matches(window, cx);
        }
    }

    fn clear_matches(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.run_find_script("clear()");
    }

    fn update_matches(
        &mut self,
        _: &[Self::Match],
        active_match_index: Option<usize>,
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        if let Some(index) = active_match_index {
            self.run_find_script(&format!("activate({index})"));
        }
    }

    fn query_suggestion(
        &mut self,
        _: Option<settings::SeedQuerySetting>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> String {
        String::new()
    }

    fn activate_match(
        &mut self,
        index: usize,
        _: &[Self::Match],
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.run_find_script(&format!("activate({index})"));
    }

    fn select_matches(
        &mut self,
        _: &[Self::Match],
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn replace(
        &mut self,
        _: &Self::Match,
        _: &project::search::SearchQuery,
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn find_matches(
        &mut self,
        query: std::sync::Arc<project::search::SearchQuery>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Vec<Self::Match>> {
        let query = serde_json::json!({
            "text": query.as_str(),
            "caseSensitive": query.case_sensitive(),
            "wholeWord": query.whole_word(),
            "regex": query.is_regex(),
        });
        let Some(result) = self.run_find_script(&format!("search({query})")) else {
            return Task::ready(Vec::new());
        };
        cx.background_spawn(async move {
            let count = match result.await {
                Ok(Ok(count)) => count.as_u64().unwrap_or(0),
                Ok(Err(error)) => {
                    log::error!("could not search the page: {error:#}");
                    0
                }
                Err(_) => 0,
            };
            (0..count as usize).collect()
        })
    }

    fn active_match_index(
        &mut self,
        _: Direction,
        matches: &[Self::Match],
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        (!matches.is_empty()).then_some(0)
    }
}

impl Focusable for BrowserView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SerializableItem for BrowserView {
    fn serialized_item_kind() -> &'static str {
        "BrowserView"
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let db = BrowserDb::global(cx);
        workspace::delete_unloaded_items(alive_items, workspace_id, "browser_tabs", &db, cx)
    }

    fn deserialize(
        _project: Entity<project::Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        if !is_enabled(cx) {
            return Task::ready(Err(anyhow::anyhow!("the browser is turned off")));
        }
        let db = BrowserDb::global(cx);
        window.spawn(cx, async move |cx| {
            let (url, title) = db
                .get_browser_tab(item_id, workspace_id)?
                .context("no browser tab to restore")?;
            cx.update(|window, cx| {
                let storage =
                    PageStorage::for_workspace(Some(workspace_id), workspace.entity_id(), cx);
                cx.new(|cx| {
                    let mut view = BrowserView::new(None, storage, workspace, window, cx);
                    view.title = title.into();
                    if !url.is_empty() {
                        view.url = url.clone().into();
                        view.address_bar
                            .update(cx, |editor, cx| editor.set_text(url.as_str(), window, cx));
                        view.deferred_url = Some(url);
                    }
                    view
                })
            })
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        // Developer tools belong to their page and close with it, a web view's owner recreates
        // it, and an agent's tab belongs to a run that is over.
        if self.is_dev_tools
            || self.webview.is_some()
            || self.agent.is_some()
            || self.file.is_some()
        {
            return None;
        }
        let workspace_id = workspace.database_id()?;
        let db = BrowserDb::global(cx);
        let url = self.url.to_string();
        let title = self.title.to_string();
        Some(cx.background_spawn(async move {
            db.save_browser_tab(item_id, workspace_id, url, title).await
        }))
    }

    fn should_serialize(&self, event: &Self::Event) -> bool {
        self.webview.is_none() && matches!(event, BrowserViewEvent::TitleChanged)
    }
}

mod persistence {
    use db::{query, sqlez::domain::Domain, sqlez_macros::sql};
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    pub struct BrowserDb(db::sqlez::thread_safe_connection::ThreadSafeConnection);

    impl Domain for BrowserDb {
        const NAME: &str = stringify!(BrowserDb);

        const MIGRATIONS: &[&str] = &[
            sql!(
                CREATE TABLE browser_tabs (
                    workspace_id INTEGER,
                    item_id INTEGER UNIQUE,
                    url TEXT NOT NULL,
                    title TEXT NOT NULL,

                    PRIMARY KEY(workspace_id, item_id),
                    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                    ON DELETE CASCADE
                ) STRICT;
            ),
            sql!(
                CREATE TABLE site_permissions (
                    origin TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    allowed INTEGER NOT NULL,

                    PRIMARY KEY(origin, kind)
                ) STRICT;
                CREATE TABLE certificate_exceptions (
                    host TEXT NOT NULL,
                    fingerprint TEXT NOT NULL,
                    accepted_at INTEGER NOT NULL,

                    PRIMARY KEY(host, fingerprint)
                ) STRICT;
            ),
            sql!(
                CREATE TABLE browser_history (
                    url TEXT NOT NULL PRIMARY KEY,
                    title TEXT NOT NULL,
                    last_visit INTEGER NOT NULL,
                    visit_count INTEGER NOT NULL
                ) STRICT;
                CREATE INDEX browser_history_by_last_visit ON browser_history(last_visit);
            ),
        ];
    }

    db::static_connection!(BrowserDb, [WorkspaceDb]);

    impl BrowserDb {
        query! {
            pub async fn save_browser_tab(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                url: String,
                title: String
            ) -> Result<()> {
                INSERT OR REPLACE INTO browser_tabs(item_id, workspace_id, url, title)
                VALUES (?, ?, ?, ?)
            }
        }

        query! {
            pub async fn record_visit(url: String, title: String, time: i64) -> Result<()> {
                INSERT INTO browser_history(url, title, last_visit, visit_count)
                VALUES (?1, ?2, ?3, 1)
                ON CONFLICT(url) DO UPDATE SET
                    last_visit = excluded.last_visit,
                    visit_count = visit_count + 1
            }
        }

        query! {
            pub async fn set_history_title(url: String, title: String, time: i64) -> Result<()> {
                INSERT INTO browser_history(url, title, last_visit, visit_count)
                VALUES (?1, ?2, ?3, 0)
                ON CONFLICT(url) DO UPDATE SET title = excluded.title
            }
        }

        query! {
            pub async fn trim_history(max_entries: i64) -> Result<()> {
                DELETE FROM browser_history WHERE url NOT IN (
                    SELECT url FROM browser_history ORDER BY last_visit DESC LIMIT ?
                )
            }
        }

        query! {
            pub fn search_history(pattern: String, limit: i64) -> Result<Vec<(String, String)>> {
                SELECT url, title FROM browser_history
                WHERE lower(url) LIKE ?1 ESCAPE '!' OR lower(title) LIKE ?1 ESCAPE '!'
                ORDER BY last_visit DESC
                LIMIT ?2
            }
        }

        query! {
            pub fn frequent_history(pattern: String, limit: i64) -> Result<Vec<(String, String)>> {
                SELECT url, title FROM browser_history
                WHERE lower(url) LIKE ?1 ESCAPE '!' OR lower(title) LIKE ?1 ESCAPE '!'
                ORDER BY visit_count DESC, last_visit DESC
                LIMIT ?2
            }
        }

        query! {
            pub async fn clear_history() -> Result<()> {
                DELETE FROM browser_history
            }
        }

        query! {
            pub async fn save_site_permission(
                origin: String,
                kind: String,
                allowed: bool
            ) -> Result<()> {
                INSERT OR REPLACE INTO site_permissions(origin, kind, allowed)
                VALUES (?, ?, ?)
            }
        }

        query! {
            pub fn site_permissions() -> Result<Vec<(String, String, bool)>> {
                SELECT origin, kind, allowed FROM site_permissions
            }
        }

        query! {
            pub async fn delete_site_permission(origin: String, kind: String) -> Result<()> {
                DELETE FROM site_permissions WHERE origin = ? AND kind = ?
            }
        }

        query! {
            pub async fn save_certificate_exception(
                host: String,
                fingerprint: String,
                accepted_at: i64
            ) -> Result<()> {
                INSERT OR REPLACE INTO certificate_exceptions(host, fingerprint, accepted_at)
                VALUES (?, ?, ?)
            }
        }

        query! {
            pub fn certificate_exceptions() -> Result<Vec<(String, String, i64)>> {
                SELECT host, fingerprint, accepted_at FROM certificate_exceptions
            }
        }

        query! {
            pub async fn delete_certificate_exception(
                host: String,
                fingerprint: String
            ) -> Result<()> {
                DELETE FROM certificate_exceptions WHERE host = ? AND fingerprint = ?
            }
        }

        query! {
            pub fn get_browser_tab(
                item_id: ItemId,
                workspace_id: WorkspaceId
            ) -> Result<Option<(String, String)>> {
                SELECT url, title
                FROM browser_tabs
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

impl Item for BrowserView {
    type Event = BrowserViewEvent;

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        match event {
            BrowserViewEvent::TitleChanged => f(ItemEvent::UpdateTab),
            BrowserViewEvent::Closed => f(ItemEvent::CloseItem),
            BrowserViewEvent::WebviewMessage(_) => {}
        }
    }

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        if self.is_dev_tools {
            t!("Developer Tools")
        } else if let Some(webview) = &self.webview {
            webview.title.clone()
        } else if let Some((file, _)) = &self.file {
            file.read(cx).file_name()
        } else if !self.title.is_empty() {
            self.title.clone()
        } else if !self.url.is_empty() {
            self.url.clone()
        } else {
            t!("New Tab")
        }
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
    ) {
        if let Some((file, _)) = &self.file {
            f(file.entity_id(), file.read(cx))
        }
    }

    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        if self.file.is_some() {
            ItemBufferKind::Singleton
        } else {
            ItemBufferKind::None
        }
    }

    fn has_deleted_file(&self, cx: &App) -> bool {
        self.file
            .as_ref()
            .is_some_and(|(file, _)| file.read(cx).is_deleted())
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        if let Some((file, _)) = &self.file {
            return file.read(cx).tooltip(cx);
        }
        (!self.url.is_empty()).then(|| self.url.clone())
    }

    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        if self.file.is_some() {
            let title = self.tab_content_text(params.detail.unwrap_or_default(), cx);
            return file_tab_title(&title, params.text_color(), &params);
        }
        let label = Label::new(self.tab_content_text(0, cx))
            .single_line()
            .color(params.text_color());
        let agent_marker = self.agent.is_some().then(|| {
            Icon::new(IconName::Sparkle)
                .size(IconSize::XSmall)
                .color(Color::Accent)
        });
        let Some(favicon) = self.favicon.clone() else {
            return h_flex()
                .gap_1()
                .child(label)
                .children(agent_marker)
                .into_any_element();
        };
        // Drawn here rather than as the tab's icon, which only takes Cheetah's own icons. The
        // slot matches the one panes give tab icons.
        h_flex()
            .gap(px(3.))
            .child(
                h_flex()
                    .flex_none()
                    .size(px(18.))
                    .justify_center()
                    .when(!params.selected, |slot| slot.opacity(0.78))
                    .child(img(favicon).size(px(14.)).with_fallback(|| {
                        Icon::new(IconName::Public)
                            .size(IconSize::Small)
                            .color(Color::Muted)
                            .into_any_element()
                    })),
            )
            .child(label)
            .children(agent_marker)
            .into_any_element()
    }

    fn tab_extra_context_menu_actions(
        &self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Vec<(SharedString, Box<dyn Action>)> {
        if self.is_dev_tools || !(self.is_browsing_tab() || self.agent.is_some()) {
            return Vec::new();
        }
        vec![
            (t!("Duplicate Tab"), Box::new(DuplicateTab)),
            (t!("Close All Browser Tabs"), Box::new(CloseAllTabsInPane)),
        ]
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        if let Some((file, _)) = &self.file {
            return file.read(cx).icon(cx);
        }
        if self.is_dev_tools {
            return Some(Icon::new(IconName::Code));
        }
        if let Some(webview) = &self.webview {
            return Some(Icon::new(webview.icon));
        }
        self.favicon.is_none().then(|| Icon::new(IconName::Public))
    }

    fn window_transfer(&self, _: &App) -> WindowTransfer {
        // What owns a web view or an agent's tab keeps hold of this view.
        if self.webview.is_some()
            || self.agent.is_some()
            || (self.is_dev_tools && self.shows_native_view())
        {
            WindowTransfer::None
        } else {
            WindowTransfer::Move
        }
    }

    fn open_in_window(
        &mut self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        Task::ready(Some(self.move_to_window(workspace.downgrade(), window, cx)))
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.workspace = workspace.weak_handle();
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.answer_script_dialog(false, window, cx);
        self.hide();
        self.schedule_webview_release(cx);
    }

    fn as_searchable(
        &self,
        handle: &Entity<Self>,
        _: &App,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(handle.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::{FakeFs, Fs as _, Project};
    use std::cell::RefCell;
    use util::path;
    use workspace::{AppState, MultiWorkspace};

    #[derive(Default)]
    struct EngineLog {
        calls: Vec<String>,
        stopped: bool,
        /// Makes the engine leave zooming to the tab, as WebKit does.
        cannot_zoom: bool,
        /// Makes the engine leave finding to the pane's search bar, as WebKit does.
        cannot_find: bool,
        stops_to_clear_storage: bool,
        /// Makes file pages read only their own folder, as WebKit does.
        reads_only_the_page_folder: bool,
        tools_events: Option<mpsc::UnboundedSender<BrowserEvent>>,
        events: Option<mpsc::UnboundedSender<BrowserEvent>>,
        requests: Option<mpsc::UnboundedSender<BrowserRequest>>,
        script_results: VecDeque<serde_json::Value>,
        native: bool,
        /// Makes the engine keep its developer tools in a window of its own, as WebKit does.
        inspector_window: bool,
        focus_count: usize,
        bounds: Option<Bounds<Pixels>>,
    }

    struct FakeEngine(Rc<RefCell<EngineLog>>);

    impl BrowserEngine for FakeEngine {
        fn is_running(&self) -> bool {
            !self.0.borrow().stopped
        }
        fn navigate(&mut self, url: &str) {
            self.0.borrow_mut().calls.push(format!("navigate {url}"));
        }
        fn go_back(&mut self) {
            self.0.borrow_mut().calls.push("back".into());
        }
        fn go_forward(&mut self) {
            self.0.borrow_mut().calls.push("forward".into());
        }
        fn reload(&mut self) {
            self.0.borrow_mut().calls.push("reload".into());
        }
        fn stop(&mut self) {
            self.0.borrow_mut().calls.push("stop".into());
        }
        fn set_bounds(&mut self, bounds: Bounds<Pixels>, _: &mut Window) {
            let mut log = self.0.borrow_mut();
            log.calls.push("bounds".into());
            log.bounds = Some(bounds);
        }
        fn set_visible(&mut self, visible: bool) {
            self.0.borrow_mut().calls.push(format!("visible {visible}"));
        }
        fn focus(&mut self, _: &mut Window) {
            self.0.borrow_mut().focus_count += 1;
        }
        fn shows_native_view(&self) -> bool {
            self.0.borrow().native
        }
        fn answer_dialog(&mut self, accept: bool, text: Option<String>) {
            self.0
                .borrow_mut()
                .calls
                .push(format!("answer {accept} {text:?}"));
        }
        fn choose_files(&mut self, paths: Vec<PathBuf>) {
            self.0.borrow_mut().calls.push(format!("files {paths:?}"));
        }
        fn compose_text(&mut self, text: &str, selection: Range<usize>) {
            self.0
                .borrow_mut()
                .calls
                .push(format!("compose {text} {selection:?}"));
        }
        fn commit_text(&mut self, text: &str) {
            self.0.borrow_mut().calls.push(format!("commit {text}"));
        }
        fn can_open_dev_tools(&self) -> bool {
            true
        }
        fn open_dev_tools(
            &mut self,
            inspect_at: Option<Point<Pixels>>,
            channels: EngineChannels,
        ) -> Option<Box<dyn BrowserEngine>> {
            let mut log = self.0.borrow_mut();
            log.calls.push(format!("tools {inspect_at:?}"));
            log.tools_events = Some(channels.events);
            Some(Box::new(FakeEngine(Rc::default())))
        }
        fn inspect(&mut self, _: Point<Pixels>) {
            self.0.borrow_mut().calls.push("inspect".into());
        }
        fn can_zoom(&self) -> bool {
            !self.0.borrow().cannot_zoom
        }
        fn can_emulate_devices(&self) -> bool {
            true
        }
        fn has_inspector_window(&self) -> bool {
            self.0.borrow().inspector_window
        }
        fn toggle_inspector_window(&mut self) {
            self.0.borrow_mut().calls.push("inspector window".into());
        }
        fn inspect_in_window(&mut self) {
            self.0.borrow_mut().calls.push("inspect in window".into());
        }
        fn zoom(&mut self, change: ZoomChange) {
            self.0.borrow_mut().calls.push(format!("zoom {change:?}"));
        }
        fn can_find(&self) -> bool {
            !self.0.borrow().cannot_find
        }
        fn find(&mut self, text: &str, from_match: bool, forward: bool) {
            self.0
                .borrow_mut()
                .calls
                .push(format!("find {text} {from_match} {forward}"));
        }
        fn stop_finding(&mut self) {
            self.0.borrow_mut().calls.push("stop finding".into());
        }
        fn edit(&mut self, edit: PageEdit) {
            self.0.borrow_mut().calls.push(format!("edit {edit:?}"));
        }
        fn cancel_download(&mut self, id: u32) {
            self.0.borrow_mut().calls.push(format!("cancel {id}"));
        }
        fn handle_input(&mut self, input: BrowserInput) {
            if let BrowserInput::KeyDown { keystroke } = input {
                self.0
                    .borrow_mut()
                    .calls
                    .push(format!("key {}", keystroke.key));
            }
        }
        fn set_zoom(&mut self, zoom: f32) {
            self.0.borrow_mut().calls.push(format!("zoom {zoom}"));
        }
        fn set_user_agent(&mut self, user_agent: Option<&str>) {
            let user_agent = user_agent.map_or("default", |user_agent| {
                if user_agent.contains("iPhone") {
                    "iPhone"
                } else {
                    "other"
                }
            });
            self.0
                .borrow_mut()
                .calls
                .push(format!("user agent {user_agent}"));
        }
        fn set_dark_mode(&mut self, dark: Option<bool>) {
            self.0.borrow_mut().calls.push(format!("dark {dark:?}"));
        }
        fn evaluate(&mut self, script: &str, world: ScriptWorld) -> ScriptResult {
            let mut log = self.0.borrow_mut();
            let last_line = script.lines().last().unwrap_or_default();
            log.calls.push(format!("evaluate {world:?} {last_line}"));
            let (done, result) = oneshot::channel();
            done.send(Ok(log.script_results.pop_front().unwrap_or_default()))
                .ok();
            result
        }
    }

    struct FakeProvider(Rc<RefCell<EngineLog>>);

    impl BrowserEngineProvider for FakeProvider {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn create(
            &self,
            channels: EngineChannels,
            _: &mut Window,
            _: &mut App,
        ) -> Result<Box<dyn BrowserEngine>> {
            let mut log = self.0.borrow_mut();
            log.events = Some(channels.events);
            log.requests = Some(channels.requests);
            log.stopped = false;
            drop(log);
            Ok(Box::new(FakeEngine(self.0.clone())))
        }

        fn shows_files(&self) -> bool {
            true
        }

        fn reads_only_the_page_folder(&self) -> bool {
            self.0.borrow().reads_only_the_page_folder
        }

        fn stops_to_clear_storage(&self) -> bool {
            self.0.borrow().stops_to_clear_storage
        }

        fn clear_storage(&self, _: &mut App) -> Task<Result<()>> {
            self.0.borrow_mut().calls.push("clear storage".into());
            Task::ready(Ok(()))
        }

        fn create_private(
            &self,
            channels: EngineChannels,
            partition: &str,
            _: &mut Window,
            _: &mut App,
        ) -> Result<Box<dyn BrowserEngine>> {
            let mut log = self.0.borrow_mut();
            log.calls.push(format!("private {partition}"));
            log.events = Some(channels.events);
            log.requests = Some(channels.requests);
            Ok(Box::new(FakeEngine(self.0.clone())))
        }

        fn create_with_storage(
            &self,
            channels: EngineChannels,
            storage: &PageStorage,
            window: &mut Window,
            cx: &mut App,
        ) -> Result<Box<dyn BrowserEngine>> {
            match storage {
                PageStorage::Named(name) => {
                    let mut log = self.0.borrow_mut();
                    log.calls.push(format!("named {name}"));
                    log.events = Some(channels.events);
                    log.requests = Some(channels.requests);
                    Ok(Box::new(FakeEngine(self.0.clone())))
                }
                PageStorage::Shared => self.create(channels, window, cx),
                PageStorage::Ephemeral(partition) => {
                    self.create_private(channels, partition, window, cx)
                }
                PageStorage::Debugging => anyhow::bail!("no debugging"),
            }
        }

        fn create_webview(
            &self,
            channels: EngineChannels,
            options: &WebviewOptions,
            bootstrap: &WebviewBootstrap,
            _: &mut Window,
            _: &mut App,
        ) -> Result<Box<dyn BrowserEngine>> {
            let mut log = self.0.borrow_mut();
            let state = bootstrap.state.clone().unwrap_or_default();
            log.calls
                .push(format!("webview {} state {state}", options.owner));
            log.events = Some(channels.events);
            log.requests = Some(channels.requests);
            Ok(Box::new(FakeEngine(self.0.clone())))
        }
    }

    fn enable_browser(cx: &mut App) {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.browser.get_or_insert_default().enabled = Some(true);
            });
        });
    }

    fn take_calls(log: &Rc<RefCell<EngineLog>>) -> Vec<String> {
        std::mem::take(&mut log.borrow_mut().calls)
    }

    async fn browser_workspace(
        cx: &mut TestAppContext,
    ) -> (Rc<RefCell<EngineLog>>, Entity<Workspace>, VisualTestContext) {
        let log = Rc::new(RefCell::new(EngineLog::default()));
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            AppState::test(cx);
            editor::init(cx);
            set_engine_provider(FakeProvider(log.clone()), cx);
            enable_browser(cx);
            crate::init(cx);
        });
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = VisualTestContext::from_window(window.into(), cx);
        (log, workspace, cx)
    }

    fn open_page(
        url: &str,
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<BrowserView> {
        workspace.update_in(cx, |workspace, window, cx| {
            open(workspace, Some(url.into()), window, cx);
        });
        cx.run_until_parked();
        workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_item_as::<BrowserView>(cx)
            })
            .unwrap()
    }

    fn states(view: &BrowserView) -> Vec<(u32, DownloadState)> {
        view.downloads
            .iter()
            .map(|download| (download.id, download.state))
            .collect()
    }

    async fn build_workspace(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            AppState::test(cx);
            editor::init(cx);
            command_palette_hooks::init(cx);
            enable_browser(cx);
            crate::init(cx);
        });
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        (workspace, cx)
    }

    #[gpui::test]
    async fn test_links_open_in_the_preferred_browser(cx: &mut TestAppContext) {
        let (workspace, cx) = build_workspace(cx).await;
        let opened_here = |links, url: &str, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                    store.update_user_settings(cx, |content| {
                        content.browser.get_or_insert_default().open_links = Some(links);
                    });
                });
            });
            let count = |cx: &mut VisualTestContext| {
                workspace.read_with(cx, |workspace, cx| {
                    workspace.items_of_type::<BrowserView>(cx).count()
                })
            };
            let previous = count(cx);
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.open_url_or_file(url, None, window, cx);
            });
            cx.run_until_parked();
            let opened_here = count(cx) > previous;
            assert_eq!(cx.opened_url().as_deref() == Some(url), !opened_here);
            opened_here
        };

        assert!(
            !opened_here(BrowserLinks::Always, "https://example.com/", cx),
            "without an engine"
        );
        cx.update(|_, cx| set_engine_provider(FakeProvider(Rc::default()), cx));
        for (links, url, expected) in [
            (BrowserLinks::Never, "http://localhost:1/", false),
            (BrowserLinks::Local, "http://localhost:2/", true),
            (BrowserLinks::Local, "https://example.com/2", false),
            (BrowserLinks::Always, "https://example.com/3", true),
            (BrowserLinks::Always, "mailto:someone@example.com", false),
        ] {
            assert_eq!(opened_here(links, url, cx), expected, "{links:?} {url}");
        }
    }

    #[gpui::test]
    async fn test_pages_open_beside_the_active_tab(cx: &mut TestAppContext) {
        let (workspace, cx) = build_workspace(cx).await;
        cx.update(|_, cx| set_engine_provider(FakeProvider(Rc::default()), cx));
        let page = "http://127.0.0.1:4000/index.html";
        let other = "http://127.0.0.1:4000/other.html";
        workspace.update_in(cx, |workspace, window, cx| {
            open(workspace, Some("https://example.com".into()), window, cx);
        });
        let active_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        for url in [page, other, page] {
            workspace.update_in(cx, |workspace, window, cx| {
                open_beside(workspace, url.into(), url, window, cx);
            });
            cx.run_until_parked();
        }
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.active_pane(), &active_pane);
            let [_, beside] = workspace.panes() else {
                panic!("expected two panes, got {}", workspace.panes().len());
            };
            let beside = beside.read(cx);
            assert_eq!(beside.items_len(), 2);
            let shown = beside.active_item().and_then(|item| item.downcast());
            let shown: Entity<BrowserView> = shown.unwrap();
            assert_eq!(shown.read(cx).url, page);
        });
    }

    #[test]
    fn test_local_pages() {
        for url in [
            "http://localhost:3000/a?b",
            "https://app.localhost/",
            "http://127.0.0.1",
            "http://0.0.0.0:8000",
            "http://[::1]:5173/",
        ] {
            assert!(is_local_page(url), "{url}");
        }
        for url in [
            "https://localhost.example.com",
            "http://192.168.1.5",
            "file:///tmp/a.html",
            "localhost:3000",
        ] {
            assert!(!is_local_page(url), "{url}");
        }
    }

    #[gpui::test]
    async fn test_browser_view_drives_its_engine(cx: &mut TestAppContext) {
        let log = Rc::new(RefCell::new(EngineLog::default()));
        let (workspace, cx) = build_workspace(cx).await;
        cx.update(|_, cx| set_engine_provider(FakeProvider(log.clone()), cx));

        workspace.update_in(cx, |workspace, window, cx| {
            open(workspace, Some("example.com".into()), window, cx);
        });
        cx.run_until_parked();
        let view = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_item_as::<BrowserView>(cx)
            })
            .unwrap();
        assert_eq!(
            take_calls(&log),
            [
                "dark Some(true)",
                "navigate https://example.com",
                "bounds",
                "visible true"
            ]
        );

        let events = log.borrow().events.clone().unwrap();
        events
            .unbounded_send(BrowserEvent::TitleChanged("Example Domain".into()))
            .unwrap();
        events
            .unbounded_send(BrowserEvent::NavigationChanged {
                can_go_back: true,
                can_go_forward: false,
            })
            .unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.tab_content_text(0, cx), "Example Domain");
            assert!(view.can_go_back);
        });

        for tooltip in ["Docs", "Docs", "More"] {
            events
                .unbounded_send(BrowserEvent::TooltipChanged(tooltip.into()))
                .unwrap();
        }
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.tooltip, "More");
            assert_eq!(view.tooltip_generation, 2, "a repeated tooltip stays");
        });

        view.update_in(cx, |view, window, cx| {
            view.go_back(&GoBack, window, cx);
            view.reload(&Reload, window, cx);
        });
        assert_eq!(take_calls(&log), ["back", "reload"]);

        view.update_in(cx, |view, window, cx| {
            window.focus(&view.focus_handle, cx);
        });
        cx.simulate_keystrokes("a");
        assert_eq!(take_calls(&log), ["key a"]);

        let ask = |kind| {
            events
                .unbounded_send(BrowserEvent::DialogRequested(ScriptDialog {
                    kind,
                    url: "https://example.com/".into(),
                    message: "Sure?".into(),
                }))
                .unwrap();
        };
        ask(ScriptDialogKind::Confirm);
        cx.run_until_parked();
        cx.simulate_keystrokes("a");
        cx.dispatch_action(menu::Cancel);
        assert_eq!(
            take_calls(&log),
            ["answer false None"],
            "keys stay out of a page that waits for an answer"
        );
        ask(ScriptDialogKind::Prompt {
            default_text: "old".into(),
        });
        cx.run_until_parked();
        cx.simulate_input("new");
        cx.dispatch_action(menu::Confirm);
        assert_eq!(take_calls(&log), [r#"answer true Some("new")"#]);
        view.update_in(cx, |view, window, cx| {
            view.navigate("b.example", window, cx)
        });
        ask(ScriptDialogKind::LeavePage { reloading: false });
        cx.run_until_parked();
        cx.dispatch_action(menu::Cancel);
        view.read_with(cx, |view, cx| {
            assert_eq!(view.url, "https://example.com/");
            assert_eq!(view.address_bar.read(cx).text(cx), "https://example.com/");
        });
        assert_eq!(
            take_calls(&log),
            ["navigate https://b.example", "answer false None"]
        );
        ask(ScriptDialogKind::Alert);
        events.unbounded_send(BrowserEvent::DialogClosed).unwrap();
        cx.run_until_parked();
        view.update_in(cx, |view, window, _| {
            assert!(view.script_dialog.is_none());
            assert!(view.focus_handle.is_focused(window));
        });
        assert_eq!(take_calls(&log), Vec::<String>::new());

        for chosen in [Some(vec!["/a.txt".into(), "/b.txt".into()]), None] {
            events
                .unbounded_send(BrowserEvent::FilesRequested(FileRequest::Open {
                    multiple: true,
                }))
                .unwrap();
            cx.run_until_parked();
            cx.simulate_path_prompt_response(|options| {
                assert!(options.files && options.multiple && !options.directories);
                chosen
            });
            cx.run_until_parked();
        }
        assert_eq!(
            take_calls(&log),
            [r#"files ["/a.txt", "/b.txt"]"#, "files []"]
        );

        let download = |id, state| {
            events
                .unbounded_send(BrowserEvent::DownloadChanged(Download {
                    id,
                    path: "/downloads/a.zip".into(),
                    received_bytes: 10,
                    total_bytes: Some(20),
                    state,
                }))
                .unwrap();
        };
        download(1, DownloadState::InProgress);
        download(2, DownloadState::InProgress);
        download(1, DownloadState::Complete);
        cx.run_until_parked();
        view.update_in(cx, |view, _, cx| {
            assert_eq!(
                states(view),
                [(2, DownloadState::InProgress), (1, DownloadState::Complete)]
            );
            view.cancel_download(2);
            view.dismiss_downloads(cx);
        });
        assert!(take_calls(&log).contains(&"cancel 2".to_string()));
        download(2, DownloadState::InProgress);
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert_eq!(states(view), []));
        download(2, DownloadState::Failed);
        download(3, DownloadState::InProgress);
        cx.run_until_parked();

        events
            .unbounded_send(BrowserEvent::MenuRequested(PageMenu {
                edits: vec![PageEdit::Copy],
                ..Default::default()
            }))
            .unwrap();
        cx.run_until_parked();
        take_calls(&log);
        cx.dispatch_action(menu::SelectFirst);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(take_calls(&log), ["edit Copy"]);
        view.update_in(cx, |view, window, _| {
            assert!(view.page_menu.is_none());
            assert!(view.focus_handle.is_focused(window));
        });

        take_calls(&log);
        view.update_in(cx, |view, window, cx| {
            view.replace_and_mark_text_in_range(None, "ni", None, window, cx);
            assert_eq!(view.marked_text_range(window, cx), Some(0..2));
            view.replace_text_in_range(None, "你", window, cx);
            assert_eq!(view.marked_text_range(window, cx), None);
        });
        assert_eq!(take_calls(&log), ["compose ni 2..2", "commit 你"]);
        view.update_in(cx, |view, window, cx| {
            view.replace_and_mark_text_in_range(None, "´", None, window, cx);
        });
        cx.simulate_keystrokes("e x");
        assert_eq!(take_calls(&log), ["compose ´ 1..1", "commit e", "key x"]);

        cx.dispatch_action(ToggleDevTools);
        cx.run_until_parked();
        assert!(take_calls(&log).contains(&"tools None".to_string()));
        let shown = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                (
                    workspace.panes().len(),
                    workspace
                        .active_item(cx)
                        .map(|item| item.tab_content_text(0, cx)),
                )
            })
        };
        assert_eq!(shown(cx), (2, Some("Developer Tools".into())));
        view.update_in(cx, |view, window, cx| {
            view.inspect(Point::default(), window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            shown(cx).0,
            2,
            "tools that are open are used again: {:?}",
            take_calls(&log)
        );
        let tools_events = log.borrow().tools_events.clone().unwrap();
        tools_events.unbounded_send(BrowserEvent::Closed).unwrap();
        // The workspace holds a tab it is about to save until the save runs.
        cx.executor()
            .advance_clock(workspace::SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
        assert_eq!(shown(cx), (1, Some("Example Domain".into())));
        view.update_in(cx, |view, window, cx| {
            assert!(view.dev_tools.as_ref().unwrap().upgrade().is_none());
            window.focus(&view.focus_handle, cx);
        });
        cx.run_until_parked();
        take_calls(&log);

        cx.dispatch_action(ZoomIn);
        cx.dispatch_action(ResetZoom);
        assert_eq!(take_calls(&log), ["zoom In", "zoom Reset"]);

        cx.dispatch_action(Find);
        cx.simulate_input("ab");
        cx.dispatch_action(menu::Confirm);
        cx.dispatch_action(FindPrevious);
        events
            .unbounded_send(BrowserEvent::LoadingChanged(false))
            .unwrap();
        cx.run_until_parked();
        let finds = |calls: Vec<String>| {
            calls
                .into_iter()
                .filter(|call| call.contains("find"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            finds(take_calls(&log)),
            [
                "find a false true",
                "find ab false true",
                "find ab true true",
                "find ab true false",
                "find ab false true"
            ]
        );
        cx.dispatch_action(menu::Cancel);
        assert_eq!(finds(take_calls(&log)), ["stop finding"]);
        view.update_in(cx, |view, window, _| {
            assert!(view.find_bar.is_none());
            assert!(view.focus_handle.is_focused(window));
        });
        cx.run_until_parked();

        view.update_in(cx, |view, window, cx| {
            view.focus_address_bar(&FocusAddressBar, window, cx);
        });
        take_calls(&log);
        cx.simulate_keystrokes("b");
        assert_eq!(
            take_calls(&log),
            Vec::<String>::new(),
            "the address bar's keys stay out of the page"
        );

        let crash = |stopped| {
            let mut log = log.borrow_mut();
            log.stopped = stopped;
            let events = log.events.as_ref().unwrap();
            events
                .unbounded_send(BrowserEvent::Crashed("It stopped.".into()))
                .unwrap();
        };
        crash(false);
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            assert!(view.crash.is_some());
            view.reload(&Reload, window, cx);
            assert!(view.crash.is_none());
        });
        cx.run_until_parked();
        assert_eq!(take_calls(&log), ["reload"]);

        crash(true);
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| view.reload(&Reload, window, cx));
        cx.run_until_parked();
        assert_eq!(
            take_calls(&log),
            [
                "dark Some(true)",
                "navigate https://example.com/",
                "bounds",
                "visible true"
            ],
            "a new engine gets the color scheme and shows the page again"
        );
        view.read_with(cx, |view, _| {
            assert!(view.crash.is_none());
            assert!(!view.can_go_back, "the history went with the old engine");
            assert_eq!(
                states(view),
                [(3, DownloadState::Failed), (2, DownloadState::Failed)]
            );
        });

        let request_tab = |in_background| {
            let events = log.borrow().events.clone().unwrap();
            events
                .unbounded_send(BrowserEvent::TabRequested {
                    url: "https://b.example/".into(),
                    in_background,
                })
                .unwrap();
        };
        let tabs = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                let pane = workspace.active_pane().read(cx);
                (pane.items_len(), pane.active_item_index())
            })
        };
        request_tab(true);
        cx.run_until_parked();
        assert_eq!(
            take_calls(&log),
            ["dark Some(true)", "navigate https://b.example/"]
        );
        assert_eq!(tabs(cx), (2, 0));

        workspace.update_in(cx, |workspace, window, cx| {
            open(workspace, None, window, cx)
        });
        cx.run_until_parked();
        let calls = take_calls(&log);
        assert!(
            calls.contains(&"visible false".to_string()),
            "a tab that is no longer shown hides its page: {calls:?}"
        );
    }

    #[gpui::test]
    async fn test_failed_load_shows_an_error_page_that_retries(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        take_calls(&log);

        let events = log.borrow().events.clone().unwrap();
        events
            .unbounded_send(BrowserEvent::UrlChanged("https://example.com/a".into()))
            .unwrap();
        events
            .unbounded_send(BrowserEvent::LoadFailed {
                url: "https://unreachable.test/".into(),
                description: "A server with the specified hostname could not be found.".into(),
            })
            .unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.load_error.as_ref().unwrap().url,
                "https://unreachable.test/"
            );
        });

        view.update_in(cx, |view, window, cx| view.reload(&Reload, window, cx));
        assert_eq!(take_calls(&log), ["navigate https://unreachable.test/"]);
        view.read_with(cx, |view, _| assert!(view.load_error.is_none()));

        events
            .unbounded_send(BrowserEvent::Crashed("stopped".into()))
            .unwrap();
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| view.reload(&Reload, window, cx));
        assert_eq!(take_calls(&log), ["reload"]);
        view.read_with(cx, |view, _| assert!(view.crash.is_none()));
    }

    #[gpui::test]
    async fn test_agents_tabs_keep_their_storage_apart(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let weak_workspace = cx.weak_entity();
            let view = cx.new(|cx| {
                BrowserView::for_agent(
                    Some("http://localhost:3000".into()),
                    "chat-1".into(),
                    weak_workspace,
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        cx.run_until_parked();
        let calls = take_calls(&log);
        assert_eq!(calls[0], "private agent:chat-1");
        assert!(
            calls.contains(&"navigate http://localhost:3000".to_string()),
            "{calls:?}"
        );
        view.read_with(cx, |view, _| {
            assert_eq!(view.agent_chat().map(|chat| chat.as_ref()), Some("chat-1"))
        });

        // Its links open as the agent's tabs too.
        let requests = log.borrow().requests.clone().unwrap();
        requests
            .unbounded_send(BrowserRequest::OpenInNewTab {
                url: "http://localhost:3000/next".into(),
                background: true,
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(take_calls(&log)[0], "private agent:chat-1");
        let agent_tabs = workspace.read_with(cx, |workspace, cx| {
            workspace
                .items_of_type::<BrowserView>(cx)
                .filter(|view| view.read(cx).agent_chat().is_some())
                .count()
        });
        assert_eq!(agent_tabs, 2);

        // The agent answers the page's questions.
        let (done, answer) = oneshot::channel();
        requests
            .unbounded_send(BrowserRequest::Prompt {
                origin: "localhost".into(),
                message: "Name?".into(),
                default_text: "Ada".into(),
                done,
            })
            .unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.agent_dialog(), Some(("prompt", "Name?".into())))
        });
        let answered = view.update_in(cx, |view, window, cx| {
            view.answer_agent_dialog(true, Some("Grace"), window, cx)
        });
        assert!(answered);
        assert_eq!(answer.await.unwrap(), Some("Grace".to_string()));
        view.read_with(cx, |view, _| assert_eq!(view.agent_dialog(), None));

        view.update(cx, |view, cx| view.take_over(cx));
        view.read_with(cx, |view, _| assert_eq!(view.agent_chat(), None));
    }

    #[gpui::test]
    async fn test_pages_open_new_tabs_next_to_their_opener(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let opener = open_page("example.com", &workspace, cx);
        let requests = log.borrow().requests.clone().unwrap();
        open_page("example.org", &workspace, cx);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&opener, true, true, window, cx);
        });
        let tab_titles = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                let pane = workspace.active_pane().read(cx);
                let titles = pane
                    .items()
                    .map(|item| item.tab_content_text(0, cx).to_string())
                    .collect::<Vec<_>>();
                let active = pane.active_item().unwrap().tab_content_text(0, cx);
                (titles, active.to_string())
            })
        };

        // A link opened with Cmd+click goes in a background tab next to its page.
        requests
            .unbounded_send(BrowserRequest::OpenInNewTab {
                url: "https://example.com/next".into(),
                background: true,
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            tab_titles(cx),
            (
                vec![
                    "https://example.com".to_string(),
                    "https://example.com/next".to_string(),
                    "https://example.org".to_string(),
                ],
                "https://example.com".to_string()
            )
        );

        // A popup the engine made becomes the active tab.
        let (channels, streams) = engine_channels();
        requests
            .unbounded_send(BrowserRequest::NewPage {
                page: EnginePage {
                    engine: Box::new(FakeEngine(log)),
                    streams,
                },
                background: false,
            })
            .unwrap();
        cx.run_until_parked();
        channels
            .events
            .unbounded_send(BrowserEvent::TitleChanged("Sign in".into()))
            .unwrap();
        cx.run_until_parked();
        let (titles, active) = tab_titles(cx);
        assert_eq!(titles[1], "Sign in");
        assert_eq!(active, "Sign in");

        // The popup closes its own tab.
        channels
            .events
            .unbounded_send(BrowserEvent::CloseRequested)
            .unwrap();
        cx.run_until_parked();
        assert!(!tab_titles(cx).0.contains(&"Sign in".to_string()));
    }

    #[gpui::test]
    async fn test_page_dialogs_are_answered_in_order(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        let requests = log.borrow().requests.clone().unwrap();

        let (done, mut confirmed) = oneshot::channel();
        requests
            .unbounded_send(BrowserRequest::Confirm {
                origin: "example.com".into(),
                message: "Leave?".into(),
                done,
            })
            .unwrap();
        let (done, mut prompted) = oneshot::channel();
        requests
            .unbounded_send(BrowserRequest::Prompt {
                origin: "example.com".into(),
                message: "Name?".into(),
                default_text: "Ada".into(),
                done,
            })
            .unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.dialogs.len(), 2);
            assert_eq!(view.dialogs[0].message, "Leave?");
        });

        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(confirmed.try_recv().unwrap(), Some(true));
        view.update_in(cx, |view, window, cx| {
            assert!(matches!(view.dialogs[0].kind, PageDialogKind::Prompt(_)));
            let input = &view.dialogs[0].inputs[0];
            assert!(input.focus_handle(cx).is_focused(window));
            assert_eq!(input.read(cx).text(cx), "Ada");
            input.update(cx, |input, cx| input.set_text("Grace", window, cx));
        });
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(
            prompted.try_recv().unwrap(),
            Some(Some("Grace".to_string()))
        );

        // An unanswered dialog is answered "Cancel" when its tab closes.
        let (done, mut dropped) = oneshot::channel();
        requests
            .unbounded_send(BrowserRequest::Confirm {
                origin: "example.com".into(),
                message: "Stay?".into(),
                done,
            })
            .unwrap();
        cx.run_until_parked();
        drop(view);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                pane.close_active_item(&Default::default(), window, cx)
                    .detach();
            });
        });
        cx.run_until_parked();
        assert!(dropped.try_recv().is_err());
    }

    #[gpui::test]
    async fn test_login_and_certificate_dialogs(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        let requests = log.borrow().requests.clone().unwrap();

        let (done, mut login) = oneshot::channel();
        requests
            .unbounded_send(BrowserRequest::Credentials {
                host: "intranet.test".into(),
                realm: Some("Staff".into()),
                retry: false,
                done,
            })
            .unwrap();
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            let inputs = view.dialogs[0].inputs.clone();
            inputs[0].update(cx, |input, cx| input.set_text("ada", window, cx));
            inputs[1].update(cx, |input, cx| input.set_text("secret", window, cx));
        });
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(
            login.try_recv().unwrap(),
            Some(Some(("ada".to_string(), "secret".to_string())))
        );

        // Enter goes back from an untrusted site; only the button goes ahead.
        let (done, mut proceed) = oneshot::channel();
        requests
            .unbounded_send(BrowserRequest::UntrustedCertificate {
                host: "self-signed.test".into(),
                fingerprint: "ab12".into(),
                reason: "It is self-signed.".into(),
                done,
            })
            .unwrap();
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(proceed.try_recv().unwrap(), Some(false));
    }

    #[gpui::test]
    async fn test_tabs_keep_data_where_the_setting_says(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let set_storage = |storage: BrowserDataStorage, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                cx.update_global::<SettingsStore, _>(|store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.browser.get_or_insert_default().data_storage = Some(storage);
                    })
                })
            });
        };
        let opened = |cx: &mut VisualTestContext| {
            open_page("example.com", &workspace, cx);
            take_calls(&log)
                .into_iter()
                .filter(|call| call.starts_with("private") || call.starts_with("named"))
                .collect::<Vec<_>>()
        };

        assert_eq!(opened(cx), Vec::<String>::new());
        set_storage(BrowserDataStorage::Ephemeral, cx);
        assert_eq!(opened(cx), ["private ephemeral"]);
        // A workspace that isn't saved yet keeps its pages' data in memory.
        set_storage(BrowserDataStorage::Workspace, cx);
        let calls = opened(cx);
        assert!(calls[0].starts_with("private workspace:"), "{calls:?}");
    }

    #[gpui::test]
    async fn test_history_keeps_visited_pages(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        open_page("example.com", &workspace, cx);
        let events = log.borrow().events.clone().unwrap();
        for event in [
            BrowserEvent::UrlChanged("https://example.com/".into()),
            BrowserEvent::TitleChanged("Example Domain".into()),
            BrowserEvent::UrlChanged("https://example.com/100%_done".into()),
            BrowserEvent::UrlChanged("about:blank".into()),
        ] {
            events.unbounded_send(event).unwrap();
            cx.run_until_parked();
        }
        let urls = |entries: Vec<history::HistoryEntry>| {
            entries
                .into_iter()
                .map(|entry| entry.url)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            urls(cx.update(|_, cx| history::search("", cx)).await),
            ["https://example.com/100%_done", "https://example.com/"]
        );
        assert_eq!(
            cx.update(|_, cx| history::search("domain", cx)).await,
            [history::HistoryEntry {
                url: "https://example.com/".into(),
                title: "Example Domain".into(),
            }]
        );
        assert_eq!(
            urls(cx.update(|_, cx| history::search("%_", cx)).await),
            ["https://example.com/100%_done"]
        );

        // Nothing is kept from ephemeral storage.
        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.browser.get_or_insert_default().data_storage =
                        Some(BrowserDataStorage::Ephemeral);
                })
            })
        });
        open_page("private.test", &workspace, cx);
        let events = log.borrow().events.clone().unwrap();
        events
            .unbounded_send(BrowserEvent::UrlChanged("https://private.test/".into()))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            urls(cx.update(|_, cx| history::search("private", cx)).await),
            Vec::<String>::new()
        );

        cx.dispatch_action(ClearHistory);
        cx.run_until_parked();
        assert_eq!(cx.update(|_, cx| history::search("", cx)).await, []);
    }

    #[gpui::test]
    async fn test_toggle_favorite_writes_settings(cx: &mut TestAppContext) {
        let (_, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let fs = FakeFs::new(cx.executor());
        cx.update(|_, cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let view = open_page("example.com", &workspace, cx);
        view.update(cx, |view, _| view.title = "Example Domain".into());
        let url = view.read_with(cx, |view, _| view.url.to_string());

        cx.dispatch_action(ToggleFavorite);
        cx.run_until_parked();
        let written = fs::Fs::load(fs.as_ref(), paths::settings_file())
            .await
            .unwrap();
        let written: serde_json::Value = serde_json_lenient::from_str(&written).unwrap();
        assert_eq!(
            written["browser"]["favorites"],
            serde_json::json!([{ "url": url, "name": "Example Domain" }])
        );

        // The store reads the file back as the app's watcher would.
        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.browser.get_or_insert_default().favorites =
                        Some(vec![settings::BrowserFavorite {
                            url: url.clone(),
                            name: None,
                        }]);
                })
            })
        });
        assert!(cx.update(|_, cx| favorites::is_favorite(&url, cx)));
        cx.dispatch_action(ToggleFavorite);
        cx.run_until_parked();
        let written = fs::Fs::load(fs.as_ref(), paths::settings_file())
            .await
            .unwrap();
        let written: serde_json::Value = serde_json_lenient::from_str(&written).unwrap();
        assert_eq!(written["browser"]["favorites"], serde_json::json!([]));
    }

    #[gpui::test]
    async fn test_address_bar_suggests_favorites_and_history(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        let events = log.borrow().events.clone().unwrap();
        for url in [
            "https://example.com/often",
            "https://example.com/rarely",
            "https://example.com/often",
            "https://other.test/",
        ] {
            events
                .unbounded_send(BrowserEvent::UrlChanged(url.into()))
                .unwrap();
            cx.run_until_parked();
        }
        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.browser.get_or_insert_default().favorites =
                        Some(vec![settings::BrowserFavorite {
                            url: "https://example.com/rarely".into(),
                            name: Some("Rare Example".into()),
                        }]);
                })
            })
        });

        view.update_in(cx, |view, window, cx| {
            window.focus(&view.address_bar.focus_handle(cx), cx);
            view.address_bar.update(cx, |editor, cx| {
                editor.select_all(&Default::default(), window, cx)
            });
        });
        cx.simulate_input("example");
        cx.run_until_parked();
        let suggested = view.read_with(cx, |view, _| {
            view.suggestions
                .iter()
                .map(|suggestion| (suggestion.url.clone(), suggestion.favorite))
                .collect::<Vec<_>>()
        });
        assert_eq!(
            suggested,
            [
                ("https://example.com/rarely".to_string(), true),
                ("https://example.com/often".to_string(), false),
            ]
        );

        take_calls(&log);
        cx.dispatch_action(wu_actions::editor::MoveDown);
        cx.dispatch_action(wu_actions::editor::MoveDown);
        assert_eq!(
            view.read_with(cx, |view, _| view.selected_suggestion),
            Some(1)
        );
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert!(
            take_calls(&log).contains(&"navigate https://example.com/often".to_string()),
            "the selected suggestion opens"
        );
        assert!(view.read_with(cx, |view, _| view.suggestions.is_empty()));

        // Escape closes the suggestions.
        view.update_in(cx, |view, window, cx| {
            window.focus(&view.address_bar.focus_handle(cx), cx);
            view.address_bar.update(cx, |editor, cx| {
                editor.select_all(&Default::default(), window, cx)
            });
        });
        cx.simulate_input("other");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |view, _| view.suggestions.len()), 1);
        cx.dispatch_action(editor::actions::Cancel);
        assert!(view.read_with(cx, |view, _| view.suggestions.is_empty()));
    }

    #[gpui::test]
    async fn test_forwarded_pages_show_remote_addresses(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        // A local project loads `localhost` directly.
        let view = open_page("http://localhost:3000/", &workspace, cx);
        assert!(take_calls(&log).contains(&"navigate http://localhost:3000/".to_string()));

        view.update(cx, |view, _| {
            view.forwarded_origins.push((
                "http://localhost:3001".into(),
                "http://localhost:3000".into(),
            ))
        });
        let events = log.borrow().events.clone().unwrap();
        events
            .unbounded_send(BrowserEvent::UrlChanged(
                "http://localhost:3001/docs?page=2".into(),
            ))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.url.to_string()),
            "http://localhost:3000/docs?page=2"
        );
        // Only the whole origin is replaced.
        events
            .unbounded_send(BrowserEvent::UrlChanged("http://localhost:30011/".into()))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.url.to_string()),
            "http://localhost:30011/"
        );
    }

    fn browser_tabs(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
        workspace.read_with(cx, |workspace, cx| {
            workspace
                .panes()
                .iter()
                .flat_map(|pane| pane.read(cx).items_of_type::<BrowserView>())
                .map(|view| view.read(cx).url.to_string())
                .collect()
        })
    }

    fn open_agent_page(
        url: &str,
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<BrowserView> {
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let weak_workspace = cx.weak_entity();
            let view = cx.new(|cx| {
                BrowserView::for_agent(
                    Some(url.into()),
                    "chat-1".into(),
                    weak_workspace,
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        cx.run_until_parked();
        view
    }

    #[gpui::test]
    async fn test_duplicate_tab(cx: &mut TestAppContext) {
        let (_log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        open_page("example.org", &workspace, cx);
        let view = open_page("example.com", &workspace, cx);
        view.update(cx, |view, cx| view.set_zoom(1.5, cx));
        open_page("example.net", &workspace, cx);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&view, true, true, window, cx);
        });
        view.update_in(cx, |view, window, cx| {
            view.duplicate_tab(&DuplicateTab, window, cx)
        });
        cx.run_until_parked();

        assert_eq!(
            browser_tabs(&workspace, cx),
            [
                "https://example.org",
                "https://example.com",
                "https://example.com",
                "https://example.net"
            ],
            "the duplicate goes right after the tab"
        );
        let duplicate = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_item_as::<BrowserView>(cx)
            })
            .unwrap();
        assert_ne!(duplicate, view);
        duplicate.read_with(cx, |duplicate, _| {
            assert_eq!(duplicate.zoom, 1.5);
            assert!(duplicate.agent.is_none());
        });

        // An agent's tab is duplicated as a tab of the user's.
        let agent_view = open_agent_page("http://localhost:3000", &workspace, cx);
        agent_view.update_in(cx, |view, window, cx| {
            view.duplicate_tab(&DuplicateTab, window, cx)
        });
        cx.run_until_parked();
        let duplicate = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_item_as::<BrowserView>(cx)
            })
            .unwrap();
        duplicate.read_with(cx, |duplicate, _| {
            assert!(duplicate.agent.is_none());
            assert_eq!(duplicate.url.as_ref(), "http://localhost:3000");
            assert_eq!(duplicate.storage, PageStorage::Shared);
        });
    }

    #[gpui::test]
    async fn test_close_all_browser_tabs_keeps_agents_tabs(cx: &mut TestAppContext) {
        let (_log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        open_page("example.org", &workspace, cx);
        open_agent_page("http://localhost:3000", &workspace, cx);
        let view = open_page("example.com", &workspace, cx);
        view.update_in(cx, |view, window, cx| {
            view.close_all_tabs_in_pane(&CloseAllTabsInPane, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(browser_tabs(&workspace, cx), ["http://localhost:3000"]);

        open_page("example.org", &workspace, cx);
        workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.active_pane().clone();
            workspace.split_pane(pane, SplitDirection::Right, window, cx);
        });
        open_page("example.net", &workspace, cx);
        cx.dispatch_action(CloseAllTabs);
        cx.run_until_parked();
        assert_eq!(browser_tabs(&workspace, cx), ["http://localhost:3000"]);
    }

    #[gpui::test]
    async fn test_new_tabs_in_a_side_pane(cx: &mut TestAppContext) {
        let (_log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.browser.get_or_insert_default().new_tab_placement =
                        Some(settings::BrowserNewTabPlacement::SidePane);
                })
            })
        });
        let first_pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let first = open_page("example.com", &workspace, cx);
        // Even when the first pane is active again, the next tab goes to the same side pane.
        workspace.update_in(cx, |workspace, window, cx| {
            window.focus(&first_pane.focus_handle(cx), cx);
            workspace.activate_pane_in_direction(SplitDirection::Left, window, cx);
        });
        let second = open_page("example.org", &workspace, cx);
        workspace.read_with(cx, |workspace, _| {
            assert_eq!(workspace.panes().len(), 2);
            let side_pane = workspace.pane_for(&first).unwrap();
            assert_ne!(side_pane, first_pane);
            assert_eq!(workspace.pane_for(&second), Some(side_pane));
        });
    }

    #[gpui::test]
    async fn test_title_bar_button_modes(cx: &mut TestAppContext) {
        let (_log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let set_mode = |mode: settings::BrowserShowInTitleBar, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                cx.update_global::<SettingsStore, _>(|store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.browser.get_or_insert_default().show_in_title_bar = Some(mode);
                    })
                })
            });
        };
        let shown = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| shows_title_bar_button(workspace, cx))
        };

        assert!(!shown(cx), "hidden by default while no browser tab is open");
        set_mode(settings::BrowserShowInTitleBar::Always(true), cx);
        assert!(shown(cx));

        // With no tabs, the button opens one; with tabs, it lists them.
        workspace.update_in(cx, |workspace, window, cx| {
            open_or_list_tabs(workspace, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(browser_tabs(&workspace, cx), [""]);
        workspace.update_in(cx, |workspace, window, cx| {
            open_or_list_tabs(workspace, window, cx)
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(
                workspace
                    .active_modal::<tabs_picker::TabsModal>(cx)
                    .is_some()
            );
            assert_eq!(workspace.items_of_type::<BrowserView>(cx).count(), 1);
        });

        set_mode(settings::BrowserShowInTitleBar::default(), cx);
        assert!(shown(cx), "shown while a browser tab is open");
        set_mode(settings::BrowserShowInTitleBar::Always(false), cx);
        assert!(!shown(cx));

        // The setting reads VS Code's values.
        let parsed =
            |json: &str| serde_json::from_str::<settings::BrowserShowInTitleBar>(json).unwrap();
        assert_eq!(
            parsed("true"),
            settings::BrowserShowInTitleBar::Always(true)
        );
        assert_eq!(
            parsed("false"),
            settings::BrowserShowInTitleBar::Always(false)
        );
        assert_eq!(
            parsed("\"when_open\""),
            settings::BrowserShowInTitleBar::default()
        );
    }

    #[gpui::test]
    async fn test_welcome_page_until_the_first_page(cx: &mut TestAppContext) {
        let (_log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        workspace.update_in(cx, |workspace, window, cx| {
            open(workspace, None, window, cx)
        });
        cx.run_until_parked();
        let view = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_item_as::<BrowserView>(cx)
            })
            .unwrap();
        view.update_in(cx, |view, window, cx| {
            assert!(view.shows_welcome_page());
            assert!(
                view.address_bar
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            );
        });
        view.update_in(cx, |view, window, cx| {
            view.navigate("example.com", window, cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(!view.shows_welcome_page()));

        // Agents' tabs never show it.
        let agent_view = open_agent_page("", &workspace, cx);
        agent_view.read_with(cx, |view, _| assert!(!view.shows_welcome_page()));
    }

    #[gpui::test]
    async fn test_tabs_picker_lists_browser_tabs(cx: &mut TestAppContext) {
        let (_log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let first = open_page("example.com", &workspace, cx);
        open_agent_page("http://localhost:3000", &workspace, cx);
        open_page("example.org", &workspace, cx);
        let tabs = workspace.read_with(cx, |workspace, cx| tabs_picker::open_tabs(workspace, cx));
        let listed = tabs
            .iter()
            .map(|tab| (tab.url.to_string(), tab.agent))
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                ("https://example.com".to_string(), false),
                ("http://localhost:3000".to_string(), true),
                ("https://example.org".to_string(), false),
            ]
        );

        cx.dispatch_action(ShowTabs);
        cx.run_until_parked();
        cx.simulate_input("example.com");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        let active = workspace.read_with(cx, |workspace, cx| {
            workspace.active_item_as::<BrowserView>(cx)
        });
        assert_eq!(active, Some(first));
    }

    #[gpui::test]
    async fn test_window_zoom_places_the_page_again(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let _view = open_page("example.com", &workspace, cx);
        let before = log.borrow().bounds.unwrap();
        take_calls(&log);

        cx.update(|window, cx| {
            window.set_zoom(2., cx);
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
        let calls = take_calls(&log);
        assert!(calls.contains(&"bounds".to_string()), "{calls:?}");
        let after = log.borrow().bounds.unwrap();
        assert!(
            after.size.width < before.size.width,
            "the page's logical width shrinks as the window zooms in: {before:?} {after:?}"
        );
    }

    #[gpui::test]
    async fn test_device_emulation(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        let full = log.borrow().bounds.unwrap();
        take_calls(&log);

        let phone = emulation::DEVICES
            .iter()
            .find(|device| device.name == "iPhone SE");
        view.update_in(cx, |view, window, cx| view.emulate(phone, window, cx));
        cx.run_until_parked();
        let calls = take_calls(&log);
        assert!(
            calls.contains(&"user agent iPhone".to_string()),
            "{calls:?}"
        );
        assert!(calls.contains(&"reload".to_string()), "{calls:?}");
        let frame = log.borrow().bounds.unwrap();
        let (expected, scale) = emulation::device_frame(full, phone);
        assert_eq!(frame, expected);
        assert!(full.contains(&frame.origin) && frame.size.width < full.size.width);
        if scale < 1. {
            assert!(calls.contains(&format!("zoom {scale}")), "{calls:?}");
        }
        assert_eq!(
            view.read_with(cx, |view, _| view.device()),
            Some("iPhone SE")
        );

        view.update_in(cx, |view, window, cx| view.emulate(None, window, cx));
        cx.run_until_parked();
        let calls = take_calls(&log);
        assert!(
            calls.contains(&"user agent default".to_string()),
            "{calls:?}"
        );
        assert_eq!(log.borrow().bounds, Some(full));
    }

    fn drag(from: Point<Pixels>, to: Point<Pixels>, cx: &mut VisualTestContext) {
        cx.simulate_mouse_down(from, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(to, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(to, MouseButton::Left, gpui::Modifiers::none());
    }

    #[gpui::test]
    async fn test_area_selection_in_page_pixels(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        view.update(cx, |view, cx| view.set_zoom(2., cx));
        cx.run_until_parked();
        let content = log.borrow().bounds.unwrap();
        let origin = content.origin;

        let mut selected = view.update_in(cx, |view, window, cx| view.select_area(window, cx));
        take_calls(&log);
        // A click isn't an area: the selection goes on.
        let click = origin + gpui::point(px(30.), px(30.));
        drag(click, click, cx);
        assert_eq!(selected.try_recv(), Ok(None));
        drag(
            origin + gpui::point(px(120.), px(60.)),
            origin + gpui::point(px(20.), px(160.)),
            cx,
        );
        assert_eq!(
            selected.try_recv(),
            Ok(Some(Some(Bounds::new(
                gpui::point(10., 30.),
                size(50., 50.)
            )))),
            "in CSS pixels at zoom 2, whichever way the drag went"
        );
        let calls = take_calls(&log);
        assert!(
            !calls.iter().any(|call| call.starts_with("mouse")),
            "the page didn't get the drag: {calls:?}"
        );

        // A drag past the page stops at its edge.
        let mut selected = view.update_in(cx, |view, window, cx| view.select_area(window, cx));
        drag(
            origin + gpui::point(px(20.), px(20.)),
            content.bottom_right() + gpui::point(px(50.), px(50.)),
            cx,
        );
        let page_size = content.size.map(|value| f32::from(value) / 2.);
        assert_eq!(
            selected.try_recv(),
            Ok(Some(Some(Bounds::new(
                gpui::point(10., 10.),
                size(page_size.width - 10., page_size.height - 10.)
            ))))
        );

        // Escape cancels, and the keys don't reach the page.
        let mut selected = view.update_in(cx, |view, window, cx| view.select_area(window, cx));
        cx.simulate_keystrokes("escape");
        assert_eq!(selected.try_recv(), Ok(Some(None)));
        view.read_with(cx, |view, _| assert!(view.area_selection.is_none()));
    }

    #[gpui::test]
    async fn test_area_selection_with_an_emulated_device(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        let full = log.borrow().bounds.unwrap();
        let phone = emulation::DEVICES
            .iter()
            .find(|device| device.name == "iPad Pro 12.9\"")
            .or_else(|| emulation::DEVICES.last());
        view.update_in(cx, |view, window, cx| view.emulate(phone, window, cx));
        cx.run_until_parked();
        let frame = log.borrow().bounds.unwrap();
        let (_, scale) = emulation::device_frame(full, phone);

        let mut selected = view.update_in(cx, |view, window, cx| view.select_area(window, cx));
        drag(
            frame.origin + gpui::point(px(10.), px(10.)),
            frame.origin + gpui::point(px(50.), px(90.)),
            cx,
        );
        let Ok(Some(Some(area))) = selected.try_recv() else {
            panic!("no area was selected");
        };
        let expected = Bounds::new(
            gpui::point(10. / scale, 10. / scale),
            size(40. / scale, 80. / scale),
        );
        assert!(
            (area.origin.x - expected.origin.x).abs() < 0.01
                && (area.size.height - expected.size.height).abs() < 0.01,
            "{area:?} at scale {scale}"
        );
    }

    #[gpui::test]
    async fn test_comments_on_elements(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        view.update(cx, |view, cx| view.set_zoom(2., cx));
        cx.run_until_parked();
        let element = |selector: &str, y: f64| {
            serde_json::json!({
                "selector": selector,
                "markup": "<button>Buy</button>",
                "url": "https://example.com/",
                "styles": {},
                "rect": { "x": 10.0, "y": y, "width": 40.0, "height": 20.0 },
            })
        };
        log.borrow_mut().script_results.extend([
            element("#buy", 30.),
            element("#sell", 90.),
            // Where the tracker finds the first element after the page scrolls.
            serde_json::json!([{ "x": 10.0, "y": 5.0, "width": 40.0, "height": 20.0 }]),
        ]);
        take_calls(&log);
        cx.dispatch_action(CommentOnElements);
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.is_commenting());
            assert!(view.element_comments.draft.is_some());
        });

        cx.simulate_input("Make it blue");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let comments = view.element_comments();
            assert_eq!(comments.len(), 1);
            assert_eq!(comments[0].number, 1);
            assert_eq!(comments[0].text, "Make it blue");
            assert_eq!(comments[0].element["selector"], "#buy");
            assert_eq!(
                comments[0].rect,
                Some(Bounds::new(gpui::point(10., 5.), size(40., 20.))),
                "the pin follows the element"
            );
            // The mode stays on: the next element was picked.
            assert_eq!(
                view.element_comments.draft.as_ref().unwrap().element["selector"],
                "#sell"
            );
            assert_eq!(
                view.window_point(gpui::point(10., 5.)),
                Some(view.content_bounds.unwrap().origin + gpui::point(px(20.), px(10.)))
            );
        });
        let calls = take_calls(&log);
        assert!(
            calls
                .iter()
                .any(|call| call.contains("evaluate Isolated") && call.contains("});")),
            "{calls:?}"
        );

        // Escape in the box cancels the comment; the picker then ends with nothing picked.
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(!view.is_commenting());
            assert_eq!(view.element_comments().len(), 1);
        });

        view.update(cx, |view, cx| view.remove_element_comment(1, cx));
        view.read_with(cx, |view, _| assert!(view.element_comments().is_empty()));

        // Comments go when the page changes, or when they're taken for the chat.
        log.borrow_mut()
            .script_results
            .extend([element("#buy", 30.)]);
        cx.dispatch_action(CommentOnElements);
        cx.run_until_parked();
        cx.simulate_input("Bigger");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        let taken = view.update(cx, |view, cx| view.take_element_comments(cx));
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].text, "Bigger");
        view.read_with(cx, |view, _| {
            assert!(view.element_comments().is_empty());
            assert!(!view.is_commenting());
        });

        log.borrow_mut()
            .script_results
            .extend([element("#buy", 30.)]);
        cx.dispatch_action(CommentOnElements);
        cx.run_until_parked();
        cx.simulate_input("Gone soon");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        let events = log.borrow().events.clone().unwrap();
        events
            .unbounded_send(BrowserEvent::UrlChanged("https://example.com/other".into()))
            .unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.element_comments().is_empty()));

        // A page loading again, at the same address, has new elements too.
        log.borrow_mut()
            .script_results
            .extend([element("#buy", 30.)]);
        cx.dispatch_action(CommentOnElements);
        cx.run_until_parked();
        cx.simulate_input("Gone on reload");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert_eq!(view.element_comments().len(), 1));
        events
            .unbounded_send(BrowserEvent::LoadingChanged(true))
            .unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.element_comments().is_empty());
            assert!(!view.is_commenting());
        });
    }

    #[gpui::test]
    async fn test_developer_tools_in_the_engines_window(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        log.borrow_mut().inspector_window = true;
        take_calls(&log);

        cx.dispatch_action(ToggleDevTools);
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            view.inspect(gpui::point(px(10.), px(10.)), window, cx)
        });
        cx.run_until_parked();
        assert_eq!(take_calls(&log), ["inspector window", "inspect in window"]);
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.items_of_type::<BrowserView>(cx).count(),
                1,
                "no developer tools tab"
            );
        });
        view.read_with(cx, |view, _| assert!(view.can_open_dev_tools()));
    }

    #[gpui::test]
    async fn test_answers_to_sites_are_remembered(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        let requests = log.borrow().requests.clone().unwrap();
        let ask = |cx: &mut VisualTestContext| {
            let (done, answer) = oneshot::channel();
            requests
                .unbounded_send(BrowserRequest::Permission {
                    origin: "https://example.com".into(),
                    kind: PermissionKind::Camera,
                    done,
                })
                .unwrap();
            cx.run_until_parked();
            answer
        };
        let mut first = ask(cx);
        assert!(view.read_with(cx, |view, _| !view.dialogs.is_empty()));
        view.update_in(cx, |view, window, cx| view.answer_dialog(true, window, cx));
        cx.run_until_parked();
        assert_eq!(first.try_recv().unwrap(), Some(true));
        let mut second = ask(cx);
        assert!(view.read_with(cx, |view, _| view.dialogs.is_empty()));
        assert_eq!(second.try_recv().unwrap(), Some(true));

        let certificate = |cx: &mut VisualTestContext| {
            let (done, answer) = oneshot::channel();
            requests
                .unbounded_send(BrowserRequest::UntrustedCertificate {
                    host: "self-signed.test".into(),
                    fingerprint: "ab12".into(),
                    reason: "It is self-signed.".into(),
                    done,
                })
                .unwrap();
            cx.run_until_parked();
            answer
        };
        let mut first = certificate(cx);
        view.update_in(cx, |view, window, cx| view.answer_dialog(true, window, cx));
        cx.run_until_parked();
        assert_eq!(first.try_recv().unwrap(), Some(true));
        let mut second = certificate(cx);
        assert!(view.read_with(cx, |view, _| view.dialogs.is_empty()));
        assert_eq!(second.try_recv().unwrap(), Some(true));
    }

    #[gpui::test]
    async fn test_file_inputs_ask_for_files(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        open_page("example.com", &workspace, cx);
        let requests = log.borrow().requests.clone().unwrap();

        let (done, mut chosen) = oneshot::channel();
        requests
            .unbounded_send(BrowserRequest::ChooseFiles {
                multiple: true,
                directories: false,
                done,
            })
            .unwrap();
        cx.run_until_parked();
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(|options| {
            assert!(options.multiple && options.files && !options.directories);
            Some(vec![PathBuf::from("/tmp/a.png")])
        });
        cx.run_until_parked();
        assert_eq!(
            chosen.try_recv().unwrap(),
            Some(Some(vec![PathBuf::from("/tmp/a.png")]))
        );
    }

    #[gpui::test]
    async fn test_pages_move_to_another_window(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("https://example.com", &workspace, cx);
        cx.run_until_parked();
        let send = |event| {
            let events = log.borrow().events.clone().unwrap();
            events.unbounded_send(event).unwrap();
        };
        send(BrowserEvent::TitleChanged("Example".into()));
        cx.dispatch_action(ToggleDevTools);
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&view, true, true, window, cx);
        });
        take_calls(&log);

        cx.dispatch_action(workspace::pane::MoveTabToNewWindow);
        cx.run_until_parked();
        let moved = cx.update(|_, cx| {
            cx.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
                .filter_map(|window| {
                    let workspace = window.read(cx).ok()?.workspace().read(cx);
                    workspace.active_item_as::<BrowserView>(cx)
                })
                .find(|moved| !moved.read(cx).is_dev_tools)
                .unwrap()
        });
        assert_ne!(moved, view);
        assert!(
            !take_calls(&log)
                .iter()
                .any(|call| call.starts_with("navigate")),
            "the page should not load again"
        );
        send(BrowserEvent::LoadingChanged(true));
        cx.run_until_parked();
        let moved_id = moved.entity_id();
        moved.read_with(cx, |moved, cx| {
            assert_eq!(moved.title(), "Example");
            assert_eq!(moved.url(), "https://example.com");
            assert!(moved.loading, "the view in the new window gets the events");
            let tools = moved.dev_tools.as_ref().unwrap().upgrade().unwrap();
            let inspected = tools.read(cx).inspected_page.as_ref().unwrap();
            assert_eq!(inspected.entity_id(), moved_id);
        });
    }

    #[gpui::test]
    async fn test_media_files(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        let fs = fs.as_fake();
        fs.insert_tree(
            util::path!("/files"),
            serde_json::json!({ "a & b.MP4": "" }),
        )
        .await;
        let (worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(util::path!("/files"), true, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let path = (
            worktree.read_with(cx, |worktree, _| worktree.id()),
            util::rel_path::rel_path("a & b.MP4"),
        );
        let item = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(path, None, true, window, cx)
            })
            .await
            .unwrap();
        let view = item.downcast::<BrowserView>().unwrap();
        cx.run_until_parked();

        let calls = take_calls(&log);
        let player = calls
            .iter()
            .find_map(|call| call.strip_prefix("navigate "))
            .unwrap()
            .to_string();
        let player_path = url::Url::parse(&player).unwrap().to_file_path().unwrap();
        let page = std::fs::read_to_string(&player_path).unwrap();
        assert!(
            page.contains(&format!(
                r#"<video controls src="{}""#,
                util::uri!("file:///files/a%20&amp;%20b.MP4")
            )),
            "{page}"
        );
        assert!(
            page.contains(r#"ArrowRight: 5"#),
            "the arrow keys skip: {page}"
        );
        assert!(
            page.contains(r#"event.key === " ""#),
            "space plays and pauses: {page}"
        );

        let events = log.borrow().events.clone().unwrap();
        let has_warning = |fragment: &str, cx: &mut VisualTestContext| {
            events
                .unbounded_send(BrowserEvent::UrlChanged(format!("{player}{fragment}")))
                .unwrap();
            cx.run_until_parked();
            view.update(cx, |view, cx| {
                assert_eq!(view.tab_content_text(0, cx), "a & b.MP4");
                assert!(view.shows_file(cx));
                view.render_unplayable_file(cx).is_some()
            })
        };
        assert!(!has_warning("", cx));
        assert!(has_warning("#unplayable", cx));
        assert!(!has_warning("#", cx));
        take_calls(&log);

        fs.rename(
            util::path!("/files/a & b.MP4").as_ref(),
            util::path!("/files/c.mp4").as_ref(),
            Default::default(),
        )
        .await
        .unwrap();
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(take_calls(&log), ["reload"]);
        let page = std::fs::read_to_string(&player_path).unwrap();
        let source = format!(r#"src="{}""#, util::uri!("file:///files/c.mp4"));
        assert!(page.contains(&source), "{page}");
    }

    #[gpui::test]
    async fn test_media_files_are_copied_beside_the_player(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        log.borrow_mut().reads_only_the_page_folder = true;
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        let fs = fs.as_fake();
        fs.insert_tree(
            util::path!("/files"),
            serde_json::json!({ "clip.mp4": "first", "paper.pdf": "%PDF" }),
        )
        .await;
        let (worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(util::path!("/files"), true, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        let open = |name: &'static str, cx: &mut VisualTestContext| {
            let task = workspace.update_in(cx, |workspace, window, cx| {
                let path = (worktree_id, util::rel_path::rel_path(name));
                workspace.open_path(path, None, true, window, cx)
            });
            cx.background_executor.run_until_parked();
            task
        };

        open("clip.mp4", cx).await.unwrap();
        cx.run_until_parked();
        let player = take_calls(&log)
            .iter()
            .find_map(|call| call.strip_prefix("navigate ").map(str::to_string))
            .unwrap();
        let player_path = url::Url::parse(&player).unwrap().to_file_path().unwrap();
        let folder = player_path.parent().unwrap();
        let copy = folder.join("clip.mp4");
        let page = std::fs::read_to_string(&player_path).unwrap();
        let source = url::Url::from_file_path(&copy).unwrap().to_string();
        assert!(page.contains(&format!(r#"src="{source}""#)), "{page}");
        assert_eq!(fs.load(&copy).await.unwrap(), "first");

        fs.save(
            util::path!("/files/clip.mp4").as_ref(),
            &"second".into(),
            Default::default(),
        )
        .await
        .unwrap();
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(take_calls(&log), ["reload"]);
        assert_eq!(fs.load(&copy).await.unwrap(), "second");

        // A PDF is shown by the engine itself, from where it is.
        open("paper.pdf", cx).await.unwrap();
        cx.run_until_parked();
        let pdf = url::Url::from_file_path(util::path!("/files/paper.pdf")).unwrap();
        assert!(
            take_calls(&log).contains(&format!("navigate {pdf}")),
            "the PDF opens in place"
        );
    }

    #[gpui::test]
    async fn test_pdf_files(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        let fs = fs.as_fake();
        fs.insert_tree(
            util::path!("/files"),
            serde_json::json!({ "a b.pdf": "one", "notes": "" }),
        )
        .await;
        let (worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(util::path!("/files"), true, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let path = (
            worktree.read_with(cx, |worktree, _| worktree.id()),
            util::rel_path::rel_path("a b.pdf"),
        );
        let item = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(path, None, true, window, cx)
            })
            .await
            .unwrap();
        let view = item.downcast::<BrowserView>().unwrap();
        cx.run_until_parked();
        let pdf = format!("navigate {}", util::uri!("file:///files/a%20b.pdf"));
        assert!(take_calls(&log).contains(&pdf));
        let describe = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, cx| {
                (
                    view.tab_content_text(0, cx).to_string(),
                    view.shows_file(cx),
                    view.has_deleted_file(cx),
                )
            })
        };
        assert_eq!(describe(cx), ("a b.pdf".into(), true, false));
        workspace.read_with(cx, |workspace, cx| {
            assert!(tabs_picker::open_tabs(workspace, cx).is_empty());
        });

        let wait = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(1));
            cx.run_until_parked();
        };
        let events = log.borrow().events.clone().unwrap();
        events
            .unbounded_send(BrowserEvent::UrlChanged(
                util::uri!("file:///files/a%20b.pdf#page=4").into(),
            ))
            .unwrap();
        fs.save(
            util::path!("/files/a b.pdf").as_ref(),
            &"two".into(),
            Default::default(),
        )
        .await
        .unwrap();
        wait(cx);
        assert_eq!(take_calls(&log), ["reload"]);
        assert!(describe(cx).1, "the page's number is not another file");

        fs.rename(
            util::path!("/files/a b.pdf").as_ref(),
            util::path!("/files/c.pdf").as_ref(),
            Default::default(),
        )
        .await
        .unwrap();
        wait(cx);
        assert_eq!(
            take_calls(&log),
            [format!("navigate {}", util::uri!("file:///files/c.pdf"))]
        );
        assert_eq!(describe(cx), ("c.pdf".into(), true, false));

        fs.remove_file(util::path!("/files/c.pdf").as_ref(), Default::default())
            .await
            .unwrap();
        wait(cx);
        assert_eq!(describe(cx), ("c.pdf".into(), true, true));

        events
            .unbounded_send(BrowserEvent::UrlChanged("https://a.example/".into()))
            .unwrap();
        cx.run_until_parked();
        assert!(!describe(cx).1, "a link in the file led to a page");
    }

    #[gpui::test]
    async fn test_pages_load_again_once_storage_is_cleared(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        log.borrow_mut().stops_to_clear_storage = true;
        for url in ["https://hidden.example/", "https://shown.example/"] {
            workspace.update_in(cx, |workspace, window, cx| {
                open(workspace, Some(url.into()), window, cx);
            });
        }
        cx.run_until_parked();
        take_calls(&log);

        cx.dispatch_action(ClearBrowsingData);
        cx.run_until_parked();
        let loads = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            let mut calls = take_calls(&log);
            calls.retain(|call| call.starts_with("navigate") || call == "clear storage");
            calls
        };
        assert_eq!(
            loads(cx),
            ["clear storage", "navigate https://shown.example/"]
        );
        workspace.update_in(cx, |workspace, window, cx| {
            let hidden = workspace.items_of_type::<BrowserView>(cx).next().unwrap();
            workspace.activate_item(&hidden, true, true, window, cx);
        });
        assert_eq!(loads(cx), ["navigate https://hidden.example/"]);
    }

    #[gpui::test]
    async fn test_tabs_are_restored_without_loading_until_shown(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let item_id: ItemId = 7;
        let (workspace_db, browser_db) =
            cx.update(|_, cx| (workspace::WorkspaceDb::global(cx), BrowserDb::global(cx)));
        let workspace_id = workspace_db.next_id().await.unwrap();
        browser_db
            .save_browser_tab(
                item_id,
                workspace_id,
                "https://example.com/docs".into(),
                "Docs".into(),
            )
            .await
            .unwrap();

        let restored = workspace
            .update_in(cx, |workspace, window, cx| {
                BrowserView::deserialize(
                    workspace.project().clone(),
                    workspace.weak_handle(),
                    workspace_id,
                    item_id,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        restored.read_with(cx, |view, cx| {
            assert_eq!(view.tab_content_text(0, cx), "Docs");
            assert_eq!(view.url(), "https://example.com/docs");
        });
        assert!(
            !take_calls(&log)
                .iter()
                .any(|call| call.starts_with("navigate")),
            "a restored tab doesn't load before it is shown"
        );

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(restored), None, true, window, cx);
        });
        cx.run_until_parked();
        assert!(take_calls(&log).contains(&"navigate https://example.com/docs".to_string()));
    }

    #[gpui::test]
    async fn test_disabled_browser_opens_no_tabs(cx: &mut TestAppContext) {
        let log = Rc::new(RefCell::new(EngineLog::default()));
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            AppState::test(cx);
            editor::init(cx);
            command_palette_hooks::init(cx);
            set_engine_provider(FakeProvider(log.clone()), cx);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.browser.get_or_insert_default().enabled = Some(false);
                });
            });
            crate::init(cx);
        });
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let cx = &mut VisualTestContext::from_window(window.into(), cx);

        cx.update(|_, cx| {
            assert!(!is_enabled(cx));
            assert!(
                CommandPaletteFilter::try_global(cx)
                    .unwrap()
                    .is_hidden(&Open)
            );
        });
        cx.dispatch_action(Open);
        cx.run_until_parked();
        assert!(take_calls(&log).is_empty());

        cx.update(|_, cx| enable_browser(cx));
        cx.update(|_, cx| {
            assert!(
                !CommandPaletteFilter::try_global(cx)
                    .unwrap()
                    .is_hidden(&Open)
            );
        });
    }

    #[gpui::test]
    async fn test_localhost_links_open_in_a_browser_tab(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let browser_tabs = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.items_of_type::<BrowserView>(cx).count()
            })
        };

        let open_links = |links, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                cx.update_global::<SettingsStore, _>(|store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.browser.get_or_insert_default().open_links = Some(links);
                    });
                });
            });
        };
        open_links(BrowserLinks::Local, cx);

        cx.update(|_, cx| workspace::open_link_in_active_window("http://localhost:3000/", cx));
        cx.run_until_parked();
        assert_eq!(browser_tabs(cx), 1);
        assert!(take_calls(&log).contains(&"navigate http://localhost:3000/".to_string()));

        cx.update(|_, cx| workspace::open_link_in_active_window("http://localhost:3000", cx));
        cx.update(|_, cx| workspace::open_link_in_active_window("http://127.0.0.1:8080/", cx));
        cx.run_until_parked();
        assert_eq!(browser_tabs(cx), 2);

        cx.update(|_, cx| workspace::open_link_in_active_window("https://example.com/", cx));
        cx.run_until_parked();
        assert_eq!(browser_tabs(cx), 2);
        assert_eq!(cx.opened_url().as_deref(), Some("https://example.com/"));

        open_links(BrowserLinks::Never, cx);
        cx.update(|_, cx| workspace::open_link_in_active_window("http://localhost:4000/", cx));
        cx.run_until_parked();
        assert_eq!(browser_tabs(cx), 2);
        assert_eq!(cx.opened_url().as_deref(), Some("http://localhost:4000/"));
    }

    #[gpui::test]
    async fn test_native_pages_get_the_keyboard_back_with_focus(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        log.borrow_mut().native = true;
        let view = open_page("example.com", &workspace, cx);
        view.update_in(cx, |view, window, cx| {
            view.focus_address_bar(&FocusAddressBar, window, cx);
        });
        cx.run_until_parked();
        let before = log.borrow().focus_count;
        view.update_in(cx, |view, window, cx| {
            window.focus(&view.focus_handle, cx);
        });
        cx.run_until_parked();
        assert_eq!(log.borrow().focus_count, before + 1);
    }

    #[gpui::test]
    async fn test_pages_from_files_reload_when_files_change(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let fs = workspace.read_with(cx, |workspace, cx| {
            workspace.project().read(cx).fs().as_fake()
        });
        fs.insert_tree(
            path!("/site"),
            serde_json::json!({"index.html": "<p>hi</p>", "style.css": ""}),
        )
        .await;
        let view = open_page(path!("/site/index.html"), &workspace, cx);
        cx.run_until_parked();
        take_calls(&log);

        fs.insert_file(path!("/site/style.css"), b"p { color: red }".to_vec())
            .await;
        fs.insert_file(path!("/site/index.html"), b"<p>hello</p>".to_vec())
            .await;
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(take_calls(&log), ["reload"], "several changes reload once");

        view.update_in(cx, |view, window, cx| {
            view.toggle_auto_reload(&ToggleAutoReload, window, cx)
        });
        fs.insert_file(path!("/site/style.css"), b"".to_vec()).await;
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(take_calls(&log), Vec::<String>::new());

        let localhost = open_page("http://localhost:3000/", &workspace, cx);
        localhost.read_with(cx, |view, _| {
            assert!(
                view.auto_reload.is_none(),
                "dev servers reload their own pages unless asked"
            )
        });
    }

    #[gpui::test]
    async fn test_webviews_talk_to_their_owner(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let weak_workspace = cx.weak_entity();
            let view = cx.new(|cx| {
                BrowserView::webview(
                    WebviewOptions {
                        owner: "builtin-test".into(),
                        root: PathBuf::from("/site"),
                        entry: "index.html".into(),
                        enable_scripts: true,
                        embedded_files: &[],
                        allowed_origins: Vec::new(),
                        project_root: None,
                        retain_when_hidden: false,
                    },
                    "Preview".into(),
                    IconName::Eye,
                    Some(serde_json::json!({"scroll": 4})),
                    weak_workspace,
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        cx.run_until_parked();
        let calls = take_calls(&log);
        assert_eq!(calls[0], r#"webview builtin-test state {"scroll":4}"#);
        assert!(calls.contains(&"navigate cheetah-webview://builtin-test/index.html".to_string()));
        view.read_with(cx, |view, cx| {
            assert_eq!(view.tab_content_text(0, cx), "Preview");
            assert!(view.is_webview());
        });

        let received = Rc::new(RefCell::new(Vec::new()));
        let _subscription = cx.update(|_, cx| {
            let received = received.clone();
            cx.subscribe(&view, move |_, event: &BrowserViewEvent, _| {
                if let BrowserViewEvent::WebviewMessage(message) = event {
                    received.borrow_mut().push(message.clone());
                }
            })
        });
        let events = log.borrow().events.clone().unwrap();
        events
            .unbounded_send(BrowserEvent::WebviewMessage(
                serde_json::json!({"type": "ready"}),
            ))
            .unwrap();
        events
            .unbounded_send(BrowserEvent::WebviewStateChanged(
                serde_json::json!({"scroll": 9}),
            ))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(*received.borrow(), [serde_json::json!({"type": "ready"})]);
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.webview_state(),
                Some(&serde_json::json!({"scroll": 9}))
            );
            assert!(!view.should_serialize(&BrowserViewEvent::TitleChanged));
        });

        view.update(cx, |view, _| {
            view.post_message(&serde_json::json!({"html": "<p>hi</p>"}))
        });
        assert_eq!(take_calls(&log), Vec::<String>::new());
        events
            .unbounded_send(BrowserEvent::LoadingChanged(true))
            .unwrap();
        events
            .unbounded_send(BrowserEvent::LoadingChanged(false))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            take_calls(&log).first().map(String::as_str),
            Some(r#"evaluate Page window.__cheetahWebview?.receive({"html":"<p>hi</p>"});"#)
        );
        view.update(cx, |view, _| {
            view.post_message(&serde_json::json!({"html": "<p>again</p>"}))
        });
        assert_eq!(
            take_calls(&log),
            [r#"evaluate Page window.__cheetahWebview?.receive({"html":"<p>again</p>"});"#]
        );

        open_page("example.com", &workspace, cx);
        cx.executor()
            .advance_clock(WEBVIEW_RELEASE_DELAY + Duration::from_secs(1));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.engine.is_none(), "a hidden web view closes its page")
        });
        take_calls(&log);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&view, true, true, window, cx);
        });
        cx.run_until_parked();
        let calls = take_calls(&log);
        assert!(
            calls.contains(&r#"webview builtin-test state {"scroll":9}"#.to_string()),
            "it opens again with the state its page saved: {calls:?}"
        );
        assert!(calls.contains(&"navigate cheetah-webview://builtin-test/index.html".to_string()));
    }

    #[gpui::test]
    async fn test_tabs_show_the_page_icon(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        let events = log.borrow().events.clone().unwrap();
        log.borrow_mut()
            .script_results
            .push_back(serde_json::json!("https://example.com/icon.svg"));
        events
            .unbounded_send(BrowserEvent::UrlChanged("https://example.com/".into()))
            .unwrap();
        events
            .unbounded_send(BrowserEvent::LoadingChanged(false))
            .unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.favicon.as_ref().map(|uri| uri.as_ref()),
                Some("https://example.com/icon.svg")
            );
        });

        events
            .unbounded_send(BrowserEvent::UrlChanged("https://example.com/b".into()))
            .unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.favicon.is_some()));

        events
            .unbounded_send(BrowserEvent::UrlChanged("https://zed.dev/".into()))
            .unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert!(view.favicon.is_none()));
    }

    #[gpui::test]
    async fn test_pages_follow_the_color_scheme_setting(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        open_page("example.com", &workspace, cx);
        take_calls(&log);
        cx.update(|_, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.browser.get_or_insert_default().color_scheme =
                        Some(BrowserColorScheme::Light);
                });
            });
        });
        cx.run_until_parked();
        assert_eq!(take_calls(&log), ["dark Some(false)"]);
    }

    #[gpui::test]
    async fn test_zoom_steps_through_levels(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        log.borrow_mut().cannot_zoom = true;
        open_page("example.com", &workspace, cx);
        take_calls(&log);
        cx.dispatch_action(ZoomIn);
        cx.dispatch_action(ZoomIn);
        cx.dispatch_action(ZoomOut);
        cx.dispatch_action(ResetZoom);
        assert_eq!(
            take_calls(&log),
            ["zoom 1.1", "zoom 1.25", "zoom 1.1", "zoom 1"]
        );

        assert_eq!(next_zoom_level(0.25, false), 0.25);
        assert_eq!(next_zoom_level(5., true), 5.);
        assert_eq!(next_zoom_level(1.05, true), 1.1);
    }

    #[gpui::test]
    async fn test_find_opens_the_pane_search_when_the_engine_cannot_find(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let deployed = Rc::new(RefCell::new(0));
        cx.update(|_, cx| {
            let deployed = deployed.clone();
            cx.on_action(move |_: &wu_actions::buffer_search::Deploy, _| {
                *deployed.borrow_mut() += 1;
            });
        });
        log.borrow_mut().cannot_find = true;
        let view = open_page("example.com", &workspace, cx);
        view.update_in(cx, |view, window, cx| {
            window.focus(&view.focus_handle, cx);
        });
        cx.dispatch_action(Find);
        cx.run_until_parked();
        assert_eq!(*deployed.borrow(), 1);
        view.read_with(cx, |view, _| assert!(view.find_bar.is_none()));
    }

    #[gpui::test]
    async fn test_find_in_page_counts_and_activates_matches(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        take_calls(&log);

        log.borrow_mut()
            .script_results
            .push_back(serde_json::json!(3));
        let query = project::search::SearchQuery::text(
            "needle",
            true,
            false,
            false,
            Default::default(),
            Default::default(),
            false,
            None,
        )
        .unwrap();
        let matches = view
            .update_in(cx, |view, window, cx| {
                view.find_matches(std::sync::Arc::new(query), window, cx)
            })
            .await;
        assert_eq!(matches, [0, 1, 2]);
        view.update_in(cx, |view, window, cx| {
            view.activate_match(2, &matches, SearchToken::default(), window, cx);
            view.clear_matches(window, cx);
        });
        assert_eq!(
            take_calls(&log),
            [
                r#"evaluate Isolated return __cheetahFind.search({"text":"needle","caseSensitive":false,"wholeWord":true,"regex":false});"#,
                "evaluate Isolated return __cheetahFind.activate(2);",
                "evaluate Isolated return __cheetahFind.clear();",
            ]
        );
    }

    #[gpui::test]
    async fn test_loads_search_again_only_while_the_search_bar_is_shown(cx: &mut TestAppContext) {
        let (log, workspace, mut cx) = browser_workspace(cx).await;
        let cx = &mut cx;
        let view = open_page("example.com", &workspace, cx);
        let invalidations = Rc::new(RefCell::new(0));
        let _subscription = cx.update(|_, cx| {
            let invalidations = invalidations.clone();
            cx.subscribe(&view, move |_, event: &SearchEvent, _| {
                if matches!(event, SearchEvent::MatchesInvalidated) {
                    *invalidations.borrow_mut() += 1;
                }
            })
        });
        let finish_load = |cx: &mut VisualTestContext| {
            let events = log.borrow().events.clone().unwrap();
            events
                .unbounded_send(BrowserEvent::LoadingChanged(true))
                .unwrap();
            events
                .unbounded_send(BrowserEvent::LoadingChanged(false))
                .unwrap();
            cx.run_until_parked();
        };

        finish_load(cx);
        assert_eq!(*invalidations.borrow(), 0);
        view.update_in(cx, |view, window, cx| {
            view.search_bar_visibility_changed(true, window, cx)
        });
        finish_load(cx);
        assert_eq!(*invalidations.borrow(), 1);
        view.update_in(cx, |view, window, cx| {
            view.search_bar_visibility_changed(false, window, cx)
        });
        finish_load(cx);
        assert_eq!(*invalidations.borrow(), 1);
    }

    #[test]
    fn test_unique_download_paths() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path();
        assert_eq!(
            unique_path_in(directory, "report.pdf"),
            directory.join("report.pdf")
        );
        std::fs::write(directory.join("report.pdf"), "").unwrap();
        std::fs::write(directory.join("report (1).pdf"), "").unwrap();
        assert_eq!(
            unique_path_in(directory, "report.pdf"),
            directory.join("report (2).pdf")
        );
        assert_eq!(
            unique_path_in(directory, "../../etc/passwd"),
            directory.join("passwd")
        );
        assert_eq!(
            unique_path_in(directory, ".zshrc"),
            directory.join("download")
        );
    }

    #[test]
    fn test_url_from_input() {
        let url_from_input = |input| url_from_input(input, DEFAULT_SEARCH_URL);
        assert_eq!(url_from_input("https://zed.dev"), "https://zed.dev");
        assert_eq!(url_from_input(" example.com/a "), "https://example.com/a");
        assert_eq!(url_from_input("localhost:3000"), "http://localhost:3000");
        assert_eq!(
            url_from_input("127.0.0.1:8080/x"),
            "http://127.0.0.1:8080/x"
        );
        assert_eq!(url_from_input("/tmp/page.html"), "file:///tmp/page.html");
        #[cfg(windows)]
        assert_eq!(
            url_from_input(r"C:\site\index.html"),
            "file:///C:/site/index.html"
        );
        assert_eq!(url_from_input("about:blank"), "about:blank");
        assert_eq!(
            url_from_input("rust borrow checker"),
            "https://duckduckgo.com/?q=rust+borrow+checker"
        );
    }
}
