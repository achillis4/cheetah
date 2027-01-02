//! Web views: pages served from their owner's folder at `cheetah-webview://<owner>/`, which talk
//! to their owner through `chrome.webview.postMessage`.

use std::rc::Rc;

use anyhow::Result;
use browser::{WEBVIEW_SCHEME, WebviewOptions, parse_message};
use webview2_com::{
    CoreWebView2CustomSchemeRegistration, Microsoft::Web::WebView2::Win32::*,
    WebMessageReceivedEventHandler, WebResourceRequestedEventHandler,
};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows_core::{HSTRING, PCWSTR};

use crate::{
    engine::{LogWebView2Error as _, read_string},
    page_requests::RequestContext,
};

/// How the bridge script sends a string to Cheetah.
pub(crate) const HOST_POST: &str = "message => window.chrome.webview.postMessage(message)";

/// The scheme's registration, which the environment needs when it is created.
pub(crate) fn scheme_registration() -> ICoreWebView2CustomSchemeRegistration {
    let registration = CoreWebView2CustomSchemeRegistration::new(WEBVIEW_SCHEME.to_string());
    unsafe {
        // Secure, so that pages get the APIs only secure contexts have, as on the other engines.
        registration.set_treat_as_secure(true);
        registration.set_has_authority_component(true);
    }
    registration.into()
}

/// Serves the web view's files and passes on what its pages post.
pub(crate) fn add_webview_handlers(
    webview: &ICoreWebView2,
    environment: &ICoreWebView2Environment,
    options: Rc<WebviewOptions>,
    requests: &RequestContext,
) -> Result<()> {
    let events = requests.events.clone();
    let mut token = 0i64;
    let filter = HSTRING::from(format!("{WEBVIEW_SCHEME}://*"));
    unsafe {
        webview.AddWebResourceRequestedFilter(
            PCWSTR(filter.as_ptr()),
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
        )?;
        webview.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new({
                let environment = environment.clone();
                let options = options.clone();
                let requests = requests.clone();
                move |_, arguments| {
                    if let Some(arguments) = arguments
                        && let Err(error) = serve(&environment, &options, &requests, arguments)
                    {
                        log::error!("WebView2, serving a web view's file: {error}");
                    }
                    Ok(())
                }
            })),
            &mut token,
        )?;
        webview.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_, arguments| {
                let Some(arguments) = arguments else {
                    return Ok(());
                };
                let source = read_string(|value| arguments.Source(value))?;
                // Only the web view's own pages speak for its owner.
                if !is_webview_url(&options, &source) {
                    return Ok(());
                }
                let Ok(message) = read_string(|value| arguments.TryGetWebMessageAsString(value))
                else {
                    return Ok(());
                };
                if let Some(event) = parse_message(&message) {
                    events.unbounded_send(event).ok();
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// Answers a request for one of the web view's files. The file is read on a background thread,
/// since a large one would otherwise stall the UI, and the request waits on a deferral meanwhile.
fn serve(
    environment: &ICoreWebView2Environment,
    options: &Rc<WebviewOptions>,
    requests: &RequestContext,
    arguments: ICoreWebView2WebResourceRequestedEventArgs,
) -> windows_core::Result<()> {
    let url = unsafe { read_string(|value| arguments.Request()?.Uri(value)) }?;
    let deferral = unsafe { arguments.GetDeferral() }?;
    let read = requests.background_executor.spawn({
        let options = WebviewOptions::clone(options);
        let url = url.clone();
        async move { options.read_file(&url) }
    });
    let environment = environment.clone();
    let options = options.clone();
    requests
        .executor
        .spawn(async move {
            let file = read.await;
            if let Err(error) = unsafe { respond(&environment, &options, &arguments, &url, file) } {
                log::error!("WebView2, serving a web view's file: {error}");
            }
            // Completed even without a response, or the page would wait for it forever.
            unsafe { deferral.Complete() }.log_webview2_error("answering a web view's request");
        })
        .detach();
    Ok(())
}

unsafe fn respond(
    environment: &ICoreWebView2Environment,
    options: &WebviewOptions,
    arguments: &ICoreWebView2WebResourceRequestedEventArgs,
    url: &str,
    file: Result<(Vec<u8>, &'static str)>,
) -> windows_core::Result<()> {
    unsafe {
        let (status, reason, body, headers) = match file {
            Ok((contents, mime_type)) => (
                200,
                "OK",
                contents,
                format!(
                    "Content-Type: {mime_type}\r\nContent-Security-Policy: {}",
                    options.content_security_policy()
                ),
            ),
            Err(error) => {
                log::warn!("web view {}: {url}: {error:#}", options.owner);
                (404, "Not Found", Vec::new(), String::new())
            }
        };
        let stream = SHCreateMemStream(Some(&body));
        let reason = HSTRING::from(reason);
        let headers = HSTRING::from(headers);
        let response = environment.CreateWebResourceResponse(
            stream.as_ref(),
            status,
            PCWSTR(reason.as_ptr()),
            PCWSTR(headers.as_ptr()),
        )?;
        arguments.SetResponse(&response)
    }
}

/// Whether `url` is one of the web view's own addresses.
pub(crate) fn is_webview_url(options: &WebviewOptions, url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| {
        url.scheme() == WEBVIEW_SCHEME && url.host_str() == Some(options.owner.as_str())
    })
}

/// Where a top-level navigation of a web view goes instead, if it leaves the web view.
pub(crate) fn url_leaving_webview(options: &WebviewOptions, url: &str) -> Option<String> {
    if url == "about:blank" || is_webview_url(options, url) {
        None
    } else {
        Some(url.to_string())
    }
}

/// The environment options every page is created with.
pub(crate) fn environment_options(debugging_port: Option<u16>) -> ICoreWebView2EnvironmentOptions {
    let options = webview2_com::CoreWebView2EnvironmentOptions::default();
    if let Some(port) = debugging_port {
        unsafe {
            options.set_additional_browser_arguments(format!("--remote-debugging-port={port}"))
        };
    }
    unsafe { options.set_scheme_registrations(vec![Some(scheme_registration())]) };
    options.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_links_leaving_a_web_view() {
        let options = WebviewOptions {
            owner: "builtin-markdown".into(),
            root: std::path::PathBuf::from("C:\\docs"),
            entry: "index.html".into(),
            enable_scripts: false,
            embedded_files: &[],
            allowed_origins: Vec::new(),
            retain_when_hidden: false,
            project_root: None,
        };
        assert_eq!(
            url_leaving_webview(&options, "cheetah-webview://builtin-markdown/a.html"),
            None
        );
        assert_eq!(url_leaving_webview(&options, "about:blank"), None);
        assert_eq!(
            url_leaving_webview(&options, "cheetah-webview://other/a.html"),
            Some("cheetah-webview://other/a.html".into())
        );
        assert_eq!(
            url_leaving_webview(&options, "https://example.com/"),
            Some("https://example.com/".into())
        );
    }
}
