use gpui::{
    div, prelude::*, px, App, FontWeight, IntoElement, Pixels, RenderOnce, SharedString, Window,
};

use super::theme;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LabelSize {
    XSmall,
    Small,
    Default,
    Large,
}

impl LabelSize {
    pub fn pixels(self) -> Pixels {
        match self {
            LabelSize::XSmall => px(10.),
            LabelSize::Small => px(12.),
            LabelSize::Default => px(14.),
            LabelSize::Large => px(16.),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LabelColor {
    #[default]
    Default,
    Muted,
    Accent,
    Error,
    Success,
    Warning,
}

impl LabelColor {
    pub fn color(self) -> gpui::Rgba {
        match self {
            LabelColor::Default => theme::text(),
            LabelColor::Muted => theme::text_muted(),
            LabelColor::Accent => theme::text_accent(),
            LabelColor::Error => theme::status_error(),
            LabelColor::Success => theme::status_success(),
            LabelColor::Warning => theme::status_warning(),
        }
    }
}

/// A text label in Zed's UI type scale.
#[derive(gpui::IntoElement)]
pub struct Label {
    text: SharedString,
    size: LabelSize,
    color: LabelColor,
    weight: Option<FontWeight>,
}

impl Label {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            size: LabelSize::Default,
            color: LabelColor::Default,
            weight: None,
        }
    }

    pub fn size(mut self, size: LabelSize) -> Self {
        self.size = size;
        self
    }

    pub fn color(mut self, color: LabelColor) -> Self {
        self.color = color;
        self
    }

    pub fn weight(mut self, weight: FontWeight) -> Self {
        self.weight = Some(weight);
        self
    }
}

impl RenderOnce for Label {
    fn render(self, _window: &mut Window, _app: &mut App) -> impl IntoElement {
        div()
            .font_family(theme::UI_FONT)
            .text_size(self.size.pixels())
            .text_color(self.color.color())
            .when_some(self.weight, |this, weight| this.font_weight(weight))
            .child(self.text)
    }
}
