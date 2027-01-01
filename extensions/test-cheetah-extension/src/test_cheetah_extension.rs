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
        if id == "shout" {
            // The page asks for the text when it loads, and sends the text it wants.
            match message {
                Value::String(text) => {
                    webview.document().replace(&text.to_uppercase()).ok();
                }
                _ => post_document(webview),
            }
            return;
        }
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

    fn custom_editor_opened(&mut self, webview: Webview, view_type: &str) {
        let path = webview.document().path().unwrap_or_default();
        webview
            .post_message(&json!({ "opened": view_type, "path": path }))
            .ok();
    }

    fn document_changed(&mut self, webview: Webview, _view_type: &str) {
        post_document(webview);
    }
}

fn post_document(webview: Webview) {
    match webview.document().text() {
        Ok(text) => webview.post_message(&json!({ "text": text })).ok(),
        Err(error) => webview.post_message(&json!({ "error": error })).ok(),
    };
}

zed::register_cheetah_extension!(TestCheetahExtension);
