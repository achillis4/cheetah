mod download_file_capability;
mod npm_install_package_capability;
mod process_exec_capability;
mod webview_network_capability;

pub use download_file_capability::*;
pub use npm_install_package_capability::*;
pub use process_exec_capability::*;
pub use webview_network_capability::*;

use serde::{Deserialize, Serialize};

/// A capability for an extension.
#[derive(Debug, PartialEq, Eq, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExtensionCapability {
    #[serde(rename = "process:exec")]
    ProcessExec(ProcessExecCapability),
    DownloadFile(DownloadFileCapability),
    #[serde(rename = "npm:install")]
    NpmInstallPackage(NpmInstallPackageCapability),
    #[serde(rename = "webview:network")]
    WebviewNetwork(WebviewNetworkCapability),
    /// Lets web view pages load images, media, fonts and data files of the open project.
    #[serde(rename = "webview:project-files")]
    WebviewProjectFiles,
    /// Lets the extension read and change the focused editor, and open files.
    #[serde(rename = "editor:access")]
    EditorAccess,
    /// Lets the extension read the open project's files.
    #[serde(rename = "project:read")]
    ProjectRead,
}
