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

/// Where the files of the open project are served.
pub const PROJECT_PREFIX: &str = "__project";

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
    /// The project folder whose images, media, fonts and data files pages may load from
    /// `/__project/`, if the owner was allowed that.
    pub project_root: Option<PathBuf>,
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
    /// the folder and the allowed origins only when enabled. Enabled scripts may also compile
    /// WebAssembly and use `blob:` addresses for images, media and workers: those hold only
    /// what the page's own scripts made, so injected markup gains nothing from them.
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
        let mut blob = "";
        let mut workers = String::new();
        if self.enable_scripts {
            // Not 'unsafe-eval', which would let strings run as JavaScript too.
            scripts.push(format!("'self' 'wasm-unsafe-eval'{origins}"));
            blob = " blob:";
            workers = format!("; worker-src 'self' blob:{origins}");
        }
        let scripts = if scripts.is_empty() {
            "'none'".to_string()
        } else {
            scripts.join(" ")
        };
        format!(
            "default-src 'none'; img-src 'self' data:{blob}{origins}; \
             media-src 'self'{blob}{origins}; \
             font-src 'self' data:{origins}; style-src 'self' 'unsafe-inline'{origins}; \
             script-src {scripts}; connect-src 'self'{origins}; frame-src 'self'{workers}"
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
        let (root, relative) = match relative.strip_prefix(PROJECT_PREFIX) {
            Ok(relative) => {
                // Anything that could run as a script stays out, as `script-src 'self'` would
                // let a page run it.
                anyhow::ensure!(
                    is_data_file(relative),
                    "web views may only load images, media, fonts and data files of the project"
                );
                let root = self
                    .project_root
                    .as_ref()
                    .context("this web view may not load files of the project")?;
                (root, relative.to_path_buf())
            }
            Err(_) => (&self.root, relative),
        };
        let root = fs::canonicalize(root)
            .with_context(|| format!("the web view's folder {root:?} is missing"))?;
        let file = fs::canonicalize(root.join(&relative))
            .with_context(|| format!("{relative:?} is not in the web view's folder"))?;
        anyhow::ensure!(
            file.starts_with(&root),
            "{relative:?} leads outside the web view's folder"
        );
        // A link named like a data file may point at a script.
        anyhow::ensure!(
            !root_is_project(&self.project_root, &root) || is_data_file(&file),
            "{relative:?} is not a data file"
        );
        let contents = fs::read(&file).with_context(|| format!("could not read {file:?}"))?;
        Ok((contents, mime_type(&file)))
    }
}

fn root_is_project(project_root: &Option<PathBuf>, root: &Path) -> bool {
    project_root
        .as_ref()
        .and_then(|project_root| fs::canonicalize(project_root).ok())
        .is_some_and(|project_root| project_root == root)
}

fn is_data_file(path: &Path) -> bool {
    const EXTENSIONS: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "svg", "avif", "bmp", "ico", "mp3", "wav", "ogg",
        "mp4", "webm", "woff", "woff2", "ttf", "otf", "json", "csv", "tsv", "txt", "md",
    ];
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            EXTENSIONS
                .iter()
                .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        })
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
    let status = theme.status();
    let mut variables = Map::new();
    // VS Code's colors, by the names its web views use, and the Cheetah colors that stand for them.
    #[rustfmt::skip]
    let vscode_colors = [
        (colors.editor_background, "editor-background editorPane-background editorGutter-background breadcrumb-background button-foreground badge-foreground activityBarBadge-foreground"),
        (colors.editor_foreground, "editor-foreground editorCursor-foreground"),
        (colors.editor_line_number, "editorLineNumber-foreground"),
        (colors.editor_active_line_number, "editorLineNumber-activeForeground"),
        (colors.editor_active_line_background, "editor-lineHighlightBackground"),
        (colors.editor_highlighted_line_background, "editor-rangeHighlightBackground"),
        (colors.editor_document_highlight_read_background, "editor-wordHighlightBackground"),
        (colors.editor_document_highlight_write_background, "editor-wordHighlightStrongBackground"),
        (colors.editor_indent_guide, "editorIndentGuide-background1"),
        (colors.editor_indent_guide_active, "editorIndentGuide-activeBackground1"),
        (colors.editor_invisible, "editorWhitespace-foreground"),
        (colors.editor_wrap_guide, "editorRuler-foreground"),
        (colors.editor_subheader_background, "editorStickyScroll-background"),
        (colors.search_match_background, "editor-findMatchBackground editor-findMatchHighlightBackground searchEditor-findMatchBackground"),
        (colors.element_selection_background, "editor-selectionBackground selection-background editor-inactiveSelectionBackground"),
        (colors.text, "foreground input-foreground dropdown-foreground checkbox-foreground sideBar-foreground sideBarTitle-foreground list-activeSelectionForeground list-hoverForeground editorWidget-foreground menu-foreground quickInput-foreground keybindingLabel-foreground button-secondaryForeground settings-headerForeground settings-textInputForeground"),
        (colors.text_muted, "descriptionForeground tab-inactiveForeground titleBar-inactiveForeground panelTitle-inactiveForeground"),
        (colors.text_disabled, "disabledForeground"),
        (colors.text_placeholder, "input-placeholderForeground"),
        (colors.text_accent, "textLink-foreground textLink-activeForeground button-background button-hoverBackground badge-background activityBarBadge-background progressBar-background list-highlightForeground pickerGroup-foreground editorLink-activeForeground inputOption-activeBorder"),
        (colors.icon, "icon-foreground"),
        (colors.border, "panel-border widget-border sideBar-border sideBarSectionHeader-border tab-border editorGroup-border editorWidget-border input-border dropdown-border checkbox-border button-border contrastBorder tree-indentGuidesStroke menu-border menu-separatorBackground keybindingLabel-border pickerGroup-border"),
        (colors.border_variant, "textSeparator-foreground editorGroupHeader-border"),
        (colors.border_focused, "focusBorder tab-activeBorderTop panelTitle-activeBorder inputValidation-infoBorder"),
        (colors.element_background, "input-background dropdown-background checkbox-background button-secondaryBackground keybindingLabel-background settings-textInputBackground settings-dropdownBackground"),
        (colors.element_hover, "button-secondaryHoverBackground inputOption-hoverBackground toolbar-hoverBackground"),
        (colors.element_active, "toolbar-activeBackground inputOption-activeBackground"),
        (colors.ghost_element_hover, "list-hoverBackground"),
        (colors.ghost_element_selected, "list-activeSelectionBackground list-inactiveSelectionBackground list-focusBackground quickInputList-focusBackground menu-selectionBackground"),
        (colors.surface_background, "textCodeBlock-background textBlockQuote-background textPreformat-background sideBarSectionHeader-background"),
        (colors.elevated_surface_background, "editorWidget-background menu-background quickInput-background editorHoverWidget-background editorSuggestWidget-background notifications-background"),
        (colors.panel_background, "sideBar-background panel-background"),
        (colors.tab_bar_background, "editorGroupHeader-tabsBackground"),
        (colors.tab_active_background, "tab-activeBackground"),
        (colors.tab_inactive_background, "tab-inactiveBackground"),
        (colors.title_bar_background, "titleBar-activeBackground"),
        (colors.status_bar_background, "statusBar-background"),
        (colors.scrollbar_thumb_background, "scrollbarSlider-background"),
        (colors.scrollbar_thumb_hover_background, "scrollbarSlider-hoverBackground scrollbarSlider-activeBackground"),
        (colors.terminal_ansi_black, "terminal-ansiBlack"),
        (colors.terminal_ansi_bright_black, "terminal-ansiBrightBlack"),
        (colors.terminal_ansi_red, "terminal-ansiRed"),
        (colors.terminal_ansi_bright_red, "terminal-ansiBrightRed"),
        (colors.terminal_ansi_green, "terminal-ansiGreen"),
        (colors.terminal_ansi_bright_green, "terminal-ansiBrightGreen"),
        (colors.terminal_ansi_yellow, "terminal-ansiYellow"),
        (colors.terminal_ansi_bright_yellow, "terminal-ansiBrightYellow"),
        (colors.terminal_ansi_blue, "terminal-ansiBlue"),
        (colors.terminal_ansi_bright_blue, "terminal-ansiBrightBlue"),
        (colors.terminal_ansi_magenta, "terminal-ansiMagenta"),
        (colors.terminal_ansi_bright_magenta, "terminal-ansiBrightMagenta"),
        (colors.terminal_ansi_cyan, "terminal-ansiCyan"),
        (colors.terminal_ansi_bright_cyan, "terminal-ansiBrightCyan"),
        (colors.terminal_ansi_white, "terminal-ansiWhite"),
        (colors.terminal_ansi_bright_white, "terminal-ansiBrightWhite"),
        (colors.terminal_foreground, "terminal-foreground"),
        (colors.terminal_background, "terminal-background"),
        (status.error, "errorForeground editorError-foreground inputValidation-errorBorder charts-red testing-iconFailed"),
        (status.warning, "editorWarning-foreground inputValidation-warningBorder notificationsWarningIcon-foreground charts-orange charts-yellow"),
        (status.info, "editorInfo-foreground notificationsInfoIcon-foreground charts-blue"),
        (status.success, "charts-green testing-iconPassed"),
        (status.hint, "charts-purple"),
        (status.created, "gitDecoration-addedResourceForeground gitDecoration-untrackedResourceForeground editorGutter-addedBackground"),
        (status.modified, "gitDecoration-modifiedResourceForeground editorGutter-modifiedBackground"),
        (status.deleted, "gitDecoration-deletedResourceForeground editorGutter-deletedBackground"),
        (status.ignored, "gitDecoration-ignoredResourceForeground"),
        (status.conflict, "gitDecoration-conflictingResourceForeground"),
        (status.error_background, "inputValidation-errorBackground diffEditor-removedTextBackground"),
        (status.warning_background, "inputValidation-warningBackground"),
        (status.info_background, "inputValidation-infoBackground"),
        (status.created_background, "diffEditor-insertedTextBackground"),
    ];
    for (color, names) in vscode_colors {
        for name in names.split(' ') {
            variables.insert(format!("--vscode-{name}"), Value::String(css_color(color)));
        }
    }
    for (color, name) in [
        (colors.editor_background, "editor-background"),
        (colors.editor_foreground, "editor-foreground"),
        (colors.text, "foreground"),
        (colors.text_muted, "muted-foreground"),
        (colors.text_placeholder, "placeholder-foreground"),
        (colors.border, "border"),
        (colors.border_focused, "focus-border"),
        (colors.text_accent, "link"),
        (colors.element_background, "input-background"),
        (colors.surface_background, "code-background"),
        (colors.scrollbar_thumb_background, "scrollbar-thumb"),
    ] {
        variables.insert(format!("--cheetah-{name}"), Value::String(css_color(color)));
    }
    let mut add = |names: &[&str], value: String| {
        for name in names {
            variables.insert((*name).to_string(), Value::String(value.clone()));
        }
    };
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
            project_root: None,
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
        assert!(policy.contains("script-src 'self' 'wasm-unsafe-eval' https://cdn.example.com;"));
        assert!(policy.contains("img-src 'self' data: blob: https://cdn.example.com;"));
        assert!(policy.contains("worker-src 'self' blob: https://cdn.example.com"));
        assert!(!policy.contains("'unsafe-eval'"));
        options.enable_scripts = false;
        let policy = options.content_security_policy();
        assert!(!policy.contains("blob:") && !policy.contains("wasm"));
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

    #[gpui::test]
    fn test_theme_variables(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            let value = theme(cx);
            let variables = value["variables"].as_object().expect("variables");
            for name in [
                "--vscode-editor-background",
                "--vscode-button-background",
                "--vscode-list-hoverBackground",
                "--vscode-errorForeground",
                "--vscode-terminal-ansiBrightRed",
                "--vscode-font-family",
                "--cheetah-link",
            ] {
                assert!(variables.contains_key(name), "{name} is missing");
            }
            // A button's label has to stand out from the button.
            assert_ne!(
                variables["--vscode-button-foreground"],
                variables["--vscode-button-background"]
            );
        });
    }

    #[test]
    fn test_project_files() -> Result<()> {
        let extension = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        fs::write(project.path().join("a.png"), "png")?;
        fs::write(project.path().join("a.js"), "alert()")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(project.path().join("a.js"), project.path().join("link.png"))?;
        let mut options = WebviewOptions {
            owner: "test".into(),
            root: extension.path().to_path_buf(),
            project_root: Some(project.path().to_path_buf()),
            entry: "index.html".into(),
            enable_scripts: true,
            embedded_files: &[],
            allowed_origins: Vec::new(),
            retain_when_hidden: false,
        };
        let read = |options: &WebviewOptions, path: &str| {
            options.read_file(&format!("cheetah-webview://test/__project/{path}"))
        };
        assert_eq!(read(&options, "a.png")?.0, b"png");
        assert!(read(&options, "a.js").is_err());
        assert!(read(&options, "link.png").is_err());
        assert!(read(&options, "../secret.png").is_err());
        options.project_root = None;
        assert!(read(&options, "a.png").is_err());
        Ok(())
    }
}
