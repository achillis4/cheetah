use std::path::PathBuf;

use gpui::Context;
use i18n::t;
use ui::{ProgressBar, Tooltip, prelude::*};
use util::size::format_file_size;

use crate::BrowserView;

/// A file a page downloads, or did.
#[derive(Clone, Debug, PartialEq)]
pub struct Download {
    /// Stays the same while the engine runs.
    pub id: u32,
    pub path: PathBuf,
    pub received_bytes: u64,
    /// Servers may not tell.
    pub total_bytes: Option<u64>,
    pub state: DownloadState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadState {
    InProgress,
    Complete,
    Cancelled,
    Failed,
}

impl Download {
    fn name(&self) -> SharedString {
        self.path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
            .into()
    }

    fn status(&self) -> SharedString {
        let received = format_file_size(self.received_bytes, true);
        match (self.state, self.total_bytes) {
            (DownloadState::InProgress, Some(total)) => t!(
                "{received} of {total}",
                received = received,
                total = format_file_size(total, true)
            ),
            (DownloadState::InProgress | DownloadState::Complete, _) => received.into(),
            (DownloadState::Cancelled, _) => t!("Cancelled"),
            (DownloadState::Failed, _) => t!("Download failed"),
        }
    }
}

impl BrowserView {
    pub(crate) fn update_download(&mut self, download: Download) {
        match self
            .downloads
            .iter_mut()
            .find(|existing| existing.id == download.id)
        {
            Some(existing) => *existing = download,
            // One that was taken off the list stays off, unless it fails.
            None if self.dismissed_downloads.contains(&download.id)
                && download.state != DownloadState::Failed => {}
            None => self.downloads.insert(0, download),
        }
    }

    /// The engine stopped, and its downloads with it.
    pub(crate) fn fail_downloads(&mut self) {
        for download in &mut self.downloads {
            if download.state == DownloadState::InProgress {
                download.state = DownloadState::Failed;
            }
        }
    }

    pub(crate) fn cancel_download(&mut self, id: u32) {
        if let Some(engine) = self.engine.as_mut() {
            engine.cancel_download(id);
        }
    }

    pub(crate) fn dismiss_downloads(&mut self, cx: &mut Context<Self>) {
        self.dismissed_downloads
            .extend(self.downloads.drain(..).map(|download| download.id));
        cx.notify();
    }

    pub(crate) fn render_downloads(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.downloads.is_empty() {
            return None;
        }
        let rows = self.downloads.iter().map(|download| {
            let id = download.id;
            let progress = download
                .total_bytes
                .filter(|_| download.state == DownloadState::InProgress);
            h_flex()
                .id(("browser-download", u64::from(id)))
                .gap_2()
                .child(
                    Icon::new(match download.state {
                        DownloadState::InProgress => IconName::Download,
                        DownloadState::Complete => IconName::Check,
                        DownloadState::Cancelled | DownloadState::Failed => IconName::XCircle,
                    })
                    .size(IconSize::Small)
                    .color(match download.state {
                        DownloadState::Complete => Color::Success,
                        DownloadState::Failed => Color::Error,
                        _ => Color::Muted,
                    }),
                )
                .child(Label::new(download.name()).truncate())
                .child(
                    Label::new(download.status())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .flex_none(),
                )
                .when_some(progress, |this, total| {
                    this.child(div().w(rems(8.)).flex_none().child(ProgressBar::new(
                        ("browser-download-progress", u64::from(id)),
                        download.received_bytes as f32,
                        total.max(1) as f32,
                        cx,
                    )))
                })
                .when(download.state == DownloadState::InProgress, |this| {
                    this.child(
                        Button::new(("browser-download-cancel", u64::from(id)), t!("Cancel"))
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(move |this, _, _, _| this.cancel_download(id))),
                    )
                })
                .when(download.state == DownloadState::Complete, |this| {
                    let path = download.path.clone();
                    this.child(
                        Button::new(
                            ("browser-download-show", u64::from(id)),
                            t!("Show in Folder"),
                        )
                        .label_size(LabelSize::Small)
                        .on_click(move |_, _, cx| cx.reveal_path(&path)),
                    )
                })
        });
        Some(
            h_flex()
                .flex_none()
                .w_full()
                .items_start()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .child(
                    v_flex()
                        .id("browser-downloads")
                        .flex_1()
                        .min_w_0()
                        .max_h(rems(8.))
                        .overflow_y_scroll()
                        .px_2()
                        .py_1()
                        .gap_1()
                        .children(rows),
                )
                .child(
                    div().p_1().child(
                        IconButton::new("browser-downloads-hide", IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text(t!("Hide Downloads")))
                            .on_click(cx.listener(|this, _, _, cx| this.dismiss_downloads(cx))),
                    ),
                ),
        )
    }
}
