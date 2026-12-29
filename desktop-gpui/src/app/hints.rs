use super::*;

// A sibling of cached sections. Pointer motion invalidates only this layer.
#[derive(Default)]
pub(super) struct Hints(Option<(SharedString, Point<Pixels>)>);

fn anchor(cursor: f32, extent: f32, limit: f32) -> f32 {
    if cursor + 14. + extent <= limit {
        (cursor + 14.).max(0.)
    } else {
        (cursor - 14. - extent).clamp(0., (limit - extent).max(0.))
    }
}

#[core::prelude::v1::test]
fn follows_cursor_and_flips_only_at_edges() {
    assert_eq!(anchor(20., 80., 400.), 34.);
    assert_eq!(anchor(27., 80., 400.), 41.);
    assert_eq!(anchor(306., 80., 400.), 320.);
    assert_eq!(anchor(390., 80., 400.), 296.);
    assert_eq!(anchor(195., 27., 200.), 154.);
    assert_eq!(anchor(10., 100., 100.), 0.);
}

impl Hints {
    pub(super) fn show(&mut self, label: SharedString, pos: Point<Pixels>, cx: &mut Context<Self>) {
        if self
            .0
            .as_ref()
            .is_some_and(|(s, p)| *p == pos && s == &label)
        {
            return;
        }
        self.0 = Some((label, pos));
        cx.notify();
    }
    // A new target may have handled this same mouse event before the old one leaves.
    pub(super) fn clear_if(
        &mut self,
        owner: impl FnOnce(&str, Point<Pixels>) -> bool,
        cx: &mut Context<Self>,
    ) {
        if self.0.as_ref().is_some_and(|(s, p)| owner(s, *p)) {
            self.clear(cx)
        }
    }
    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        if self.0.take().is_some() {
            cx.notify();
        }
    }
}

pub(super) trait FollowHint: StatefulInteractiveElement {
    fn hint(self, hints: &Entity<Hints>, text: impl Into<SharedString>) -> Self {
        let label = text.into();
        let leave = label.clone();
        let target = hints.clone();
        let layer = hints.clone();
        self.on_mouse_move(move |e, _, cx| {
            target.update(cx, |h, cx| h.show(label.clone(), e.position, cx));
        })
        .on_hover(move |inside, _, cx| {
            if !inside {
                layer.update(cx, |h, cx| h.clear_if(|s, _| s == leave.as_ref(), cx));
            }
        })
    }
}
impl<T: StatefulInteractiveElement> FollowHint for T {}

impl Render for Hints {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tip = self.0.clone();
        let layer = cx.entity();
        canvas(
            |_, _, _| (),
            move |_, _, window, cx| {
                let Some((label, pos)) = tip else { return };
                window.on_mouse_event(move |_: &MouseExitEvent, phase, _, cx| {
                    if phase.capture() {
                        layer.update(cx, Hints::clear);
                    }
                });
                if !window.is_window_hovered() || window.mouse_position() != pos {
                    return;
                }
                let size = window.viewport_size();
                let mut p = Painter { window, cx };
                let line = p.shape(label, TEXT);
                let width = f32::from(line.width).ceil() + 18.;
                let x = anchor(pos.x.into(), width, size.width.into());
                let y = anchor(pos.y.into(), 27., size.height.into());
                let bounds = Rect::new(x, y, width, 27.);
                p.rect(bounds, 5., CONTROL);
                p.frame(bounds, 5., LINE_STRONG);
                p.paint_line(x + 9., y + 5., &line);
            },
        )
        .absolute()
        .inset_0()
        .size_full()
    }
}
