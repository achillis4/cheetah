//! The browser engine on Windows: Microsoft Edge WebView2, the system web view that ships with
//! Windows 11. Pages are hosted in a DirectComposition visual below GPUI's drawing, which shows
//! through the hole the browser item paints, so GPUI's menus and modals draw over the page.

#[cfg(target_os = "windows")]
mod engine;
#[cfg(all(test, target_os = "windows"))]
mod engine_tests;
#[cfg(target_os = "windows")]
mod page_requests;
#[cfg(target_os = "windows")]
mod webview;

#[cfg(target_os = "windows")]
use anyhow::Context as _;
use anyhow::Result;
use browser::{
    BrowserEngine, BrowserEngineProvider, EngineChannels, PageStorage, WebviewBootstrap,
    WebviewOptions,
};
use gpui::{App, Window};

pub fn init(cx: &mut App) {
    browser::set_engine_provider(WebView2Provider::default(), cx);
}

#[derive(Default)]
pub struct WebView2Provider {
    #[cfg(target_os = "windows")]
    environment: engine::SharedEnvironment,
    /// Made when a debug session first asks for it.
    #[cfg(target_os = "windows")]
    debugging: std::cell::OnceCell<(u16, engine::SharedEnvironment)>,
}

impl BrowserEngineProvider for WebView2Provider {
    fn name(&self) -> &'static str {
        "WebView2"
    }

    #[cfg(target_os = "windows")]
    fn debugging_port(&self) -> Result<u16> {
        if let Some((port, _)) = self.debugging.get() {
            return Ok(*port);
        }
        let port = browser::free_port()?;
        let (port, _) = self
            .debugging
            .get_or_init(|| (port, engine::SharedEnvironment::for_debugging(port)));
        Ok(*port)
    }

    fn shows_files(&self) -> bool {
        true
    }

    fn create(
        &self,
        channels: EngineChannels,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        self.create_with_storage(channels, &PageStorage::Shared, window, cx)
    }

    fn create_webview(
        &self,
        channels: EngineChannels,
        options: &WebviewOptions,
        bootstrap: &WebviewBootstrap,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        #[cfg(target_os = "windows")]
        {
            let host = engine::Host::for_window(window, cx)?;
            Ok(Box::new(engine::WebView2Engine::new_webview(
                channels,
                &self.environment,
                options,
                bootstrap,
                host,
            )?))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (channels, options, bootstrap, window, cx);
            Err(anyhow::anyhow!(
                "the WebView2 engine is only built for Windows"
            ))
        }
    }

    fn create_private(
        &self,
        channels: EngineChannels,
        partition: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        let storage = PageStorage::Ephemeral(partition.to_string());
        self.create_with_storage(channels, &storage, window, cx)
    }

    fn create_with_storage(
        &self,
        channels: EngineChannels,
        storage: &PageStorage,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        #[cfg(target_os = "windows")]
        {
            let host = engine::Host::for_window(window, cx)?;
            let environment = match storage {
                PageStorage::Debugging => {
                    self.debugging_port()?;
                    &self
                        .debugging
                        .get()
                        .context("the debugging environment wasn't made")?
                        .1
                }
                _ => &self.environment,
            };
            Ok(Box::new(engine::WebView2Engine::new(
                channels,
                environment,
                storage,
                host,
            )))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (channels, storage, window, cx);
            Err(anyhow::anyhow!(
                "the WebView2 engine is only built for Windows"
            ))
        }
    }
}
