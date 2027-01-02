//! A tab about one extension: what its manifest says, its README and its changelog.

use std::sync::Arc;

use extension_host::ExtensionStore;
use futures::AsyncReadExt as _;
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, ImageSource,
    ScrollHandle, SharedString, Window, img, prelude::*,
};
use http_client::{AsyncBody, HttpClient};
use i18n::t;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownOptions, MarkdownStyle};
use ui::prelude::*;
use url::Url;
use util::ResultExt as _;
use workspace::{
    Workspace,
    item::{Item, ItemEvent},
};

/// A README longer than this isn't shown.
const LARGEST_DOCUMENT: u64 = 1024 * 1024;

/// What is known about an extension before its files are read.
#[derive(Clone, Default)]
pub(crate) struct About {
    pub id: Arc<str>,
    pub name: SharedString,
    pub version: SharedString,
    pub description: SharedString,
    pub authors: SharedString,
    pub repository: Option<SharedString>,
    /// Addresses to read what isn't installed from.
    pub readme: Option<String>,
    pub changelog: Option<String>,
    pub icon: Option<String>,
}

pub(crate) struct ExtensionDetails {
    about: About,
    icon: Option<ImageSource>,
    readme: Option<Entity<Markdown>>,
    changelog: Option<Entity<Markdown>>,
    loading: bool,
    /// What the documents' relative image addresses start from.
    base_address: Option<Url>,
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
}

async fn download(client: Arc<dyn HttpClient>, url: String) -> anyhow::Result<String> {
    let response = client.get(&url, AsyncBody::empty(), true).await?;
    anyhow::ensure!(
        response.status().is_success(),
        "{url} answered {}",
        response.status()
    );
    let mut text = String::new();
    response
        .into_body()
        .take(LARGEST_DOCUMENT)
        .read_to_string(&mut text)
        .await?;
    Ok(text)
}

/// Where to read a file of an extension's repository, for ones that don't package it. Only for
/// a repository of its own on GitHub: the extensions that live in Zed's would show Zed's.
fn repository_file(repository: &str, name: &str) -> Option<String> {
    let path = repository
        .strip_prefix("https://github.com/")?
        .trim_end_matches('/')
        .trim_end_matches(".git");
    let (owner, repository) = path.split_once('/')?;
    let own_repository = !repository.contains('/')
        && !(owner.eq_ignore_ascii_case("zed-industries") && repository == "zed");
    own_repository
        .then(|| format!("https://raw.githubusercontent.com/{owner}/{repository}/HEAD/{name}"))
}

/// Opens the tab about an extension, or shows the one that is open.
pub(crate) fn open(about: About, window: &mut Window, cx: &mut App) {
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return;
    };
    workspace.update(cx, |workspace, cx| {
        let open = workspace
            .items_of_type::<ExtensionDetails>(cx)
            .find(|details| details.read(cx).about.id == about.id);
        match open {
            Some(details) => {
                workspace.activate_item(&details, true, true, window, cx);
            }
            None => {
                let fs = workspace.project().read(cx).fs().clone();
                let languages = workspace.project().read(cx).languages().clone();
                let details = cx.new(|cx| ExtensionDetails::new(about, fs, languages, cx));
                workspace.add_item_to_active_pane(Box::new(details), None, true, window, cx);
            }
        }
    });
}

impl ExtensionDetails {
    fn new(
        about: About,
        fs: Arc<dyn fs::Fs>,
        languages: Arc<language::LanguageRegistry>,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = ExtensionStore::global(cx).read(cx);
        let installed = store.installed_dir.join(about.id.as_ref());
        let client: Arc<dyn HttpClient> = store.http_client();
        let from_repository = |name| repository_file(about.repository.as_deref()?, name);
        let readme_url = about
            .readme
            .clone()
            .or_else(|| from_repository("README.md"));
        let changelog_url = about
            .changelog
            .clone()
            .or_else(|| from_repository("CHANGELOG.md"));
        let icon_url = about.icon.clone();
        cx.spawn(async move |this, cx| {
            // The installed files are what is running, so they come before the registry's.
            let document = async |name: &str, url: Option<String>| match fs
                .load(&installed.join(name))
                .await
            {
                Ok(text) => Some(text),
                Err(_) => download(client.clone(), url?).await.log_err(),
            };
            let readme = document("README.md", readme_url).await;
            let changelog = document("CHANGELOG.md", changelog_url).await;
            let icon = installed.join("icon.png");
            let icon = if fs.is_file(&icon).await {
                Some(ImageSource::from(icon))
            } else {
                icon_url.map(|url| ImageSource::from(SharedString::from(url)))
            };
            this.update(cx, |this, cx| {
                let mut render = |text: Option<String>| {
                    let languages = languages.clone();
                    text.map(|text| {
                        cx.new(|cx| {
                            Markdown::new_with_options(
                                text.into(),
                                Some(languages),
                                None,
                                MarkdownOptions {
                                    parse_html: true,
                                    ..Default::default()
                                },
                                cx,
                            )
                        })
                    })
                };
                this.readme = render(readme);
                this.changelog = render(changelog);
                this.icon = icon;
                this.loading = false;
                cx.notify();
            })
        })
        .detach_and_log_err(cx);
        let base_address = about
            .readme
            .clone()
            .or_else(|| repository_file(about.repository.as_deref()?, "README.md"))
            .and_then(|address| Url::parse(&address).log_err());
        Self {
            base_address,
            about,
            icon: None,
            readme: None,
            changelog: None,
            loading: true,
            focus_handle: cx.focus_handle(),
            scroll: ScrollHandle::new(),
        }
    }
}

impl Render for ExtensionDetails {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let style = MarkdownStyle::themed(MarkdownFont::Preview, window, cx);
        let muted = |text: SharedString| Label::new(text).color(Color::Muted);
        let base_address = self.base_address.clone();
        let section = |title: SharedString, markdown: &Entity<Markdown>| {
            let base_address = base_address.clone();
            v_flex()
                .gap_2()
                .pt_4()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(Headline::new(title).size(HeadlineSize::Small))
                .child(
                    MarkdownElement::new(markdown.clone(), style.clone())
                        .image_resolver(move |address, _| {
                            let address = base_address.as_ref()?.join(address).ok()?;
                            (address.scheme() == "https")
                                .then(|| ImageSource::from(SharedString::from(address.to_string())))
                        })
                        // The documents are the extension author's: only web links open.
                        .on_url_click(|address, _, cx| {
                            if address.starts_with("https://") {
                                cx.open_url(&address);
                            }
                        }),
                )
        };
        let nothing_more = !self.loading && self.readme.is_none() && self.changelog.is_none();
        div()
            .id("extension-details")
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .bg(cx.theme().colors().editor_background)
            .child(
                v_flex()
                    .max_w(rems(48.))
                    .p_6()
                    .gap_4()
                    .child(
                        h_flex()
                            .items_start()
                            .gap_4()
                            .children(
                                self.icon
                                    .clone()
                                    .map(|icon| img(icon).size_16().flex_none()),
                            )
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .child(Headline::new(self.about.name.clone()))
                                            .child(muted(
                                                format!("v{}", self.about.version).into(),
                                            )),
                                    )
                                    .child(Label::new(self.about.description.clone()))
                                    .when(!self.about.authors.is_empty(), |column| {
                                        column.child(muted(self.about.authors.clone()))
                                    })
                                    .children(self.about.repository.clone().map(|repository| {
                                        let address = repository.clone();
                                        h_flex().child(
                                            Button::new("repository", repository)
                                                .label_size(LabelSize::Small)
                                                .on_click(move |_, _, cx| {
                                                    // A manifest's address may only lead to
                                                    // the web.
                                                    if address.starts_with("https://") {
                                                        cx.open_url(&address);
                                                    }
                                                }),
                                        )
                                    })),
                            ),
                    )
                    .children(
                        self.readme
                            .as_ref()
                            .map(|readme| section(t!("README"), readme)),
                    )
                    .children(
                        self.changelog
                            .as_ref()
                            .map(|changelog| section(t!("Changelog"), changelog)),
                    )
                    .when(nothing_more, |page| {
                        page.child(muted(t!("This extension has no README or changelog here.")))
                    }),
            )
    }
}

impl EventEmitter<ItemEvent> for ExtensionDetails {}

impl Focusable for ExtensionDetails {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for ExtensionDetails {
    type Event = ItemEvent;

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.about.name.clone()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Blocks))
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_repository_file() {
        assert_eq!(
            repository_file("https://github.com/owner/name.git", "README.md").as_deref(),
            Some("https://raw.githubusercontent.com/owner/name/HEAD/README.md")
        );
        for other in [
            "https://github.com/zed-industries/zed",
            "https://github.com/owner/name/tree/main/extension",
            "https://gitlab.com/owner/name",
            "file:///etc",
        ] {
            assert_eq!(repository_file(other, "README.md"), None, "{other}");
        }
    }
}
