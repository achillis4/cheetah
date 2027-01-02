//! The engine against the installed WebView2 Runtime, in a hidden window whose messages the
//! tests pump themselves.

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

use browser::{
    BrowserEngine as _, BrowserEvent, BrowserRequest, EngineChannels, PageStorage, ScriptResult,
    ScriptWorld, WebviewBootstrap, WebviewOptions,
};
use futures::channel::mpsc;
use gpui::{Bounds, DevicePixels, NativeViewVisual, Point, TestAppContext, point, size};
use serde_json::json;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    Graphics::DirectComposition::{
        DCompositionCreateDevice2, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
    },
    System::{
        Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
        LibraryLoader::GetModuleHandleW,
    },
    UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE,
        PeekMessageW, RegisterClassW, WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    },
};
use windows_core::{Interface as _, w};

use crate::engine::{Host, SharedEnvironment, WebView2Engine};

const TIMEOUT: Duration = Duration::from_secs(90);

/// Engines in several threads at once crashed on GitHub's runner. The app runs every page on its
/// one UI thread, so the tests take turns.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// A hidden window with a DirectComposition tree, standing in for GPUI's.
struct TestWindow {
    window: HWND,
    device: IDCompositionDevice,
    root: IDCompositionVisual,
    _target: IDCompositionTarget,
    _data: tempfile::TempDir,
    environment: SharedEnvironment,
    _turn: MutexGuard<'static, ()>,
}

unsafe extern "system" fn window_procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

impl TestWindow {
    fn new() -> Self {
        // A test that failed while holding the lock leaves nothing behind for the next.
        let turn = ONE_AT_A_TIME
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED)
                .ok()
                .expect("COM starts");
            let instance = GetModuleHandleW(None).expect("the test has a module");
            let class_name = w!("CheetahWebView2Test");
            // Fails harmlessly when an earlier test registered it.
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(window_procedure),
                hInstance: instance.into(),
                lpszClassName: class_name,
                ..Default::default()
            });
            let window = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class_name,
                w!("WebView2 test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                800,
                600,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("the window is created");
            let device: IDCompositionDevice =
                DCompositionCreateDevice2(None::<&windows_core::IUnknown>)
                    .expect("DirectComposition starts");
            let target = device
                .CreateTargetForHwnd(window, true)
                .expect("the window takes a composition target");
            let root = device.CreateVisual().expect("a visual is created");
            target.SetRoot(&root).expect("the root visual is set");
            device.Commit().expect("the tree is committed");
            let data = tempfile::tempdir().expect("a data folder is created");
            let environment = SharedEnvironment::in_folder(data.path().to_path_buf());
            Self {
                window,
                device,
                root,
                _target: target,
                _data: data,
                environment,
                _turn: turn,
            }
        }
    }

    fn host(&self, cx: &TestAppContext) -> Host {
        self.host_and_visual(cx).0
    }

    /// A host, and its visual's state, through which a test replaces the visual.
    fn host_and_visual(&self, cx: &TestAppContext) -> (Host, Rc<TestVisualState>) {
        let visual = TestVisual::add(&self.device, &self.root);
        let state = visual.state.clone();
        let host = Host {
            window: self.window,
            visual,
            scale_factor: 1.,
            executor: cx.foreground_executor().clone(),
            background_executor: cx.background_executor.clone(),
        };
        (host, state)
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.window) }.expect("the window is destroyed");
    }
}

struct TestVisual {
    state: Rc<TestVisualState>,
}

struct TestVisualState {
    device: IDCompositionDevice,
    container: IDCompositionVisual,
    visual: RefCell<IDCompositionVisual>,
    on_replaced: RefCell<Option<Box<dyn Fn()>>>,
}

impl TestVisualState {
    fn visual(&self) -> windows_core::IUnknown {
        self.visual
            .borrow()
            .cast()
            .expect("a visual is an IUnknown")
    }

    /// Does what GPUI's window does after a lost device: a new visual in place of the old.
    fn replace(&self) {
        unsafe {
            let visual = self.device.CreateVisual().expect("a visual is created");
            self.container
                .RemoveVisual(&*self.visual.borrow())
                .expect("the old visual is removed");
            self.container
                .AddVisual(&visual, true, None::<&IDCompositionVisual>)
                .expect("the visual is added");
            self.device.Commit().expect("the tree is committed");
            *self.visual.borrow_mut() = visual;
        }
        if let Some(callback) = &*self.on_replaced.borrow() {
            callback();
        }
    }
}

impl TestVisual {
    fn add(device: &IDCompositionDevice, container: &IDCompositionVisual) -> Box<Self> {
        unsafe {
            let visual = device.CreateVisual().expect("a visual is created");
            container
                .AddVisual(&visual, true, None::<&IDCompositionVisual>)
                .expect("the visual is added");
            Box::new(Self {
                state: Rc::new(TestVisualState {
                    device: device.clone(),
                    container: container.clone(),
                    visual: RefCell::new(visual),
                    on_replaced: RefCell::default(),
                }),
            })
        }
    }
}

impl NativeViewVisual for TestVisual {
    fn visual(&self) -> windows_core::IUnknown {
        self.state.visual.borrow().clone().into()
    }

    fn set_origin(&self, _origin: Point<DevicePixels>) -> anyhow::Result<()> {
        Ok(())
    }

    fn commit(&self) -> anyhow::Result<()> {
        unsafe { self.state.device.Commit() }?;
        Ok(())
    }

    fn create_sibling(&self) -> anyhow::Result<Box<dyn NativeViewVisual>> {
        Ok(Self::add(&self.state.device, &self.state.container))
    }

    fn on_replaced(&self, callback: Box<dyn Fn()>) {
        *self.state.on_replaced.borrow_mut() = Some(callback);
    }
}

/// A page and what it reports.
struct TestPage {
    engine: WebView2Engine,
    events: mpsc::UnboundedReceiver<BrowserEvent>,
    requests: mpsc::UnboundedReceiver<BrowserRequest>,
}

fn channels() -> (
    EngineChannels,
    mpsc::UnboundedReceiver<BrowserEvent>,
    mpsc::UnboundedReceiver<BrowserRequest>,
) {
    let (events, event_stream) = mpsc::unbounded();
    let (requests, request_stream) = mpsc::unbounded();
    (
        EngineChannels { events, requests },
        event_stream,
        request_stream,
    )
}

impl TestPage {
    fn new(window: &TestWindow, cx: &TestAppContext) -> Self {
        let (channels, events, requests) = channels();
        let engine = WebView2Engine::new(
            channels,
            &window.environment,
            &PageStorage::Ephemeral("test".into()),
            window.host(cx),
        );
        Self {
            engine,
            events,
            requests,
        }
    }

    fn wait_for_event(
        &mut self,
        cx: &mut TestAppContext,
        mut matches: impl FnMut(&BrowserEvent) -> bool,
    ) -> BrowserEvent {
        pump_until(cx, || {
            while let Ok(event) = self.events.try_recv() {
                if let BrowserEvent::Crashed(reason) = &event {
                    panic!("the page crashed: {reason}");
                }
                if matches(&event) {
                    return Some(event);
                }
            }
            None
        })
    }

    fn wait_for_request(&mut self, cx: &mut TestAppContext) -> BrowserRequest {
        pump_until(cx, || self.requests.try_recv().ok())
    }

    fn load(&mut self, cx: &mut TestAppContext, html: &str) {
        self.engine
            .navigate(&format!("data:text/html,{}", urlencoding(html)));
        self.wait_for_event(cx, |event| {
            matches!(event, BrowserEvent::LoadingChanged(false))
        });
    }

    fn pixel_ratio(&mut self, cx: &mut TestAppContext) -> f64 {
        self.evaluate(cx, "return window.devicePixelRatio")
            .as_f64()
            .expect("the ratio is a number")
    }

    /// A new zoom factor reaches the page asynchronously.
    fn wait_for_pixel_ratio(&mut self, cx: &mut TestAppContext, expected: f64) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let ratio = self.pixel_ratio(cx);
            if (ratio - expected).abs() < 0.01 {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the page's pixel ratio stayed {ratio}, not {expected}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn evaluate(&mut self, cx: &mut TestAppContext, script: &str) -> serde_json::Value {
        let result = self.engine.evaluate(script, ScriptWorld::Page);
        wait_for_script(cx, result)
    }
}

fn wait_for_script(cx: &mut TestAppContext, mut result: ScriptResult) -> serde_json::Value {
    pump_until(cx, || match result.try_recv() {
        Ok(Some(value)) => Some(value.expect("the script runs")),
        Ok(None) => None,
        Err(_) => panic!("the engine dropped the script"),
    })
}

/// Runs WebView2's callbacks and GPUI's tasks until `poll` has an answer.
fn pump_until<T>(cx: &mut TestAppContext, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(answer) = poll() {
            return answer;
        }
        assert!(Instant::now() < deadline, "WebView2 didn't answer in time");
        unsafe {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
        }
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn urlencoding(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[gpui::test]
fn test_pages_load_report_and_run_scripts(cx: &mut TestAppContext) {
    let window = TestWindow::new();
    let mut page = TestPage::new(&window, cx);
    page.engine.navigate(&format!(
        "data:text/html,{}",
        urlencoding("<title>Hello</title><p>hi")
    ));
    page.wait_for_event(
        cx,
        |event| matches!(event, BrowserEvent::TitleChanged(title) if title == "Hello"),
    );
    assert_eq!(page.evaluate(cx, "return document.title"), json!("Hello"));
    // The script is the body of an async function, whose promise is waited for.
    assert_eq!(
        page.evaluate(
            cx,
            "await new Promise(resolve => setTimeout(resolve, 10)); return [1, 'two']"
        ),
        json!([1, "two"])
    );
    let mut failed = page
        .engine
        .evaluate("throw new Error('nope')", ScriptWorld::Page);
    let error = pump_until(cx, || match failed.try_recv() {
        Ok(Some(result)) => Some(result.expect_err("the script fails")),
        Ok(None) => None,
        Err(_) => panic!("the engine dropped the script"),
    });
    assert!(error.to_string().contains("nope"), "{error:#}");
}

#[gpui::test]
fn test_pages_zoom_with_the_tab_and_the_window(cx: &mut TestAppContext) {
    let window = TestWindow::new();
    let mut page = TestPage::new(&window, cx);
    let bounds = Bounds::new(
        point(DevicePixels(0), DevicePixels(0)),
        size(DevicePixels(400), DevicePixels(300)),
    );
    page.engine.place(bounds, 1., 1.);
    page.load(cx, "<p>zoom");
    let unzoomed = page.pixel_ratio(cx);

    page.engine.place(bounds, 1.5, 1.5);
    page.wait_for_pixel_ratio(cx, unzoomed * 1.5);

    // The tab's zoom multiplies the window's.
    page.engine.set_zoom(2.);
    page.wait_for_pixel_ratio(cx, unzoomed * 3.);

    page.engine.place(bounds, 1., 1.);
    page.wait_for_pixel_ratio(cx, unzoomed * 2.);
}

#[gpui::test]
fn test_pages_draw_in_a_new_visual_after_a_lost_device(cx: &mut TestAppContext) {
    let window = TestWindow::new();
    let (channels, events, requests) = channels();
    let (host, visual) = window.host_and_visual(cx);
    let engine = WebView2Engine::new(
        channels,
        &window.environment,
        &PageStorage::Ephemeral("test".into()),
        host,
    );
    let mut page = TestPage {
        engine,
        events,
        requests,
    };
    page.load(cx, "<title>Before</title>");
    let target = |page: &TestPage| {
        page.engine.root_visual_target().map(|target| {
            target
                .cast::<windows_core::IUnknown>()
                .expect("an IUnknown")
        })
    };
    assert_eq!(target(&page), Some(visual.visual()));

    visual.replace();
    let new_visual = visual.visual();
    pump_until(cx, || {
        (target(&page) == Some(new_visual.clone())).then_some(())
    });
    page.load(cx, "<title>After</title>");
    assert_eq!(page.evaluate(cx, "return document.title"), json!("After"));
}

#[gpui::test]
fn test_script_dialogs_wait_for_answers(cx: &mut TestAppContext) {
    let window = TestWindow::new();
    let mut page = TestPage::new(&window, cx);
    page.load(cx, "<title>Dialogs</title>");
    let answer = page
        .engine
        .evaluate("return confirm('Sure?')", ScriptWorld::Page);
    let dialog = page.wait_for_event(cx, |event| {
        matches!(event, BrowserEvent::DialogRequested(_))
    });
    let BrowserEvent::DialogRequested(dialog) = dialog else {
        unreachable!()
    };
    assert_eq!(dialog.message, "Sure?");
    assert_eq!(dialog.kind, browser::ScriptDialogKind::Confirm);
    page.engine.answer_dialog(true, None);
    assert_eq!(wait_for_script(cx, answer), json!(true));
}

#[gpui::test]
fn test_popups_are_handed_to_the_app(cx: &mut TestAppContext) {
    let window = TestWindow::new();
    let mut page = TestPage::new(&window, cx);
    page.load(cx, "<title>Opener</title>");
    let opened = page.engine.evaluate(
        "const popup = window.open('about:blank'); return popup !== null",
        ScriptWorld::Page,
    );
    let request = page.wait_for_request(cx);
    assert!(matches!(request, BrowserRequest::NewPage { .. }));
    assert_eq!(wait_for_script(cx, opened), json!(true));
}

#[gpui::test]
fn test_webviews_serve_their_files_and_post_messages(cx: &mut TestAppContext) {
    let window = TestWindow::new();
    let folder = tempfile::tempdir().expect("a folder is created");
    std::fs::write(
        folder.path().join("index.html"),
        "<title>Web view</title><script src=\"app.js\"></script>",
    )
    .expect("the page is written");
    std::fs::write(
        folder.path().join("app.js"),
        "acquireCheetahApi().postMessage({ hello: location.href });",
    )
    .expect("the script is written");
    let options = WebviewOptions {
        owner: "builtin-test".into(),
        root: folder.path().to_path_buf(),
        entry: "index.html".into(),
        enable_scripts: true,
        embedded_files: &[],
        allowed_origins: Vec::new(),
        project_root: None,
        retain_when_hidden: false,
    };
    let bootstrap = WebviewBootstrap {
        state: None,
        theme: json!({}),
    };
    let (channels, events, requests) = channels();
    let engine = WebView2Engine::new_webview(
        channels,
        &window.environment,
        &options,
        &bootstrap,
        window.host(cx),
    )
    .expect("the web view is created");
    let mut page = TestPage {
        engine,
        events,
        requests,
    };
    let message = page.wait_for_event(cx, |event| matches!(event, BrowserEvent::WebviewMessage(_)));
    assert_eq!(
        message,
        BrowserEvent::WebviewMessage(json!({
            "hello": "cheetah-webview://builtin-test/index.html"
        }))
    );

    // Files are read off the UI thread, large ones included, and a missing one is refused.
    let large_size = 32 << 20;
    std::fs::write(folder.path().join("large.bin"), vec![b'x'; large_size])
        .expect("the large file is written");
    assert_eq!(
        page.evaluate(
            cx,
            "const response = await fetch('large.bin'); \
             return (await response.arrayBuffer()).byteLength"
        ),
        json!(large_size)
    );
    assert_eq!(
        page.evaluate(cx, "return (await fetch('missing.txt')).status"),
        json!(404)
    );

    // Pages elsewhere open in a browser tab instead.
    page.engine.navigate("https://example.com/");
    let request = page.wait_for_request(cx);
    assert!(matches!(
        request,
        BrowserRequest::OpenInNewTab { url, .. } if url == "https://example.com/"
    ));
}

/// What a debugger asks first: the pages that can be attached to.
fn debugger_targets(port: u16) -> std::io::Result<String> {
    use std::io::{Read as _, Write as _};

    let mut stream = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        stream,
        "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = Vec::new();
    let mut buffer = [0; 4096];
    // The server may keep the connection open, so a read that times out ends it too.
    while let Ok(read @ 1..) = stream.read(&mut buffer) {
        response.extend_from_slice(&buffer[..read]);
        if response.ends_with(b"]") || response.ends_with(b"]\n") {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&response).into_owned())
}

#[gpui::test]
async fn test_debugger_can_find_a_debugging_page(cx: &mut TestAppContext) {
    let mut window = TestWindow::new();
    let port = browser::free_port().expect("a port is free");
    let folder = tempfile::tempdir().expect("a data folder is created");
    window.environment = SharedEnvironment::debugging_in_folder(folder.path().to_path_buf(), port);
    let mut page = TestPage::new(&window, cx);
    page.load(cx, "<title>being debugged</title>");

    let targets = debugger_targets(port).expect("the debugging port answers");
    assert!(targets.contains("being debugged"), "{targets}");
    assert!(targets.contains("webSocketDebuggerUrl"), "{targets}");
}
