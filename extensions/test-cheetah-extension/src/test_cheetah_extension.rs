use serde_json::{Value, json};
use zed_extension_api::cheetah::{CheetahExtension, Location, Webview, WebviewOptions};
use zed_extension_api::{self as zed};

struct TestCheetahExtension {
    greeting: Option<Webview>,
}

impl zed::Extension for TestCheetahExtension {
    fn new() -> Self {
        Self { greeting: None }
    }
}

impl CheetahExtension for TestCheetahExtension {
    fn run_command(&mut self, id: &str, args: Value) -> Result<(), String> {
        match id {
            "open-greeting" => {
                let webview = Webview::open(&WebviewOptions {
                    id: "greeting".into(),
                    title: "Greeting".into(),
                    location: Location::Tab,
                    entry: None,
                    enable_scripts: true,
                    retain_when_hidden: false,
                })?;
                webview.post_message(&json!({ "hello": args }))?;
                self.greeting = Some(webview);
                Ok(())
            }
            "fail" => Err("this command always fails".into()),
            _ => Err(format!("unknown command {id}")),
        }
    }

    fn webview_message(&mut self, webview: Webview, id: &str, message: Value) {
        if message == json!("close") {
            webview.close();
            return;
        }
        webview
            .post_message(&json!({ "echo": message, "from": id }))
            .ok();
        webview.set_title(&format!("Greeting: {message}")).ok();
    }

    fn webview_closed(&mut self, webview: Webview, _id: &str) {
        if self.greeting == Some(webview) {
            self.greeting = None;
        }
    }
}

zed::register_cheetah_extension!(TestCheetahExtension);
