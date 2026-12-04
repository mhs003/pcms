//! GPUI manager window for the separate `pcms-gui` binary.
//!
//! The manager intentionally has no text inputs or textareas. It shows
//! live status and read-only logs, and every action is a medium button.

pub mod ui;

use gpui::{
    actions, div, prelude::*, px, size, App, Application, Bounds, ClickEvent, ClipboardItem,
    Context, FontWeight, KeyBinding, Render, TitlebarOptions, Window, WindowBounds, WindowOptions,
};
use pcms::manager::{
    open_path, perform, snapshot, AutostartState, ManagerAction, ManagerSnapshot, ServerState,
};
use std::time::Duration;
use ui::button::{Button, ButtonSize, ButtonVariant};
use ui::display::{Callout, Chip, Divider, Indicator, Severity};
use ui::label::{Label, LabelColor, LabelSize};
use ui::tabs::TabBar;
use ui::theme;

actions!(pcms_gui, [Quit]);

type SelectHandler = Box<dyn Fn(usize, &mut Window, &mut App) + 'static>;

fn usize_listener<T: 'static>(
    cx: &Context<T>,
    handler: impl Fn(&mut T, usize, &mut Context<T>) + 'static,
) -> SelectHandler {
    let listener = cx.listener(
        move |this, value: &usize, _window: &mut Window, cx: &mut Context<T>| {
            handler(this, *value, cx)
        },
    );
    Box::new(move |value, window, app| listener(&value, window, app))
}

struct ManagerApp {
    snapshot: ManagerSnapshot,
    tab: usize,
    busy: Option<String>,
    message: Option<(bool, String)>,
}

impl ManagerApp {
    fn new(cx: &mut Context<Self>) -> Self {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let snapshot = cx.background_executor().spawn(async { snapshot() }).await;
            if this
                .update(cx, |app, cx| {
                    app.snapshot = snapshot;
                    cx.notify();
                })
                .is_err()
            {
                break;
            }
        })
        .detach();

        Self {
            snapshot: snapshot(),
            tab: 0,
            busy: None,
            message: None,
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some("Refreshing status…".to_string());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let snapshot = cx.background_executor().spawn(async { snapshot() }).await;
            let _ = this.update(cx, |app, cx| {
                app.snapshot = snapshot;
                app.busy = None;
                cx.notify();
            });
        })
        .detach();
    }

    fn run_action(&mut self, action: ManagerAction, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(format!("{}…", action.label()));
        self.message = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (result, snapshot) = cx
                .background_executor()
                .spawn(async move {
                    let result = perform(action);
                    let snapshot = snapshot();
                    (result, snapshot)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.snapshot = snapshot;
                app.busy = None;
                app.message = Some((result.success, result.message));
                cx.notify();
            });
        })
        .detach();
    }

    fn action_button(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        action: ManagerAction,
        variant: ButtonVariant,
        disabled: bool,
    ) -> Button {
        Button::new(id, action.label())
            .size(ButtonSize::Medium)
            .variant(variant)
            .disabled(disabled || self.busy.is_some())
            .on_click(
                cx.listener(move |this, _: &ClickEvent, _: &mut Window, cx| {
                    this.run_action(action, cx);
                }),
            )
    }

    fn open_button(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        label: &'static str,
        path: std::path::PathBuf,
        disabled: bool,
    ) -> Button {
        Button::new(id, label)
            .size(ButtonSize::Medium)
            .variant(ButtonVariant::Outlined)
            .disabled(disabled || self.busy.is_some())
            .on_click(
                cx.listener(move |this, _: &ClickEvent, _: &mut Window, cx| {
                    if this.busy.is_some() {
                        return;
                    }
                    this.busy = Some(format!("Opening {}…", path.display()));
                    this.message = None;
                    cx.notify();
                    let path = path.clone();
                    cx.spawn(async move |this, cx| {
                        let result = cx
                            .background_executor()
                            .spawn(async move { open_path(&path) })
                            .await;
                        let _ = this.update(cx, |app, cx| {
                            app.busy = None;
                            app.message = Some((result.success, result.message));
                            cx.notify();
                        });
                    })
                    .detach();
                }),
            )
    }

    fn message_callout(&self, cli_missing: bool) -> Option<Callout> {
        if let Some(busy) = &self.busy {
            Some(
                Callout::new(Severity::Info, busy.clone())
                    .description("Status refreshes automatically every two seconds."),
            )
        } else if let Some((success, message)) = &self.message {
            Some(
                Callout::new(
                    if *success {
                        Severity::Success
                    } else {
                        Severity::Error
                    },
                    if *success {
                        "Action completed"
                    } else {
                        "Action failed"
                    },
                )
                .description(message.clone()),
            )
        } else if cli_missing {
            Some(
                Callout::new(Severity::Warning, "pcms CLI not found")
                    .description("Place pcms beside pcms-gui or install it on PATH."),
            )
        } else {
            None
        }
    }

    fn copy_button(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        label: &'static str,
        value: Option<String>,
    ) -> Button {
        let disabled = value.is_none() || self.busy.is_some();
        Button::new(id, label)
            .size(ButtonSize::Medium)
            .variant(ButtonVariant::Outlined)
            .disabled(disabled)
            .on_click(
                cx.listener(move |this, _: &ClickEvent, _: &mut Window, cx| {
                    if let Some(value) = &value {
                        cx.write_to_clipboard(ClipboardItem::new_string(value.clone()));
                        this.message = Some((true, format!("Copied {value}")));
                        cx.notify();
                    }
                }),
            )
    }

    fn status_color(&self) -> LabelColor {
        match self.snapshot.state {
            ServerState::Running => LabelColor::Success,
            ServerState::Stopped => LabelColor::Muted,
            ServerState::Unhealthy | ServerState::ConfigMissing => LabelColor::Warning,
            ServerState::ConfigError => LabelColor::Error,
        }
    }

    fn render_overview(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.snapshot.clone();
        let running = snapshot.state == ServerState::Running;
        let stopped = snapshot.state == ServerState::Stopped;
        let config_ready = snapshot.config_exists && snapshot.state != ServerState::ConfigError;
        let cli_missing = snapshot.cli_path.is_none();

        let mut controls = div().flex().flex_wrap().gap(px(8.));
        if !snapshot.config_exists {
            controls = controls.child(self.action_button(
                cx,
                "create-config",
                ManagerAction::Init,
                ButtonVariant::TintedAccent,
                cli_missing,
            ));
        }
        controls = controls
            .child(self.action_button(
                cx,
                "start-server",
                ManagerAction::Start,
                ButtonVariant::TintedAccent,
                !config_ready || running || cli_missing,
            ))
            .child(self.action_button(
                cx,
                "stop-server",
                ManagerAction::Stop,
                ButtonVariant::TintedError,
                !config_ready || stopped || cli_missing,
            ))
            .child(self.action_button(
                cx,
                "restart-server",
                ManagerAction::Restart,
                ButtonVariant::Outlined,
                !config_ready || cli_missing,
            ))
            .child(self.action_button(
                cx,
                "enable-login",
                ManagerAction::Enable,
                ButtonVariant::Outlined,
                !config_ready || cli_missing || snapshot.autostart == AutostartState::Enabled,
            ))
            .child(self.action_button(
                cx,
                "disable-login",
                ManagerAction::Disable,
                ButtonVariant::Outlined,
                !config_ready || cli_missing || snapshot.autostart == AutostartState::Disabled,
            ));

        let message = self.message_callout(cli_missing);

        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(
                card()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(Indicator::dot(self.status_color()).size(px(12.)))
                            .child(
                                Label::new(snapshot.state.label())
                                    .size(LabelSize::Large)
                                    .weight(FontWeight::SEMIBOLD),
                            )
                            .child(Chip::new("live").color(self.status_color()))
                            .child(div().flex_1())
                            .child(
                                Label::new(format!("pcms {}", pcms::VERSION))
                                    .size(LabelSize::Small)
                                    .color(LabelColor::Muted),
                            ),
                    )
                    .child(
                        Label::new(snapshot.detail.clone())
                            .size(LabelSize::Default)
                            .color(LabelColor::Muted),
                    )
                    .child(Divider::horizontal())
                    .child(detail_row(
                        "Endpoint",
                        snapshot.base_url.clone().unwrap_or_else(|| "—".into()),
                    ))
                    .child(detail_row(
                        "MCP URL",
                        snapshot.mcp_url.clone().unwrap_or_else(|| "—".into()),
                    ))
                    .child(detail_row(
                        "Process",
                        snapshot
                            .pid
                            .map(|pid| format!("pid {pid}"))
                            .unwrap_or_else(|| "—".into()),
                    ))
                    .child(detail_row(
                        "Health version",
                        snapshot
                            .health_version
                            .clone()
                            .unwrap_or_else(|| "—".into()),
                    ))
                    .child(detail_row("Start at login", snapshot.autostart.label()))
                    .child(detail_row(
                        "Tunnel",
                        match &snapshot.tunnel {
                            Some(tunnel) if tunnel.enabled => "Enabled".into(),
                            Some(_) => "Disabled".into(),
                            None => "—".into(),
                        },
                    ))
                    .child(detail_row(
                        "Public MCP URL",
                        snapshot
                            .tunnel
                            .as_ref()
                            .and_then(|tunnel| tunnel.mcp_url.clone())
                            .unwrap_or_else(|| "—".into()),
                    ))
                    .child(detail_row(
                        "CLI",
                        snapshot
                            .cli_path
                            .as_ref()
                            .map(|path| path.display().to_string())
                            .unwrap_or_else(|| "not found".into()),
                    )),
            )
            .child(
                card()
                    .child(card_title("Server controls"))
                    .child(controls)
                    .when_some(message, |this, message| this.child(message)),
            )
            .child(
                card()
                    .child(card_title("Configuration and files"))
                    .child(detail_row(
                        "Config file",
                        snapshot.config_path.display().to_string(),
                    ))
                    .child(detail_row(
                        "State directory",
                        snapshot.state_dir.display().to_string(),
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(8.))
                            .child(self.open_button(
                                cx,
                                "open-config",
                                "Open config file",
                                snapshot.config_path.clone(),
                                !snapshot.config_exists,
                            ))
                            .child(self.open_button(
                                cx,
                                "open-state",
                                "Open state folder",
                                snapshot.state_dir.clone(),
                                false,
                            ))
                            .child(
                                Button::new("view-logs", "View logs")
                                    .size(ButtonSize::Medium)
                                    .variant(ButtonVariant::Outlined)
                                    .on_click(cx.listener(
                                        |this, _: &ClickEvent, _: &mut Window, cx| {
                                            this.tab = 2;
                                            cx.notify();
                                        },
                                    )),
                            ),
                    ),
            )
            .child(
                card().child(card_title("Safety posture")).child(
                    Label::new(snapshot.posture.clone().unwrap_or_else(|| {
                        "Create a valid config file to see the safety posture.".into()
                    }))
                    .size(LabelSize::Small)
                    .color(LabelColor::Muted),
                ),
            )
    }

    fn render_tunnel(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.snapshot.clone();
        let config_ready = snapshot.config_exists && snapshot.state != ServerState::ConfigError;
        let cli_missing = snapshot.cli_path.is_none();
        let tunnel = snapshot.tunnel.clone();
        let enabled = tunnel.as_ref().is_some_and(|tunnel| tunnel.enabled);
        let message = self.message_callout(cli_missing);

        let state_value = match &tunnel {
            Some(tunnel) if tunnel.enabled => "Enabled".to_string(),
            Some(_) => "Disabled".to_string(),
            None => "—".to_string(),
        };
        let public_url = tunnel.as_ref().and_then(|tunnel| tunnel.public_url.clone());
        let mcp_url = tunnel.as_ref().and_then(|tunnel| tunnel.mcp_url.clone());
        let relay = match &tunnel {
            Some(tunnel) => format!(
                "{} ({})",
                tunnel.api_url,
                if tunnel.api_is_default {
                    "hosted default"
                } else {
                    "self-hosted"
                }
            ),
            None => "—".to_string(),
        };

        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(
                card()
                    .child(card_title("Public tunnel"))
                    .child(
                        Label::new(
                            "Publish this server at a stable public HTTPS hostname (OpenTunnel).                              Anyone who knows the URL can reach pcms; the bearer token is still                              required for every MCP request. TLS terminates inside pcms, so the                              relay never sees plaintext. Restart pcms after enabling or disabling                              if it is already running.",
                        )
                        .size(LabelSize::Small)
                        .color(LabelColor::Muted),
                    )
                    .child(Divider::horizontal())
                    .child(detail_row("Tunnel", state_value))
                    .child(detail_row(
                        "Public URL",
                        public_url.clone().unwrap_or_else(|| {
                            "not provisioned yet".into()
                        }),
                    ))
                    .child(detail_row(
                        "Public MCP URL",
                        mcp_url.clone().unwrap_or_else(|| "—".into()),
                    ))
                    .child(detail_row("Relay API", relay))
                    .child(detail_row("Server", snapshot.state.label().into()))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(8.))
                            .child(self.action_button(
                                cx,
                                "enable-tunnel",
                                ManagerAction::TunnelEnable,
                                ButtonVariant::TintedAccent,
                                !config_ready || cli_missing || enabled,
                            ))
                            .child(self.action_button(
                                cx,
                                "disable-tunnel",
                                ManagerAction::TunnelDisable,
                                ButtonVariant::TintedError,
                                !config_ready || cli_missing || !enabled,
                            ))
                            .child(self.copy_button(
                                cx,
                                "copy-tunnel-mcp-url",
                                "Copy MCP URL",
                                mcp_url,
                            ))
                            .child(self.copy_button(
                                cx,
                                "copy-tunnel-public-url",
                                "Copy public URL",
                                public_url,
                            )),
                    )
                    .when_some(message, |this, message| this.child(message)),
            )
    }

    fn render_logs(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.snapshot.clone();
        let lines = if snapshot.logs.is_empty() {
            vec!["No log output yet.".to_string()]
        } else {
            snapshot.logs.clone()
        };

        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        Label::new("Logs")
                            .size(LabelSize::Large)
                            .weight(FontWeight::SEMIBOLD),
                    )
                    .child(Chip::new("live tail"))
                    .child(div().flex_1())
                    .child(self.open_button(
                        cx,
                        "open-log-folder",
                        "Open log folder",
                        snapshot.state_dir.clone(),
                        false,
                    ))
                    .child(
                        Button::new("refresh-logs", "Refresh")
                            .size(ButtonSize::Medium)
                            .variant(ButtonVariant::Outlined)
                            .disabled(self.busy.is_some())
                            .on_click(cx.listener(|this, _: &ClickEvent, _: &mut Window, cx| {
                                this.refresh(cx);
                            })),
                    ),
            )
            .child(
                div()
                    .id("log-panel")
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .min_h(px(420.))
                    .p(px(14.))
                    .rounded_lg()
                    .bg(theme::editor_background())
                    .border_1()
                    .border_color(theme::border_variant())
                    .font_family(theme::MONO_FONT)
                    .text_size(px(12.))
                    .text_color(theme::text_muted())
                    .children(lines.into_iter().map(|line| {
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .child(if line.is_empty() {
                                " ".to_string()
                            } else {
                                line
                            })
                    })),
            )
    }
}

impl Render for ManagerApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.tab {
            1 => self.render_tunnel(cx).into_any_element(),
            2 => self.render_logs(cx).into_any_element(),
            _ => self.render_overview(cx).into_any_element(),
        };

        div()
            .id("pcms-gui-root")
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::editor_background())
            .font_family(theme::UI_FONT)
            .text_size(px(14.))
            .text_color(theme::text())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .h(px(52.))
                    .px(px(16.))
                    .bg(theme::title_bar_background())
                    .border_b_1()
                    .border_color(theme::border())
                    .child(Indicator::dot(self.status_color()).size(px(10.)))
                    .child(
                        Label::new("Power Control Manager")
                            .size(LabelSize::Large)
                            .weight(FontWeight::SEMIBOLD),
                    )
                    .child(Chip::new(self.snapshot.state.label()).color(self.status_color()))
                    .child(div().flex_1())
                    .child(
                        Button::new("refresh-status", "Refresh")
                            .size(ButtonSize::Medium)
                            .variant(ButtonVariant::Outlined)
                            .disabled(self.busy.is_some())
                            .on_click(cx.listener(|this, _: &ClickEvent, _: &mut Window, cx| {
                                this.refresh(cx);
                            })),
                    ),
            )
            .child(
                TabBar::new("manager-tabs", ["Overview", "Tunnel", "Logs"])
                    .selected(self.tab)
                    .on_select(usize_listener(cx, |this, tab, cx| {
                        this.tab = tab;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("manager-scroll")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .p(px(20.))
                    .child(content),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(30.))
                    .px(px(16.))
                    .border_t_1()
                    .border_color(theme::border_variant())
                    .bg(theme::panel_background())
                    .child(
                        Label::new(format!("Version {}", pcms::VERSION))
                            .size(LabelSize::XSmall)
                            .color(LabelColor::Muted),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("repo-link")
                            .cursor_pointer()
                            .child(
                                Label::new("github.com/mhs003/pcms")
                                    .size(LabelSize::XSmall)
                                    .color(LabelColor::Accent),
                            )
                            .on_click(cx.listener(|_, _: &ClickEvent, _: &mut Window, cx| {
                                cx.open_url("https://github.com/mhs003/pcms");
                            })),
                    ),
            )
    }
}

fn card() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .p(px(16.))
        .rounded_lg()
        .bg(theme::panel_background())
        .border_1()
        .border_color(theme::border_variant())
}

fn card_title(title: &'static str) -> impl IntoElement {
    Label::new(title)
        .size(LabelSize::Small)
        .weight(FontWeight::SEMIBOLD)
}

fn detail_row(label: &'static str, value: String) -> impl IntoElement {
    div()
        .flex()
        .items_start()
        .gap(px(12.))
        .child(
            div().w(px(140.)).flex_none().child(
                Label::new(label)
                    .size(LabelSize::Small)
                    .color(LabelColor::Muted),
            ),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .font_family(theme::MONO_FONT)
                .text_size(px(12.))
                .text_color(theme::text())
                .child(value),
        )
}

/// Open the pcms manager window and run until it is closed.
pub fn run() {
    Application::new().run(|cx: &mut App| {
        cx.text_system()
            .add_fonts(vec![
                std::borrow::Cow::Borrowed(
                    include_bytes!("../../assets/fonts/FiraCode-Regular.ttf").as_slice(),
                ),
                std::borrow::Cow::Borrowed(
                    include_bytes!("../../assets/fonts/FiraCode-Medium.ttf").as_slice(),
                ),
                std::borrow::Cow::Borrowed(
                    include_bytes!("../../assets/fonts/FiraCode-SemiBold.ttf").as_slice(),
                ),
                std::borrow::Cow::Borrowed(
                    include_bytes!("../../assets/fonts/FiraCode-Bold.ttf").as_slice(),
                ),
            ])
            .expect("failed to load embedded Fira Code fonts");
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("ctrl-q", Quit, None),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());

        let bounds = Bounds::centered(None, size(px(900.), px(760.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(720.), px(560.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Power Control Manager".into()),
                    appears_transparent: false,
                    traffic_light_position: None,
                }),
                app_id: Some("pcms-gui".to_string()),
                ..Default::default()
            },
            |_, cx| cx.new(ManagerApp::new),
        )
        .expect("failed to open pcms manager window");
    });
}
