use gpui::{
    div, prelude::*, px, App, ClickEvent, CursorStyle, ElementId, FontWeight, IntoElement,
    RenderOnce, SharedString, Window,
};

use super::theme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ButtonVariant {
    /// Filled with a visible border.
    Outlined,
    /// Transparent until hovered, like Zed's default `Subtle`.
    #[default]
    Subtle,
    /// Accent-colored call to action.
    TintedAccent,
    /// Destructive call to action.
    TintedError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ButtonSize {
    #[default]
    Medium,
}

impl ButtonSize {
    fn height(self) -> gpui::Pixels {
        match self {
            ButtonSize::Medium => px(28.),
        }
    }

    fn padding_x(self) -> gpui::Pixels {
        match self {
            ButtonSize::Medium => px(8.),
        }
    }

    fn text_size(self) -> gpui::Pixels {
        match self {
            ButtonSize::Medium => px(14.),
        }
    }
}

struct ButtonColors {
    background: gpui::Rgba,
    hover: gpui::Rgba,
    active: gpui::Rgba,
    border: gpui::Rgba,
    text: gpui::Rgba,
}

fn colors(variant: ButtonVariant, selected: bool, disabled: bool) -> ButtonColors {
    if disabled {
        return ButtonColors {
            background: theme::element_disabled(),
            hover: theme::element_disabled(),
            active: theme::element_disabled(),
            border: theme::border_disabled(),
            text: theme::text_disabled(),
        };
    }

    if selected {
        return ButtonColors {
            background: theme::accent_soft(),
            hover: theme::accent_soft_hover(),
            active: theme::accent_soft_hover(),
            border: theme::text_accent(),
            text: theme::text_accent(),
        };
    }

    match variant {
        ButtonVariant::Outlined => ButtonColors {
            background: theme::border_transparent(),
            hover: theme::ghost_hover(),
            active: theme::ghost_active(),
            border: theme::border(),
            text: theme::text(),
        },
        ButtonVariant::Subtle => ButtonColors {
            background: theme::border_transparent(),
            hover: theme::ghost_hover(),
            active: theme::ghost_active(),
            border: theme::border_transparent(),
            text: theme::text(),
        },
        ButtonVariant::TintedAccent => ButtonColors {
            background: theme::text_accent(),
            hover: theme::accent_hover(),
            active: theme::accent_active(),
            border: theme::border_transparent(),
            text: theme::editor_background(),
        },
        ButtonVariant::TintedError => ButtonColors {
            background: theme::status_error(),
            hover: theme::error_hover(),
            active: theme::error_active(),
            border: theme::border_transparent(),
            text: theme::editor_background(),
        },
    }
}

/// Zed's `Button`: a labelled button with the standard variants and sizes.
#[derive(gpui::IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    variant: ButtonVariant,
    size: ButtonSize,
    disabled: bool,
    on_click: Option<ClickHandler>,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            variant: ButtonVariant::default(),
            size: ButtonSize::default(),
            disabled: false,
            on_click: None,
        }
    }

    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    pub fn size(mut self, size: ButtonSize) -> Self {
        self.size = size;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, _app: &mut App) -> impl IntoElement {
        let enabled = !self.disabled;
        let palette = colors(self.variant, false, self.disabled);
        let height = self.size.height();
        let font_size = self.size.text_size();
        let padding_x = self.size.padding_x();
        let on_click = self.on_click;

        div()
            .id(self.id)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .gap_1()
            .h(height)
            .px(padding_x)
            .rounded_sm()
            .bg(palette.background)
            .border_1()
            .border_color(palette.border)
            .font_family(theme::UI_FONT)
            .text_size(font_size)
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.text)
            .whitespace_nowrap()
            .when(self.disabled, |this| this.opacity(0.65))
            .map(|this| {
                if enabled {
                    this.cursor(CursorStyle::PointingHand)
                        .hover(move |style| style.bg(palette.hover))
                        .active(move |style| style.bg(palette.active))
                } else {
                    this.cursor(CursorStyle::OperationNotAllowed)
                }
            })
            .when_some(on_click.filter(|_| enabled), |this, handler| {
                this.on_click(handler)
            })
            .child(self.label)
    }
}
