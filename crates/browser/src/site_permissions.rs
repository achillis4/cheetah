//! What the user answered when sites asked to use a device, and the untrusted certificates they
//! chose to accept, kept between runs and listed in the Site Permissions view.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Global, Task, WeakEntity, Window,
};
use i18n::t;
use picker::{Picker, PickerDelegate};
use ui::{ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use crate::{PermissionKind, persistence::BrowserDb};

/// How long an accepted certificate stays accepted, as in VS Code.
const CERTIFICATE_EXCEPTION_LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Default)]
struct SitePermissions {
    devices: HashMap<(String, PermissionKind), bool>,
    /// Accepted certificates, as host and SHA-256 fingerprint, with when they were accepted in
    /// seconds since the Unix epoch.
    certificates: HashMap<(String, String), i64>,
}

impl Global for SitePermissions {}

impl PermissionKind {
    fn key(self) -> &'static str {
        match self {
            PermissionKind::Camera => "camera",
            PermissionKind::Microphone => "microphone",
            PermissionKind::CameraAndMicrophone => "camera_and_microphone",
            PermissionKind::Clipboard => "clipboard",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        match key {
            "camera" => Some(PermissionKind::Camera),
            "microphone" => Some(PermissionKind::Microphone),
            "camera_and_microphone" => Some(PermissionKind::CameraAndMicrophone),
            "clipboard" => Some(PermissionKind::Clipboard),
            _ => None,
        }
    }

    fn label(self) -> SharedString {
        match self {
            PermissionKind::Camera => t!("Camera"),
            PermissionKind::Microphone => t!("Microphone"),
            PermissionKind::CameraAndMicrophone => t!("Camera and microphone"),
            PermissionKind::Clipboard => t!("Clipboard"),
        }
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// The database, where there is one: some tests run without.
fn database(cx: &App) -> Option<BrowserDb> {
    cx.has_global::<db::AppDatabase>()
        .then(|| BrowserDb::global(cx))
}

pub(crate) fn init(cx: &mut App) {
    cx.set_global(SitePermissions::default());
    let Some(db) = database(cx) else {
        return;
    };
    let load = cx.background_spawn(async move {
        let devices = db.site_permissions().log_err().unwrap_or_default();
        let certificates = db.certificate_exceptions().log_err().unwrap_or_default();
        (devices, certificates)
    });
    cx.spawn(async move |cx| {
        let (devices, certificates) = load.await;
        cx.update(|cx| {
            let expired_before = now() - CERTIFICATE_EXCEPTION_LIFETIME.as_secs() as i64;
            let store = cx.global_mut::<SitePermissions>();
            for (origin, kind, allowed) in devices {
                if let Some(kind) = PermissionKind::from_key(&kind) {
                    // An answer given while loading is newer.
                    store.devices.entry((origin, kind)).or_insert(allowed);
                }
            }
            for (host, fingerprint, accepted_at) in certificates {
                if accepted_at > expired_before {
                    store
                        .certificates
                        .entry((host, fingerprint))
                        .or_insert(accepted_at);
                }
            }
        });
    })
    .detach();
}

/// What the user answered before when `origin` asked to use `kind`.
pub(crate) fn device_decision(origin: &str, kind: PermissionKind, cx: &App) -> Option<bool> {
    cx.try_global::<SitePermissions>()?
        .devices
        .get(&(origin.to_string(), kind))
        .copied()
}

pub(crate) fn remember_device(origin: String, kind: PermissionKind, allowed: bool, cx: &mut App) {
    if !cx.has_global::<SitePermissions>() {
        return;
    }
    cx.global_mut::<SitePermissions>()
        .devices
        .insert((origin.clone(), kind), allowed);
    if let Some(db) = database(cx) {
        cx.background_spawn(async move {
            db.save_site_permission(origin, kind.key().to_string(), allowed)
                .await
                .log_err();
        })
        .detach();
    }
}

/// Whether the user accepted the certificate with `fingerprint` for `host` in the last week.
pub(crate) fn certificate_accepted(host: &str, fingerprint: &str, cx: &App) -> bool {
    cx.try_global::<SitePermissions>()
        .and_then(|store| {
            store
                .certificates
                .get(&(host.to_string(), fingerprint.to_string()))
        })
        .is_some_and(|accepted_at| {
            now() - accepted_at < CERTIFICATE_EXCEPTION_LIFETIME.as_secs() as i64
        })
}

pub(crate) fn accept_certificate(host: String, fingerprint: String, cx: &mut App) {
    if !cx.has_global::<SitePermissions>() {
        return;
    }
    let accepted_at = now();
    cx.global_mut::<SitePermissions>()
        .certificates
        .insert((host.clone(), fingerprint.clone()), accepted_at);
    if let Some(db) = database(cx) {
        cx.background_spawn(async move {
            db.save_certificate_exception(host, fingerprint, accepted_at)
                .await
                .log_err();
        })
        .detach();
    }
}

#[derive(Clone, Debug, PartialEq)]
enum SitePermission {
    Device {
        origin: String,
        kind: PermissionKind,
        allowed: bool,
    },
    Certificate {
        host: String,
        fingerprint: String,
        accepted_at: i64,
    },
}

impl SitePermission {
    fn site(&self) -> &str {
        match self {
            SitePermission::Device { origin, .. } => origin,
            SitePermission::Certificate { host, .. } => host,
        }
    }

    fn description(&self) -> SharedString {
        match self {
            SitePermission::Device { kind, allowed, .. } => {
                if *allowed {
                    t!("{device}: allowed", device = kind.label())
                } else {
                    t!("{device}: blocked", device = kind.label())
                }
            }
            SitePermission::Certificate { accepted_at, .. } => {
                let left = CERTIFICATE_EXCEPTION_LIFETIME.as_secs() as i64 - (now() - accepted_at);
                let days = (left / (24 * 60 * 60)).max(0) + 1;
                if days <= 1 {
                    t!("Untrusted certificate, accepted for one more day")
                } else {
                    t!(
                        "Untrusted certificate, accepted for {days} more days",
                        days = days
                    )
                }
            }
        }
    }
}

fn entries(cx: &App) -> Vec<SitePermission> {
    let Some(store) = cx.try_global::<SitePermissions>() else {
        return Vec::new();
    };
    let expired_before = now() - CERTIFICATE_EXCEPTION_LIFETIME.as_secs() as i64;
    let mut entries = store
        .devices
        .iter()
        .map(|((origin, kind), allowed)| SitePermission::Device {
            origin: origin.clone(),
            kind: *kind,
            allowed: *allowed,
        })
        .chain(
            store
                .certificates
                .iter()
                .filter(|(_, accepted_at)| **accepted_at > expired_before)
                .map(
                    |((host, fingerprint), accepted_at)| SitePermission::Certificate {
                        host: host.clone(),
                        fingerprint: fingerprint.clone(),
                        accepted_at: *accepted_at,
                    },
                ),
        )
        .collect::<Vec<_>>();
    entries.sort_by(|a, b| {
        a.site()
            .cmp(b.site())
            .then_with(|| a.description().cmp(&b.description()))
    });
    entries
}

fn revoke(entry: &SitePermission, cx: &mut App) {
    if !cx.has_global::<SitePermissions>() {
        return;
    }
    let db = database(cx);
    let store = cx.global_mut::<SitePermissions>();
    let task = match entry.clone() {
        SitePermission::Device { origin, kind, .. } => {
            store.devices.remove(&(origin.clone(), kind));
            db.map(|db| {
                cx.background_spawn(async move {
                    db.delete_site_permission(origin, kind.key().to_string())
                        .await
                })
            })
        }
        SitePermission::Certificate {
            host, fingerprint, ..
        } => {
            store
                .certificates
                .remove(&(host.clone(), fingerprint.clone()));
            db.map(|db| {
                cx.background_spawn(async move {
                    db.delete_certificate_exception(host, fingerprint).await
                })
            })
        }
    };
    if let Some(task) = task {
        cx.background_spawn(async move { task.await.log_err() })
            .detach();
    }
}

pub(crate) fn toggle_modal(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    workspace.toggle_modal(window, cx, |window, cx| {
        let delegate = SitePermissionsDelegate {
            modal: cx.entity().downgrade(),
            query: String::new(),
            matches: Vec::new(),
            selected_index: 0,
        };
        let picker = cx.new(|cx| {
            let mut picker = Picker::uniform_list(delegate, window, cx);
            picker.refresh(window, cx);
            picker
        });
        SitePermissionsModal { picker }
    });
}

pub(crate) struct SitePermissionsModal {
    picker: Entity<Picker<SitePermissionsDelegate>>,
}

impl Render for SitePermissionsModal {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(34.)).child(self.picker.clone())
    }
}

impl Focusable for SitePermissionsModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for SitePermissionsModal {}
impl ModalView for SitePermissionsModal {}

pub(crate) struct SitePermissionsDelegate {
    modal: WeakEntity<SitePermissionsModal>,
    query: String,
    matches: Vec<SitePermission>,
    selected_index: usize,
}

impl PickerDelegate for SitePermissionsDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "site permissions"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        t!("Search sites; Enter forgets the selected answer…")
            .as_ref()
            .into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(t!("No site has been allowed or blocked."))
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = index;
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let needle = query.to_lowercase();
        self.matches = entries(cx)
            .into_iter()
            .filter(|entry| entry.site().to_lowercase().contains(&needle))
            .collect();
        self.query = query;
        self.selected_index = self
            .selected_index
            .min(self.matches.len().saturating_sub(1));
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(entry) = self.matches.get(self.selected_index).cloned() {
            revoke(&entry, cx);
            let query = self.query.clone();
            self.update_matches(query, window, cx).detach();
            cx.notify();
        }
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let entry = self.matches.get(index)?;
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_between()
                        .child(Label::new(entry.site().to_string()))
                        .child(
                            Label::new(entry.description())
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                        ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    async fn test_answers_are_remembered_and_revoked(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            init(cx);
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(
                device_decision("https://a.test", PermissionKind::Camera, cx),
                None
            );
            remember_device("https://a.test".into(), PermissionKind::Camera, true, cx);
            remember_device(
                "https://b.test".into(),
                PermissionKind::Microphone,
                false,
                cx,
            );
            accept_certificate("self-signed.test".into(), "ab12".into(), cx);
        });
        cx.run_until_parked();

        // A later run loads what was saved.
        cx.update(init);
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(
                device_decision("https://a.test", PermissionKind::Camera, cx),
                Some(true)
            );
            assert_eq!(
                device_decision("https://b.test", PermissionKind::Microphone, cx),
                Some(false)
            );
            assert_eq!(
                device_decision("https://a.test", PermissionKind::Microphone, cx),
                None
            );
            assert!(certificate_accepted("self-signed.test", "ab12", cx));
            assert!(!certificate_accepted("self-signed.test", "cd34", cx));
            let listed = entries(cx);
            assert_eq!(listed.len(), 3);
            assert_eq!(listed[0].site(), "https://a.test");
            revoke(&listed[0], cx);
            revoke(&listed[2], cx);
        });
        cx.run_until_parked();
        cx.update(init);
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(
                device_decision("https://a.test", PermissionKind::Camera, cx),
                None
            );
            assert!(!certificate_accepted("self-signed.test", "ab12", cx));
            assert_eq!(entries(cx).len(), 1);
        });
    }
}
