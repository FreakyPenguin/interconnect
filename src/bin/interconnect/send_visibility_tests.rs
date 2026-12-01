use super::*;
use iced::advanced::{layout, widget};
use std::sync::Arc;

#[derive(Default)]
struct Probe {
    viewport: iced::Rectangle,
    translation: f32,
    outgoing: Option<iced::Rectangle>,
    target: usize,
}
impl widget::Operation for Probe {
    fn traverse(&mut self, f: &mut dyn FnMut(&mut dyn widget::Operation)) {
        f(self);
    }
    fn scrollable(
        &mut self,
        id: Option<&widget::Id>,
        bounds: iced::Rectangle,
        _: iced::Rectangle,
        translation: iced::Vector,
        _: &mut dyn widget::operation::Scrollable,
    ) {
        if id == Some(&widget::Id::new("room-timeline")) {
            self.viewport = bounds;
            self.translation = translation.y;
        }
    }
    fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
        if id == Some(&timeline::row_id(self.target)) {
            self.outgoing = Some(bounds);
        }
    }
}

#[test]
fn outgoing_row_stays_visible_through_echo_replacement_without_navigation() {
    let renderer = crate::test_renderer(iced::Font::DEFAULT, iced::Pixels(16.0));
    let size = iced::Size::new(900.0, 700.0);
    for count in [0, 20, 191, 192, 193, 500] {
        let mut app = crate::tests::demo_app();
        let _ = app.update(Message::Room("busy".into()));
        let template = app.model.room.as_ref().unwrap().rows[0].clone();
        let pane = app.model.room.as_mut().unwrap();
        pane.history = History::End;
        pane.rows = Arc::new(
            (0..count)
                .map(|index| {
                    let mut row = template.clone();
                    row.key = format!("$history-{index}");
                    row.event_id = Some(row.key.clone());
                    row.body = format!("History fixture {index}");
                    row.formatted = None;
                    row.thread_root = None;
                    row
                })
                .collect(),
        );
        let mut tree = widget::Tree::empty();
        for stage in 0..4 {
            if stage > 0 {
                let rows = Arc::make_mut(&mut app.model.room.as_mut().unwrap().rows);
                if stage == 1 {
                    let mut row = template.clone();
                    row.key = "local:outgoing".into();
                    row.event_id = None;
                    row.body = "Outgoing fixture".into();
                    row.formatted = None;
                    row.thread_root = None;
                    row.send_state = "Pending".into();
                    row.is_own = true;
                    row.is_live = false;
                    rows.push(row);
                } else {
                    let row = rows.last_mut().unwrap();
                    row.key = "$outgoing".into();
                    row.event_id = Some(row.key.clone());
                    row.send_state = "Sent".into();
                    row.is_live = stage == 3;
                }
            }
            let mut view = app.pane_sized(false, size);
            tree.diff(view.as_widget());
            let node =
                view.as_widget_mut()
                    .layout(&mut tree, &renderer, &layout::Limits::new(size, size));
            let mut probe = Probe {
                target: count,
                ..Default::default()
            };
            view.as_widget_mut().operate(
                &mut tree,
                layout::Layout::new(&node),
                &renderer,
                &mut probe,
            );
            if stage > 0 {
                let outgoing = probe.outgoing.expect("outgoing row must be mounted");
                let top = outgoing.y - probe.translation;
                assert!(
                    top < probe.viewport.y + probe.viewport.height
                        && top + outgoing.height > probe.viewport.y,
                    "outgoing row outside viewport: count={count}, stage={stage}, top={top}, viewport={:?}",
                    probe.viewport
                );
            }
        }
    }
}
