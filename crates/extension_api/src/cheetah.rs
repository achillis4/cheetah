//! Cheetah's own extension API: commands, web views and custom editors. Turn on the `cheetah` feature, implement
//! [`CheetahExtension`] next to [`Extension`], and register the type with
//! [`register_cheetah_extension!`](crate::register_cheetah_extension) instead of
//! [`register_extension!`](crate::register_extension).
//!
//! Extensions that use it load only in Cheetah.

use crate::Extension;
use serde_json::Value;

/// The editor that has the focus. Needs the `editor:access` capability in the manifest.
pub use wit::cheetah::extension::editor;
/// Text the user can read in a tab, such as a log.
pub use wit::cheetah::extension::output;
/// Tokens and passwords, kept in the system's keychain.
pub use wit::cheetah::extension::secrets;
pub use wit::cheetah::extension::webview::{Location, WebviewOptions};
/// Status bar items, pickers and messages.
pub use wit::cheetah::extension::window;
pub use wit::cheetah::extension::window::{MessageLevel, StatusItem};
/// The open project's files. Needs the `project:read` capability in the manifest.
pub use wit::cheetah::extension::workspace;

#[cfg(target_arch = "wasm32")]
#[unsafe(link_section = "cheetah:api-version")]
#[doc(hidden)]
pub static CHEETAH_API_VERSION: [u8; 6] = [0, 1, 0, 2, 0, 0];

mod wit {
    wit_bindgen::generate!({
        path: "./wit/cheetah_v1.0.0",
        world: "cheetah:extension/cheetah",
        default_bindings_module: "crate::cheetah::wit",
    });
}

wit::export!(Component);

/// What an extension adds to Cheetah beyond Zed's extension API.
pub trait CheetahExtension: Extension {
    /// Runs one of the commands the manifest's `[commands]` declares. `args` is `null` when
    /// the command was run from the command palette.
    fn run_command(&mut self, id: &str, _args: Value) -> Result<(), String> {
        Err(format!("the extension has no command {id}"))
    }

    /// A message a page posted with `acquireCheetahApi().postMessage(message)`. `id` is the id
    /// the web view was opened with: for a panel, its id in the manifest.
    fn webview_message(&mut self, _webview: Webview, _id: &str, _message: Value) {}

    /// A web view was closed.
    fn webview_closed(&mut self, _webview: Webview, _id: &str) {}

    /// Cheetah opened one of the manifest's `custom_editors` for a file. `view_type` is its key
    /// in the manifest, and is also the `id` its page's messages come with. Read and change the
    /// file through [`Webview::document`].
    fn custom_editor_opened(&mut self, _webview: Webview, _view_type: &str) {}

    /// A custom editor's file changed, by an edit from any source, including this extension's
    /// own, or by reloading from disk.
    fn document_changed(&mut self, _webview: Webview, _view_type: &str) {}
}

/// An open web view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Webview(u32);

impl Webview {
    /// Opens a web view, or shows the open one with the same id.
    pub fn open(options: &WebviewOptions) -> Result<Self, String> {
        wit::cheetah::extension::webview::open(options).map(Self)
    }

    /// Sends `message` to the page, which receives it as a `message` event on `window`.
    pub fn post_message(&self, message: &Value) -> Result<(), String> {
        wit::cheetah::extension::webview::post_message(self.0, &message.to_string())
    }

    /// Changes a tab's title.
    pub fn set_title(&self, title: &str) -> Result<(), String> {
        wit::cheetah::extension::webview::set_title(self.0, title)
    }

    /// Closes the web view.
    pub fn close(&self) {
        wit::cheetah::extension::webview::close(self.0)
    }

    /// The file this web view shows, when it is a custom editor.
    pub fn document(&self) -> Document {
        Document(self.0)
    }
}

/// The file a custom editor shows. Text files are changed through Cheetah's buffer, so the tab
/// shows unsaved changes, and saving and undo work as in the text editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Document(u32);

impl Document {
    /// The file's path, relative to its project folder.
    pub fn path(&self) -> Result<String, String> {
        wit::cheetah::extension::document::path(self.0)
    }

    /// The file's text, with its unsaved changes.
    pub fn text(&self) -> Result<String, String> {
        wit::cheetah::extension::document::text(self.0)
    }

    /// Replaces the bytes in `range` of the text with `text`. The range must fall on character
    /// boundaries.
    pub fn edit(&self, range: std::ops::Range<usize>, text: &str) -> Result<(), String> {
        let start = u32::try_from(range.start).map_err(|error| error.to_string())?;
        let end = u32::try_from(range.end).map_err(|error| error.to_string())?;
        wit::cheetah::extension::document::edit(self.0, start, end, text)
    }

    /// Replaces the whole text.
    pub fn replace(&self, text: &str) -> Result<(), String> {
        wit::cheetah::extension::document::replace(self.0, text)
    }

    /// The file's bytes, for custom editors declared with `binary = true`.
    pub fn bytes(&self) -> Result<Vec<u8>, String> {
        wit::cheetah::extension::document::bytes(self.0)
    }
}

/// Registers the provided type as a Cheetah extension: one that implements both [`Extension`]
/// and [`CheetahExtension`].
#[macro_export]
macro_rules! register_cheetah_extension {
    ($extension_type:ty) => {
        zed_extension_api::__extension_entry_point!(zed_extension_api::cheetah::register::<
            $extension_type,
        >());
    };
}

#[doc(hidden)]
pub fn register<T: CheetahExtension + 'static>() {
    let mut extension = Box::new(T::new());
    let cheetah: *mut dyn CheetahExtension = &mut *extension;
    // The box is never moved or dropped once registered, so both statics point at the one
    // instance for the life of the extension.
    unsafe {
        CHEETAH_EXTENSION = Some(cheetah);
    }
    crate::register_extension_boxed(extension);
}

static mut CHEETAH_EXTENSION: Option<*mut dyn CheetahExtension> = None;

fn extension() -> Option<&'static mut dyn CheetahExtension> {
    // Calls into an extension are never concurrent.
    unsafe { CHEETAH_EXTENSION.map(|extension| &mut *extension) }
}

fn parse(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or(Value::Null)
}

struct Component;

impl wit::Guest for Component {
    fn run_command(id: String, args: String) -> Result<(), String> {
        match extension() {
            Some(extension) => extension.run_command(&id, parse(&args)),
            None => Err("the extension isn't registered as a Cheetah extension".into()),
        }
    }

    fn webview_message(webview: u32, id: String, message: String) {
        if let Some(extension) = extension() {
            extension.webview_message(Webview(webview), &id, parse(&message));
        }
    }

    fn webview_closed(webview: u32, id: String) {
        if let Some(extension) = extension() {
            extension.webview_closed(Webview(webview), &id);
        }
    }

    fn custom_editor_opened(webview: u32, view_type: String) {
        if let Some(extension) = extension() {
            extension.custom_editor_opened(Webview(webview), &view_type);
        }
    }

    fn document_changed(webview: u32, view_type: String) {
        if let Some(extension) = extension() {
            extension.document_changed(Webview(webview), &view_type);
        }
    }
}
