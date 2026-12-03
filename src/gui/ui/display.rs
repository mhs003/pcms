use gpui::{div, prelude::*, px, App, FontWeight, IntoElement, RenderOnce, SharedString, Window};

use super::label::{Label, LabelColor, LabelSize};
use super::theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DividerDirection {
    Horizontal,
}

/// A 1px separator.
#[derive(gpui::IntoElement)]
pub struct Divider {
    direction: DividerDirection,
    color: gpui::Rgba,
}

impl Divider {
    pub fn horizontal() -> Self {
        Self {
            direction: DividerDirection::Horizontal,
            color: theme::border(),
        }
    }
}

impl RenderOnce for Divider {
    fn render(self, _window: &mut Window, _app: &mut App) -> impl IntoElement {
        match self.direction {
            DividerDirection::Horizontal => div().w_full().h(px(1.)).bg(self.color),
        }
    }
}

/// A compact label container for tags and metadata.
#[derive(gpui::IntoElement)]
pub struct Chip {
    label: SharedString,
    color: LabelColor,
}

impl Chip {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            color: LabelColor::Muted,
        }
    }

    pub fn color(mut self, color: LabelColor) -> Self {
        self.color = color;
        self
    }
}

impl RenderOnce for Chip {
    fn render(self, _window: &mut Window, _app: &mut App) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .items_center()
            .px(px(4.))
            .py(px(1.))
            .rounded_sm()
            .border_1()
            .border_color(theme::border())
            .bg(theme::background())
            .child(
                Label::new(self.label)
                    .size(LabelSize::Small)
                    .color(self.color),
            )
    }
}

/// A small status dot.
#[derive(gpui::IntoElement)]
pub struct Indicator {
    color: LabelColor,
    size: gpui::Pixels,
}

impl Indicator {
    pub fn dot(color: LabelColor) -> Self {
        Self {
            color,
            size: px(6.),
        }
    }

    pub fn size(mut self, size: gpui::Pixels) -> Self {
        self.size = size;
        self
    }
}

impl RenderOnce for Indicator {
    fn render(self, _window: &mut Window, _app: &mut App) -> impl IntoElement {
        div()
            .flex_none()
            .size(self.size)
            .rounded_full()
            .bg(self.color.color())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Info,
    Success,
    Warning,
    Error,
}

impl Severity {
    fn icon(self) -> &'static str {
        match self {
            Severity::Info => "i",
            Severity::Success => "✓",
            Severity::Warning => "!",
            Severity::Error => "×",
        }
    }

    fn color(self) -> LabelColor {
        match self {
            Severity::Info => LabelColor::Accent,
            Severity::Success => LabelColor::Success,
            Severity::Warning => LabelColor::Warning,
            Severity::Error => LabelColor::Error,
        }
    }

    fn background(self) -> gpui::Rgba {
        match self {
            Severity::Info => theme::info_soft(),
            Severity::Success => theme::success_soft(),
            Severity::Warning => theme::warning_soft(),
            Severity::Error => theme::error_soft(),
        }
    }
}

/// A tinted message block with an icon, title and description.
#[derive(gpui::IntoElement)]
pub struct Callout {
    severity: Severity,
    title: SharedString,
    description: Option<SharedString>,
}

impl Callout {
    pub fn new(severity: Severity, title: impl Into<SharedString>) -> Self {
        Self {
            severity,
            title: title.into(),
            description: None,
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }
}

impl RenderOnce for Callout {
    fn render(self, _window: &mut Window, _app: &mut App) -> impl IntoElement {
        let color = self.severity.color();
        div()
            .flex()
            .items_start()
            .gap(px(8.))
            .w_full()
            .p(px(8.))
            .rounded_sm()
            .border_1()
            .border_color(color.color())
            .bg(self.severity.background())
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(16.))
                    .rounded_full()
                    .border_1()
                    .border_color(color.color())
                    .text_size(px(10.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(color.color())
                    .child(self.severity.icon()),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(Label::new(self.title).size(LabelSize::Small))
                    .when_some(self.description, |this, description| {
                        this.child(
                            Label::new(description)
                                .size(LabelSize::Small)
                                .color(LabelColor::Muted),
                        )
                    }),
            )
    }
}
