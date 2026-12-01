//! Toggleable reaction chips, shared by room messages and thread originals/replies.
use super::{Message, emoji, shell, tooltips};
use iced::{
    Border, Element,
    widget::{button, container, image, row, text},
};
use interconnect::connected::Reaction;

pub fn view<'a>(
    reactions: &'a [Reaction],
    images: &'a interconnect::media::Snapshot<interconnect::image_media::Key>,
    on_toggle: impl Fn(&Reaction) -> Option<Message>,
) -> Option<Element<'a, Message>> {
    if reactions.is_empty() {
        return None;
    }
    let badges = reactions.iter().map(|reaction| {
        let is_own = reaction.is_own;
        let uri = matrix_sdk::ruma::OwnedMxcUri::from(reaction.key.as_str());
        let custom = uri.is_valid();
        let label: Element<'a, Message> = if custom {
            let glyph: Element<'a, Message> = if let Some(handle) = images
                .ready
                .get(&interconnect::image_media::Key::inline(uri))
            {
                image(handle.clone())
                    .width(18)
                    .height(18)
                    .content_fit(iced::ContentFit::Contain)
                    .into()
            } else {
                container(text("◇").size(14))
                    .center_x(18)
                    .center_y(18)
                    .into()
            };
            row![glyph, text(reaction.count.to_string()).size(12)]
                .spacing(5)
                .align_y(iced::Alignment::Center)
                .into()
        } else {
            emoji::preview(format!("{}  {}", reaction.key, reaction.count))
                .size(12)
                .into()
        };
        let chip = container(
            button(label)
                .padding([3, 8])
                .on_press_maybe(on_toggle(reaction))
                .style(move |theme, status| button::Style {
                    background: Some(
                        if is_own {
                            shell::palette(theme).selected
                        } else if matches!(
                            status,
                            button::Status::Hovered | button::Status::Pressed
                        ) {
                            shell::palette(theme).rail
                        } else {
                            shell::palette(theme).sidebar
                        }
                        .into(),
                    ),
                    text_color: if is_own {
                        shell::palette(theme).accent
                    } else {
                        shell::palette(theme).ink
                    },
                    border: Border {
                        color: if is_own {
                            shell::palette(theme).accent.scale_alpha(0.45)
                        } else {
                            shell::palette(theme).line
                        },
                        width: 1.0,
                        radius: 7.0.into(),
                    },
                    ..Default::default()
                }),
        )
        .max_width(180)
        .id(format!("reaction-chip:{}", reaction.key));
        tooltips::tooltip(
            chip,
            sender_names(reaction),
            iced::widget::tooltip::Position::Top,
        )
        .into()
    });
    Some(
        container(row(badges).spacing(5).wrap())
            .padding([4, 0])
            .id("message-reactions")
            .into(),
    )
}

fn sender_names(reaction: &Reaction) -> String {
    reaction
        .senders
        .iter()
        .map(|sender| {
            if sender.name.trim().is_empty() || sender.name == sender.user_id {
                sender.user_id.clone()
            } else {
                format!("{} ({})", sender.name, sender.user_id)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::{
        Event, Rectangle, Size,
        advanced::{Layout, Shell, layout, mouse, widget::Tree},
    };

    #[test]
    fn chips_wrap_unicode_and_text_keys_and_stay_disabled_without_actions_or_timers() {
        let reactions: Vec<_> = ["👍🏽", "👩🏽‍💻", "❤️", "approved", "a-long-custom-annotation-key"]
            .into_iter()
            .enumerate()
            .map(|(index, key)| Reaction {
                key: key.into(),
                count: index + 1,
                is_own: index % 2 == 0,
                senders: vec![interconnect::connected::ReactionSender::new(
                    "@maya:example.org".into(),
                )],
            })
            .collect();
        assert!(view(&[], &Default::default(), |_| None).is_none());
        let images = Default::default();
        let renderer = crate::test_renderer(iced::Font::DEFAULT, iced::Pixels(14.0));
        let mut heights = Vec::new();
        for width in [700.0, 120.0, 64.0] {
            let mut badges = view(&reactions, &images, |_| None).unwrap();
            let mut tree = Tree::new(&badges);
            let size = Size::new(width, 1000.0);
            let node = badges.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, size),
            );
            fn fits(layout: Layout<'_>, width: f32) {
                let bounds = layout.bounds();
                assert!(
                    bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.1,
                    "{bounds:?} exceeds {width}"
                );
                for child in layout.children() {
                    fits(child, width);
                }
            }
            fits(Layout::new(&node), width);
            heights.push(node.size().height);
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            let mut clipboard = iced::advanced::clipboard::Null;
            for event in [
                Event::Window(iced::window::Event::RedrawRequested(
                    iced::time::Instant::now(),
                )),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ] {
                badges.as_widget_mut().update(
                    &mut tree,
                    &event,
                    Layout::new(&node),
                    mouse::Cursor::Available(iced::Point::new(10.0, 10.0)),
                    &renderer,
                    &mut clipboard,
                    &mut shell,
                    &Rectangle::with_size(size),
                );
            }
            assert!(shell.is_empty());
            // Opening a tooltip requests one redraw; a settled hover needs no timer.
            let mut shell = Shell::new(&mut messages);
            badges.as_widget_mut().update(
                &mut tree,
                &Event::Window(iced::window::Event::RedrawRequested(
                    iced::time::Instant::now(),
                )),
                Layout::new(&node),
                mouse::Cursor::Available(iced::Point::new(10.0, 10.0)),
                &renderer,
                &mut clipboard,
                &mut shell,
                &Rectangle::with_size(size),
            );
            assert!(!matches!(
                shell.redraw_request(),
                iced::window::RedrawRequest::At(_)
            ));
        }
        assert!(heights[1] > heights[0]);
        assert!(heights[2] > heights[1]);
    }

    #[test]
    fn hovering_unicode_text_and_custom_reactions_shows_identities_and_dismisses_without_timers() {
        use interconnect::connected::ReactionSender;

        let renderer = crate::test_renderer(iced::Font::DEFAULT, iced::Pixels(14.0));
        let images = Default::default();
        for key in ["👍🏽", "approved", "mxc://example.org/reaction"] {
            let reactions = [Reaction {
                key: key.into(),
                count: 3,
                is_own: false,
                senders: vec![
                    ReactionSender {
                        user_id: "@maya:example.org".into(),
                        name: "Maya Chen".into(),
                    },
                    ReactionSender {
                        user_id: "@maya:elsewhere.org".into(),
                        name: "Maya Chen".into(),
                    },
                    ReactionSender::new("@unknown:example.org".into()),
                ],
            }];
            assert_eq!(
                sender_names(&reactions[0]),
                "Maya Chen (@maya:example.org)\nMaya Chen (@maya:elsewhere.org)\n@unknown:example.org"
            );
            let mut chips = view(&reactions, &images, |_| None).unwrap();
            let mut tree = Tree::new(&chips);
            let size = Size::new(360.0, 300.0);
            let viewport = Rectangle::with_size(size);
            let node = chips.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, size),
            );
            let point = iced::Point::new(10.0, 10.0);
            let mut clipboard = iced::advanced::clipboard::Null;
            let mut messages = Vec::new();
            for hovered in [true, false] {
                let cursor = if hovered {
                    mouse::Cursor::Available(point)
                } else {
                    mouse::Cursor::Unavailable
                };
                chips.as_widget_mut().update(
                    &mut tree,
                    &Event::Mouse(mouse::Event::CursorMoved { position: point }),
                    Layout::new(&node),
                    cursor,
                    &renderer,
                    &mut clipboard,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
                {
                    let overlay = chips.as_widget_mut().overlay(
                        &mut tree,
                        Layout::new(&node),
                        &renderer,
                        &viewport,
                        iced::Vector::ZERO,
                    );
                    assert_eq!(overlay.is_some(), hovered, "tooltip follows chip hover");
                }
                let mut shell = Shell::new(&mut messages);
                chips.as_widget_mut().update(
                    &mut tree,
                    &Event::Window(iced::window::Event::RedrawRequested(
                        iced::time::Instant::now(),
                    )),
                    Layout::new(&node),
                    cursor,
                    &renderer,
                    &mut clipboard,
                    &mut shell,
                    &viewport,
                );
                assert!(shell.is_empty());
                assert!(!matches!(
                    shell.redraw_request(),
                    iced::window::RedrawRequest::At(_)
                ));
            }
        }
    }
}
