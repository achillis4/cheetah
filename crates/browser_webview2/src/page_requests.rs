//! What pages ask of Cheetah: dialogs, logins, certificates, permissions, downloads and closing.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
};

use anyhow::Result;
use browser::{
    BrowserEvent, BrowserRequest, Download, DownloadState, PermissionKind, ScriptDialog,
    ScriptDialogKind,
};
use futures::channel::{mpsc, oneshot};
use gpui::{BackgroundExecutor, ForegroundExecutor};
use sha2::{Digest as _, Sha256};
use webview2_com::{
    BasicAuthenticationRequestedEventHandler, BytesReceivedChangedEventHandler,
    DownloadStartingEventHandler, Microsoft::Web::WebView2::Win32::*,
    PermissionRequestedEventHandler, ScriptDialogOpeningEventHandler,
    ServerCertificateErrorDetectedEventHandler, StateChangedEventHandler,
    WindowCloseRequestedEventHandler,
};
use windows_core::{HSTRING, Interface, PCWSTR};

use crate::engine::{describe_web_error, read_string};

/// Where a page's requests go, and what answers them later.
#[derive(Clone)]
pub(crate) struct RequestContext {
    pub events: mpsc::UnboundedSender<BrowserEvent>,
    pub requests: mpsc::UnboundedSender<BrowserRequest>,
    pub executor: ForegroundExecutor,
    pub background_executor: BackgroundExecutor,
    /// The script dialog the page waits on, answered by [`answer_dialog`].
    pub open_dialog: Rc<RefCell<Option<OpenDialog>>>,
    /// The host a user name and password were last given for, to tell a refusal from a first
    /// request.
    pub credentials_host: Rc<RefCell<Option<String>>>,
    pub downloads: Rc<RefCell<HashMap<u32, ICoreWebView2DownloadOperation>>>,
    pub next_download_id: Rc<Cell<u32>>,
    /// How many logins the user is asked for.
    pub logins_waiting: Rc<Cell<usize>>,
}

pub(crate) struct OpenDialog {
    arguments: ICoreWebView2ScriptDialogOpeningEventArgs,
    deferral: ICoreWebView2Deferral,
    prompt: bool,
}

/// Answers the page's open script dialog.
pub(crate) fn answer_dialog(context: &RequestContext, accept: bool, text: Option<String>) {
    let Some(dialog) = context.open_dialog.borrow_mut().take() else {
        return;
    };
    let answered = unsafe {
        (|| -> windows_core::Result<()> {
            if accept {
                if dialog.prompt {
                    let text = HSTRING::from(text.unwrap_or_default());
                    dialog.arguments.SetResultText(PCWSTR(text.as_ptr()))?;
                }
                dialog.arguments.Accept()?;
            }
            dialog.deferral.Complete()
        })()
    };
    if let Err(error) = answered {
        log::error!("WebView2, answering a dialog: {error}");
    }
}

pub(crate) fn add_request_handlers(webview: &ICoreWebView2, context: RequestContext) -> Result<()> {
    let mut token = 0i64;
    unsafe {
        webview
            .Settings()?
            .SetAreDefaultScriptDialogsEnabled(false)?;
        webview.add_ScriptDialogOpening(
            &ScriptDialogOpeningEventHandler::create(Box::new({
                let context = context.clone();
                move |_, arguments| {
                    if let Some(arguments) = arguments {
                        script_dialog(&context, arguments).log_request_error("a script dialog");
                    }
                    Ok(())
                }
            })),
            &mut token,
        )?;
        webview.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new({
                let context = context.clone();
                move |_, arguments| {
                    if let Some(arguments) = arguments {
                        permission(&context, arguments).log_request_error("a permission request");
                    }
                    Ok(())
                }
            })),
            &mut token,
        )?;
        webview.add_WindowCloseRequested(
            &WindowCloseRequestedEventHandler::create(Box::new({
                let events = context.events.clone();
                move |_, _| {
                    events.unbounded_send(BrowserEvent::CloseRequested).ok();
                    Ok(())
                }
            })),
            &mut token,
        )?;
        // Newer interfaces: an older runtime leaves these to WebView2's own handling.
        if let Ok(webview) = webview.cast::<ICoreWebView2_10>() {
            webview.add_BasicAuthenticationRequested(
                &BasicAuthenticationRequestedEventHandler::create(Box::new({
                    let context = context.clone();
                    move |_, arguments| {
                        if let Some(arguments) = arguments {
                            credentials(&context, arguments).log_request_error("a login");
                        }
                        Ok(())
                    }
                })),
                &mut token,
            )?;
        }
        if let Ok(webview) = webview.cast::<ICoreWebView2_14>() {
            webview.add_ServerCertificateErrorDetected(
                &ServerCertificateErrorDetectedEventHandler::create(Box::new({
                    let context = context.clone();
                    move |_, arguments| {
                        if let Some(arguments) = arguments {
                            certificate_error(&context, arguments)
                                .log_request_error("a certificate error");
                        }
                        Ok(())
                    }
                })),
                &mut token,
            )?;
        }
        if let Ok(webview) = webview.cast::<ICoreWebView2_4>() {
            webview.add_DownloadStarting(
                &DownloadStartingEventHandler::create(Box::new(move |_, arguments| {
                    if let Some(arguments) = arguments {
                        download(&context, arguments).log_request_error("a download");
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        }
    }
    Ok(())
}

fn answer_later<T: 'static>(
    executor: &ForegroundExecutor,
    answer: oneshot::Receiver<T>,
    default: T,
    call: impl FnOnce(T) + 'static,
) {
    executor
        .spawn(async move { call(answer.await.unwrap_or(default)) })
        .detach();
}

unsafe fn script_dialog(
    context: &RequestContext,
    arguments: ICoreWebView2ScriptDialogOpeningEventArgs,
) -> windows_core::Result<()> {
    unsafe {
        let mut kind = COREWEBVIEW2_SCRIPT_DIALOG_KIND::default();
        arguments.Kind(&mut kind)?;
        let url = read_string(|value| arguments.Uri(value))?;
        let message = read_string(|value| arguments.Message(value))?;
        let kind = match kind {
            COREWEBVIEW2_SCRIPT_DIALOG_KIND_ALERT => ScriptDialogKind::Alert,
            COREWEBVIEW2_SCRIPT_DIALOG_KIND_CONFIRM => ScriptDialogKind::Confirm,
            COREWEBVIEW2_SCRIPT_DIALOG_KIND_PROMPT => ScriptDialogKind::Prompt {
                default_text: read_string(|value| arguments.DefaultText(value))?,
            },
            _ => ScriptDialogKind::LeavePage { reloading: false },
        };
        let prompt = matches!(kind, ScriptDialogKind::Prompt { .. });
        let deferral = arguments.GetDeferral()?;
        // A page that asks again before the last answer gives up on it.
        if let Some(previous) = context.open_dialog.borrow_mut().replace(OpenDialog {
            arguments,
            deferral,
            prompt,
        }) {
            previous.deferral.Complete()?;
        }
        context
            .events
            .unbounded_send(BrowserEvent::DialogRequested(ScriptDialog {
                kind,
                url,
                message,
            }))
            .ok();
    }
    Ok(())
}

unsafe fn permission(
    context: &RequestContext,
    arguments: ICoreWebView2PermissionRequestedEventArgs,
) -> windows_core::Result<()> {
    unsafe {
        let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
        arguments.PermissionKind(&mut kind)?;
        // Other permissions keep WebView2's own handling.
        let kind = match kind {
            COREWEBVIEW2_PERMISSION_KIND_CAMERA => PermissionKind::Camera,
            COREWEBVIEW2_PERMISSION_KIND_MICROPHONE => PermissionKind::Microphone,
            _ => return Ok(()),
        };
        let origin = origin(&read_string(|value| arguments.Uri(value))?);
        let deferral = arguments.GetDeferral()?;
        let (done, answer) = oneshot::channel();
        context
            .requests
            .unbounded_send(BrowserRequest::Permission { origin, kind, done })
            .ok();
        answer_later(&context.executor, answer, false, move |allowed| {
            let state = if allowed {
                COREWEBVIEW2_PERMISSION_STATE_ALLOW
            } else {
                COREWEBVIEW2_PERMISSION_STATE_DENY
            };
            if let Err(error) = arguments.SetState(state).and_then(|()| deferral.Complete()) {
                log::error!("WebView2, answering a permission request: {error}");
            }
        });
    }
    Ok(())
}

unsafe fn credentials(
    context: &RequestContext,
    arguments: ICoreWebView2BasicAuthenticationRequestedEventArgs,
) -> windows_core::Result<()> {
    unsafe {
        let url = read_string(|value| arguments.Uri(value))?;
        let challenge = read_string(|value| arguments.Challenge(value))?;
        let host = origin(&url);
        let retry = context.credentials_host.borrow().as_deref() == Some(host.as_str());
        let deferral = arguments.GetDeferral()?;
        let (done, answer) = oneshot::channel();
        context
            .requests
            .unbounded_send(BrowserRequest::Credentials {
                host: host.clone(),
                realm: realm(&challenge),
                retry,
                done,
            })
            .ok();
        let credentials_host = context.credentials_host.clone();
        let logins_waiting = context.logins_waiting.clone();
        logins_waiting.set(logins_waiting.get() + 1);
        answer_later(&context.executor, answer, None, move |credentials| {
            logins_waiting.set(logins_waiting.get().saturating_sub(1));
            let answered = (|| -> windows_core::Result<()> {
                match credentials {
                    Some((user, password)) => {
                        *credentials_host.borrow_mut() = Some(host);
                        let response = arguments.Response()?;
                        let user = HSTRING::from(user);
                        let password = HSTRING::from(password);
                        response.SetUserName(PCWSTR(user.as_ptr()))?;
                        response.SetPassword(PCWSTR(password.as_ptr()))?;
                    }
                    None => {
                        credentials_host.borrow_mut().take();
                        arguments.SetCancel(true)?;
                    }
                }
                deferral.Complete()
            })();
            if let Err(error) = answered {
                log::error!("WebView2, answering a login: {error}");
            }
        });
    }
    Ok(())
}

unsafe fn certificate_error(
    context: &RequestContext,
    arguments: ICoreWebView2ServerCertificateErrorDetectedEventArgs,
) -> windows_core::Result<()> {
    unsafe {
        let host = origin(&read_string(|value| arguments.RequestUri(value))?);
        let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
        arguments.ErrorStatus(&mut status)?;
        let pem = read_string(|value| arguments.ServerCertificate()?.ToPemEncoding(value))?;
        let Some(fingerprint) = pem_fingerprint(&pem) else {
            // Without a fingerprint an answer couldn't be remembered; WebView2's page explains.
            return Ok(());
        };
        let deferral = arguments.GetDeferral()?;
        let (done, answer) = oneshot::channel();
        context
            .requests
            .unbounded_send(BrowserRequest::UntrustedCertificate {
                host,
                fingerprint,
                reason: describe_web_error(status),
                done,
            })
            .ok();
        answer_later(&context.executor, answer, false, move |trusted| {
            let action = if trusted {
                COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW
            } else {
                COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_CANCEL
            };
            if let Err(error) = arguments
                .SetAction(action)
                .and_then(|()| deferral.Complete())
            {
                log::error!("WebView2, answering a certificate error: {error}");
            }
        });
    }
    Ok(())
}

unsafe fn download(
    context: &RequestContext,
    arguments: ICoreWebView2DownloadStartingEventArgs,
) -> windows_core::Result<()> {
    unsafe {
        let suggested = PathBuf::from(read_string(|value| arguments.ResultFilePath(value))?);
        let name = suggested
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "download".into());
        let path = browser::download_path(&name);
        let path_string = HSTRING::from(path.as_os_str());
        arguments.SetResultFilePath(PCWSTR(path_string.as_ptr()))?;
        // The browser item lists downloads itself, instead of WebView2's download bubble.
        arguments.SetHandled(true)?;
        let operation = arguments.DownloadOperation()?;
        let id = context.next_download_id.get();
        context.next_download_id.set(id + 1);
        context.downloads.borrow_mut().insert(id, operation.clone());

        let report = {
            let events = context.events.clone();
            let downloads = context.downloads.clone();
            move |operation: &ICoreWebView2DownloadOperation| -> windows_core::Result<()> {
                let download = download_state(id, &path, operation)?;
                if download.state != DownloadState::InProgress {
                    downloads.borrow_mut().remove(&id);
                }
                events
                    .unbounded_send(BrowserEvent::DownloadChanged(download))
                    .ok();
                Ok(())
            }
        };
        let mut token = 0i64;
        operation.add_BytesReceivedChanged(
            &BytesReceivedChangedEventHandler::create(Box::new({
                let report = report.clone();
                move |operation, _| match operation {
                    Some(operation) => report(&operation),
                    None => Ok(()),
                }
            })),
            &mut token,
        )?;
        operation.add_StateChanged(
            &StateChangedEventHandler::create(Box::new({
                let report = report.clone();
                move |operation, _| match operation {
                    Some(operation) => report(&operation),
                    None => Ok(()),
                }
            })),
            &mut token,
        )?;
        report(&operation)?;
    }
    Ok(())
}

unsafe fn download_state(
    id: u32,
    path: &std::path::Path,
    operation: &ICoreWebView2DownloadOperation,
) -> windows_core::Result<Download> {
    unsafe {
        let mut state = COREWEBVIEW2_DOWNLOAD_STATE::default();
        operation.State(&mut state)?;
        let mut received = 0i64;
        operation.BytesReceived(&mut received)?;
        let mut total = 0i64;
        operation.TotalBytesToReceive(&mut total)?;
        let state = match state {
            COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED => DownloadState::Complete,
            COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED => {
                let mut reason = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
                operation.InterruptReason(&mut reason)?;
                if reason == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED {
                    DownloadState::Cancelled
                } else {
                    DownloadState::Failed
                }
            }
            _ => DownloadState::InProgress,
        };
        Ok(Download {
            id,
            path: path.to_path_buf(),
            received_bytes: received.max(0) as u64,
            // WebView2 reports -1, or nothing, when the server doesn't tell.
            total_bytes: u64::try_from(total).ok().filter(|total| *total > 0),
            state,
        })
    }
}

/// Stops a download the item lists.
pub(crate) fn cancel_download(context: &RequestContext, id: u32) {
    let operation = context.downloads.borrow().get(&id).cloned();
    if let Some(operation) = operation {
        unsafe { operation.Cancel() }
            .unwrap_or_else(|error| log::error!("WebView2, cancelling a download: {error}"));
    }
}

trait LogRequestError {
    fn log_request_error(self, request: &str);
}

impl LogRequestError for windows_core::Result<()> {
    /// WebView2 ignores what its event handlers return, so their errors are logged here.
    fn log_request_error(self, request: &str) {
        if let Err(error) = self {
            log::error!("WebView2, handling {request}: {error}");
        }
    }
}

/// Who asks, for dialogs' titles: the host, or the scheme for pages without one.
fn origin(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(url) => url
            .host_str()
            .map(str::to_string)
            .unwrap_or_else(|| url.scheme().to_string()),
        Err(_) => url.to_string(),
    }
}

/// The realm of a `WWW-Authenticate` challenge, such as `Basic realm="Staging"`.
fn realm(challenge: &str) -> Option<String> {
    let start = challenge.find("realm=\"")? + "realm=\"".len();
    let length = challenge[start..].find('"')?;
    Some(challenge[start..start + length].to_string())
}

/// The SHA-256 fingerprint of a PEM certificate's DER bytes, in hex.
fn pem_fingerprint(pem: &str) -> Option<String> {
    use base64::Engine as _;
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body.trim())
        .ok()?;
    Some(hex::encode(Sha256::digest(der)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_origins_realms_and_fingerprints() {
        assert_eq!(origin("https://example.com/a?b"), "example.com");
        assert_eq!(origin("file:///C:/site/index.html"), "file");
        assert_eq!(
            realm(r#"Basic realm="Staging", charset="UTF-8""#),
            Some("Staging".into())
        );
        assert_eq!(realm("Basic"), None);

        let pem = "-----BEGIN CERTIFICATE-----\naGVsbG8=\n-----END CERTIFICATE-----\n";
        assert_eq!(
            pem_fingerprint(pem).unwrap(),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(pem_fingerprint("-----BEGIN-----\n!!!\n"), None);
    }
}
