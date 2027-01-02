use std::sync::Arc;

use collections::HashMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::{MergeFrom, with_fallible_options};

#[with_fallible_options]
#[derive(Debug, Default, PartialEq, Clone, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct ExtensionSettingsContent {
    /// The extensions that should be automatically installed by Cheetah.
    ///
    /// This is used to make functionality provided by extensions (e.g., language support)
    /// available out-of-the-box.
    ///
    /// Default: { "html": true }
    #[serde(default)]
    pub auto_install_extensions: HashMap<Arc<str>, bool>,
    /// Whether to update extensions when you open the Extensions page.
    /// When off, you can still update each extension from that page.
    ///
    /// Default: true
    pub extension_auto_update: Option<bool>,
    /// Which installed extensions may be updated to a newer version.
    ///
    /// Updates are only checked for when you open the Extensions page,
    /// never in the background. Set an extension's id to `false` to keep
    /// its current version. This overrides `extension_auto_update`.
    #[serde(default)]
    pub auto_update_extensions: HashMap<Arc<str>, bool>,
    /// The address of a JSON index of extensions that use Cheetah's API, shown on the
    /// Extensions page beside Zed's registry.
    ///
    /// Default: Cheetah's registry, at github.com/achillis4/cheetah-extensions
    pub extension_registry_url: Option<String>,
    /// Whether to suggest installing extensions based on the files you open.
    ///
    /// Default: true
    pub suggest_extensions: Option<bool>,
    /// The capabilities granted to extensions.
    pub granted_extension_capabilities: Option<Vec<ExtensionCapabilityContent>>,
    /// Which editor opens files, by glob: the view type of an extension's custom editor, or
    /// `default` for the text editor. A glob without `/` matches the file name; one with `/`
    /// matches the path in the project folder. When several match, the longest wins.
    ///
    /// Default: {}
    #[serde(default)]
    pub custom_editor_associations: HashMap<String, String>,
}

/// A capability for an extension.
#[derive(Debug, PartialEq, Eq, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExtensionCapabilityContent {
    #[serde(rename = "process:exec")]
    ProcessExec {
        /// The command to execute.
        command: String,
        /// The arguments to pass to the command. Use `*` for a single wildcard argument.
        /// If the last element is `**`, then any trailing arguments are allowed.
        args: Vec<String>,
    },
    DownloadFile {
        host: String,
        path: Vec<String>,
    },
    #[serde(rename = "npm:install")]
    NpmInstallPackage {
        package: String,
    },
    #[serde(rename = "webview:network")]
    WebviewNetwork {
        /// A host extensions' web view pages may load from, when the extension lists it too,
        /// or `*` for any host an extension lists.
        host: String,
    },
    /// Extensions' web view pages may load images, media, fonts and data files of the open
    /// project, when the extension asks for it too.
    #[serde(rename = "webview:project-files")]
    WebviewProjectFiles,
    /// Extensions that ask for it may read and change the focused editor, and open files.
    #[serde(rename = "editor:access")]
    EditorAccess,
    /// Extensions that ask for it may read the open project's files.
    #[serde(rename = "project:read")]
    ProjectRead,
}
