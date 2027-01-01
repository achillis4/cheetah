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
}

impl BrowserEngineProvider for WebView2Provider {
    fn name(&self) -> &'static str {
        "WebView2"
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
            let host = engine::Host::for_window(window, cx.foreground_executor().clone())?;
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
            let host = engine::Host::for_window(window, cx.foreground_executor().clone())?;
            Ok(Box::new(engine::WebView2Engine::new(
                channels,
                &self.environment,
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
