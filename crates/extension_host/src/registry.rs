//! Cheetah's own extension registry: a JSON index that names each extension's latest release.
//! Zed's registry only takes extensions that use Zed's API.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use futures::AsyncReadExt as _;
use gpui::{AppContext as _, Context, Task, TaskExt as _};
use http_client::{AsyncBody, HttpClient as _};
use semver::Version;
use serde::Deserialize;
use settings::Settings as _;
use url::Url;
use util::ResultExt as _;

use crate::{ExtensionSettings, ExtensionStore};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RegistryEntry {
    pub id: Arc<str>,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// The release's archive, absolute or relative to the index.
    pub url: String,
    /// Addresses of what the details page shows before the extension is installed.
    #[serde(default)]
    pub readme: Option<String>,
    #[serde(default)]
    pub changelog: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
}

impl RegistryEntry {
    /// Whether this is a newer release than an installed `version`.
    pub fn is_newer_than(&self, version: &str) -> bool {
        match (Version::parse(&self.version), Version::parse(version)) {
            (Ok(listed), Ok(installed)) => listed > installed,
            _ => false,
        }
    }
}

#[derive(Deserialize)]
struct Index {
    extensions: Vec<RegistryEntry>,
}

/// Entries with their archives' addresses made absolute. Ones that lead nowhere are left out.
fn parse_index(index_url: &Url, index: &[u8]) -> Result<Vec<RegistryEntry>> {
    let index: Index =
        serde_json::from_slice(index).context("the extension registry isn't a valid index")?;
    Ok(index
        .extensions
        .into_iter()
        .filter_map(|mut entry| {
            // A page on the web must not have a file of this machine read or installed.
            let resolve = |address: &str| {
                let url = index_url.join(address).log_err()?;
                (url.scheme() == "https" || url.scheme() == index_url.scheme())
                    .then(|| url.to_string())
            };
            entry.url = resolve(&entry.url)?;
            entry.readme = entry.readme.as_deref().and_then(resolve);
            entry.changelog = entry.changelog.as_deref().and_then(resolve);
            entry.icon = entry.icon.as_deref().and_then(resolve);
            Some(entry)
        })
        .collect())
}

impl ExtensionStore {
    /// The extensions that the registry in the `extension_registry_url` setting lists, none if
    /// there is no such setting.
    pub fn fetch_registry(&self, cx: &mut Context<Self>) -> Task<Result<Vec<RegistryEntry>>> {
        let Some(url) = ExtensionSettings::get_global(cx).registry_url.clone() else {
            return Task::ready(Ok(Vec::new()));
        };
        let http_client = self.http_client.clone();
        cx.background_spawn(async move {
            let url = Url::parse(&url).context("extension_registry_url isn't a URL")?;
            let mut response = http_client
                .get(url.as_str(), AsyncBody::empty(), true)
                .await
                .context("reading the extension registry")?;
            anyhow::ensure!(
                response.status().is_success(),
                "reading the extension registry failed with status {}",
                response.status()
            );
            let mut body = Vec::new();
            response.body_mut().read_to_end(&mut body).await?;
            parse_index(&url, &body)
        })
    }

    /// Installs the newer releases of installed extensions that the registry lists.
    pub(crate) fn update_from_registry(&mut self, cx: &mut Context<Self>) {
        let listed = self.fetch_registry(cx);
        cx.spawn(async move |this, cx| {
            for entry in listed.await? {
                let install = this.update(cx, |this, cx| {
                    let installed = this.extension_index.extensions.get(&entry.id)?;
                    let wanted = !installed.dev
                        && entry.is_newer_than(&installed.manifest.version)
                        && ExtensionSettings::get_global(cx).should_auto_update(&entry.id);
                    let url = Url::parse(&entry.url).log_err()?;
                    wanted.then(|| this.install_extension_from_url(url, cx))
                })?;
                if let Some(install) = install {
                    install.await.log_err();
                }
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reading_an_index() {
        let url = Url::parse("https://example.com/registry/index.json").unwrap();
        let entries = parse_index(
            &url,
            br#"{"extensions": [
                {"id": "a", "name": "A", "version": "1.2.0", "url": "releases/a.tar.gz",
                 "readme": "a/README.md", "icon": "file:///etc/icon.png"},
                {"id": "b", "name": "B", "version": "0.1.0", "url": "file:///etc/b.tar.gz"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].url,
            "https://example.com/registry/releases/a.tar.gz"
        );
        assert_eq!(
            entries[0].readme.as_deref(),
            Some("https://example.com/registry/a/README.md")
        );
        assert_eq!(entries[0].icon, None);
        assert!(entries[0].is_newer_than("1.1.9"));
        assert!(!entries[0].is_newer_than("1.2.0"));
        assert!(parse_index(&url, b"<html>").is_err());
    }
}
