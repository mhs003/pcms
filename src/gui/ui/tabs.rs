use std::rc::Rc;

use gpui::{
    div, prelude::*, px, App, CursorStyle, ElementId, IntoElement, RenderOnce, SharedString, Window,
};

use super::label::{Label, LabelColor, LabelSize};
use super::theme;

type SelectHandler = Box<dyn Fn(usize, &mut Window, &mut App) + 'static>;

/// A horizontal tab strip in Zed's tab-bar style.
#[derive(gpui::IntoElement)]
pub struct TabBar {
    id: ElementId,
    tabs: Vec<SharedString>,
    selected: usize,
    on_select: Option<SelectHandler>,
}

impl TabBar {
    pub fn new(
        id: impl Into<ElementId>,
        tabs: impl IntoIterator<Item = impl Into<SharedString>>,
    ) -> Self {
        Self {
            id: id.into(),
            tabs: tabs.into_iter().map(Into::into).collect(),
            selected: 0,
            on_select: None,
        }
    }

    pub fn selected(mut self, selected: usize) -> Self {
        self.selected = selected;
        self
    }

    pub fn on_select(mut self, handler: impl Fn(usize, &mut Window, &mut App) + 'static) -> Self {
        self.on_select = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for TabBar {
    fn render(self, _window: &mut Window, _app: &mut App) -> impl IntoElement {
        let selected = self.selected;
        let on_select = Rc::new(self.on_select);

        let tabs = self
            .tabs
            .into_iter()
            .enumerate()
            .map(|(index, tab)| {
                let is_selected = index == selected;
                let on_select = on_select.clone();
                div()
                    .id(ElementId::named_usize("ui-tab", index))
                    .flex()
                    .items_center()
                    .h_full()
                    .px(px(8.))
                    .border_r_1()
                    .border_color(theme::border())
                    .bg(if is_selected {
                        theme::tab_active_background()
                    } else {
                        theme::tab_inactive_background()
                    })
                    .cursor(CursorStyle::PointingHand)
                    .when(!is_selected, |this| {
                        this.hover(|style| style.bg(theme::element_hover()))
                    })
                    .on_click(move |_event, window, cx| {
                        if let Some(handler) = on_select.as_ref() {
                            handler(index, window, cx);
                        }
                    })
                    .child(
                        Label::new(tab)
                            .size(LabelSize::Small)
                            .color(if is_selected {
                                LabelColor::Default
                            } else {
                                LabelColor::Muted
                            }),
                    )
            })
            .collect::<Vec<_>>();

        div()
            .id(self.id)
            .flex()
            .items_center()
            .w_full()
            .h(px(32.))
            .bg(theme::tab_bar_background())
            .border_b_1()
            .border_color(theme::border())
            .children(tabs)
    }
}
