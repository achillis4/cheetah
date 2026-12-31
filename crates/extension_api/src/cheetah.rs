//! Cheetah's own extension API: commands and web views. Turn on the `cheetah` feature, implement
//! [`CheetahExtension`] next to [`Extension`], and register the type with
//! [`register_cheetah_extension!`](crate::register_cheetah_extension) instead of
//! [`register_extension!`](crate::register_extension).
//!
//! Extensions that use it load only in Cheetah.

use crate::Extension;
use serde_json::Value;

pub use wit::cheetah::extension::webview::{Location, WebviewOptions};

#[cfg(target_arch = "wasm32")]
#[unsafe(link_section = "cheetah:api-version")]
#[doc(hidden)]
pub static CHEETAH_API_VERSION: [u8; 6] = [0, 1, 0, 0, 0, 0];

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
}
