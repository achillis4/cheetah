use std::time::Duration;

use anyhow::Context as _;
use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, FocusHandle,
    Focusable, ScrollHandle, Subscription, Task, Window, actions,
};
use i18n::t;
use project::forwarded_ports::{
    ForwardedPort, ForwardedPorts, ListeningPort, PortRequest, PortState,
};
use remote::PortForward;
use ui::{
    IconButton, Indicator, KeyBinding, ListItem, ListItemSpacing, ListSubHeader, Tooltip,
    WithScrollbar as _, prelude::*,
};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::{
    Item, Workspace,
    item::{ItemEvent, TabContentParams},
};

const REFRESH_INTERVAL: Duration = Duration::from_secs(3);

actions!(
    projects,
    [
        /// Lists the ports of the remote host that are open on this computer, and opens more.
        ShowForwardedPorts
    ]
);

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ShowForwardedPorts, window, cx| {
            if let Some(existing) = workspace.item_of_type::<ForwardedPortsView>(cx) {
                workspace.activate_item(&existing, true, true, window, cx);
                return;
            }
            let forwarded_ports = workspace.project().read(cx).forwarded_ports(cx);
            let view = cx.new(|cx| ForwardedPortsView::new(forwarded_ports, window, cx));
            workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
        });
    })
    .detach();
}

struct ForwardedPortsView {
    forwarded_ports: Option<Entity<ForwardedPorts>>,
    input: Entity<InputField>,
    scroll_handle: ScrollHandle,
    _refresh: Option<Task<()>>,
    _subscription: Option<Subscription>,
}

impl ForwardedPortsView {
    fn new(
        forwarded_ports: Option<Entity<ForwardedPorts>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let refresh = forwarded_ports.as_ref().map(|forwarded_ports| {
            let forwarded_ports = forwarded_ports.downgrade();
            cx.spawn(async move |_, cx| {
                while let Ok(refreshed) =
                    forwarded_ports.update(cx, |ports, cx| ports.refresh_listening(cx))
                {
                    // It fails while the connection is lost, which the window shows already.
                    if let Err(error) = refreshed.await {
                        log::debug!("finding the ports of the remote host: {error:#}");
                    }
                    cx.background_executor().timer(REFRESH_INTERVAL).await;
                }
            })
        });
        Self {
            _subscription: forwarded_ports
                .as_ref()
                .map(|forwarded_ports| cx.observe(forwarded_ports, |_, _, cx| cx.notify())),
            _refresh: refresh,
            input: cx.new(|cx| {
                InputField::new(
                    window,
                    cx,
                    &t!("Port, such as 3000, 8080:3000 or 8080:database:5432"),
                )
            }),
            scroll_handle: ScrollHandle::new(),
            forwarded_ports,
        }
    }

    fn forward_from_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text(cx);
        let request = text.parse::<PortRequest>();
        self.input.update(cx, |input, cx| {
            let error = request
                .is_err()
                .then(|| t!("Enter a port, or local port:host:port"));
            input.set_error(error, cx);
        });
        if let Ok(request) = request {
            self.input.update(cx, |input, cx| input.clear(window, cx));
            self.forward(request, cx);
        }
    }

    fn forward(&mut self, request: PortRequest, cx: &mut Context<Self>) {
        let Some(forwarded_ports) = &self.forwarded_ports else {
            return;
        };
        let forwarded = forwarded_ports.update(cx, |ports, cx| ports.forward(request, cx));
        // The row of the port shows the error.
        cx.background_spawn(async move {
            forwarded.await.context("forwarding a port").log_err();
        })
        .detach();
    }

    fn render_forwarded(&self, index: usize, row: PortRow, cx: &mut Context<Self>) -> AnyElement {
        let PortRow {
            forward,
            process,
            color,
            note,
            is_open,
            has_failed,
            can_stop,
        } = row;
        let address = format!("localhost:{}", forward.local_port);

        ListItem::new(("forwarded-port", index))
            .spacing(ListItemSpacing::Sparse)
            .selectable(false)
            .start_slot(Indicator::dot().color(color))
            .child(
                h_flex()
                    .min_w_0()
                    .gap_2()
                    .child(Label::new(address.clone()))
                    .child(
                        Icon::new(IconName::ArrowRight)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(format!("{}:{}", forward.remote_host, forward.remote_port))
                            .color(Color::Muted),
                    )
                    .children(process.map(|process| Label::new(process).color(Color::Muted)))
                    .children(note.map(|note| {
                        Label::new(note)
                            .size(LabelSize::Small)
                            .color(if has_failed {
                                Color::Error
                            } else {
                                Color::Muted
                            })
                            .truncate()
                    })),
            )
            .end_slot(
                h_flex()
                    .gap_1()
                    .when(is_open, |this| {
                        let url = format!("http://{address}");
                        this.child(
                            IconButton::new("open", IconName::ArrowUpRight)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(t!("Open in Browser")))
                                .on_click(move |_, window, cx| {
                                    workspace::open_link(&url, window, cx)
                                }),
                        )
                        .child(
                            IconButton::new("copy", IconName::Copy)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(t!("Copy Address")))
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        address.clone(),
                                    ))
                                }),
                        )
                    })
                    .when(has_failed, |this| {
                        let request = PortRequest {
                            local_port: Some(forward.local_port),
                            remote_host: forward.remote_host.clone(),
                            remote_port: forward.remote_port,
                        };
                        this.child(
                            IconButton::new("retry", IconName::RotateCw)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(t!("Try Again")))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.forward(request.clone(), cx)
                                })),
                        )
                    })
                    .when(can_stop, |this| {
                        this.child(
                            IconButton::new("stop", IconName::Close)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(t!("Stop Forwarding")))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(forwarded_ports) = &this.forwarded_ports {
                                        forwarded_ports
                                            .update(cx, |ports, cx| ports.stop(&forward, cx));
                                    }
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_listening(
        &self,
        index: usize,
        listening: &ListeningPort,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let port = listening.port;
        ListItem::new(("listening-port", index))
            .spacing(ListItemSpacing::Sparse)
            .selectable(false)
            .start_slot(Indicator::dot().color(Color::Muted))
            .child(
                h_flex()
                    .min_w_0()
                    .gap_2()
                    .child(Label::new(port.to_string()))
                    .child(Label::new(listening.process.clone()).color(Color::Muted)),
            )
            .end_slot(
                Button::new("forward", t!("Forward Port"))
                    .label_size(LabelSize::Small)
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.forward(PortRequest::new(port), cx)),
                    ),
            )
            .into_any_element()
    }

    fn render_lists(
        &self,
        forwarded_ports: &Entity<ForwardedPorts>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (forwarded, listening) = forwarded_ports.update(cx, |ports, _| {
            let forwarded = ports
                .ports()
                .iter()
                .map(|port| PortRow::new(port, ports.process_for(&port.forward)))
                .collect::<Vec<_>>();
            (forwarded, ports.listening().cloned().collect::<Vec<_>>())
        });
        let has_forwarded = !forwarded.is_empty();
        v_flex()
            .child(ListSubHeader::new(t!("Forwarded")))
            .children(
                forwarded
                    .into_iter()
                    .enumerate()
                    .map(|(index, row)| self.render_forwarded(index, row, cx)),
            )
            .when(!has_forwarded, |this| {
                this.child(
                    div().px_2().pb_2().child(
                        Label::new(t!("No ports are forwarded yet."))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .when(!listening.is_empty(), |this| {
                this.child(
                    div()
                        .pt_2()
                        .child(ListSubHeader::new(t!("Open on the Remote Host"))),
                )
                .children(
                    listening
                        .iter()
                        .enumerate()
                        .map(|(index, port)| self.render_listening(index, port, cx)),
                )
            })
    }
}

struct PortRow {
    forward: PortForward,
    process: Option<SharedString>,
    color: Color,
    note: Option<SharedString>,
    is_open: bool,
    has_failed: bool,
    can_stop: bool,
}

impl PortRow {
    fn new(port: &ForwardedPort, process: Option<SharedString>) -> Self {
        let (color, note) = match &port.state {
            PortState::FromSettings => (Color::Success, Some(t!("From settings"))),
            PortState::Opening => (Color::Info, Some(t!("Opening…"))),
            PortState::Open(_) => (Color::Success, None),
            PortState::Failed(error) => (Color::Error, Some(error.clone())),
        };
        Self {
            forward: port.forward.clone(),
            process,
            color,
            note,
            is_open: matches!(port.state, PortState::FromSettings | PortState::Open(_)),
            has_failed: matches!(port.state, PortState::Failed(_)),
            can_stop: !matches!(port.state, PortState::FromSettings),
        }
    }
}

struct Close;

impl EventEmitter<Close> for ForwardedPortsView {}

impl Focusable for ForwardedPortsView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Item for ForwardedPortsView {
    type Event = Close;

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        t!("Ports")
    }

    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(0, cx))
            .color(params.text_color())
            .into_any_element()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Server))
    }

    fn to_item_events(_: &Close, emit: &mut dyn FnMut(ItemEvent)) {
        emit(ItemEvent::CloseItem);
    }
}

impl Render for ForwardedPortsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = v_flex()
            .id("forwarded-ports")
            .key_context("ForwardedPorts")
            .size_full()
            .bg(cx.theme().colors().editor_background);
        let Some(forwarded_ports) = self.forwarded_ports.clone() else {
            return content.p_4().child(
                Label::new(t!(
                    "Ports can be forwarded in projects that are opened over SSH."
                ))
                .color(Color::Muted),
            );
        };
        content
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                this.forward_from_input(window, cx)
            }))
            .child(
                h_flex()
                    .p_2()
                    .gap_2()
                    .items_start()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(div().flex_1().child(self.input.clone()))
                    .child(
                        Button::new("forward-port", t!("Forward Port"))
                            .style(ButtonStyle::Filled)
                            .size(ButtonSize::Medium)
                            .key_binding(KeyBinding::for_action_in(
                                &menu::Confirm,
                                &self.input.focus_handle(cx),
                                cx,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.forward_from_input(window, cx)
                            })),
                    ),
            )
            .child(
                div()
                    .id("ports")
                    .flex_1()
                    .min_h_0()
                    .p_1()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(self.render_lists(&forwarded_ports, cx)),
            )
            .vertical_scrollbar_for(&self.scroll_handle, window, cx)
    }
}
