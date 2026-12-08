use super::{Draft, DraftKey, Message};
use iced::{
    keyboard::Modifiers,
    widget::text_editor::{self, Binding, Cursor, Edit, Status},
};
use interconnect::{composition::NamedMention, custom_emoji::Selection};
use std::{
    collections::VecDeque,
    mem::{Discriminant, discriminant},
    time::{Duration, Instant},
};

const HISTORY_LIMIT: usize = 32;
const HISTORY_TEXT_BUDGET: usize = 256 * 1024;
const GROUP_INTERVAL: Duration = Duration::from_millis(750);

#[derive(Clone, Copy, Debug)]
pub(super) enum Direction {
    Undo,
    Redo,
}

pub(super) fn binding(
    press: &text_editor::KeyPress,
    composing: bool,
    key: &DraftKey,
) -> Option<Binding<Message>> {
    if composing || !matches!(press.status, Status::Focused { .. }) {
        return None;
    }
    let command = Modifiers::COMMAND;
    let direction = match (press.key.to_latin(press.physical_key), press.modifiers) {
        (Some('z' | 'Z'), modifiers) if modifiers == command => Direction::Undo,
        (Some('z' | 'Z'), modifiers) if modifiers == (command | Modifiers::SHIFT) => {
            Direction::Redo
        }
        (Some('y' | 'Y'), modifiers) if !cfg!(target_os = "macos") && modifiers == command => {
            Direction::Redo
        }
        _ => return None,
    };
    Some(Binding::Custom(Message::ComposerHistory(
        key.clone(),
        direction,
    )))
}

struct Snapshot {
    text: String,
    cursor: Cursor,
    named_mentions: Vec<NamedMention>,
    emoji: Vec<Selection>,
}

impl Snapshot {
    fn capture(draft: &Draft) -> Self {
        let current = draft.content.cursor();
        let cursor = super::selectable::explicit_selection(&draft.content).map_or(
            current,
            |mut selection| {
                if current.selection.is_some_and(|anchor| {
                    (current.position.line, current.position.column) < (anchor.line, anchor.column)
                }) {
                    let anchor = selection.selection.unwrap();
                    selection.selection = Some(selection.position);
                    selection.position = anchor;
                }
                selection
            },
        );
        Self {
            text: draft.content.text(),
            cursor,
            named_mentions: draft.markdown.named_mentions.clone(),
            emoji: draft.markdown.emoji.clone(),
        }
    }

    fn restore(self, draft: &mut Draft) {
        draft.content = text_editor::Content::with_text(&self.text);
        draft.content.move_to(self.cursor);
        draft.markdown.named_mentions = self.named_mentions;
        draft.markdown.emoji = self.emoji;
    }
}

struct Group {
    edit: Discriminant<Edit>,
    cursor: Cursor,
    time: Instant,
}

#[derive(Default)]
pub(super) struct History {
    undo: VecDeque<Snapshot>,
    redo: Vec<Snapshot>,
    group: Option<Group>,
}

impl Draft {
    pub(super) fn edit_with_history(
        &mut self,
        edit: Option<&Edit>,
        apply: impl FnOnce(&mut Self),
    ) -> bool {
        let before = Snapshot::capture(self);
        apply(self);
        self.record_edit(before, edit)
    }

    pub(super) fn replace_with_emoji(
        &mut self,
        cursor: Cursor,
        custom: Option<&interconnect::custom_emoji::Emoji>,
        glyph: &str,
    ) -> bool {
        let before = Snapshot::capture(self);
        let glyph = if let Some(custom) = custom {
            let Some(token) = self.markdown.insert_emoji(custom, &before.text) else {
                return false;
            };
            token
        } else {
            glyph.to_owned()
        };
        self.markdown.clear_preview();
        self.content.move_to(cursor);
        self.apply_text_edit(text_editor::Action::Edit(Edit::Paste(std::sync::Arc::new(
            glyph,
        ))));
        self.record_edit(before, None);
        true
    }

    fn record_edit(&mut self, before: Snapshot, edit: Option<&Edit>) -> bool {
        let text = self.content.text();
        let changed = before.text != text
            || before.named_mentions != self.markdown.named_mentions
            || before.emoji != self.markdown.emoji;
        if !changed {
            if before.cursor != self.content.cursor() {
                self.history.end_group();
            }
            return false;
        }
        let group = edit
            .filter(|edit| matches!(edit, Edit::Insert(_) | Edit::Backspace | Edit::Delete))
            .filter(|_| before.cursor.selection.is_none())
            .map(|edit| Group {
                edit: discriminant(edit),
                cursor: self.content.cursor(),
                time: Instant::now(),
            });
        let continues =
            group
                .as_ref()
                .zip(self.history.group.as_ref())
                .is_some_and(|(new, last)| {
                    new.edit == last.edit
                        && before.cursor == last.cursor
                        && new.time.duration_since(last.time) <= GROUP_INTERVAL
                });
        if !continues {
            self.history.push_undo(before);
        }
        self.history.redo.clear();
        self.history.group = group;
        true
    }

    pub(super) fn recall_edit(&mut self, direction: Direction) -> bool {
        self.history.end_group();
        let snapshot = match direction {
            Direction::Undo => self.history.undo.pop_back(),
            Direction::Redo => self.history.redo.pop(),
        };
        let Some(snapshot) = snapshot else {
            return false;
        };
        let current = Snapshot::capture(self);
        match direction {
            Direction::Undo => self.history.redo.push(current),
            Direction::Redo => self.history.push_undo(current),
        }
        snapshot.restore(self);
        true
    }

    pub(super) fn clear_composer_text(&mut self) {
        self.content = text_editor::Content::new();
        self.history = History::default();
    }
}

impl History {
    pub(super) fn end_group(&mut self) {
        self.group = None;
    }

    fn push_undo(&mut self, snapshot: Snapshot) {
        let mut bytes = snapshot.text.len()
            + self
                .undo
                .iter()
                .map(|previous| previous.text.len())
                .sum::<usize>();
        while !self.undo.is_empty()
            && (self.undo.len() >= HISTORY_LIMIT || bytes > HISTORY_TEXT_BUDGET)
        {
            bytes -= self.undo.pop_front().unwrap().text.len();
        }
        self.undo.push_back(snapshot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::keyboard::{
        Key,
        key::{Code, Physical},
    };
    use std::sync::Arc;
    use text_editor::{Action, Motion};

    #[test]
    fn undo_restores_a_word_selection_as_an_explicit_range() {
        let mut draft = Draft {
            content: text_editor::Content::with_text("first word last"),
            ..Draft::default()
        };
        draft.content.move_to(Cursor {
            position: text_editor::Position { line: 0, column: 7 },
            selection: None,
        });
        draft.perform(Action::SelectWord);
        assert_eq!(draft.content.selection().as_deref(), Some("word"));
        draft.perform(Action::Edit(Edit::Insert('x')));
        assert_eq!(draft.content.text(), "first x last");
        assert!(draft.recall_edit(Direction::Undo));
        assert_eq!(draft.content.selection().as_deref(), Some("word"));
    }

    #[test]
    fn shortcuts_restore_selection_and_keep_room_and_thread_history_independent() {
        let mut app = crate::tests::demo_app();
        let _ = app.update(Message::Thread("review".into()));
        let room = app.draft_key(false).unwrap();
        let thread = app.draft_key(true).unwrap();
        let apply = |app: &mut crate::App, key: &DraftKey, action: Action| {
            let _ = app.update(Message::Edit(key.clone(), action));
        };
        let paste = |text: &str| Action::Edit(Edit::Paste(Arc::new(text.to_owned())));
        apply(&mut app, &room, paste("room draft"));
        apply(&mut app, &thread, paste("👋 Thread\nsecond line"));
        apply(&mut app, &thread, Action::Select(Motion::DocumentStart));
        let selected = app.drafts[&thread].content.cursor();
        apply(&mut app, &thread, paste("replacement"));

        let key = Key::Character("z".into());
        let mut press = text_editor::KeyPress {
            key: key.clone(),
            modified_key: key,
            physical_key: Physical::Code(Code::KeyZ),
            modifiers: Modifiers::COMMAND,
            text: None,
            status: Status::Focused { is_hovered: false },
        };
        assert!(binding(&press, true, &thread).is_none());
        press.status = Status::Active;
        assert!(binding(&press, false, &thread).is_none());
        press.status = Status::Focused { is_hovered: false };
        let dispatch = |app: &mut crate::App, press: &text_editor::KeyPress| {
            let Some(Binding::Custom(message)) =
                crate::composer_binding(press.clone(), false, &thread, Default::default())
            else {
                panic!("expected composer history shortcut");
            };
            let _ = app.update(message);
        };
        dispatch(&mut app, &press);
        assert_eq!(app.drafts[&thread].content.text(), "👋 Thread\nsecond line");
        assert_eq!(app.drafts[&thread].content.cursor(), selected);
        assert_eq!(app.drafts[&room].content.text(), "room draft");

        press.modifiers |= Modifiers::SHIFT;
        dispatch(&mut app, &press);
        assert_eq!(app.drafts[&thread].content.text(), "replacement");
        press.modifiers = Modifiers::COMMAND;
        dispatch(&mut app, &press);
        apply(&mut app, &thread, paste("new branch"));
        press.modifiers |= Modifiers::SHIFT;
        dispatch(&mut app, &press);
        assert_eq!(app.drafts[&thread].content.text(), "new branch");

        let _ = app.update(Message::Send(thread.clone()));
        press.modifiers = Modifiers::COMMAND;
        dispatch(&mut app, &press);
        assert!(app.drafts[&thread].content.is_empty());
        assert_eq!(app.drafts[&room].content.text(), "room draft");
    }
}
