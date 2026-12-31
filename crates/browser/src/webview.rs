//! Web views: pages that Cheetah or an extension shows from its own files, served from
//! `cheetah-webview://<owner>/`, with a message bridge to their owner and the theme's colors.
//! Engines serve the files and carry the messages; the rules for both live here, so that every
//! engine applies the same ones.

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context as _, Result};
use gpui::{App, Hsla};
use serde_json::{Map, Value, json};
use theme::ActiveTheme as _;
use theme_settings::ThemeSettings;

use crate::BrowserEvent;
use settings::Settings as _;

/// The scheme web view pages are served from.
pub const WEBVIEW_SCHEME: &str = "cheetah-webview";

/// Where a web view's embedded files are served, ahead of its folder.
pub const EMBEDDED_PREFIX: &str = "__cheetah/";

const BRIDGE_SCRIPT: &str = include_str!("webview_bridge.js");

/// What a web view shows and what it may do.
#[derive(Clone, Debug)]
pub struct WebviewOptions {
    /// Who the web view belongs to: an extension's id, or `builtin-markdown` and the like. It is
    /// the host of the web view's addresses and keeps its storage apart from other owners'.
    pub owner: String,
    /// The folder the web view's files are served from. Nothing outside it is served.
    pub root: PathBuf,
    /// The page first shown, relative to `root`.
    pub entry: String,
    /// Whether files from `root` may run as scripts. Leave it off when `root` holds content
    /// rather than the owner's code, such as the folder of a document being previewed.
    pub enable_scripts: bool,
    /// The owner's own files, built into Cheetah and served under `/__cheetah/` ahead of
    /// `root`, by their path there. They may always run as scripts.
    pub embedded_files: &'static [(&'static str, &'static str)],
    /// Origins, such as `https://cdn.example.com`, that pages may also load from. Every other
    /// network load is refused.
    pub allowed_origins: Vec<String>,
    /// Whether a hidden web view keeps its page, as browser tabs do. Otherwise its page is
    /// closed after `WEBVIEW_RELEASE_DELAY` and opened again, with its saved state, when it is
    /// shown, which saves memory for pages that restore themselves from their state.
    pub retain_when_hidden: bool,
}

/// How long a hidden web view that doesn't keep its page waits before closing it, so that
/// switching tabs quickly doesn't reload it.
pub const WEBVIEW_RELEASE_DELAY: std::time::Duration = std::time::Duration::from_secs(30);

impl WebviewOptions {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.owner.is_empty()
                && self
                    .owner
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.'),
            "a web view's owner can only have lowercase letters, digits, dashes and dots: {:?}",
            self.owner
        );
        for origin in &self.allowed_origins {
            let url = url::Url::parse(origin)
                .with_context(|| format!("{origin:?} is not a valid origin"))?;
            anyhow::ensure!(
                matches!(url.scheme(), "https" | "http") && url.host().is_some(),
                "{origin:?} is not an http or https origin"
            );
        }
        Ok(())
    }

    /// The address of a file in the web view's folder.
    pub fn url(&self, path: &str) -> String {
        format!(
            "{WEBVIEW_SCHEME}://{}/{}",
            self.owner,
            path.trim_start_matches('/')
        )
    }

    /// The policy sent with every file: the web view's own files, data URLs for images and
    /// fonts, inline styles, and the allowed origins. Scripts from the embedded files, and from
    /// the folder and the allowed origins only when enabled.
    pub fn content_security_policy(&self) -> String {
        let origins = self
            .allowed_origins
            .iter()
            .map(|origin| format!(" {}", origin.trim_end_matches('/')))
            .collect::<String>();
        let mut scripts = Vec::new();
        if !self.embedded_files.is_empty() {
            scripts.push(self.url(EMBEDDED_PREFIX));
        }
        if self.enable_scripts {
            scripts.push(format!("'self'{origins}"));
        }
        let scripts = if scripts.is_empty() {
            "'none'".to_string()
        } else {
            scripts.join(" ")
        };
        format!(
            "default-src 'none'; img-src 'self' data:{origins}; media-src 'self'{origins}; \
             font-src 'self' data:{origins}; style-src 'self' 'unsafe-inline'{origins}; \
             script-src {scripts}; connect-src 'self'{origins}; frame-src 'self'"
        )
    }

    /// Reads the file an address names, with its MIME type. Refuses addresses for another
    /// owner and paths that lead outside the folder, through `..` or a link.
    pub fn read_file(&self, url: &str) -> Result<(Vec<u8>, &'static str)> {
        let url = url::Url::parse(url).context("not a valid address")?;
        anyhow::ensure!(
            url.scheme() == WEBVIEW_SCHEME && url.host_str() == Some(self.owner.as_str()),
            "the address is not this web view's"
        );
        let mut relative = PathBuf::new();
        for segment in url.path_segments().into_iter().flatten() {
            let segment = percent_encoding::percent_decode_str(segment)
                .decode_utf8()
                .context("the path is not UTF-8")?;
            let path = Path::new(segment.as_ref());
            for component in path.components() {
                match component {
                    Component::Normal(part) => relative.push(part),
                    Component::CurDir => {}
                    _ => anyhow::bail!("the path leaves the web view's folder"),
                }
            }
        }
        anyhow::ensure!(relative.file_name().is_some(), "the address names no file");
        if let Ok(embedded) = relative.strip_prefix(EMBEDDED_PREFIX.trim_end_matches('/')) {
            let path = embedded.to_string_lossy();
            let (_, contents) = self
                .embedded_files
                .iter()
                .find(|(name, _)| *name == path)
                .with_context(|| format!("no built-in file {path:?}"))?;
            return Ok((contents.as_bytes().to_vec(), mime_type(embedded)));
        }
        let root = fs::canonicalize(&self.root)
            .with_context(|| format!("the web view's folder {:?} is missing", self.root))?;
        let file = fs::canonicalize(root.join(&relative))
            .with_context(|| format!("{relative:?} is not in the web view's folder"))?;
        anyhow::ensure!(
            file.starts_with(&root),
            "{relative:?} leads outside the web view's folder"
        );
        let contents = fs::read(&file).with_context(|| format!("could not read {file:?}"))?;
        Ok((contents, mime_type(&file)))
    }
}

/// What a web view's pages start with: their saved state and the theme.
#[derive(Clone, Debug, PartialEq)]
pub struct WebviewBootstrap {
    pub state: Option<Value>,
    pub theme: Value,
}

impl WebviewBootstrap {
    /// The script an engine runs at the start of every page, in the page's own world.
    /// `host_post` is a JavaScript expression for a function that sends a string to Cheetah.
    pub fn script(&self, host_post: &str) -> String {
        let bootstrap = json!({ "state": self.state, "theme": self.theme });
        BRIDGE_SCRIPT
            .replacen("__CHEETAH_BOOTSTRAP__", &bootstrap.to_string(), 1)
            .replacen("__CHEETAH_HOST_POST__", &format!("({host_post})"), 1)
    }
}

/// The event for a string a page sent through the bridge, or `None` if it isn't one.
pub fn parse_message(message: &str) -> Option<BrowserEvent> {
    let Value::Object(mut message) = serde_json::from_str(message).ok()? else {
        return None;
    };
    let data = message.remove("data").unwrap_or(Value::Null);
    match message.get("kind")?.as_str()? {
        "message" => Some(BrowserEvent::WebviewMessage(data)),
        "state" => Some(BrowserEvent::WebviewStateChanged(data)),
        _ => None,
    }
}

/// The script that delivers a message from the owner to the page.
pub(crate) fn receive_script(message: &Value) -> String {
    format!("window.__cheetahWebview?.receive({message});")
}

/// The script that applies a new theme to a page.
pub(crate) fn set_theme_script(theme: &Value) -> String {
    format!("window.__cheetahWebview?.setTheme({theme});")
}

/// The theme as CSS variables, under Cheetah's names and the ones VS Code web views use, and
/// whether it is light or dark.
pub fn theme(cx: &App) -> Value {
    let theme = cx.theme();
    let colors = theme.colors();
    let settings = ThemeSettings::get_global(cx);
    let mut variables = Map::new();
    let mut add = |names: &[&str], value: String| {
        for name in names {
            variables.insert((*name).to_string(), Value::String(value.clone()));
        }
    };
    add(
        &["--cheetah-editor-background", "--vscode-editor-background"],
        css_color(colors.editor_background),
    );
    add(
        &["--cheetah-editor-foreground", "--vscode-editor-foreground"],
        css_color(colors.editor_foreground),
    );
    add(
        &["--cheetah-foreground", "--vscode-foreground"],
        css_color(colors.text),
    );
    add(
        &[
            "--cheetah-muted-foreground",
            "--vscode-descriptionForeground",
        ],
        css_color(colors.text_muted),
    );
    add(
        &[
            "--cheetah-placeholder-foreground",
            "--vscode-input-placeholderForeground",
        ],
        css_color(colors.text_placeholder),
    );
    add(
        &[
            "--cheetah-border",
            "--vscode-panel-border",
            "--vscode-widget-border",
        ],
        css_color(colors.border),
    );
    add(
        &["--cheetah-focus-border", "--vscode-focusBorder"],
        css_color(colors.border_focused),
    );
    add(
        &[
            "--cheetah-link",
            "--vscode-textLink-foreground",
            "--vscode-button-background",
        ],
        css_color(colors.text_accent),
    );
    add(
        &["--vscode-button-foreground"],
        css_color(colors.editor_background),
    );
    add(
        &["--cheetah-input-background", "--vscode-input-background"],
        css_color(colors.element_background),
    );
    add(&["--vscode-input-foreground"], css_color(colors.text));
    add(
        &[
            "--cheetah-code-background",
            "--vscode-textCodeBlock-background",
        ],
        css_color(colors.surface_background),
    );
    add(
        &[
            "--cheetah-scrollbar-thumb",
            "--vscode-scrollbarSlider-background",
        ],
        css_color(colors.scrollbar_thumb_background),
    );
    add(
        &["--cheetah-font-family", "--vscode-font-family"],
        css_font_family(&settings.ui_font.family),
    );
    add(
        &["--cheetah-font-size", "--vscode-font-size"],
        format!("{}px", f32::from(settings.ui_font_size(cx))),
    );
    add(
        &[
            "--cheetah-editor-font-family",
            "--vscode-editor-font-family",
        ],
        css_font_family(&settings.buffer_font.family),
    );
    add(
        &["--cheetah-editor-font-size", "--vscode-editor-font-size"],
        format!("{}px", f32::from(settings.buffer_font_size(cx))),
    );
    let kind = if theme.appearance().is_light() {
        "light"
    } else {
        "dark"
    };
    json!({ "kind": kind, "variables": variables })
}

fn css_color(color: Hsla) -> String {
    format!(
        "hsla({:.1}, {:.1}%, {:.1}%, {:.3})",
        color.h * 360.,
        color.s * 100.,
        color.l * 100.,
        color.a
    )
}

fn css_font_family(family: &str) -> String {
    let escaped = family.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\", system-ui, sans-serif")
}

fn mime_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(root: &Path) -> WebviewOptions {
        WebviewOptions {
            owner: "builtin-test".into(),
            root: root.to_path_buf(),
            entry: "index.html".into(),
            enable_scripts: false,
            embedded_files: &[("preview.js", "1"), ("style.css", "body {}")],
            allowed_origins: Vec::new(),
            retain_when_hidden: true,
        }
    }

    #[test]
    fn test_files_are_served_only_from_the_folder() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("site");
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("index.html"), "<p>hi</p>").unwrap();
        fs::write(root.join("assets/app file.js"), "1").unwrap();
        fs::write(folder.path().join("secret.txt"), "secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(folder.path().join("secret.txt"), root.join("link.txt"))
            .unwrap();
        let options = options(&root);

        let (contents, mime) = options
            .read_file("cheetah-webview://builtin-test/index.html")
            .unwrap();
        assert_eq!(
            (contents.as_slice(), mime),
            (b"<p>hi</p>".as_slice(), "text/html; charset=utf-8")
        );
        assert!(
            options
                .read_file("cheetah-webview://builtin-test/assets/app%20file.js?v=2")
                .is_ok()
        );
        let (contents, mime) = options
            .read_file("cheetah-webview://builtin-test/__cheetah/style.css")
            .unwrap();
        assert_eq!(
            (contents.as_slice(), mime),
            (b"body {}".as_slice(), "text/css; charset=utf-8")
        );
        assert!(
            options
                .read_file("cheetah-webview://builtin-test/__cheetah/missing.js")
                .is_err()
        );
        for refused in [
            "cheetah-webview://builtin-test/../secret.txt",
            "cheetah-webview://builtin-test/assets/%2e%2e/%2e%2e/secret.txt",
            "cheetah-webview://builtin-test/%2Fetc%2Fpasswd",
            "cheetah-webview://builtin-test/link.txt",
            "cheetah-webview://other-owner/index.html",
            "https://builtin-test/index.html",
            "cheetah-webview://builtin-test/",
        ] {
            assert!(options.read_file(refused).is_err(), "{refused} was served");
        }
    }

    #[test]
    fn test_content_security_policy() {
        let mut options = options(Path::new("/site"));
        assert!(
            options
                .content_security_policy()
                .contains("script-src cheetah-webview://builtin-test/__cheetah/;")
        );
        options.embedded_files = &[];
        assert!(
            options
                .content_security_policy()
                .contains("script-src 'none'")
        );
        options.enable_scripts = true;
        options.allowed_origins = vec!["https://cdn.example.com/".into()];
        let policy = options.content_security_policy();
        assert!(policy.contains("script-src 'self' https://cdn.example.com;"));
        assert!(policy.contains("connect-src 'self' https://cdn.example.com;"));
        assert!(policy.starts_with("default-src 'none';"));
    }

    #[test]
    fn test_options_are_validated() {
        let mut options = options(Path::new("/site"));
        assert!(options.validate().is_ok());
        options.owner = "Bad Owner".into();
        assert!(options.validate().is_err());
        options.owner = "builtin-test".into();
        options.allowed_origins = vec!["javascript:alert(1)".into()];
        assert!(options.validate().is_err());
    }

    #[test]
    fn test_bridge_messages() {
        assert!(matches!(
            parse_message(r#"{"kind":"message","data":{"type":"ready"}}"#),
            Some(BrowserEvent::WebviewMessage(data)) if data == json!({"type": "ready"})
        ));
        assert!(matches!(
            parse_message(r#"{"kind":"state","data":[1,2]}"#),
            Some(BrowserEvent::WebviewStateChanged(data)) if data == json!([1, 2])
        ));
        assert!(parse_message(r#"{"kind":"other"}"#).is_none());
        assert!(parse_message("not json").is_none());

        let script = WebviewBootstrap {
            state: Some(json!({"scroll": 3})),
            theme: json!({"kind": "dark", "variables": {}}),
        }
        .script("message => window.webkit.messageHandlers.cheetah.postMessage(message)");
        assert!(script.contains(
            r#"const bootstrap = {"state":{"scroll":3},"theme":{"kind":"dark","variables":{}}};"#
        ));
        assert!(script.contains("(message => window.webkit.messageHandlers.cheetah.postMessage(message))(JSON.stringify(message))"));
    }
}
