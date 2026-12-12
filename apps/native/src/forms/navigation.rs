//! Record focus targets in layout order. The editor model also holds hidden
//! fields and the order buttons are constructed in differs from their rows.
use super::*;
use gpui::{Bounds, Pixels, ScrollHandle, canvas};
use std::{cell::RefCell, rc::Rc};

struct Target {
    handle: FocusHandle,
    bounds: Bounds<Pixels>,
}

#[derive(Default)]
struct Page {
    targets: Vec<Target>,
    start: usize,
    scrollable: usize,
}

#[derive(Default)]
pub(super) struct Navigation {
    page: Rc<RefCell<Page>>,
    pub(super) scroll: ScrollHandle,
}

impl Navigation {
    pub(super) fn begin(&self) -> impl Fn(Vec<Bounds<Pixels>>, &mut Window, &mut App) + use<> {
        let page = self.page.clone();
        move |_, _, _| {
            let mut page = page.borrow_mut();
            page.targets.clear();
            page.start = 0;
            page.scrollable = 0;
        }
    }

    pub(super) fn target<F: Fn(&App) -> FocusHandle + 'static>(
        &self,
        focus: F,
    ) -> impl IntoElement + use<F> {
        let page = self.page.clone();
        canvas(
            move |bounds, _, cx| {
                page.borrow_mut().targets.push(Target {
                    handle: focus(cx),
                    bounds,
                });
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    pub(super) fn start_scroll_region(
        &self,
    ) -> impl Fn(Vec<Bounds<Pixels>>, &mut Window, &mut App) + use<> {
        let page = self.page.clone();
        move |_, _, _| {
            let mut page = page.borrow_mut();
            page.start = page.targets.len();
        }
    }

    pub(super) fn end_scroll_region(
        &self,
    ) -> impl Fn(Vec<Bounds<Pixels>>, &mut Window, &mut App) + use<> {
        let page = self.page.clone();
        move |_, _, _| {
            let mut page = page.borrow_mut();
            page.scrollable = page.targets.len();
        }
    }

    pub(super) fn advance(&self, reverse: bool, window: &mut Window, cx: &mut App) {
        let page = self.page.borrow();
        let n = page.targets.len();
        if n == 0 {
            return;
        }
        let current = page
            .targets
            .iter()
            .position(|t| t.handle.is_focused(window));
        let next = if reverse {
            (current.unwrap_or(0) + n - 1) % n
        } else {
            current.map_or(0, |i| (i + 1) % n)
        };
        let target = &page.targets[next];
        if (page.start..page.scrollable).contains(&next) {
            let mut offset = self.scroll.offset();
            let view = self.scroll.bounds();
            offset.y += reveal(view, target.bounds);
            if self.scroll.max_offset().x > px(0.) {
                let gap = px(crate::style::S4);
                offset.x += if target.bounds.left() < view.left() + gap
                    || target.bounds.size.width + gap * 2. > view.size.width
                {
                    view.left() + gap - target.bounds.left()
                } else {
                    (view.right() - gap - target.bounds.right()).min(px(0.))
                };
            }
            self.scroll.set_offset(offset);
        }
        let handle = target.handle.clone();
        drop(page);
        window.focus(&handle, cx);
    }
}

fn reveal(view: Bounds<Pixels>, field: Bounds<Pixels>) -> Pixels {
    let gap = px(crate::style::S4);
    if field.top() < view.top() + gap || field.size.height + gap * 2. > view.size.height {
        view.top() + gap - field.top()
    } else {
        (view.bottom() - gap - field.bottom()).min(px(0.))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reveal_moves_only_as_far_as_needed_and_keeps_tall_field_labels_visible() {
        let rect =
            |y, height| Bounds::new(gpui::point(px(0.), px(y)), gpui::size(px(180.), px(height)));
        let viewport = rect(40., 240.);
        let gap = px(crate::style::S4);
        assert_eq!(reveal(viewport, rect(80., 48.)), px(0.));
        assert_eq!(reveal(viewport, rect(260., 60.)), -px(40.) - gap);
        assert_eq!(reveal(viewport, rect(20., 60.)), px(20.) + gap);
        assert_eq!(reveal(viewport, rect(100., 320.)), -px(60.) + gap);
    }
}
