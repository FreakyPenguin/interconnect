//! Connected UI experiment: one session, cancellable view futures, latest-state delivery.
use std::{future::pending, pin::Pin, sync::Arc, time::Duration};

use anyhow::{Context, ensure};
use iced::futures::StreamExt;
use matrix_sdk::{Client, ruma::api::error::ErrorKind};
use matrix_sdk_ui::{
    encryption_sync_service,
    room_list_service::{self, State as RoomState},
    sync_service::{self, State, SyncService},
    timeline::{
        EventItemOrigin, EventSendState, EventTimelineItem, Timeline, TimelineBuilder,
        TimelineEventItemId, TimelineFocus, TimelineItemContent,
    },
};
use tokio::sync::{mpsc, watch};

mod queued_sends;
pub use queued_sends::CancelSend;
mod deleting;
#[cfg(test)]
mod deleting_tests;
mod editing;
#[cfg(test)]
mod editing_tests;
mod key_prefetch;
#[cfg(test)]
mod polls_tests;
#[cfg(test)]
mod replies_tests;
pub mod room_settings;
#[cfg(test)]
mod send_visibility_tests;
mod subscriptions;
pub use editing::EditSource;
mod receipts;
pub use receipts::ReadTarget;
mod typing;
pub use typing::{Activity as TypingActivity, Typing};
pub(crate) mod members;
pub use members::{Member, Members};
mod presence;
pub use presence::{Demand as PresenceDemand, Status as Presence, Users as PresenceUsers};
mod pinned;
pub use pinned::Pinned;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub typing: Option<TypingActivity>,
    pub privacy: crate::settings::Privacy,
    pub read: [Option<ReadTarget>; 2],
    pub room: Option<(u64, String)>,
    pub thread: Option<(u64, String)>,
    /// Event-centered navigation, scoped to each pane generation.
    pub event_focus: [Option<(u64, String)>; 2],
    /// Unique request generation; only load the selected room while People is open.
    pub members: Option<u64>,
    pub shutdown: bool,
    /// Nonzero explicit sign-out request; UI waits for pending writes first.
    pub sign_out: u64,
    pub preferences: Option<crate::navigation_preferences::Preferences>,
    pub avatars: Vec<matrix_sdk::ruma::OwnedMxcUri>,
    pub images: Vec<crate::image_media::Key>,
    pub image_retry: u64,
    pub notifications: crate::settings::Notifications,
    pub conversation_visible: bool,
    pub verification_visible: bool,
    pub presence: PresenceDemand,
    /// Source rooms for the currently displayed saved messages only.
    pub bookmark_rooms: Vec<String>,
}

pub use crate::navigation::{RoomEntry, SpaceEntry};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Message,
    Activity,
}
impl RowKind {
    pub(crate) fn from_content(content: &TimelineItemContent) -> Self {
        match content {
            TimelineItemContent::MembershipChange(_)
            | TimelineItemContent::ProfileChange(_)
            | TimelineItemContent::OtherState(_)
            | TimelineItemContent::FailedToParseState { .. }
            | TimelineItemContent::CallInvite
            | TimelineItemContent::RtcNotification { .. } => Self::Activity,
            _ => Self::Message,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MessageRow {
    pub key: String,
    pub kind: RowKind,
    pub event_id: Option<String>,
    pub sender: String,
    pub display_name: String,
    pub avatar_url: Option<matrix_sdk::ruma::OwnedMxcUri>,
    pub image: Option<crate::image_media::Attachment>,
    pub download: Option<crate::download::Attachment>,
    pub poll: Option<crate::polls::Poll>,
    pub reactions: Vec<Reaction>,
    pub can_react: bool,
    pub redactable: bool,
    /// Editable source excludes presentation prefixes and reply fallbacks.
    pub edit_source: Option<EditSource>,
    pub edited: bool,
    pub reply: Option<ReplyPreview>,
    pub read_by: Vec<String>,
    pub timestamp_ms: Option<i64>,
    pub thread_replies: u32,
    pub thread_root: Option<String>,
    pub is_own: bool,
    pub is_live: bool,
    pub body: String,
    pub formatted: Option<Arc<crate::message_document::Document>>,
    pub send_state: String,
    pub retry: Option<RetrySend>,
    pub cancel_send: Option<CancelSend>,
}

/// Bounded, plain reply context; unavailable events retain their identity.
#[derive(Clone, Debug)]
pub struct ReplyPreview {
    pub event: String,
    pub sender: Option<String>,
    pub body: String,
}
impl ReplyPreview {
    pub fn from_row(row: &MessageRow) -> Option<Self> {
        Some(Self {
            event: row.event_id.clone()?,
            sender: Some(row.display_name.clone()),
            body: reply_excerpt(&row.body),
        })
    }
}
fn reply_excerpt(body: &str) -> String {
    body.chars()
        .take(160)
        .map(|ch| if ch.is_whitespace() { ' ' } else { ch })
        .collect()
}
fn reply_preview(content: &TimelineItemContent) -> Option<ReplyPreview> {
    let details = content.in_reply_to()?;
    let mut preview = ReplyPreview {
        event: details.event_id.to_string(),
        sender: None,
        body: "Original message unavailable".into(),
    };
    if let matrix_sdk_ui::timeline::TimelineDetails::Ready(event) = details.event {
        preview.body = reply_excerpt(&crate::event_text::body(&event.content, &event.sender));
        preview.sender = Some(match event.sender_profile {
            matrix_sdk_ui::timeline::TimelineDetails::Ready(profile) => profile
                .display_name
                .filter(|name| !name.trim().is_empty())
                .map(|name| {
                    if profile.display_name_ambiguous {
                        format!("{name} ({})", event.sender)
                    } else {
                        name
                    }
                })
                .unwrap_or_else(|| event.sender.to_string()),
            _ => event.sender.to_string(),
        });
    }
    Some(preview)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reaction {
    pub key: String,
    pub count: usize,
    pub is_own: bool,
    pub senders: Vec<ReactionSender>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReactionSender {
    pub user_id: String,
    pub name: String,
}
impl ReactionSender {
    pub fn new(user_id: String) -> Self {
        Self {
            name: user_id.clone(),
            user_id,
        }
    }
}

fn reactions(event: &EventTimelineItem, own_user: &matrix_sdk::ruma::UserId) -> Vec<Reaction> {
    let mut reactions: Vec<_> = event
        .reactions()
        .iter()
        .filter(|(_, senders)| !senders.is_empty())
        .map(|(key, senders)| Reaction {
            key: key.clone(),
            count: senders.len(),
            is_own: senders.contains_key(own_user),
            senders: {
                let mut users: Vec<_> = senders.keys().map(ToString::to_string).collect();
                users.sort_unstable();
                users.into_iter().map(ReactionSender::new).collect()
            },
        })
        .collect();
    // Redaction can reorder SDK entries. Keep remaining badges in place.
    reactions.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    reactions
}

/// UI snapshots and messages can be destroyed on Iced's main thread, outside
/// Executor::enter. SDK/SQLite destructors may call Tokio's spawn_blocking.
/// Keep their final drop inside the originating runtime context, including when
/// a queued snapshot or retry message is discarded rather than handled.
#[derive(Debug)]
pub(crate) struct RuntimeOwned<T> {
    value: Option<T>,
    runtime: tokio::runtime::Handle,
}
impl<T> RuntimeOwned<T> {
    pub(crate) fn new(value: T) -> Arc<Self> {
        Self::with_runtime(value, tokio::runtime::Handle::current())
    }
    pub(crate) fn with_runtime(value: T, runtime: tokio::runtime::Handle) -> Arc<Self> {
        Arc::new(Self {
            value: Some(value),
            runtime,
        })
    }
}
impl<T> std::ops::Deref for RuntimeOwned<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.value
            .as_ref()
            .expect("runtime-owned value present until drop")
    }
}
impl<T> Drop for RuntimeOwned<T> {
    fn drop(&mut self) {
        let _entered = self.runtime.enter();
        drop(self.value.take());
    }
}

/// Captured send target; survives navigation until queue admission completes.
#[derive(Clone)]
pub struct Composer(Arc<RuntimeOwned<Arc<Timeline>>>);
impl std::fmt::Debug for Composer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Composer")
    }
}
impl Composer {
    pub async fn create_poll(self, creation: crate::polls::Creation) -> Result<(), String> {
        self.queue_poll(creation.to_content()?).await
    }

    async fn queue_poll(
        self,
        content: matrix_sdk::ruma::events::poll::unstable_start::NewUnstablePollStartEventContent,
    ) -> Result<(), String> {
        self.check_active_room()?;
        let content =
            matrix_sdk::ruma::events::poll::unstable_start::UnstablePollStartEventContent::New(
                content,
            );
        tokio::time::timeout(
            Duration::from_secs(30),
            Box::pin(self.0.send(content.into())),
        )
        .await
        .map_err(|_| "Queueing poll timed out; check the conversation before retrying.".to_owned())?
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub async fn vote_poll(self, event: String, answers: Vec<String>) -> Result<(), String> {
        self.check_active_room()?;
        let event_id = matrix_sdk::ruma::EventId::parse(event).map_err(|e| e.to_string())?;
        let items = self.0.items().await;
        let item = items
            .iter()
            .filter_map(|item| item.as_event())
            .find(|item| item.event_id() == Some(&event_id))
            .ok_or("Poll is no longer available")?;
        let poll = crate::polls::Poll::from_content(item.content(), self.0.room().own_user_id())
            .ok_or("Poll is no longer available")?;
        poll.validate_vote(&answers)?;
        drop(items);
        tokio::time::timeout(std::time::Duration::from_secs(30), self.0.room().send(matrix_sdk::ruma::events::poll::unstable_response::UnstablePollResponseEventContent::new(answers, event_id))).await.map_err(|_| "Voting timed out".to_owned())?.map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Ending is author-only and uses a captured transaction for explicit retries.
    pub async fn end_poll(
        self,
        event: String,
        transaction: matrix_sdk::ruma::OwnedTransactionId,
    ) -> Result<(), String> {
        let end = async {
            self.check_active_room()?;
            let event =
                matrix_sdk::ruma::EventId::parse(event).map_err(|error| error.to_string())?;
            let room = self.0.room();
            let levels = room
                .power_levels()
                .await
                .map_err(|error| error.to_string())?;
            if room.state() != matrix_sdk::RoomState::Joined
                || !levels.user_can_send_message(
                    room.own_user_id(),
                    matrix_sdk::ruma::events::MessageLikeEventType::UnstablePollEnd,
                )
            {
                return Err("You no longer have permission to end polls in this room.".into());
            }
            let item = self
                .0
                .item_by_event_id(&event)
                .await
                .ok_or("Poll is no longer available")?;
            if !item.is_own() {
                return Err("You can only end your own polls.".into());
            }
            let poll = crate::polls::Poll::from_content(item.content(), room.own_user_id())
                .ok_or("Poll is no longer available")?;
            if poll.ended {
                return Ok(());
            }
            room.send(
                matrix_sdk::ruma::events::poll::unstable_end::UnstablePollEndEventContent::new(
                    "Poll ended",
                    event,
                ),
            )
            .with_transaction_id(transaction)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
        };
        tokio::time::timeout(Duration::from_secs(30), end)
            .await
            .map_err(|_| {
                "Ending the poll timed out and may have succeeded. Check the poll before retrying."
                    .to_owned()
            })?
    }

    pub async fn edit_poll(
        self,
        event: String,
        original: crate::polls::Creation,
        replacement: crate::polls::Creation,
    ) -> Result<(), String> {
        self.edit_poll_with_transaction(
            event,
            original,
            replacement,
            matrix_sdk::ruma::TransactionId::new(),
        )
        .await
    }

    pub async fn edit_poll_with_transaction(
        self,
        event: String,
        original: crate::polls::Creation,
        replacement: crate::polls::Creation,
        transaction: matrix_sdk::ruma::OwnedTransactionId,
    ) -> Result<(), String> {
        let update = async {
            let prepared = replacement.to_content()?;
            let event =
                matrix_sdk::ruma::EventId::parse(event).map_err(|error| error.to_string())?;
            self.validate_poll_edit(&event, &original).await?;
            let content = self
                .0
                .room()
                .make_edit_event(
                    &event,
                    matrix_sdk::room::edit::EditedContent::PollStart {
                        fallback_text: prepared.text.unwrap_or_default(),
                        new_content: prepared.poll_start,
                    },
                )
                .await
                .map_err(|error| error.to_string())?;
            // Fetching the original event can yield to incoming votes, ends, or edits.
            self.validate_poll_edit(&event, &original).await?;
            self.0
                .room()
                .send(content)
                .with_transaction_id(transaction)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        };
        tokio::time::timeout(Duration::from_secs(30), update)
            .await
            .map_err(|_| {
                "Editing poll timed out; check the conversation before retrying.".to_owned()
            })?
    }

    async fn validate_poll_edit(
        &self,
        event: &matrix_sdk::ruma::EventId,
        original: &crate::polls::Creation,
    ) -> Result<(), String> {
        self.check_active_room()?;
        let room = self.0.room();
        let levels = room
            .power_levels()
            .await
            .map_err(|error| error.to_string())?;
        if room.state() != matrix_sdk::RoomState::Joined
            || !levels.user_can_send_message(
                room.own_user_id(),
                matrix_sdk::ruma::events::MessageLikeEventType::UnstablePollStart,
            )
        {
            return Err("You no longer have permission to edit polls in this room.".into());
        }
        let item = self
            .0
            .item_by_event_id(event)
            .await
            .ok_or("Poll is no longer available")?;
        let poll = crate::polls::Poll::from_event(&item, room.own_user_id())
            .ok_or("Poll is no longer available")?;
        if !item.is_own() || !poll.editable || poll.ended {
            return Err(
                "Only your own polls without responses can be edited before they end.".into(),
            );
        }
        if crate::polls::Creation::from(&poll) != *original {
            return Err(
                "This poll changed elsewhere. Close and reopen the editor to review it.".into(),
            );
        }
        Ok(())
    }

    fn check_active_room(&self) -> Result<(), String> {
        if self.0.room().is_tombstoned() {
            return Err("This room has been replaced. Continue in the replacement room.".into());
        }
        Ok(())
    }

    /// Keep the runtime-owned timeline alive for the duration of the media request.
    pub async fn download_attachment(
        self,
        attachment: crate::download::Attachment,
    ) -> Result<Vec<u8>, String> {
        attachment.fetch(&self.0.room().client()).await
    }

    pub fn people_directory(&self) -> crate::people::Directory {
        crate::people::Directory::from_runtime(
            self.0.room().client().clone(),
            self.0.runtime.clone(),
        )
    }

    /// Explicit writes finish against the captured room, even after navigation.
    pub async fn invite_member(self, input: String) -> Result<(), String> {
        crate::room_management::invite(self.0.room(), &input).await
    }

    /// Read current server state so successive local pin changes preserve one another
    /// while the sync stream is still catching up. Callers serialize writes per room.
    pub async fn set_message_pinned(self, event: String, pinned: bool) -> Result<(), String> {
        let update = async {
            use matrix_sdk::ruma::events::{
                StateEventType, room::pinned_events::RoomPinnedEventsEventContent,
            };
            let event: matrix_sdk::ruma::OwnedEventId = event
                .parse()
                .map_err(|error: matrix_sdk::ruma::IdParseError| error.to_string())?;
            let room = self.0.room();
            let mut pins = room
                .load_pinned_events()
                .await
                .map_err(|error| error.to_string())?
                .unwrap_or_default();
            let levels = room
                .power_levels()
                .await
                .map_err(|error| error.to_string())?;
            if room.state() != matrix_sdk::RoomState::Joined
                || !levels.user_can_send_state(room.own_user_id(), StateEventType::RoomPinnedEvents)
            {
                return Err(
                    "You no longer have permission to change pinned messages in this room.".into(),
                );
            }
            let changed = if pinned {
                if pins.contains(&event) {
                    false
                } else {
                    pins.push(event);
                    true
                }
            } else {
                let previous = pins.len();
                pins.retain(|id| id != &event);
                pins.len() != previous
            };
            if changed {
                room.send_state_event(RoomPinnedEventsEventContent::new(pins))
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(30), update)
            .await
            .map_err(|_| {
                "Updating pinned messages timed out. Check pinned messages before retrying."
                    .to_owned()
            })?
    }

    /// Use the captured room, rechecking current state permissions before sending.
    pub async fn set_topic(self, topic: String) -> Result<(), String> {
        let update = async {
            let room = self.0.room();
            let levels = room
                .power_levels()
                .await
                .map_err(|error| error.to_string())?;
            if room.state() != matrix_sdk::RoomState::Joined
                || !levels.user_can_send_state(
                    room.own_user_id(),
                    matrix_sdk::ruma::events::StateEventType::RoomTopic,
                )
            {
                return Err("You no longer have permission to edit this room topic.".into());
            }
            room.set_room_topic(&topic)
                .await
                .map_err(|error| error.to_string())?;
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(30), update)
            .await
            .map_err(|_| {
                "Saving topic timed out. Check the room topic before retrying.".to_owned()
            })?
    }

    pub async fn report_message(self, event: String, reason: String) -> Result<(), String> {
        crate::message_reporting::report(self.0.room(), event, reason).await
    }

    /// Set the state shown by a chip, so repeated/stale clicks cannot invert it.
    pub async fn set_reaction(
        self,
        event_id: String,
        key: String,
        selected: bool,
    ) -> Result<(), String> {
        if selected {
            return self.add_reaction(event_id, key).await;
        }
        use matrix_sdk::ruma::events::{
            AnySyncMessageLikeEvent, AnySyncTimelineEvent, relation::RelationType,
        };
        let event_id: matrix_sdk::ruma::OwnedEventId = event_id
            .parse()
            .map_err(|error: matrix_sdk::ruma::IdParseError| error.to_string())?;
        let remove = async {
            {
                let items = self.0.items().await;
                let event = items
                    .iter()
                    .filter_map(|item| item.as_event())
                    .find(|event| event.event_id() == Some(event_id.as_ref()))
                    .ok_or("Message is no longer available")?;
                if !can_react(event.content()) {
                    return Err("This message cannot receive reactions".to_owned());
                }
                if !event
                    .reactions()
                    .get(&key)
                    .is_some_and(|senders| senders.contains_key(self.0.room().own_user_id()))
                {
                    return Ok(());
                }
            }
            let room = self.0.room();
            let (cache, _lifetime) = room
                .client()
                .event_cache()
                .ok_or("Event cache is unavailable")?
                .room(room.room_id())
                .await
                .map_err(|error| error.to_string())?;
            let related = cache
                .find_event_relations(&event_id, Some(vec![RelationType::Annotation]))
                .await
                .map_err(|error| error.to_string())?;
            let mut ids = std::collections::HashSet::new();
            for event in related {
                let Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::Reaction(event))) =
                    event.raw().deserialize()
                else {
                    continue;
                };
                let Some(event) = event.as_original() else {
                    continue;
                };
                if event.sender == self.0.room().own_user_id()
                    && event.content.relates_to.event_id == event_id
                    && event.content.relates_to.key == key
                {
                    ids.insert(event.event_id.clone());
                }
            }
            if ids.is_empty() {
                return Err(
                    "Your reaction is not available yet. Wait for sync and try again.".into(),
                );
            }
            // A sender can have duplicate annotations. Remove all our matching
            // events, keeping every other sender's reaction intact.
            for id in ids {
                self.0
                    .room()
                    .redact(&id, None, None)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(30), remove)
            .await
            .map_err(|_| "Removing reaction timed out".to_owned())?
    }

    /// Add-only: picking an existing own reaction must never toggle it off.
    /// Keep the originating timeline alive until this asynchronous request ends.
    pub async fn add_reaction(self, event_id: String, key: String) -> Result<(), String> {
        use matrix_sdk::ruma::events::{reaction::ReactionEventContent, relation::Annotation};
        let event_id: matrix_sdk::ruma::OwnedEventId = event_id
            .parse()
            .map_err(|error: matrix_sdk::ruma::IdParseError| error.to_string())?;
        if key.trim().is_empty() {
            return Err("Reaction is empty".into());
        }
        {
            let items = self.0.items().await;
            let event = items
                .iter()
                .filter_map(|item| item.as_event())
                .find(|event| event.event_id() == Some(event_id.as_ref()))
                .ok_or("Message is no longer available")?;
            if !can_react(event.content()) {
                return Err("This message cannot receive reactions".into());
            }
            if event
                .reactions()
                .get(&key)
                .is_some_and(|senders| senders.contains_key(self.0.room().own_user_id()))
            {
                return Ok(());
            }
        }
        // Await the request so delivery errors can be shown and retried by the
        // picker. The SDK sync stream supplies the resulting reaction badge.
        tokio::time::timeout(
            Duration::from_secs(30),
            self.0
                .room()
                .send(ReactionEventContent::from(Annotation::new(event_id, key))),
        )
        .await
        .map_err(|_| "Sending reaction timed out".to_owned())?
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    /// Read locally on a blocking worker, then let the SDK own upload, encryption,
    /// local echoes and retries. The captured timeline supplies the thread relation.
    pub async fn send_attachment(
        self,
        attachment: crate::attachment::Attachment,
        caption: String,
    ) -> Result<(), String> {
        self.send_attachment_reply(attachment, caption, None).await
    }

    pub async fn send_attachment_reply(
        self,
        attachment: crate::attachment::Attachment,
        caption: String,
        reply: Option<String>,
    ) -> Result<(), String> {
        use matrix_sdk::ruma::events::room::message::TextMessageEventContent;
        use matrix_sdk_ui::timeline::{AttachmentConfig, AttachmentSource};
        let reply = parse_reply(reply)?;
        self.check_active_room()?;
        let prepared = attachment.read().await?;
        self.check_active_room()?;
        if let Some(event) = reply {
            // Explicit room replies must not inherit the target's thread when
            // it was reached through a focused room timeline or search.
            let config = matrix_sdk::attachment::AttachmentConfig {
                reply: Some(self.explicit_reply(event)),
                info: Some(prepared.info),
                thumbnail: prepared.thumbnail,
                caption: (!caption.trim().is_empty())
                    .then(|| TextMessageEventContent::plain(caption)),
                ..Default::default()
            };
            return self
                .0
                .room()
                .send_queue()
                .send_attachment(prepared.filename, prepared.mime, prepared.bytes, config)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string());
        }
        let config = AttachmentConfig {
            info: Some(prepared.info),
            thumbnail: prepared.thumbnail,
            caption: (!caption.trim().is_empty()).then(|| TextMessageEventContent::plain(caption)),
            ..Default::default()
        };
        self.0
            .send_attachment(
                AttachmentSource::Data {
                    bytes: prepared.bytes,
                    filename: prepared.filename,
                },
                prepared.mime,
                config,
            )
            .use_send_queue()
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn send(self, body: String) -> Result<(), String> {
        self.send_as(body, crate::composition::Format::Markdown)
            .await
    }

    pub async fn send_as(
        self,
        body: String,
        format: crate::composition::Format,
    ) -> Result<(), String> {
        self.send_with_emoji(body, format, Vec::new()).await
    }

    pub async fn send_with_emoji(
        self,
        body: String,
        format: crate::composition::Format,
        emoji: Vec<crate::custom_emoji::Selection>,
    ) -> Result<(), String> {
        self.send_with_mentions(body, format, emoji, Vec::new())
            .await
    }

    pub async fn send_with_mentions(
        self,
        body: String,
        format: crate::composition::Format,
        emoji: Vec<crate::custom_emoji::Selection>,
        mentions: Vec<matrix_sdk::ruma::OwnedUserId>,
    ) -> Result<(), String> {
        self.send_with_bindings(
            body,
            format,
            crate::composition::Bindings {
                emoji,
                mentions,
                ..Default::default()
            },
        )
        .await
    }
    async fn check_room_notification_permission(&self) -> Result<(), String> {
        let room = self.0.room();
        let levels = room
            .power_levels()
            .await
            .map_err(|_| "Could not check permission to notify this room.".to_owned())?;
        if !levels.user_can_trigger_room_notification(room.own_user_id()) {
            return Err("You do not have permission to notify everyone in this room.".into());
        }
        Ok(())
    }
    pub async fn send_with_bindings(
        self,
        body: String,
        format: crate::composition::Format,
        bindings: crate::composition::Bindings,
    ) -> Result<(), String> {
        self.send_reply_with_bindings(body, format, bindings, None)
            .await
    }
    fn explicit_reply(
        &self,
        event_id: matrix_sdk::ruma::OwnedEventId,
    ) -> matrix_sdk::room::reply::Reply {
        use matrix_sdk::room::reply::{EnforceThread, Reply};
        use matrix_sdk::ruma::events::room::message::{AddMentions, ReplyWithinThread};
        Reply {
            event_id,
            enforce_thread: if self.0.is_threaded() {
                EnforceThread::Threaded(ReplyWithinThread::Yes)
            } else {
                EnforceThread::Unthreaded
            },
            add_mentions: AddMentions::Yes,
        }
    }
    pub async fn send_reply_with_bindings(
        self,
        body: String,
        format: crate::composition::Format,
        bindings: crate::composition::Bindings,
        reply: Option<String>,
    ) -> Result<(), String> {
        self.check_active_room()?;
        if let Some(poll) = crate::polls::compose(&body)? {
            if reply.is_some() {
                return Err("Create polls without an explicit reply target.".into());
            }
            return self.queue_poll(poll).await;
        }
        let reply = parse_reply(reply)?;
        let prepared = crate::composition::prepare_with_bindings(body, format, bindings).await?;
        if prepared.room_mention {
            self.check_room_notification_permission().await?;
        }
        let content = prepared.message_content();
        let content = if let Some(event) = reply {
            self.0
                .room()
                .make_reply_event(content.into(), self.explicit_reply(event))
                .await
                .map_err(|error| error.to_string())?
        } else {
            content
        };
        self.check_active_room()?;
        Box::pin(self.0.send(content.into()))
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

fn parse_reply(reply: Option<String>) -> Result<Option<matrix_sdk::ruma::OwnedEventId>, String> {
    reply
        .map(|event| {
            event
                .parse()
                .map_err(|_| "Invalid reply target.".to_owned())
        })
        .transpose()
}

fn can_react(content: &TimelineItemContent) -> bool {
    matches!(content, TimelineItemContent::MsgLike(content) if !matches!(content.kind,
        matrix_sdk_ui::timeline::MsgLikeKind::Redacted | matrix_sdk_ui::timeline::MsgLikeKind::UnableToDecrypt(_)))
}

#[derive(Clone, Debug)]
pub struct RetrySend {
    pub transaction: String,
    state: Arc<RuntimeOwned<RetryState>>,
}
#[derive(Debug)]
struct RetryState {
    handle: matrix_sdk::send_queue::SendHandle,
    queue: matrix_sdk::send_queue::RoomSendQueue,
}
impl RetrySend {
    pub async fn retry(self) -> Result<(), String> {
        self.state
            .handle
            .unwedge()
            .await
            .map_err(|e| e.to_string())?;
        self.state.queue.set_enabled(true);
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub enum History {
    Loading,
    Ready,
    End,
    Failed(String),
}

const HISTORY_PAGE_SIZE: u16 = 50;
const INITIAL_THREAD_PAGES: usize = 10;
const INITIAL_THREAD_EVENTS: usize = 500;

#[derive(Clone, Debug)]
pub struct Pane {
    pub generation: u64,
    /// Read position captured on opening this view; retained as receipts advance.
    pub read_boundary: Option<String>,
    pub rows: Arc<Vec<MessageRow>>,
    pub error: Option<String>,
    /// A failed jump on this live timeline, scoped to the requested event.
    pub focus_error: Option<(String, String)>,
    pub history: History,
    pub history_revision: u64,
    pub load_older: Option<mpsc::Sender<u64>>,
    pub composer: Option<Composer>,
}

impl Pane {
    pub fn focus_error_for(&self, event: &str) -> Option<&str> {
        self.focus_error
            .as_ref()
            .filter(|(failed, _)| failed == event)
            .map(|(_, reason)| reason.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Authentication {
    Checking,
    SignIn { error: Option<String> },
    Waiting { url: Option<String> },
    Registration(crate::session::RegistrationChallenge),
    Failed(String),
}

#[derive(Clone, Debug)]
pub enum LoginRequest {
    /// Cancel the active sign-in; idle cancellations are ignored.
    Cancel,
    SignIn {
        homeserver: String,
        method: crate::session::LoginMethod,
    },
}

#[derive(Debug)]
struct SignInTimedOut;
impl std::fmt::Display for SignInTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sign-in timed out")
    }
}
impl std::error::Error for SignInTimedOut {}

/// Keep an admitted attempt alive while cancelling. This allows native credential
/// writes and a successful authentication's persistence to complete safely.
async fn await_sign_in(
    attempt: impl std::future::Future<Output = anyhow::Result<()>>,
    cancel: &tokio_util::sync::CancellationToken,
    login: &mut mpsc::Receiver<LoginRequest>,
    selection: &mut watch::Receiver<Selection>,
    timeout: Duration,
) -> anyhow::Result<()> {
    tokio::pin!(attempt);
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut timed_out = false;
    loop {
        tokio::select! {
            biased;
            result = &mut attempt => return if timed_out && result.as_ref().is_err_and(|error| error.is::<crate::session::SignInCancelled>()) { Err(SignInTimedOut.into()) } else { result },
            request = login.recv() => match request {
                Some(LoginRequest::Cancel) => cancel.cancel(),
                Some(LoginRequest::SignIn { .. }) => {}, // Old form snapshots never queue another device.
                None => { cancel.cancel(); return Err(crate::session::SignInCancelled.into()); },
            },
            _ = &mut deadline, if !timed_out => { timed_out = true; cancel.cancel(); },
            _ = selection.wait_for(|s| s.shutdown) => { cancel.cancel(); return Err(crate::session::SignInCancelled.into()); },
        }
    }
}

#[derive(Debug)]
struct SignInRequired;
impl std::fmt::Display for SignInRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "The server rejected this session. Sign-in is required; saved credentials retained.",
        )
    }
}
impl std::error::Error for SignInRequired {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SignOut {
    #[default]
    Idle,
    Running,
    Failed {
        error: String,
        revoked: bool,
    },
    Complete,
}

#[derive(Clone, Debug)]
pub struct Model {
    pub sign_out: SignOut,
    pub saved_drafts: Option<Result<crate::drafts::Loaded, String>>,
    pub sign_out_request: u64,
    pub custom_emoji: Arc<crate::custom_emoji::Snapshot>,
    pub emoji_management: Option<crate::custom_emoji::management::Service>,
    pub search: Option<crate::search::Service>,
    pub bookmarks_service: Option<crate::bookmarks::Service>,
    pub bookmarks: crate::bookmarks::Snapshot,
    pub people_directory: Option<crate::people::Directory>,
    pub typing: Option<Typing>,
    pub authentication: Option<Authentication>,
    pub account_id: Option<String>,
    pub verification: crate::verification::Snapshot,
    pub recovery: crate::recovery::Snapshot,
    pub diagnostics: Arc<crate::diagnostics::Diagnostics>,
    pub status: String,
    pub rooms: Arc<Vec<RoomEntry>>,
    pub invitations: Arc<Vec<crate::room_membership::Invitation>>,
    pub invitations_ready: bool,
    pub spaces: Arc<Vec<SpaceEntry>>,
    pub all_rooms_in_home: bool,
    pub sections: Arc<Vec<crate::navigation::SectionEntry>>,
    pub navigation_error: Option<String>,
    pub saved_navigation: Option<crate::navigation_preferences::Preferences>,
    pub preferences_error: Option<String>,
    pub account_name: String,
    pub account_avatar_url: Option<matrix_sdk::ruma::OwnedMxcUri>,
    pub avatars: Arc<crate::media::Images>,
    pub presence: Arc<PresenceUsers>,
    pub presence_loading: bool,
    pub images: crate::media::Snapshot<crate::image_media::Key>,
    pub media_error: Option<String>,
    pub notification_history: Arc<Vec<crate::notifications::Entry>>,
    pub notification_error: Option<String>,
    pub notification_activation: Option<Arc<crate::notifications::Activation>>,
    pub receipt_errors: [Option<(u64, String)>; 2],
    pub room: Option<Pane>,
    pub thread: Option<Pane>,
    pub pinned: Option<Pinned>,
    pub members: Option<Members>,
}
impl Default for Model {
    fn default() -> Self {
        Self {
            sign_out: SignOut::Idle,
            saved_drafts: None,
            sign_out_request: 0,
            custom_emoji: Arc::default(),
            emoji_management: None,
            search: None,
            bookmarks_service: None,
            bookmarks: Default::default(),
            people_directory: None,
            typing: None,
            authentication: Some(Authentication::Checking),
            account_id: None,
            verification: Default::default(),
            recovery: Default::default(),
            diagnostics: Arc::default(),
            status: "Restoring saved session…".into(),
            rooms: Arc::default(),
            invitations: Arc::default(),
            invitations_ready: false,
            spaces: Arc::default(),
            all_rooms_in_home: false,
            sections: crate::navigation::sections_from_settings(&serde_json::Value::Null).into(),
            navigation_error: None,
            saved_navigation: None,
            preferences_error: None,
            account_name: "Me".into(),
            account_avatar_url: None,
            avatars: Arc::default(),
            presence: Arc::default(),
            presence_loading: false,
            images: Default::default(),
            media_error: None,
            notification_history: Arc::default(),
            notification_error: None,
            notification_activation: None,
            receipt_errors: Default::default(),
            room: None,
            thread: None,
            pinned: None,
            members: None,
        }
    }
}

pub(crate) type ViewFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
pub(crate) fn inactive() -> ViewFuture {
    Box::pin(pending())
}

/// UI state is replaceable, so a watch channel retains only the latest snapshot.
/// SDK diffs are consumed in order by the SDK; we never coalesce raw diffs.
pub async fn run(
    profile: String,
    mut selection: watch::Receiver<Selection>,
    state: watch::Sender<Model>,
    mut login: mpsc::Receiver<LoginRequest>,
) -> anyhow::Result<()> {
    let opened = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(90), crate::session::DesktopSession::open(&profile)) => result.context("session restoration timed out").and_then(|r| r),
        _ = selection.wait_for(|s| s.shutdown) => return Ok(()),
    };
    let mut desktop = match opened {
        Ok(desktop) => desktop,
        Err(error) => {
            state.send_modify(|s| {
                s.authentication = Some(Authentication::Failed(format!("{error:#}")))
            });
            return Err(error);
        }
    };
    loop {
        if desktop.client.is_none() {
            if !matches!(
                state.borrow().authentication,
                Some(Authentication::SignIn { .. })
            ) {
                state.send_modify(|s| {
                    s.authentication = Some(Authentication::SignIn { error: None })
                });
            }
            loop {
                let (homeserver, method) = tokio::select! {
                    request = login.recv() => match request {
                        Some(LoginRequest::SignIn { homeserver, method }) => (homeserver, method),
                        Some(LoginRequest::Cancel) => continue,
                        None => return Ok(()),
                    },
                    _ = selection.wait_for(|s| s.shutdown) => return Ok(()),
                };
                let registering = matches!(method, crate::session::LoginMethod::Register { .. });
                state.send_modify(|s| {
                    s.authentication = Some(Authentication::Waiting { url: None })
                });
                let cancel = tokio_util::sync::CancellationToken::new();
                let sign_in = desktop.sign_in_cancellable(
                    &homeserver,
                    method,
                    |progress| {
                        state.send_modify(|s| {
                            s.authentication = Some(match progress {
                                crate::session::LoginProgress::Browser(url) => {
                                    Authentication::Waiting { url: Some(url) }
                                }
                                crate::session::LoginProgress::Registration(challenge) => {
                                    Authentication::Registration(challenge)
                                }
                            })
                        });
                    },
                    &cancel,
                );
                let result = await_sign_in(
                    sign_in,
                    &cancel,
                    &mut login,
                    &mut selection,
                    Duration::from_secs(if registering { 900 } else { 180 }),
                )
                .await;
                // Discard duplicate submissions from an older UI snapshot.
                while login.try_recv().is_ok() {}
                match result {
                    Ok(()) => break,
                    Err(error) => state.send_modify(|s| s.authentication = Some(Authentication::SignIn {
                        error: if error.is::<crate::session::RegistrationCancelled>() || error.is::<crate::session::SignInCancelled>() { None }
                        else if let Some(failure) = error.downcast_ref::<crate::session::RegistrationFailure>() { Some(failure.to_string()) }
                        else if registering && error.is::<SignInTimedOut>() { Some("Registration expired after fifteen minutes. If your account was created, return to sign in instead of registering again.".into()) }
                        else if registering { Some("Registration could not finish. Check your homeserver and system keyring. If your account was created, return to sign in. Remove any abandoned Interconnect device in another client.".into()) }
                        else { Some("Sign-in could not finish. Check your credentials, homeserver, and system keyring, then try again. For browser sign-in, check the callback connection. If you approved a device, remove the abandoned Interconnect device in another client.".into()) },
                    })),
                }
            }
        }
        let drafts = desktop.drafts().await;
        let client = desktop.client.as_ref().expect("authenticated");
        state.send_modify(|s| {
            s.saved_drafts = Some(drafts.clone());
            s.authentication = None;
            s.emoji_management = Some(crate::custom_emoji::management::Service::new(
                client.clone(),
            ));
            s.search = Some(crate::search::Service::new(client.clone()));
            s.people_directory = Some(crate::people::Directory::new(client.clone()));
            s.bookmarks_service = Some(crate::bookmarks::Service::new(client.clone()));
            s.account_id = client.user_id().map(ToString::to_string);
            s.status = "Loading conversations…".into();
        });
        let result = run_authenticated(&profile, client, selection.clone(), state.clone()).await;
        if selection.borrow().sign_out != 0 && !selection.borrow().shutdown {
            loop {
                let request = selection.borrow().sign_out;
                state.send_modify(|s| {
                    s.sign_out = SignOut::Running;
                    s.sign_out_request = request;
                });
                // Keep the session owner alive throughout revocation and local cleanup.
                match desktop.sign_out().await {
                    Ok(()) => {
                        state.send_replace(Model {
                            sign_out: SignOut::Complete,
                            authentication: Some(Authentication::SignIn { error: None }),
                            ..Model::default()
                        });
                        // Wait until the UI has destroyed all account-scoped state.
                        if selection
                            .wait_for(|s| s.sign_out == 0 || s.shutdown)
                            .await
                            .is_err()
                            || selection.borrow().shutdown
                        {
                            return Ok(());
                        }
                        state.send_modify(|s| s.sign_out = SignOut::Idle);
                        break;
                    }
                    Err(error) => state.send_modify(|s| {
                        s.sign_out = SignOut::Failed {
                            error: format!("{error:#}"),
                            revoked: desktop.client.is_none(),
                        }
                    }),
                }
                if selection
                    .wait_for(|s| s.shutdown || s.sign_out != request)
                    .await
                    .is_err()
                    || selection.borrow().shutdown
                {
                    return Ok(());
                }
                if selection.borrow().sign_out == 0 && desktop.client.is_some() {
                    state.send_modify(|s| s.sign_out = SignOut::Idle);
                    break;
                }
            }
            continue;
        }
        if result.as_ref().is_err_and(|e| e.is::<SignInRequired>()) && !selection.borrow().shutdown
        {
            desktop.client = None;
            state.send_replace(Model { authentication: Some(Authentication::SignIn {
                error: Some("Your session has expired. Sign in to continue. This creates a new device; previous encrypted stores are retained.".into()),
            }), ..Model::default() });
            // Wait for an explicit sign-in; do not replace a device automatically.
            continue;
        }
        return result;
    }
}

async fn run_authenticated(
    profile: &str,
    client: &Client,
    mut selection: watch::Receiver<Selection>,
    state: watch::Sender<Model>,
) -> anyhow::Result<()> {
    let directory = std::path::PathBuf::from(&profile);
    let load_directory = directory.clone();
    let loaded = tokio::task::spawn_blocking(move || {
        crate::navigation_preferences::Preferences::load(&load_directory)
    })
    .await;
    let preferences = match loaded {
        Ok(Ok(preferences)) => preferences,
        _ => {
            state.send_modify(|s| {
                s.preferences_error =
                    Some("Could not restore navigation. Using the default view.".into())
            });
            Default::default()
        }
    };
    state.send_modify(|s| s.saved_navigation = Some(preferences.clone()));
    let sync = build_sync(client.clone()).await?;
    let stop_preferences = tokio_util::sync::CancellationToken::new();
    let persistence = crate::navigation_preferences::persist(
        directory,
        selection.clone(),
        state.clone(),
        preferences,
        stop_preferences.clone(),
    );
    // Register before starting sync. Delivery runs independently of UI snapshots
    // and never holds up SDK sync processing on a desktop service.
    let notifications =
        crate::notifications::Service::install(client, selection.clone(), state.clone()).await;
    let stop_verification = tokio_util::sync::CancellationToken::new();
    let verification_service = crate::verification::Service::new(client.clone());
    let verification = async {
        tokio::join!(
            verification_service.run(state.clone(), stop_verification.clone()),
            crate::recovery::run(client.clone(), state.clone(), stop_verification.clone()),
        );
    };
    tokio::pin!(verification);
    let connection = async {
        tokio::select! {
            result = connected(client, &sync, &mut selection, &state) => result,
            _ = notifications.run() => anyhow::bail!("Notification worker ended"),
        }
    };
    let mut verification_finished = false;
    let outcome = {
        tokio::pin!(persistence, connection);
        let mut writer_finished = false;
        let result = tokio::select! {
            result = &mut connection => result,
            _ = &mut verification => { verification_finished = true; Err(anyhow::anyhow!("Verification worker ended")) },
            _ = &mut persistence => {
                writer_finished = true;
                tokio::select! {
                    result = &mut connection => result,
                    _ = &mut verification => { verification_finished = true; Err(anyhow::anyhow!("Verification worker ended")) },
                }
            },
        };
        stop_preferences.cancel();
        if !writer_finished {
            persistence.await;
        }
        result
    };
    stop_verification.cancel();
    if !verification_finished {
        verification.await;
    }
    state.send_modify(|s| s.status = "Stopping synchronization…".into());
    let stopped = crate::sso::stop_with_deadline(sync.stop(), Duration::from_secs(15)).await;
    // Keep the profile guard alive until SDK stop has completed or failed.
    drop(sync);
    outcome.and(stopped)
}

async fn build_sync(client: Client) -> anyhow::Result<SyncService> {
    Ok(SyncService::builder(client)
        .with_offline_mode()
        // The SDK default of one event can hide a mention behind a later
        // message in an unselected room. Retain a bounded live burst for alerts.
        .with_room_list_timeline_limit(20)
        .build()
        .await?)
}

fn sync_rejected_session(error: &sync_service::Error) -> bool {
    match error {
        sync_service::Error::RoomList(room_list_service::Error::SlidingSync(error))
        | sync_service::Error::EncryptionSync(encryption_sync_service::Error::SlidingSync(error)) =>
        {
            matches!(
                error.client_api_error_kind(),
                Some(ErrorKind::UnknownToken(_))
            )
        }
        _ => false,
    }
}

fn connection_status(sync: &State, rooms: &RoomState) -> &'static str {
    match sync {
        State::Offline => {
            "Offline — reconnecting automatically. You can still compose and queue messages."
        }
        State::Running => match rooms {
            RoomState::SettingUp | RoomState::Running | RoomState::Recovering => "Connected",
            RoomState::Error { .. } | RoomState::Terminated { .. } => {
                "Offline — reconnecting automatically. You can still compose and queue messages."
            }
            RoomState::Init => "Connecting… Messages and drafts are retained.",
        },
        State::Idle => "Connecting… Messages and drafts are retained.",
        State::Error(_) | State::Terminated => "Synchronization interrupted. Session retained.",
    }
}

/// Decide whether this pane needs a new worker and clear its obsolete snapshot.
fn reset_timeline(
    previous: &Selection,
    next: &Selection,
    thread: bool,
    state: &watch::Sender<Model>,
) -> bool {
    let index = usize::from(thread);
    let conversation_changed =
        previous.room != next.room || (thread && previous.thread != next.thread);
    if !conversation_changed && previous.event_focus[index] == next.event_focus[index] {
        return false;
    }

    let mut rebuild = true;
    state.send_if_modified(|model| {
        let slot = if thread {
            &mut model.thread
        } else {
            &mut model.room
        };
        // After the initial search finishes, this is already the ordinary live
        // timeline. Dropping its focus only dismisses the notice. A pending
        // search must still be cancelled, and a stopped worker must be retried.
        if !conversation_changed
            && next.event_focus[index].is_none()
            && let Some((generation, event)) = &previous.event_focus[index]
            && let Some(pane) = slot.as_mut().filter(|pane| pane.generation == *generation)
            && pane.error.is_none()
            && (pane.focus_error_for(event).is_some() || !matches!(pane.history, History::Loading))
        {
            rebuild = false;
            return pane.focus_error.take().is_some();
        }
        slot.take().is_some()
    });
    rebuild
}

async fn connected(
    client: &Client,
    sync: &SyncService,
    selection: &mut watch::Receiver<Selection>,
    state: &watch::Sender<Model>,
) -> anyhow::Result<()> {
    let (avatar_requests, requests) = watch::channel(crate::media::Demand::default());
    let (images, mut avatar_updates) = watch::channel(crate::media::Snapshot::default());
    let slots = Arc::new(tokio::sync::Semaphore::new(4));
    let media = crate::media::run_requests(client.clone(), requests, images, slots.clone());
    let (image_requests, requests) = watch::channel(crate::media::Demand::default());
    let (images, mut image_updates) = watch::channel(crate::media::Snapshot::default());
    let attachments = crate::media::run_requests(client.clone(), requests, images, slots);
    tokio::pin!(media, attachments);
    let mut media_finished = false;
    let mut images_finished = false;
    let mut retry_epoch = 0;
    let profile = account_profile_updates(client, state);
    tokio::pin!(profile);
    let emoji = crate::custom_emoji::run(client.clone(), selection.clone(), state.clone());
    tokio::pin!(emoji);
    let presence = presence::run(client, selection.clone(), state);
    tokio::pin!(presence);
    let navigation = navigation_updates(client, state, sync);
    tokio::pin!(navigation);
    let bookmarks_service = state.borrow().bookmarks_service.clone();
    let storage = bookmarks_service
        .as_ref()
        .map(crate::bookmarks::Service::storage_demand);
    let (displayed_rooms, displayed) = watch::channel(Default::default());
    let subscriptions = subscriptions::run(sync.room_list_service(), displayed, storage);
    tokio::pin!(subscriptions);
    let bookmarks = async {
        if let Some(service) = bookmarks_service {
            service.run(state.clone()).await;
        } else {
            pending::<()>().await;
        }
    };
    tokio::pin!(bookmarks);
    let mut sync_states = sync.state();
    let mut room_states = sync.room_list_service().state();
    // A finite session-owned read pass; dropping this future cancels it before
    // sign-out or shutdown proceeds. It never owns a presentation timeline.
    let keys = key_prefetch::run(client, sync, state.subscribe());
    tokio::pin!(keys);
    let mut keys_finished = false;
    let mut session_changes = client.subscribe_to_session_changes();
    let queue_recovery = queued_sends::recover(client);
    tokio::pin!(queue_recovery);
    let starting = {
        let selection = selection.borrow();
        !selection.shutdown && selection.sign_out == 0
    };
    if starting {
        client
            .send_queue()
            .respawn_tasks_for_rooms_with_unsent_requests()
            .await;
        sync.start().await;
    }
    let mut active = Selection::default();
    let mut room_view = inactive();
    let mut typing_view = inactive();
    let typing_stop = tokio_util::sync::CancellationToken::new();
    let outgoing = typing::outgoing(client.clone(), selection.clone(), typing_stop.clone());
    tokio::pin!(outgoing);
    let mut outgoing_finished = false;
    let mut pinned_view = inactive();
    let mut members_view = inactive();
    let mut thread_view = inactive();
    let result = async {
        loop {
            let next = selection.borrow_and_update().clone();
            if next.shutdown || next.sign_out != 0 { break; }
            let demand = crate::media::Demand { uris: next.avatars.clone(), retry_epoch };
            avatar_requests.send_if_modified(|old| {
                if *old == demand { false } else { *old = demand; true }
            });
            let demand = crate::media::Demand { uris: next.images.clone(), retry_epoch: retry_epoch.wrapping_add(next.image_retry) };
            image_requests.send_if_modified(|old| {
                if *old == demand { false } else { *old = demand; true }
            });
            let status = connection_status(&sync_states.get(), &room_states.get());
            state.send_if_modified(|s| {
                if s.status == status { false } else {
                    tracing::info!(target: "interconnect::connection", status, "Connection status changed");
                    s.status = status.into(); true
                }
            });
            let room_changed = active.room != next.room;
            if room_changed {
                typing_view = inactive();
                pinned_view = inactive();
                state.send_modify(|s| { s.pinned = None; s.typing = None; });
            }
            if active.room != next.room || active.bookmark_rooms != next.bookmark_rooms {
                displayed_rooms.send_replace(subscriptions::displayed_rooms(client, &next)?);
            }
            if room_changed && let Some((generation, id)) = &next.room {
                let typing_client = client.clone();
                let typing_id = id.clone();
                let typing_generation = *generation;
                let typing_state = state.clone();
                typing_view = Box::pin(async move {
                    let Ok(id) = typing_id.parse::<matrix_sdk::ruma::OwnedRoomId>() else { return; };
                    if wait_for_room(&typing_client, &id).await.is_ok() {
                        typing::incoming(typing_client, typing_id, typing_generation, typing_state).await;
                    }
                });
                pinned_view = Box::pin(pinned::view(client.clone(), id.clone(), *generation, state.clone()));
            }
            if reset_timeline(&active, &next, false, state) {
                room_view = inactive();
                if let Some((generation, id)) = &next.room {
                    room_view = Box::pin(view(client.clone(), id.clone(), None, *generation, state.clone(), selection.clone()));
                }
            }
            if reset_timeline(&active, &next, true, state) {
                thread_view = inactive();
                if let (Some((_, room)), Some((generation, root))) = (&next.room, &next.thread) {
                    thread_view = Box::pin(view(client.clone(), room.clone(), Some(root.clone()), *generation, state.clone(), selection.clone()));
                }
            }
            if active.members != next.members || active.room != next.room {
                members_view = inactive();
                state.send_modify(|s| s.members = None);
                if let (Some((_, room)), Some(generation)) = (&next.room, next.members) {
                    members_view = Box::pin(members::view(client.clone(), room.clone(), generation, state.clone()));
                }
            }
            active = next;
            tokio::select! {
                result = &mut media, if !media_finished => {
                    media_finished = true;
                    if result.is_err() {
                        state.send_modify(|s| s.media_error = Some("Could not initialize the avatar cache.".into()));
                    }
                }
                result = &mut attachments, if !images_finished => {
                    images_finished = true;
                    if result.is_err() {
                        state.send_modify(|s| s.media_error = Some("Could not initialize the image cache.".into()));
                    }
                }
                changed = image_updates.changed(), if !images_finished => {
                    if changed.is_ok() {
                        let images = image_updates.borrow_and_update().clone();
                        state.send_modify(|s| s.images = images);
                    }
                }
                changed = avatar_updates.changed(), if !media_finished => {
                    if changed.is_ok() {
                        let images = avatar_updates.borrow_and_update().clone();
                        state.send_modify(|s| s.avatars = images.ready);
                    }
                }
                changed = selection.changed() => { if changed.is_err() { break; } }
                _ = &mut queue_recovery => anyhow::bail!("Send queue error stream ended"),
                _ = &mut keys, if !keys_finished => keys_finished = true,
                _ = &mut profile => {},
                _ = &mut emoji => anyhow::bail!("Emoji update stream ended"),
                _ = &mut presence => anyhow::bail!("Presence update stream ended"),
                _ = &mut navigation => anyhow::bail!("Navigation update stream ended"),
                _ = &mut subscriptions => anyhow::bail!("Room subscription worker ended"),
                _ = &mut bookmarks => anyhow::bail!("Bookmarks update stream ended"),
                _ = &mut typing_view => typing_view = inactive(),
                _ = &mut outgoing, if !outgoing_finished => outgoing_finished = true,
                _ = &mut room_view => room_view = inactive(),
                _ = &mut pinned_view => pinned_view = inactive(),
                _ = &mut members_view => members_view = inactive(),
                _ = &mut thread_view => thread_view = inactive(),
                event = room_states.next() => {
                    if event.is_none() { anyhow::bail!("room-list stream ended"); }

                }
                event = session_changes.recv() => match event {
                    Ok(matrix_sdk::SessionChange::UnknownToken(_)) => return Err(SignInRequired.into()),
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {},
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => anyhow::bail!("Session notification stream ended"),
                },
                event = sync_states.next() => match event {
                    // This state can be handled before the session change notification.
                    Some(State::Error(error)) if sync_rejected_session(&error) => return Err(SignInRequired.into()),
                    Some(State::Error(error)) => anyhow::bail!("Synchronization service stopped: {error}. Session retained."),
                    None | Some(State::Terminated) => anyhow::bail!("Synchronization ended. Session retained."),
                    Some(State::Running) => retry_epoch += 1,
                    _ => {},
                }
            }
        }
        Ok(())
    }.await;
    typing_stop.cancel();
    if !outgoing_finished {
        outgoing.await;
    }
    drop(typing_view);
    drop(room_view);
    drop(pinned_view);
    drop(members_view);
    drop(thread_view);
    presence::clear(state);
    result
}

// Scoped to the connection future: shutdown drops profile requests and subscriptions.
async fn account_profile_updates(client: &Client, state: &watch::Sender<Model>) {
    use crate::account_profile::Details;
    use matrix_sdk::ruma::profile::UserProfile;

    let mut edits = state
        .borrow()
        .people_directory
        .as_ref()
        .map(|d| d.profile_changes());
    async fn edited(edits: &mut Option<tokio::sync::broadcast::Receiver<Details>>) -> Details {
        loop {
            match edits {
                Some(receiver) => match receiver.recv().await {
                    Ok(details) => return details,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => *edits = None,
                },
                None => return pending().await,
            }
        }
    }
    let fallback = client.user_id().map_or("Me", |id| id.as_str());
    let publish = |profile: Details| {
        let name = profile
            .display_name
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| fallback.to_owned());
        let avatar = profile.avatar_url;
        state.send_if_modified(|s| {
            if s.account_name == name && s.account_avatar_url == avatar {
                return false;
            }
            s.account_name = name;
            s.account_avatar_url = avatar;
            true
        });
    };
    let publish_sdk = |profile: UserProfile| {
        if let Ok(details) = Details::from_profile(&profile) {
            publish(details);
        }
    };
    publish(Details::default());
    if let Ok(updates) = client.subscribe_to_own_profile() {
        tokio::pin!(updates);
        if let Some(cached) = updates.next().await {
            publish_sdk(cached);
        }
        // A one-time fetch also supports servers without the profiles extension.
        // Sync profile updates supersede an in-flight fetch.
        let account = client.account();
        tokio::select! {
            details = edited(&mut edits) => publish(details),
            result = account.fetch_user_profile() => {
                if let Ok(profile) = result { publish_sdk(profile.data); }
            }
            Some(profile) = updates.next() => publish_sdk(profile),
        }
        loop {
            tokio::select! {
                details = edited(&mut edits) => publish(details),
                Some(profile) = updates.next() => publish_sdk(profile),
            }
        }
    }
    loop {
        publish(edited(&mut edits).await);
    }
}

async fn navigation_updates(client: &Client, state: &watch::Sender<Model>, sync: &SyncService) {
    let mut sync_updates = sync.room_list_service().state();
    // Explicit creation also refreshes navigation before its first sync arrives.
    let mut refresh = state
        .borrow()
        .people_directory
        .as_ref()
        .map(|d| d.navigation_changes());
    // Subscribe before reading the cache so startup changes cannot be missed.
    let (settings_changed, mut settings_updates) = mpsc::channel(1);
    let handler = client.add_event_handler(
        move |event: matrix_sdk::ruma::events::AnyGlobalAccountDataEvent| {
            let changed = settings_changed.clone();
            async move {
                if event.event_type() == crate::navigation::ELEMENT_SETTINGS.into() {
                    let _ = changed.try_send(());
                }
            }
        },
    );
    let _handler_guard = client.event_handler_drop_guard(handler);
    let mut rooms = client.subscribe_to_all_room_updates();
    let mut metadata = client.room_info_notable_update_receiver();
    loop {
        let invitations = crate::room_membership::invitations(client).await;
        // Cached invitations are available offline, but initial server results
        // remain a silent notification baseline until the first successful sync.
        let synced = matches!(
            sync_updates.get(),
            RoomState::SettingUp | RoomState::Running | RoomState::Recovering
        );
        state.send_if_modified(|s| {
            let ready = s.invitations_ready || synced;
            if s.invitations_ready == ready && *s.invitations == invitations {
                false
            } else {
                s.invitations_ready = ready;
                s.invitations = Arc::new(invitations);
                true
            }
        });
        match crate::navigation::snapshot(client).await {
            Ok(crate::navigation::Snapshot {
                rooms,
                spaces,
                sections,
                all_rooms_in_home,
            }) => {
                state.send_if_modified(|s| {
                    if *s.rooms == rooms
                        && *s.spaces == spaces
                        && *s.sections == sections
                        && s.all_rooms_in_home == all_rooms_in_home
                        && s.navigation_error.is_none()
                    {
                        return false;
                    }
                    s.rooms = Arc::new(rooms);
                    s.spaces = Arc::new(spaces);
                    s.sections = Arc::new(sections);
                    s.all_rooms_in_home = all_rooms_in_home;
                    s.navigation_error = None;
                    true
                });
            }
            Err(_) => {
                state.send_if_modified(|s| {
                    let error =
                        "Could not refresh room navigation. Retrying on the next account update.";
                    if s.navigation_error.as_deref() == Some(error) {
                        return false;
                    }
                    s.navigation_error = Some(error.into());
                    true
                });
            }
        }
        tokio::select! {
            _ = async { match &mut refresh { Some(receiver) => { if matches!(receiver.recv().await, Err(tokio::sync::broadcast::error::RecvError::Closed)) { pending::<()>().await; } }, None => pending::<()>().await } } => {},
            _ = settings_updates.recv() => {},
            event = rooms.recv() => if matches!(event, Err(tokio::sync::broadcast::error::RecvError::Closed)) { return; },
            event = metadata.recv() => if matches!(event, Err(tokio::sync::broadcast::error::RecvError::Closed)) { return; },
            event = sync_updates.next() => if event.is_none() { return; },
        }
        // Superseded notifications need one fresh snapshot, not one DB scan each.
        while rooms.try_recv().is_ok() {}
        while metadata.try_recv().is_ok() {}
    }
}

/// A single-attempt createRoom returns an ID before sync has registered its room.
/// Subscribe before checking to avoid missing that first update. The owning view
/// cancels this wait on navigation/shutdown; no polling or extra join is needed.
async fn wait_for_room(
    client: &Client,
    id: &matrix_sdk::ruma::RoomId,
) -> anyhow::Result<matrix_sdk::Room> {
    let mut updates = client.subscribe_to_all_room_updates();
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(room) = client.get_room(id) {
                return Ok(room);
            }
            match updates.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(error) => return Err(anyhow::Error::from(error)),
            }
        }
    })
    .await
    .context("Waiting for the room to sync timed out")?
}

async fn target_is_cached(
    timeline: &Timeline,
    root: Option<&str>,
    event: &matrix_sdk::ruma::EventId,
) -> anyhow::Result<bool> {
    let room = timeline.room();
    let client = room.client();
    let event_cache = client.event_cache().context("Event cache is unavailable")?;
    if let Some(root) = root {
        let root = root.parse::<matrix_sdk::ruma::OwnedEventId>()?;
        let (cache, _guard) = event_cache.thread(room.room_id(), &root).await?;
        Ok(cache
            .find_event_with_relations(event, None)
            .await?
            .is_some())
    } else {
        let (cache, _guard) = event_cache.room(room.room_id()).await?;
        Ok(cache.find_event(event).await?.is_some())
    }
}

async fn view(
    client: Client,
    room_id: String,
    root: Option<String>,
    generation: u64,
    state: watch::Sender<Model>,
    selection: watch::Receiver<Selection>,
) {
    tracing::debug!(target: "interconnect", generation, thread = root.is_some(), "connected presentation view started");
    let diagnostics = state.borrow().diagnostics.clone();
    let _lifetime = diagnostics.view(root.is_some());
    let is_thread = root.is_some();
    let target = selection.borrow().event_focus[usize::from(is_thread)]
        .as_ref()
        .filter(|(view, _)| *view == generation)
        .map(|(_, event)| event.clone());
    let result: anyhow::Result<()> = async {
        let setup = async {
            let room_id: matrix_sdk::ruma::OwnedRoomId = room_id.parse()?;
            let room = wait_for_room(&client, &room_id).await?;
            // The SDK handles both room types and chooses encryption when sending.
            let focus = match &root {
                Some(root) => TimelineFocus::Thread {
                    thread_id: root.parse()?,
                },
                None => TimelineFocus::Live {
                    // Keep thread activity in the same ordinary room view.
                    hide_threaded_events: false,
                },
            };
            Ok::<_, anyhow::Error>(
                TimelineBuilder::new(&room)
                    .with_focus(focus)
                    .track_read_marker_and_receipts(matrix_sdk_ui::timeline::TimelineReadReceiptTracking::AllEvents)
                    .build()
                    .await?,
            )
        };
        let timeline = tokio::time::timeout(Duration::from_secs(60), setup)
            .await
            .context("Timeline loading timed out")??;
        let timeline = Arc::new(timeline);
        diagnostics.timeline(&timeline);
        let receipts = receipts::run(timeline.clone(), selection, generation, is_thread, state.clone());
        // Receipt decisions can hold the SDK timeline's read lock while awaiting
        // the store. Keep polling them while snapshots and history run: an SDK
        // writer queued behind the receipt also blocks subsequent snapshot reads.
        let snapshots = async {
            // publish() projects every item, including events before the SDK's
            // default subscriber window. Observe the same set and coalesce bursts.
            let (_, updates) = timeline.subscribe_filter_map(|_| Some(())).await;
            let mut updates = Box::pin(updates.map(|_| ()).ready_chunks(256).inspect(|batch| {
                tracing::debug!(target: "interconnect::timeline", generation, thread = is_thread,
                    diffs = batch.len(), "Received SDK timeline updates");
            }));
            let (load_older, mut requests) = mpsc::channel(1);
            let mut history = History::Ready;
            let mut revision = 0;
            // Explicit event navigation uses the ordinary live/thread timeline. Load the
            // intervening history asynchronously, plus one page before the target so
            // its first stable layout has enough context to center it.
            let initial_history = async {
                let parsed = target.as_deref().map(str::parse::<matrix_sdk::ruma::OwnedEventId>);
                let target = match parsed.transpose() {
                    Ok(target) => target,
                    Err(_) => return Ok(Some("The requested message has an invalid event ID.".into())),
                };
                let mut pages = 0;
                loop {
                    let had_target = if let Some(target) = &target {
                        timeline.item_by_event_id(target).await.is_some()
                    } else { false };
                    revision += 1;
                    history = load_history(
                        &timeline, generation, is_thread, revision, &mut updates, &state, &load_older,
                    ).await?;
                    pages += 1;
                    if let Some(target) = &target {
                        let found = timeline.item_by_event_id(target).await.is_some();
                        if had_target || (found && matches!(history, History::End)) { break; }
                        if matches!(history, History::End) {
                            // Cache pagination can finish before the timeline projection.
                            // Continue delivering rows while waiting for the cached event.
                            match target_is_cached(&timeline, root.as_deref(), target).await {
                                Ok(true) => {}
                                Ok(false) => return Ok(Some(
                                    "The requested message is unavailable in this conversation's history.".into(),
                                )),
                                Err(error) => return Ok(Some(format!(
                                    "Could not find the requested message: {error:#}"
                                ))),
                            }
                            while timeline.item_by_event_id(target).await.is_none() {
                                ensure!(updates.next().await.is_some(), "Timeline subscription ended");
                                publish(
                                    &timeline, generation, is_thread, revision, &History::Loading, &state, &load_older,
                                ).await;
                            }
                            break;
                        }
                        if let History::Failed(error) = &history {
                            return Ok(Some(format!("Could not load the requested message: {error}")));
                        }
                    } else {
                        let loaded_events = timeline.items().await.iter()
                            .filter(|item| item.as_event().is_some()).count();
                        if !matches!(history, History::Ready)
                            || pages >= if is_thread { INITIAL_THREAD_PAGES } else { 1 }
                            || loaded_events >= INITIAL_THREAD_EVENTS
                        { break; }
                    }
                }
                Ok::<Option<String>, anyhow::Error>(None)
            };
            let focus_error = if target.is_some() {
                match tokio::time::timeout(Duration::from_secs(60), initial_history).await {
                    Ok(result) => result?,
                    Err(_) => Some("Loading history around the requested message timed out.".into()),
                }
            } else {
                initial_history.await?
            };
            publish(&timeline, generation, is_thread, revision, &history, &state, &load_older).await;
            let mut history_gap = Box::pin(wait_for_history_gap(&timeline));
            if let (Some(event), Some(reason)) = (target, focus_error) {
                state.send_if_modified(|model| {
                    let pane = if is_thread { &mut model.thread } else { &mut model.room };
                    let Some(pane) = pane.as_mut().filter(|pane| pane.generation == generation) else {
                        return false;
                    };
                    if pane.rows.iter().any(|row| row.event_id.as_ref() == Some(&event)) {
                        return false;
                    }
                    pane.focus_error = Some((event, reason));
                    true
                });
            }
            loop {
                tokio::select! {
                    () = &mut history_gap, if !is_thread && matches!(history, History::End) => {
                        history = History::Ready;
                        revision += 1;
                        history_gap.set(wait_for_history_gap(&timeline));
                    }
                    update = updates.next() => {
                        ensure!(update.is_some(), "Timeline subscription ended");
                    }
                    Some(requested_revision) = requests.recv() => {
                        if requested_revision == revision && !matches!(history, History::End) {
                            revision += 1;
                            history = load_history(&timeline, generation, is_thread, revision, &mut updates, &state, &load_older).await?;
                        }
                    }
                }
                publish(&timeline, generation, is_thread, revision, &history, &state, &load_older).await;
            }
        };
        tokio::select! {
            result = snapshots => result,
            _ = receipts => {
                tracing::debug!(target: "interconnect::timeline", generation, thread = is_thread,
                    "Timeline view exited with its receipt worker");
                Ok(())
            }
        }
    }
    .await;
    if let Err(error) = result {
        tracing::debug!(target: "interconnect::timeline", generation, thread = is_thread,
            "Timeline view failed");
        state.send_modify(|s| {
            let pane = if is_thread {
                &mut s.thread
            } else {
                &mut s.room
            };
            *pane = Some(Pane {
                generation,
                read_boundary: None,
                rows: Arc::default(),
                error: Some(format!("{error:#}")),
                focus_error: None,
                history: History::Ready,
                history_revision: 0,
                load_older: None,
                composer: None,
            });
        });
    }
}

// Only polled while a live room is at its previously observed start. Subscribe
// and read the current value together, including resets that raced the last page.
async fn wait_for_history_gap(timeline: &Timeline) {
    use matrix_sdk::event_cache::PaginationStatus;
    if let Some((mut status, changes)) = timeline.live_back_pagination_status().await {
        tokio::pin!(changes);
        loop {
            if matches!(
                status,
                PaginationStatus::Idle {
                    hit_timeline_start: false
                }
            ) {
                return;
            }
            let Some(next) = changes.next().await else {
                break;
            };
            status = next;
        }
    }
    pending().await
}

// Owned by the view: room switches and shutdown cancel an in-flight page.
// Live snapshots continue during each fetch, including retries.
async fn load_history(
    timeline: &Arc<Timeline>,
    generation: u64,
    thread: bool,
    revision: u64,
    updates: &mut (impl iced::futures::Stream + Unpin),
    state: &watch::Sender<Model>,
    load_older: &mpsc::Sender<u64>,
) -> anyhow::Result<History> {
    publish(
        timeline,
        generation,
        thread,
        revision,
        &History::Loading,
        state,
        load_older,
    )
    .await;
    let page = tokio::time::timeout(
        Duration::from_secs(30),
        timeline.paginate_backwards(HISTORY_PAGE_SIZE),
    );
    // Keep polling the page and its deadline while publishing interim snapshots.
    let snapshots = async {
        loop {
            ensure!(
                updates.next().await.is_some(),
                "Timeline subscription ended"
            );
            publish(
                timeline,
                generation,
                thread,
                revision,
                &History::Loading,
                state,
                load_older,
            )
            .await;
        }
    };
    tokio::select! {
        result = page => Ok(match result {
            Ok(Ok(true)) => History::End,
            Ok(Ok(false)) => History::Ready,
            Ok(Err(error)) => History::Failed(error.to_string()),
            Err(_) => History::Failed("History loading timed out".into()),
        }),
        result = snapshots => result,
    }
}

#[tracing::instrument(
    name = "timeline_snapshot",
    target = "interconnect::timeline",
    level = "debug",
    skip_all,
    fields(generation = generation, thread = thread, revision = revision, loading = matches!(history, History::Loading))
)]
async fn publish(
    timeline: &Arc<Timeline>,
    generation: u64,
    thread: bool,
    revision: u64,
    history: &History,
    state: &watch::Sender<Model>,
    load_older: &mpsc::Sender<u64>,
) {
    tracing::debug!(target: "interconnect::timeline", "Preparing timeline snapshot");
    let (previous, boundary, focus_error) = {
        let model = state.borrow();
        let pane = if thread { &model.thread } else { &model.room };
        pane.as_ref()
            .filter(|p| p.generation == generation)
            .map(|p| {
                (
                    p.rows.clone(),
                    Some(p.read_boundary.clone()),
                    p.focus_error.clone(),
                )
            })
            .unwrap_or_default()
    };
    let read_boundary = if thread {
        None
    } else if let Some(boundary) = boundary {
        boundary
    } else {
        timeline
            .latest_user_read_receipt(timeline.room().own_user_id())
            .await
            .map(|(event, _)| event.to_string())
    };
    let rows = timeline_rows_cached(timeline, previous).await;
    let focus_error = focus_error
        .filter(|(event, _)| !rows.iter().any(|row| row.event_id.as_ref() == Some(event)));
    tracing::debug!(target: "interconnect::timeline",
        rows = rows.len(), "Publishing timeline snapshot");
    state.send_modify(|s| {
        let pane = if thread { &mut s.thread } else { &mut s.room };
        // The supervisor may have dismissed this jump while we projected rows.
        let focus_error = focus_error.filter(|error| {
            pane.as_ref()
                .and_then(|current| current.focus_error.as_ref())
                == Some(error)
        });
        *pane = Some(Pane {
            generation,
            read_boundary,
            rows: Arc::new(rows),
            error: None,
            focus_error,
            history: history.clone(),
            history_revision: revision,
            composer: Some(Composer(RuntimeOwned::new(timeline.clone()))),
            load_older: matches!(history, History::Ready | History::Failed(_))
                .then(|| load_older.clone()),
        });
    });
    tracing::debug!(target: "interconnect::timeline", "Published timeline snapshot");
}

pub(crate) async fn timeline_rows(timeline: &Timeline) -> Vec<MessageRow> {
    timeline_rows_cached(timeline, Arc::default()).await
}

async fn timeline_rows_cached(
    timeline: &Timeline,
    previous: Arc<Vec<MessageRow>>,
) -> Vec<MessageRow> {
    tracing::debug!(target: "interconnect::timeline", "Reading SDK timeline items");
    let items = timeline.items().await;
    tracing::debug!(target: "interconnect::timeline", items = items.len(), "Read SDK timeline items");
    let own_user = timeline.room().own_user_id().to_owned();
    let room_id = timeline.room().room_id().to_string();
    let queue = timeline.room().send_queue();
    let has_text = items.iter().filter_map(|item| item.as_event()).any(|event| {
        matches!(event.content(), TimelineItemContent::MsgLike(content) if matches!(&content.kind,
            matrix_sdk_ui::timeline::MsgLikeKind::Message(message) if matches!(message.msgtype(), matrix_sdk::ruma::events::room::message::MessageType::Text(_) | matrix_sdk::ruma::events::room::message::MessageType::Notice(_) | matrix_sdk::ruma::events::room::message::MessageType::Emote(_))))
    });
    // Dropping a view cannot interrupt a running blocking call. Stop between
    // bounded messages so an obsolete projection does not finish an entire history.
    let stopped = tokio_util::sync::CancellationToken::new();
    let _cancel_on_drop = stopped.clone().drop_guard();
    let project = move || {
        let previous: std::collections::HashMap<_, _> =
            previous.iter().map(|row| (row.key.as_str(), row)).collect();
        items
            .iter()
            .take_while(|_| !stopped.is_cancelled())
            .filter_map(|item| item.as_event())
            .map(|event| {
                let content = event.content();
                MessageRow {
                    key: match event.identifier() {
                        TimelineEventItemId::EventId(id) => id.to_string(),
                        TimelineEventItemId::TransactionId(id) => format!("local:{id}"),
                    },
                    kind: RowKind::from_content(content),
                    event_id: event.event_id().map(ToString::to_string),
                    sender: event.sender().to_string(),
                    display_name: match event.sender_profile() {
                        matrix_sdk_ui::timeline::TimelineDetails::Ready(profile) => profile
                            .display_name
                            .as_ref()
                            .filter(|name| !name.trim().is_empty())
                            .map(|name| {
                                if profile.display_name_ambiguous {
                                    format!("{name} ({})", event.sender())
                                } else {
                                    name.clone()
                                }
                            })
                            .unwrap_or_else(|| event.sender().to_string()),
                        _ => event.sender().to_string(),
                    },
                    avatar_url: match event.sender_profile() {
                        matrix_sdk_ui::timeline::TimelineDetails::Ready(profile) => {
                            profile.avatar_url.clone()
                        }
                        _ => None,
                    },
                    image: crate::image_media::Attachment::from_content(content),
                    download: crate::download::Attachment::from_content(content),
                    poll: crate::polls::Poll::from_event(event, &own_user),
                    reactions: reactions(event, &own_user),
                    can_react: event.event_id().is_some() && can_react(content),
                    redactable: event.event_id().is_some() && deleting::redactable(content),
                    edit_source: if event.event_id().is_some() && event.is_editable() {
                        match content {
                            TimelineItemContent::MsgLike(content) => match &content.kind {
                                matrix_sdk_ui::timeline::MsgLikeKind::Message(message)
                                    if matches!(message.msgtype(), matrix_sdk::ruma::events::room::message::MessageType::Text(_) | matrix_sdk::ruma::events::room::message::MessageType::Emote(_)) => Some(EditSource::from_message_with_room_mention(message.msgtype(), message.mentions().is_some_and(|mentions| mentions.room))),
                                _ => None,
                            },
                            _ => None,
                        }
                    } else { None },
                    reply: reply_preview(content),
                    edited: matches!(content, TimelineItemContent::MsgLike(content) if match &content.kind {
                        matrix_sdk_ui::timeline::MsgLikeKind::Message(message) => message.is_edited(),
                        matrix_sdk_ui::timeline::MsgLikeKind::Poll(poll) => poll.is_edit(),
                        _ => false,
                    }),
                    read_by: {
                        let mut users: Vec<_> = event
                            .read_receipts()
                            .keys()
                            .filter(|user| **user != own_user)
                            .map(ToString::to_string)
                            .collect();
                        users.sort();
                        users
                    },
                    timestamp_ms: i64::try_from(u64::from(event.timestamp().get())).ok(),
                    thread_replies: content
                        .thread_summary()
                        .map_or(0, |summary| summary.num_replies),
                    thread_root: content.thread_root().map(|id| id.to_string()),
                    is_own: event.is_own(),
                    is_live: matches!(event.origin(), Some(EventItemOrigin::Sync)),
                    formatted: match content {
                        TimelineItemContent::MsgLike(content) => match &content.kind {
                            matrix_sdk_ui::timeline::MsgLikeKind::Message(message) => {
                                let key = match event.identifier() {
                                    TimelineEventItemId::EventId(id) => id.to_string(),
                                    TimelineEventItemId::TransactionId(id) => format!("local:{id}"),
                                };
                                crate::message_document::Document::from_message_with_room_mention(
                                    message.msgtype(),
                                    previous
                                        .get(key.as_str())
                                        .and_then(|row| row.formatted.as_ref()),
                                    message.mentions().is_some_and(|mentions| mentions.room),
                                )
                            }
                            _ => None,
                        },
                        _ => None,
                    },
                    body: crate::event_text::body(content, event.sender()),
                    send_state: match event.send_state() {
                        Some(EventSendState::NotSentYet { .. }) => "Pending".into(),
                        Some(EventSendState::SendingFailed { error, .. }) => {
                            format!("Failed: {error}")
                        }
                        Some(EventSendState::Sent { .. }) => "Sent".into(),
                        None if event.sender() == own_user => "Sent".into(),
                        None => String::new(),
                    },
                    cancel_send: if matches!(
                        event.send_state(),
                        Some(EventSendState::NotSentYet { .. } | EventSendState::SendingFailed { .. })
                    ) && event.is_own() {
                        event.local_echo_send_handle().zip(event.transaction_id()).map(|(handle, id)| {
                            CancelSend::new(room_id.clone(), id.to_string(), handle)
                        })
                    } else {
                        None
                    },
                    retry: if matches!(
                        event.send_state(),
                        Some(EventSendState::SendingFailed { .. })
                    ) {
                        event
                            .local_echo_send_handle()
                            .zip(event.transaction_id())
                            .map(|(handle, id)| RetrySend {
                                transaction: id.to_string(),
                                state: RuntimeOwned::new(RetryState {
                                    handle,
                                    queue: queue.clone(),
                                }),
                            })
                    } else {
                        None
                    },
                }
            })
            .collect()
    };
    let mut rows: Vec<MessageRow> = if has_text {
        tokio::task::spawn_blocking(project)
            .await
            .expect("message projection worker panicked")
    } else {
        project()
    };
    tracing::debug!(target: "interconnect::timeline", rows = rows.len(), "Projected SDK timeline items");
    // Resolve each distinct voter/reactor once per snapshot from local room state only.
    // This runs in the cancellable timeline worker, never on the UI thread.
    let mut names = std::collections::HashMap::<String, String>::new();
    for row in &mut rows {
        let voters = row
            .poll
            .iter_mut()
            .flat_map(|poll| &mut poll.answers)
            .flat_map(|answer| &mut answer.voters)
            .map(|voter| (&voter.user_id, &mut voter.name));
        let reactors = row
            .reactions
            .iter_mut()
            .flat_map(|reaction| &mut reaction.senders)
            .map(|sender| (&sender.user_id, &mut sender.name));
        for (user_id, display_name) in voters.chain(reactors) {
            if let Some(name) = names.get(user_id) {
                display_name.clone_from(name);
                continue;
            }
            let name = if let Ok(user) = matrix_sdk::ruma::UserId::parse(user_id) {
                timeline
                    .room()
                    .get_member_no_sync(&user)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|member| {
                        member
                            .display_name()
                            .filter(|name| !name.trim().is_empty())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| user_id.clone())
            } else {
                user_id.clone()
            };
            display_name.clone_from(&name);
            names.insert(user_id.clone(), name);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::authentication::matrix::MatrixSession;
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path, path_regex, query_param},
    };

    async fn navigation_client(server: &MockServer) -> Client {
        Mock::given(method("GET"))
            .and(path("/_matrix/client/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.11"]})))
            .mount(server)
            .await;
        let client = Client::builder()
            .homeserver_url(server.uri())
            .sliding_sync_version_builder(matrix_sdk::sliding_sync::VersionBuilder::Unstable)
            .build()
            .await
            .unwrap();
        client
            .matrix_auth()
            .restore_session(
                serde_json::from_value::<MatrixSession>(json!({
                    "user_id":"@test:example.org","device_id":"TEST","access_token":"fake"
                }))
                .unwrap(),
                Default::default(),
            )
            .await
            .unwrap();
        client
    }

    async fn sync_fixture_room(
        server: &MockServer,
        client: &Client,
        token: &str,
        timeline: serde_json::Value,
    ) {
        let _response = Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/sync"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "next_batch":token,"rooms":{"join":{"!room:example.org":{
                    "state":{"events":[{"type":"m.room.member","state_key":"@test:example.org",
                        "sender":"@test:example.org","event_id":"$member","origin_server_ts":0,
                        "content":{"membership":"join"}}]},
                    "timeline":timeline
                }}}
            })))
            .mount_as_scoped(server)
            .await;
        client
            .sync_once(matrix_sdk::config::SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
    }

    fn fixture_message(index: u64) -> serde_json::Value {
        json!({"type":"m.room.message","event_id":format!("$msg{index}"),"sender":"@test:example.org",
            "origin_server_ts":100+index,"content":{"msgtype":"m.text","body":format!("Message {index}")}})
    }

    #[tokio::test]
    async fn reaction_to_a_displayed_row_before_the_sdk_window_reaches_the_open_view() {
        let server = MockServer::start().await;
        let client = navigation_client(&server).await;
        let events: Vec<_> = (0..160).map(fixture_message).collect();
        sync_fixture_room(
            &server,
            &client,
            "one",
            json!({"events":events,"limited":false}),
        )
        .await;
        client.send_queue().set_enabled(false).await;
        let (_control, selection) = watch::channel(Selection::default());
        let (state, mut snapshots) = watch::channel(Model::default());
        let worker = tokio::spawn(view(
            client,
            "!room:example.org".into(),
            None,
            1,
            state,
            selection,
        ));
        let pane = tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|model| {
                model
                    .room
                    .as_ref()
                    .is_some_and(|p| matches!(p.history, History::Ready))
            }),
        )
        .await
        .unwrap()
        .unwrap()
        .room
        .clone()
        .unwrap();
        let event_id = pane
            .rows
            .iter()
            .find(|row| row.can_react)
            .unwrap()
            .event_id
            .clone()
            .unwrap();
        let timeline = &pane.composer.unwrap().0;
        let (window, _) = timeline.subscribe().await;
        assert!(
            window
                .iter()
                .filter_map(|i| i.as_event())
                .all(|e| e.event_id().is_none_or(|id| id.as_str() != event_id))
        );
        timeline
            .toggle_reaction(
                &TimelineEventItemId::EventId(event_id.parse().unwrap()),
                "✅",
            )
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|model| {
                model.room.as_ref().is_some_and(|p| {
                    p.rows.iter().any(|row| {
                        row.event_id.as_ref() == Some(&event_id)
                            && row.reactions.iter().any(|r| r.is_own && r.key == "✅")
                    })
                })
            }),
        )
        .await
        .expect("isolated reaction must update the older row")
        .unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn limited_sync_reopens_completed_history_in_the_same_room_view() {
        let server = MockServer::start().await;
        let client = navigation_client(&server).await;
        sync_fixture_room(
            &server,
            &client,
            "one",
            json!({
                "events":[fixture_message(1)],"limited":true,"prev_batch":"original"
            }),
        )
        .await;
        Mock::given(method("GET"))
            .and(path_regex(".*/messages"))
            .and(query_param("from", "original"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"start":"original","chunk":[]})),
            )
            .mount(&server)
            .await;
        let (_control, selection) = watch::channel(Selection::default());
        let (state, mut snapshots) = watch::channel(Model::default());
        let worker = tokio::spawn(view(
            client.clone(),
            "!room:example.org".into(),
            None,
            1,
            state,
            selection,
        ));
        let end = tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|model| {
                model
                    .room
                    .as_ref()
                    .is_some_and(|p| matches!(p.history, History::End))
            }),
        )
        .await
        .unwrap()
        .unwrap()
        .room
        .clone()
        .unwrap();
        assert!(end.load_older.is_none());
        sync_fixture_room(
            &server,
            &client,
            "two",
            json!({
                "events":[fixture_message(3)],"limited":true,"prev_batch":"gap"
            }),
        )
        .await;
        let reopened = tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|model| {
                model.room.as_ref().is_some_and(|p| {
                    matches!(p.history, History::Ready)
                        && p.rows
                            .iter()
                            .any(|r| r.event_id.as_deref() == Some("$msg3"))
                })
            }),
        )
        .await
        .expect("a new gap must restore pagination")
        .unwrap()
        .room
        .clone()
        .unwrap();
        assert!(reopened.history_revision > end.history_revision);
        Mock::given(method("GET"))
            .and(path_regex(".*/messages"))
            .and(query_param("from", "gap"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"start":"gap","chunk":[fixture_message(2)]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        reopened
            .load_older
            .unwrap()
            .send(reopened.history_revision)
            .await
            .unwrap();
        wait_for_row(&mut snapshots, false, "Message 2").await;
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn focus_changes_restart_only_the_target_pane_and_keep_its_recovered_timeline() {
        let selection = Selection {
            room: Some((7, "!room:example.org".into())),
            thread: Some((8, "$root".into())),
            members: Some(9),
            ..Default::default()
        };
        let pane = |generation| Pane {
            generation,
            read_boundary: None,
            rows: Arc::default(),
            error: None,
            focus_error: None,
            history: History::End,
            history_revision: 3,
            load_older: None,
            composer: None,
        };
        for thread in [false, true] {
            let generation = if thread { 8 } else { 7 };
            let (state, _updates) = watch::channel(Model {
                room: Some(pane(7)),
                thread: Some(pane(8)),
                ..Default::default()
            });
            let mut focused = selection.clone();
            focused.event_focus[usize::from(thread)] = Some((generation, "$missing".into()));
            assert!(!reset_timeline(&selection, &focused, !thread, &state));
            assert!(reset_timeline(&selection, &focused, thread, &state));
            {
                let model = state.borrow();
                assert_eq!(model.room.is_some(), thread);
                assert_eq!(model.thread.is_some(), !thread);
            }

            let mut recovered = pane(generation);
            recovered.focus_error = Some(("$missing".into(), "Unavailable".into()));
            let rows = recovered.rows.clone();
            state.send_modify(|model| {
                let slot = if thread {
                    &mut model.thread
                } else {
                    &mut model.room
                };
                *slot = Some(recovered);
            });
            assert!(!reset_timeline(&focused, &selection, thread, &state));
            let model = state.borrow();
            let recovered = if thread { &model.thread } else { &model.room }
                .as_ref()
                .unwrap();
            assert!(recovered.focus_error.is_none());
            assert!(Arc::ptr_eq(&rows, &recovered.rows));
            assert_eq!(recovered.history_revision, 3);
            drop(model);

            for (history, error) in [
                (History::Loading, None),
                (History::Ready, Some("Timeline subscription ended".into())),
            ] {
                state.send_modify(|model| {
                    let slot = if thread {
                        &mut model.thread
                    } else {
                        &mut model.room
                    };
                    *slot = Some(Pane {
                        history,
                        error,
                        ..pane(generation)
                    });
                });
                assert!(reset_timeline(&focused, &selection, thread, &state));
            }
        }
    }

    #[tokio::test]
    async fn newly_created_room_waits_for_sync_and_wait_is_cancellable() {
        use matrix_sdk::config::SyncSettings;
        let server = MockServer::start().await;
        let client = navigation_client(&server).await;
        let id = matrix_sdk::ruma::room_id!("!new:example.org");
        let wait = wait_for_room(&client, id);
        tokio::pin!(wait);
        assert!(iced::futures::poll!(&mut wait).is_pending());
        Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/sync"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "next_batch":"one","rooms":{"join":{"!new:example.org":{
                    "state":{"events":[]},"timeline":{"events":[],"limited":false}
                }}}
            })))
            .mount(&server)
            .await;
        client
            .sync_once(SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
        let room = tokio::time::timeout(Duration::from_secs(2), &mut wait)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(room.room_id(), id);
        // A view switch drops a wait without awaiting a network deadline.
        let mut missing = Box::pin(wait_for_room(
            &client,
            matrix_sdk::ruma::room_id!("!missing:example.org"),
        ));
        assert!(iced::futures::poll!(&mut missing).is_pending());
        drop(missing);
    }

    #[tokio::test]
    async fn event_navigation_loads_room_and_thread_targets_outside_live_history_and_cancels() {
        use matrix_sdk::config::SyncSettings;
        for (thread, target) in [
            (false, "$saved"),
            (true, "$saved"),
            (false, "$late"),
            (true, "$late"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/_matrix/client/versions"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.11"]})),
                )
                .mount(&server)
                .await;
            let state_event = |kind: &str, key: &str, content: serde_json::Value| {
                json!({
                    "type":kind,"state_key":key,"content":content,"event_id":format!("${kind}"),
                    "sender":"@test:example.org","origin_server_ts":1
                })
            };
            let message = |id: &str, timestamp: u64| {
                let mut event = json!({"type":"m.room.message","event_id":id,"room_id":"!room:example.org","sender":"@test:example.org","origin_server_ts":timestamp,"content":{"msgtype":"m.text","body":id}});
                if thread && id != "$root" {
                    event["content"]["m.relates_to"] =
                        json!({"rel_type":"m.thread","event_id":"$root","is_falling_back":false});
                }
                event
            };
            let root = message("$root", 1);
            let response = Arc::new(std::sync::Mutex::new(
                json!({"next_batch":"one","rooms":{"join":{"!room:example.org":{
                    "state":{"events":[state_event("m.room.create","",json!({"creator":"@test:example.org","room_version":"11"})),state_event("m.room.member","@test:example.org",json!({"membership":"join"}))]},
                    "timeline":{"events":[root.clone(), message("$newest", 100)],"prev_batch":"before-newest","limited":true}
                }}}}),
            ));
            let body = response.clone();
            Mock::given(method("GET"))
                .and(path("/_matrix/client/v3/sync"))
                .respond_with(move |_: &wiremock::Request| {
                    ResponseTemplate::new(200).set_body_json(body.lock().unwrap().clone())
                })
                .mount(&server)
                .await;
            Mock::given(method("GET")).and(path_regex(".*/messages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"start":"before-newest","end":"before-saved","chunk":[message("$after", 60), message("$saved", 50)],"state":[]})))
                .mount(&server).await;
            Mock::given(method("GET")).and(path_regex(".*/messages")).and(query_param("from", "before-saved"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"start":"before-saved","end":"before-context","chunk":[message("$before", 40)],"state":[]})))
                .with_priority(1).mount(&server).await;
            Mock::given(method("GET"))
                .and(path_regex(".*/messages"))
                .and(query_param("from", "before-context"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"start":"before-context","chunk":[],"state":[]})),
                )
                .with_priority(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path_regex(".*/event/.*"))
                .respond_with(ResponseTemplate::new(200).set_body_json(root))
                .mount(&server)
                .await;
            Mock::given(method("GET")).and(path_regex(".*/relations/.*"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chunk":[message("$after", 60),message("$saved",50),message("$before",40)]})))
                .mount(&server).await;
            let client = Client::builder()
                .homeserver_url(server.uri())
                .request_config(matrix_sdk::config::RequestConfig::default().retry_limit(0))
                .with_threading_support(matrix_sdk::ThreadingSupport::Enabled {
                    with_subscriptions: false,
                })
                .build()
                .await
                .unwrap();
            client.matrix_auth().restore_session(serde_json::from_value::<MatrixSession>(json!({"user_id":"@test:example.org","device_id":"TEST","access_token":"fake"})).unwrap(),Default::default()).await.unwrap();

            client
                .sync_once(SyncSettings::default().timeout(Duration::ZERO))
                .await
                .unwrap();
            let mut selection = Selection {
                room: Some((7, "!room:example.org".into())),
                thread: thread.then(|| (7, "$root".into())),
                ..Default::default()
            };
            selection.event_focus[usize::from(thread)] = Some((7, target.into()));
            let (_control, selected) = watch::channel(selection);
            let (state, mut snapshots) = watch::channel(Model::default());
            let task = tokio::spawn(view(
                client.clone(),
                "!room:example.org".into(),
                thread.then(|| "$root".into()),
                7,
                state,
                selected,
            ));
            let pane = tokio::time::timeout(
                Duration::from_secs(5),
                snapshots.wait_for(|model| {
                    let pane = if thread { &model.thread } else { &model.room };
                    pane.as_ref().is_some_and(|pane| {
                        pane.error.is_some()
                            || (!matches!(pane.history, History::Loading)
                                && (target == "$saved" || pane.focus_error_for(target).is_some()))
                    })
                }),
            )
            .await
            .unwrap()
            .unwrap()
            .clone();
            let pane = if thread { pane.thread } else { pane.room }.unwrap();
            assert!(
                pane.error.is_none(),
                "thread={thread}, {:?}, requests={:?}",
                pane.error,
                server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| r.url.to_string())
                    .collect::<Vec<_>>()
            );
            let ids: Vec<_> = pane
                .rows
                .iter()
                .filter_map(|row| row.event_id.as_deref())
                .collect();
            if target == "$saved" {
                assert!(ids.contains(&"$before"), "older context: {ids:?}");
                assert!(ids.contains(&"$saved"), "saved target: {ids:?}");
                assert!(ids.contains(&"$after"), "newer context: {ids:?}");
            }
            assert!(ids.contains(&"$newest"), "regular live history: {ids:?}");
            assert!(pane.composer.is_some());
            assert_eq!(pane.focus_error_for(target).is_some(), target == "$late");
            // Both successful and unavailable jumps retain the ordinary sync subscription.
            *response.lock().unwrap() = json!({"next_batch":"two","rooms":{"join":{"!room:example.org":{"timeline":{"events":[message("$incoming", 110)],"limited":false}}}}});
            client
                .sync_once(SyncSettings::default().timeout(Duration::ZERO))
                .await
                .unwrap();
            let pane = wait_for_row(&mut snapshots, thread, "$incoming").await;
            let retained = if target == "$saved" {
                target
            } else {
                "$newest"
            };
            assert!(
                pane.rows
                    .iter()
                    .any(|row| row.event_id.as_deref() == Some(retained))
            );
            assert!(pane.composer.is_some());
            assert_eq!(pane.focus_error_for(target).is_some(), target == "$late");
            if target == "$late" {
                assert!(matches!(pane.history, History::End));
                *response.lock().unwrap() = json!({"next_batch":"three","rooms":{"join":{"!room:example.org":{"timeline":{"events":[message(target, 120)],"limited":false}}}}});
                client
                    .sync_once(SyncSettings::default().timeout(Duration::ZERO))
                    .await
                    .unwrap();
                let pane = wait_for_row(&mut snapshots, thread, target).await;
                assert!(pane.focus_error.is_none());
            }
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert!(
                !server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .any(|request| request.url.path().contains("/context/"))
            );
        }
    }

    #[test]
    fn final_ui_handle_drop_enters_runtime_and_drains_blocking_cleanup() {
        struct NeedsRuntime(std::sync::mpsc::Sender<()>);
        impl Drop for NeedsRuntime {
            fn drop(&mut self) {
                let done = self.0.clone();
                drop(tokio::task::spawn_blocking(move || done.send(()).unwrap()));
            }
        }
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let first = runtime.block_on(async { RuntimeOwned::new(NeedsRuntime(done)) });
        let queued_message = first.clone();
        assert!(tokio::runtime::Handle::try_current().is_err());
        drop(first);
        assert!(finished.try_recv().is_err());
        // Models, queued messages, and widget trees may release their last clone
        // on arbitrary non-runtime threads.
        std::thread::spawn(move || drop(queued_message))
            .join()
            .unwrap();
        finished.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(tokio::runtime::Handle::try_current().is_err());
        crate::shutdown_runtime(runtime, Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn sqlite_client_final_drop_outside_executor_is_safe() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let client = runtime.block_on(async {
            let client = Client::builder()
                .cross_process_store_config(
                    matrix_sdk_common::cross_process_lock::CrossProcessLockConfig::SingleProcess,
                )
                .homeserver_url("http://127.0.0.1:1")
                .sliding_sync_version_builder(matrix_sdk::sliding_sync::VersionBuilder::Unstable)
                .sqlite_store(directory.path(), Some("test-only-passphrase"))
                .build()
                .await
                .unwrap();
            RuntimeOwned::new(client)
        });
        assert!(tokio::runtime::Handle::try_current().is_err());
        drop(client);
        crate::shutdown_runtime(runtime, Duration::from_secs(5)).unwrap();
    }

    #[tokio::test]
    async fn live_thread_reply_and_reactions_update_room_and_thread_snapshots() {
        let own_sender = ReactionSender::new("@test:example.org".into());
        let other_sender = ReactionSender {
            user_id: "@other:example.org".into(),
            name: "Other".into(),
        };
        use matrix_sdk::{config::SyncSettings, ruma::event_id};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/_matrix/client/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.11"]})))
            .mount(&server)
            .await;
        let response = Arc::new(std::sync::Mutex::new(
            json!({"next_batch":"one", "rooms":{"join":{"!room:example.org":{
                "state":{"events":[
                    {"type":"m.room.member","state_key":"@test:example.org","sender":"@test:example.org","event_id":"$member","origin_server_ts":1,"content":{"membership":"join"}},
                    {"type":"m.room.member","state_key":"@other:example.org","sender":"@other:example.org","event_id":"$other-member","origin_server_ts":1,"content":{"membership":"join","displayname":"Other","avatar_url":"mxc://example.org/avatar"}},
                    {"type":"m.room.encryption","state_key":"","sender":"@test:example.org","event_id":"$encryption","origin_server_ts":1,"content":{"algorithm":"m.megolm.v1.aes-sha2"}}
                ]}, "timeline":{"events":[],"limited":false}
            }}}}),
        ));
        let body = response.clone();
        Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/sync"))
            .respond_with(move |_: &wiremock::Request| {
                ResponseTemplate::new(200).set_body_json(body.lock().unwrap().clone())
            })
            .mount(&server)
            .await;
        let root = json!({"type":"m.room.message","event_id":"$outside","room_id":"!room:example.org","sender":"@other:example.org","origin_server_ts":1,"content":{"msgtype":"m.text","body":"Older thread original"}});
        Mock::given(method("GET"))
            .and(path_regex(".*/event/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(root.clone()))
            .mount(&server)
            .await;
        let client = Client::builder()
            .homeserver_url(server.uri())
            .request_config(matrix_sdk::config::RequestConfig::default().retry_limit(0))
            .with_threading_support(matrix_sdk::ThreadingSupport::Enabled {
                with_subscriptions: false,
            })
            .build()
            .await
            .unwrap();
        client
            .matrix_auth()
            .restore_session(
                serde_json::from_value::<MatrixSession>(
                    json!({"user_id":"@test:example.org","device_id":"TEST","access_token":"fake"}),
                )
                .unwrap(),
                Default::default(),
            )
            .await
            .unwrap();
        client
            .sync_once(SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
        let room = client
            .get_room(matrix_sdk::ruma::room_id!("!room:example.org"))
            .unwrap();
        let timeline = Arc::new(
            TimelineBuilder::new(&room)
                .with_focus(TimelineFocus::Live {
                    hide_threaded_events: false,
                })
                .build()
                .await
                .unwrap(),
        );
        let (_, updates) = timeline.subscribe().await;
        tokio::pin!(updates);
        let reply = json!({"type":"m.room.message","event_id":"$reply","sender":"@other:example.org","origin_server_ts":2,
            "content":{"msgtype":"m.image","body":"Fresh thread reply","url":"mxc://example.org/photo","info":{"thumbnail_url":"mxc://example.org/preview"},"m.relates_to":{"rel_type":"m.thread","event_id":"$outside","is_falling_back":false}}});
        Mock::given(method("GET"))
            .and(path_regex(".*/relations/.*"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"chunk":[reply.clone()]})),
            )
            .mount(&server)
            .await;
        let initial_reaction = json!({"type":"m.reaction", "event_id":"$reaction-cached", "sender":"@other:example.org", "origin_server_ts":2,
            "content":{"m.relates_to":{"rel_type":"m.annotation", "event_id":"$reply", "key":"📌"}}});
        *response.lock().unwrap() = json!({"next_batch":"two", "rooms":{"join":{"!room:example.org":{"timeline":{"events":[reply, initial_reaction],"limited":false}}}}});
        client
            .sync_once(SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if timeline.items().await.iter().any(|item| {
                    item.as_event()
                        .is_some_and(|event| event.event_id() == Some(event_id!("$reply")))
                }) {
                    break;
                }
                updates.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        let (state, snapshots) = watch::channel(Model::default());
        let (older, _) = mpsc::channel(1);
        publish(&timeline, 1, false, 1, &History::Ready, &state, &older).await;
        let pane = snapshots.borrow().room.clone().unwrap();
        assert!(
            !pane
                .rows
                .iter()
                .any(|row| row.event_id.as_deref() == Some("$outside"))
        );
        let reply = pane.rows.iter().find(|row| row.key == "$reply").unwrap();
        assert_eq!(reply.thread_root.as_deref(), Some("$outside"));
        assert!(reply.is_live && !reply.is_own);
        assert_eq!(reply.body, "Fresh thread reply");
        assert_eq!(
            reply.reactions,
            vec![Reaction {
                key: "📌".into(),
                count: 1,
                is_own: false,
                senders: vec![other_sender.clone()],
            }]
        );
        assert!(
            reply
                .image
                .as_ref()
                .is_some_and(|image| image.preview.is_some())
        );
        assert_eq!(
            reply.avatar_url.as_deref().map(|uri| uri.as_str()),
            Some("mxc://example.org/avatar")
        );
        assert!(
            !server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| request.url.path().contains("/event/")),
            "projecting activity must not fetch the old original"
        );
        let thread = TimelineBuilder::new(&room)
            .with_focus(TimelineFocus::Thread {
                thread_id: event_id!("$outside").to_owned(),
            })
            .build()
            .await
            .unwrap();
        thread.paginate_backwards(20).await.unwrap();
        assert!(thread.items().await.iter().any(|item| {
            item.as_event()
                .is_some_and(|event| event.event_id() == Some(event_id!("$outside")))
        }));
        let thread = Arc::new(thread);
        let (_, thread_updates) = thread.subscribe().await;
        tokio::pin!(thread_updates);

        async fn expect_reactions(
            timeline: &Arc<Timeline>,
            updates: &mut (impl iced::futures::Stream + Unpin),
            thread: bool,
            expected: &[(&str, Vec<Reaction>)],
        ) {
            let (state, snapshots) = watch::channel(Model::default());
            let (older, _) = mpsc::channel(1);
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    publish(timeline, 1, thread, 1, &History::Ready, &state, &older).await;
                    let model = snapshots.borrow();
                    let pane = if thread { &model.thread } else { &model.room };
                    let rows = &pane.as_ref().unwrap().rows;
                    // Reactions never become standalone message rows.
                    assert!(rows.iter().all(|row| !row.key.starts_with("$reaction")));
                    if expected.iter().all(|(id, reactions)| {
                        rows.iter()
                            .any(|row| row.key == *id && row.reactions == *reactions)
                    }) {
                        break;
                    }
                    drop(model);
                    updates.next().await.unwrap();
                }
            })
            .await
            .unwrap_or_else(|_| {
                let model = snapshots.borrow();
                let pane = if thread { &model.thread } else { &model.room };
                panic!("reaction update timed out (thread={thread}), expected {expected:?}, actual {:?}", pane.as_ref().unwrap().rows.iter().map(|row| (&row.key, &row.reactions)).collect::<Vec<_>>());
            });
        }

        // Opening a thread retains reactions already known to the room cache.
        expect_reactions(
            &thread,
            &mut thread_updates,
            true,
            &[(
                "$reply",
                vec![Reaction {
                    key: "📌".into(),
                    count: 1,
                    is_own: false,
                    senders: vec![other_sender.clone()],
                }],
            )],
        )
        .await;

        let reaction = |id: &str, target: &str, sender: &str, key: &str| {
            json!({
                "type":"m.reaction", "event_id":id, "sender":sender, "origin_server_ts":3,
                "content":{"m.relates_to":{"rel_type":"m.annotation", "event_id":target, "key":key}}
            })
        };
        let redaction = |id: &str, target: &str| {
            json!({
                "type":"m.room.redaction", "event_id":id, "sender":"@other:example.org", "origin_server_ts":4,
                "redacts":target, "content":{"redacts":target}
            })
        };
        // Both Unicode sequences and ordinary text annotation keys are valid.
        // Load the original into the room too: the SDK routes its live reactions
        // there, while reactions on replies also reach the thread timeline.
        let batches = [
            (
                "three",
                vec![
                    root,
                    reaction("$reaction-root", "$outside", "@other:example.org", "❤️"),
                    reaction("$reaction-own", "$reply", "@test:example.org", "👍🏽"),
                    reaction("$reaction-other", "$reply", "@other:example.org", "👍🏽"),
                    reaction("$reaction-text", "$reply", "@other:example.org", "approved"),
                ],
                vec![
                    Reaction {
                        key: "approved".into(),
                        count: 1,
                        is_own: false,
                        senders: vec![other_sender.clone()],
                    },
                    Reaction {
                        key: "👍🏽".into(),
                        count: 2,
                        is_own: true,
                        senders: vec![other_sender.clone(), own_sender.clone()],
                    },
                    Reaction {
                        key: "📌".into(),
                        count: 1,
                        is_own: false,
                        senders: vec![other_sender.clone()],
                    },
                ],
                vec![Reaction {
                    key: "❤️".into(),
                    count: 1,
                    is_own: false,
                    senders: vec![other_sender.clone()],
                }],
            ),
            (
                "four",
                vec![
                    redaction("$remove-root", "$reaction-root"),
                    redaction("$remove-other", "$reaction-other"),
                    redaction("$remove-text", "$reaction-text"),
                    redaction("$remove-cached", "$reaction-cached"),
                ],
                vec![Reaction {
                    key: "👍🏽".into(),
                    count: 1,
                    is_own: true,
                    senders: vec![own_sender.clone()],
                }],
                vec![],
            ),
            (
                "five",
                vec![redaction("$remove-own", "$reaction-own")],
                vec![],
                vec![],
            ),
        ];
        for (batch, events, reply_reactions, root_reactions) in batches {
            *response.lock().unwrap() = json!({"next_batch":batch, "rooms":{"join":{"!room:example.org":{"timeline":{"events":events,"limited":false}}}}});
            client
                .sync_once(SyncSettings::default().timeout(Duration::ZERO))
                .await
                .unwrap();
            expect_reactions(
                &timeline,
                &mut updates,
                false,
                &[
                    ("$reply", reply_reactions.clone()),
                    ("$outside", root_reactions),
                ],
            )
            .await;
            expect_reactions(
                &thread,
                &mut thread_updates,
                true,
                &[("$reply", reply_reactions)],
            )
            .await;
            if batch == "three" {
                // Add-only selection of an own reaction does not send or redact.
                Composer(RuntimeOwned::new(timeline.clone()))
                    .add_reaction("$reply".into(), "👍🏽".into())
                    .await
                    .unwrap();
            }
        }
        let requests = server.received_requests().await.unwrap();
        assert!(!requests.iter().any(|request| request.method == "PUT"));

        Mock::given(method("PUT"))
            .and(path_regex(".*/send/m.reaction/.*"))
            .respond_with(|request: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                if body["m.relates_to"]["key"] == "🛑" {
                    ResponseTemplate::new(403).set_body_json(
                        json!({"errcode":"M_FORBIDDEN","error":"fixture reaction denied"}),
                    )
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({"event_id":"$sent-reaction"}))
                }
            })
            .mount(&server)
            .await;
        let room_composer = Composer(RuntimeOwned::new(timeline.clone()));
        let thread_composer = Composer(RuntimeOwned::new(thread.clone()));
        room_composer
            .clone()
            .add_reaction("$reply".into(), "🚀".into())
            .await
            .unwrap();
        thread_composer
            .clone()
            .add_reaction("$outside".into(), "🦀".into())
            .await
            .unwrap();
        assert!(
            room_composer
                .clone()
                .add_reaction("$reply".into(), "🛑".into())
                .await
                .unwrap_err()
                .contains("fixture reaction denied")
        );
        assert!(
            room_composer
                .clone()
                .add_reaction("$missing".into(), "👍".into())
                .await
                .is_err()
        );
        assert!(
            room_composer
                .clone()
                .add_reaction("$reply".into(), " ".into())
                .await
                .is_err()
        );
        let requests = server.received_requests().await.unwrap();
        let sent: Vec<serde_json::Value> = requests
            .iter()
            .filter(|request| request.method == "PUT")
            .map(|request| {
                assert!(
                    request.url.path().contains("/send/m.reaction/"),
                    "SDK sends reactions as plaintext even in an encrypted room"
                );
                serde_json::from_slice(&request.body).unwrap()
            })
            .collect();
        assert_eq!(sent.len(), 3);
        assert_eq!(
            sent[0],
            json!({"m.relates_to":{"rel_type":"m.annotation","event_id":"$reply","key":"🚀"}})
        );
        assert_eq!(
            sent[1],
            json!({"m.relates_to":{"rel_type":"m.annotation","event_id":"$outside","key":"🦀"}})
        );

        Mock::given(method("PUT"))
            .and(path_regex(".*/redact/.*"))
            .respond_with(|request: &wiremock::Request| {
                if request.url.path().contains("toggle-denied") {
                    ResponseTemplate::new(403).set_body_json(
                        json!({"errcode":"M_FORBIDDEN","error":"fixture redaction denied"}),
                    )
                } else {
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"event_id":"$removed-reaction"}))
                }
            })
            .mount(&server)
            .await;
        let events = vec![
            reaction("$toggle-own-a", "$reply", "@test:example.org", "👍🏽"),
            reaction("$toggle-own-b", "$reply", "@test:example.org", "👍🏽"),
            reaction("$toggle-other", "$reply", "@other:example.org", "👍🏽"),
            reaction("$toggle-root", "$outside", "@test:example.org", "❤️"),
            reaction("$toggle-text", "$reply", "@test:example.org", "approved"),
            reaction("$toggle-denied", "$reply", "@test:example.org", "🛑"),
        ];
        *response.lock().unwrap() = json!({"next_batch":"six", "rooms":{"join":{"!room:example.org":{"timeline":{"events":events,"limited":false}}}}});
        client
            .sync_once(SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
        let expected = vec![
            Reaction {
                key: "approved".into(),
                count: 1,
                is_own: true,
                senders: vec![own_sender.clone()],
            },
            Reaction {
                key: "👍🏽".into(),
                count: 2,
                is_own: true,
                senders: vec![other_sender.clone(), own_sender.clone()],
            },
            Reaction {
                key: "🛑".into(),
                count: 1,
                is_own: true,
                senders: vec![own_sender.clone()],
            },
        ];
        expect_reactions(
            &timeline,
            &mut updates,
            false,
            &[
                ("$reply", expected.clone()),
                (
                    "$outside",
                    vec![Reaction {
                        key: "❤️".into(),
                        count: 1,
                        is_own: true,
                        senders: vec![own_sender.clone()],
                    }],
                ),
            ],
        )
        .await;
        expect_reactions(
            &thread,
            &mut thread_updates,
            true,
            &[("$reply", expected.clone())],
        )
        .await;
        // Remove both duplicate own events, never another sender's annotation.
        thread_composer
            .clone()
            .set_reaction("$reply".into(), "👍🏽".into(), false)
            .await
            .unwrap();
        room_composer
            .clone()
            .set_reaction("$outside".into(), "❤️".into(), false)
            .await
            .unwrap();
        room_composer
            .clone()
            .set_reaction("$reply".into(), "approved".into(), false)
            .await
            .unwrap();
        assert!(
            room_composer
                .clone()
                .set_reaction("$reply".into(), "🛑".into(), false)
                .await
                .unwrap_err()
                .contains("fixture redaction denied")
        );
        // Failure and HTTP success both leave badge updates to SDK sync.
        expect_reactions(&timeline, &mut updates, false, &[("$reply", expected)]).await;
        let requests = server.received_requests().await.unwrap();
        let redactions: Vec<_> = requests
            .iter()
            .filter(|request| request.url.path().contains("/redact/"))
            .collect();
        assert_eq!(redactions.len(), 5);
        for id in [
            "toggle-own-a",
            "toggle-own-b",
            "toggle-root",
            "toggle-text",
            "toggle-denied",
        ] {
            assert!(
                redactions
                    .iter()
                    .any(|request| request.url.path().contains(id))
            );
        }
        assert!(
            !redactions
                .iter()
                .any(|request| request.url.path().contains("toggle-other"))
        );

        let events: Vec<_> = [
            "$toggle-own-a",
            "$toggle-own-b",
            "$toggle-root",
            "$toggle-text",
        ]
        .iter()
        .enumerate()
        .map(|(index, id)| redaction(&format!("$toggle-removal-{index}"), id))
        .collect();
        *response.lock().unwrap() = json!({"next_batch":"seven", "rooms":{"join":{"!room:example.org":{"timeline":{"events":events,"limited":false}}}}});
        client
            .sync_once(SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
        let expected = vec![
            Reaction {
                key: "👍🏽".into(),
                count: 1,
                is_own: false,
                senders: vec![other_sender.clone()],
            },
            Reaction {
                key: "🛑".into(),
                count: 1,
                is_own: true,
                senders: vec![own_sender.clone()],
            },
        ];
        expect_reactions(
            &timeline,
            &mut updates,
            false,
            &[("$reply", expected.clone()), ("$outside", vec![])],
        )
        .await;
        expect_reactions(&thread, &mut thread_updates, true, &[("$reply", expected)]).await;
        // Replaying an old remove intent is a no-op rather than adding it back.
        room_composer
            .set_reaction("$reply".into(), "👍🏽".into(), false)
            .await
            .unwrap();
        assert_eq!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.url.path().contains("/redact/"))
                .count(),
            5
        );
    }

    #[tokio::test]
    async fn account_profile_loads_without_an_open_room_or_profiles_extension() {
        for (body, name, avatar) in [
            (
                json!({"displayname":"Test Person", "avatar_url":"mxc://example.org/account"}),
                "Test Person",
                Some("mxc://example.org/account"),
            ),
            (json!({"displayname":"Test Person"}), "Test Person", None),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/_matrix/client/versions"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.11"]})),
                )
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/_matrix/client/v3/profile/@test:example.org"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
            let client = Client::builder()
                .homeserver_url(server.uri())
                .sliding_sync_version_builder(matrix_sdk::sliding_sync::VersionBuilder::Unstable)
                .build()
                .await
                .unwrap();
            client
                .matrix_auth()
                .restore_session(
                    serde_json::from_value::<MatrixSession>(json!({
                        "user_id":"@test:example.org", "device_id":"TEST", "access_token":"fake"
                    }))
                    .unwrap(),
                    Default::default(),
                )
                .await
                .unwrap();
            let (state, mut updates) = watch::channel(Model::default());
            let profile = account_profile_updates(&client, &state);
            tokio::pin!(profile);
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    _ = &mut profile => panic!("profile subscription must remain pending"),
                    result = updates.wait_for(|snapshot| {
                        snapshot.account_name == name
                            && snapshot.account_avatar_url.as_deref().map(|uri| uri.as_str()) == avatar
                    }) => { result.unwrap(); },
                }
            }).await.unwrap();
        }
    }

    #[tokio::test]
    async fn navigation_tracks_sdk_state_and_account_data_without_timelines() {
        use matrix_sdk::config::SyncSettings;
        let server = MockServer::start().await;
        let client = navigation_client(&server).await;
        let event = |kind: &str, key: &str, content: serde_json::Value| json!({"type":kind,"state_key":key,"sender":"@test:example.org","event_id":format!("${kind}-{key}"),"origin_server_ts":1,"content":content});
        let room = |name: &str, space: bool, mut extra: Vec<serde_json::Value>| {
            extra.extend([
                event(
                    "m.room.create",
                    "",
                    if space {
                        json!({"creator":"@test:example.org","type":"m.space"})
                    } else {
                        json!({"creator":"@test:example.org"})
                    },
                ),
                event(
                    "m.room.member",
                    "@test:example.org",
                    json!({"membership":"join"}),
                ),
                event("m.room.name", "", json!({"name":name})),
            ]);
            json!({"state":{"events":extra},"timeline":{"events":[],"limited":false},"account_data":{"events":[]}})
        };
        let mut conversation = room(
            "Conversation",
            false,
            vec![
                event("m.room.topic", "", json!({"topic":"Initial topic"})),
                event(
                    "m.room.pinned_events",
                    "",
                    json!({"pinned":["$cached-pin"]}),
                ),
                event(
                    "m.room.power_levels",
                    "",
                    json!({"users":{"@test:example.org":50},"state_default":100,"events":{"m.room.topic":50,"m.room.pinned_events":50}}),
                ),
            ],
        );
        conversation["account_data"] = json!({"events":[{"type":"m.tag","content":{"tags":{"m.favourite":{}}}},{"type":"m.marked_unread","content":{"unread":true}}]});
        let first = json!({"next_batch":"one","rooms":{"join":{
            "!space:example.org": room("Space",true,vec![event("m.room.avatar","",json!({"url":"mxc://example.org/space"})),event("m.space.child","!nested:example.org",json!({"via":["example.org"]}))]),
            "!nested:example.org": room("Nested",true,vec![event("m.space.child","!room:example.org",json!({"via":["example.org"]}))]),
            "!other:example.org": room("Other",true,vec![event("m.space.child","!room:example.org",json!({"via":["example.org"]}))]),
            "!room:example.org": conversation
        }},"account_data":{"events":[{"type":"m.direct","content":{"@peer:example.org":["!room:example.org"]}},{"type":"im.vector.web.settings","content":{"Spaces.allRoomsInHome":true}}]}});
        let response = Arc::new(std::sync::Mutex::new(first));
        let body = response.clone();
        Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/sync"))
            .respond_with(move |_: &wiremock::Request| {
                ResponseTemplate::new(200).set_body_json(body.lock().unwrap().clone())
            })
            .mount(&server)
            .await;
        let (state, mut snapshots) = watch::channel(Model::default());
        let watched = client.clone();
        let sync = build_sync(watched.clone()).await.unwrap();
        let task = tokio::spawn(async move { navigation_updates(&watched, &state, &sync).await });
        client
            .sync_once(SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
        let first = tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|s| {
                s.all_rooms_in_home
                    && s.spaces.len() == 3
                    && s.spaces.iter().any(|s| {
                        s.avatar_url.as_deref().map(|u| u.as_str())
                            == Some("mxc://example.org/space")
                    })
                    && s.rooms.len() == 1
                    && s.rooms[0].topic == "Initial topic"
                    && s.rooms[0].can_edit_topic
                    && s.rooms[0].can_pin
                    && s.rooms[0].can_invite
                    && s.rooms[0].pinned_events == ["$cached-pin"]
                    && s.rooms[0].favorite
                    && s.rooms[0].direct
                    && s.rooms[0].direct_user.as_deref() == Some("@peer:example.org")
                    && s.rooms[0].unread
            }),
        )
        .await
        .unwrap()
        .unwrap()
        .clone();
        let members = crate::navigation::members(
            &crate::navigation::Scope::Space("!space:example.org".into()),
            &first.spaces,
        )
        .unwrap();
        assert!(members.contains("!room:example.org"));
        assert!(first.room.is_none() && first.thread.is_none());

        let room = client
            .get_room(matrix_sdk::ruma::room_id!("!room:example.org"))
            .unwrap();
        let composer = Composer(RuntimeOwned::new(Arc::new(
            TimelineBuilder::new(&room).build().await.unwrap(),
        )));
        Mock::given(method("PUT"))
            .and(path_regex(".*/state/m.room.topic/?"))
            .and(wiremock::matchers::body_partial_json(
                json!({"topic":"Saved topic"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"event_id":"$topic"})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(".*/rooms/[^/]+/invite"))
            .and(wiremock::matchers::body_json(
                json!({"user_id":"@invite:remote.example"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        assert!(
            composer
                .clone()
                .invite_member("not a Matrix ID".into())
                .await
                .is_err()
        );
        assert!(
            composer
                .clone()
                .invite_member("@test:example.org".into())
                .await
                .unwrap_err()
                .contains("already")
        );
        composer
            .clone()
            .invite_member(" @invite:remote.example ".into())
            .await
            .unwrap();
        composer
            .clone()
            .set_topic("Saved topic".into())
            .await
            .unwrap();
        let pins = Arc::new(std::sync::Mutex::new(vec!["$existing".to_owned()]));
        let current = pins.clone();
        Mock::given(method("GET"))
            .and(path_regex(".*/state/m.room.pinned_events/?"))
            .respond_with(move |_: &wiremock::Request| {
                ResponseTemplate::new(200)
                    .set_body_json(json!({"pinned":current.lock().unwrap().clone()}))
            })
            .mount(&server)
            .await;
        let current = pins.clone();
        Mock::given(method("PUT"))
            .and(path_regex(".*/state/m.room.pinned_events/?"))
            .respond_with(move |request: &wiremock::Request| {
                let content: serde_json::Value = request.body_json().unwrap();
                *current.lock().unwrap() =
                    serde_json::from_value(content["pinned"].clone()).unwrap();
                ResponseTemplate::new(200).set_body_json(json!({"event_id":"$pins"}))
            })
            .expect(3)
            .mount(&server)
            .await;
        composer
            .clone()
            .set_message_pinned("$pin-one".into(), true)
            .await
            .unwrap();
        composer
            .clone()
            .set_message_pinned("$pin-two".into(), true)
            .await
            .unwrap();
        composer
            .clone()
            .set_message_pinned("$pin-two".into(), true)
            .await
            .unwrap();
        assert_eq!(
            *pins.lock().unwrap(),
            vec!["$existing", "$pin-one", "$pin-two"]
        );
        composer
            .clone()
            .set_message_pinned("$pin-one".into(), false)
            .await
            .unwrap();
        composer
            .clone()
            .set_message_pinned("$pin-one".into(), false)
            .await
            .unwrap();
        assert_eq!(*pins.lock().unwrap(), vec!["$existing", "$pin-two"]);
        // Global and room account-data updates must work without a room-list lifecycle transition.
        *response.lock().unwrap() = json!({"next_batch":"two","account_data":{"events":[{"type":"m.direct","content":{}},{"type":"im.vector.web.settings","content":{"Spaces.allRoomsInHome":false}}]},"rooms":{"join":{
            "!room:example.org":{"state":{"events":[event("m.room.name","",json!({"name":"Renamed"})), event("m.room.topic","",json!({"topic":""})), event("m.room.pinned_events","",json!({"pinned":["$existing","$pin-one","$pin-two"]})), event("m.room.power_levels","",json!({"users":{"@test:example.org":50},"invite":100,"state_default":50,"events":{"m.room.topic":100,"m.room.pinned_events":100}}))]},"account_data":{"events":[{"type":"m.tag","content":{"tags":{}}},{"type":"m.marked_unread","content":{"unread":false}}]}},
            "!space:example.org":{"state":{"events":[event("m.room.avatar","",json!({}))]}},
            "!other:example.org":{"state":{"events":[event("m.room.avatar","",json!({"url":"mxc://example.org/other"}))]}},
            "!nested:example.org":{"state":{"events":[event("m.space.child","!room:example.org",json!({}))]}}
        }}});
        client
            .sync_once(SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
        let updated = tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|s| {
                !s.all_rooms_in_home
                    && s.rooms.len() == 1
                    && s.spaces
                        .iter()
                        .any(|s| s.id == "!space:example.org" && s.avatar_url.is_none())
                    && s.spaces.iter().any(|s| {
                        s.id == "!other:example.org"
                            && s.avatar_url.as_deref().map(|u| u.as_str())
                                == Some("mxc://example.org/other")
                    })
                    && s.rooms[0].topic.is_empty()
                    && !s.rooms[0].can_edit_topic
                    && !s.rooms[0].can_pin
                    && !s.rooms[0].can_invite
                    && s.rooms[0].pinned_events.contains(&"$pin-two".to_owned())
                    && s.rooms[0].name == "Renamed"
                    && !s.rooms[0].favorite
                    && !s.rooms[0].direct
                    && !s.rooms[0].unread
                    && s.spaces
                        .iter()
                        .any(|s| s.id == "!nested:example.org" && s.children.is_empty())
            }),
        )
        .await
        .unwrap()
        .unwrap()
        .clone();
        assert!(
            composer
                .clone()
                .invite_member("@forbidden:remote.example".into())
                .await
                .unwrap_err()
                .contains("permission")
        );
        assert!(
            composer
                .clone()
                .set_topic("Must not be sent".into())
                .await
                .unwrap_err()
                .contains("permission")
        );
        assert!(
            composer
                .clone()
                .set_message_pinned("$forbidden".into(), true)
                .await
                .unwrap_err()
                .contains("permission")
        );
        assert!(
            composer
                .clone()
                .set_message_pinned("$existing".into(), false)
                .await
                .unwrap_err()
                .contains("permission")
        );
        assert!(
            !crate::navigation::members(
                &crate::navigation::Scope::Space("!space:example.org".into()),
                &updated.spaces
            )
            .unwrap()
            .contains("!room:example.org")
        );
        assert!(
            crate::navigation::members(
                &crate::navigation::Scope::Space("!other:example.org".into()),
                &updated.spaces
            )
            .unwrap()
            .contains("!room:example.org")
        );
        // Room tags can arrive before definitions. Unknown sections must not hide rooms.
        *response.lock().unwrap() = json!({"next_batch":"section-tags","rooms":{"join":{
            "!room:example.org":{"account_data":{"events":[{"type":"m.tag","content":{"tags":{"element.io.section.fixture":{}}}}]}}
        }}});
        client
            .sync_once(SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|s| {
                s.rooms[0].tags == ["element.io.section.fixture"]
                    && s.rooms[0].section_in(&s.sections) == "Rooms"
            }),
        )
        .await
        .unwrap()
        .unwrap();
        // Settings-only syncs (no room updates) must create, rename, reorder, and remove headers.
        for (batch, name, order, expected) in [
            (
                "section-created",
                Some("Projects"),
                json!(["element.io.section.fixture", "chats"]),
                "element.io.section.fixture",
            ),
            (
                "section-renamed",
                Some("Renamed section"),
                json!(["chats", "element.io.section.fixture"]),
                "element.io.section.fixture",
            ),
            ("section-deleted", None, json!([]), "Rooms"),
        ] {
            let definitions = name.map_or(json!({}), |name| json!({
                "element.io.section.fixture":{"tag":"element.io.section.fixture", "name":name, "spaceId":"!other:example.org"}
            }));
            let settings = json!({"RoomList.CustomSectionData":definitions, "RoomList.OrderedCustomSections":order});
            *response.lock().unwrap() = json!({"next_batch":batch,"account_data":{"events":[{
                "type":"im.vector.web.settings", "content":settings
            }]}});
            client
                .sync_once(SyncSettings::default().timeout(Duration::ZERO))
                .await
                .unwrap();
            let expected_sections = crate::navigation::sections_from_settings(&settings);
            tokio::time::timeout(
                Duration::from_secs(5),
                snapshots.wait_for(|s| {
                    *s.sections == expected_sections
                        && s.rooms[0].section_in(&s.sections) == expected
                }),
            )
            .await
            .unwrap()
            .unwrap();
        }
        // Replacement state is projected without paginating history. New room IDs
        // may omit a server, so retain the tombstone sender's server for joining.
        assert!(snapshots.borrow().rooms[0].tombstone.is_none());
        for (batch, content, replacement) in [
            (
                "upgraded",
                json!({"body":"Please continue here", "replacement_room":"!replacement"}),
                Some("!replacement"),
            ),
            (
                "empty-reason",
                json!({"body":" ", "replacement_room":"!replacement:remote.example.org"}),
                Some("!replacement:remote.example.org"),
            ),
            ("redacted-upgrade", json!({}), None),
        ] {
            let mut tombstone = event("m.room.tombstone", "", content);
            tombstone["event_id"] = json!(format!("$tombstone-{batch}"));
            tombstone["sender"] = json!("@upgrader:remote.example.org");
            if batch == "redacted-upgrade" {
                tombstone["unsigned"] = json!({"redacted_because":{
                    "type":"m.room.redaction", "event_id":"$redaction", "sender":"@test:example.org",
                    "origin_server_ts":2, "content":{}, "redacts":"$tombstone-redacted-upgrade"
                }});
            }
            *response.lock().unwrap() = json!({"next_batch":batch,"rooms":{"join":{
                "!room:example.org":{"state":{"events":[tombstone]},"timeline":{"events":[],"limited":false}}
            }}});
            client
                .sync_once(SyncSettings::default().timeout(Duration::ZERO))
                .await
                .unwrap();
            let updated = tokio::time::timeout(
                Duration::from_secs(5),
                snapshots.wait_for(|s| {
                    s.rooms[0].tombstone.as_ref().is_some_and(|t| {
                        t.replacement.as_ref().map(|r| r.room.as_str()) == replacement
                            && t.body.as_deref()
                                == (batch == "upgraded").then_some("Please continue here")
                    })
                }),
            )
            .await
            .unwrap()
            .unwrap()
            .clone();
            let tombstone = updated.rooms[0].tombstone.as_ref().unwrap();
            if let Some(address) = &tombstone.replacement {
                assert_eq!(
                    address.via,
                    [matrix_sdk::ruma::server_name!("remote.example.org")]
                );
            }
            assert_eq!(
                crate::navigation::snapshot(&client).await.unwrap().rooms[0]
                    .tombstone
                    .as_ref(),
                Some(tombstone)
            );
            assert!(updated.room.is_none() && updated.thread.is_none());
            // A composer captured before the upgrade cannot queue into the old room.
            assert!(
                composer
                    .clone()
                    .send("Retained draft".into())
                    .await
                    .unwrap_err()
                    .contains("replaced")
            );
            assert!(
                composer
                    .clone()
                    .edit_message(
                        "$old".into(),
                        "Retained edit".into(),
                        crate::composition::Format::Plain,
                        Vec::new()
                    )
                    .await
                    .unwrap_err()
                    .contains("replaced")
            );
        }
        *response.lock().unwrap() = json!({"next_batch":"three","rooms":{"leave":{"!room:example.org":{"timeline":{"events":[event("m.room.member","@test:example.org",json!({"membership":"leave"}))]}}}}});
        client
            .sync_once(SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|s| s.rooms.is_empty()),
        )
        .await
        .unwrap()
        .unwrap();
        task.abort();
        let _ = task.await;
        assert!(
            !server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|r| r.url.path().contains("/messages"))
        );
    }

    #[tokio::test]
    async fn sdk_views_switch_and_shutdown_without_ui_consumption() {
        history_fixture(false, false, 3, 3, true).await;
    }

    #[tokio::test]
    async fn unencrypted_rooms_support_history_threads_sending_and_retry() {
        history_fixture(false, false, 3, 3, false).await;
    }

    #[tokio::test]
    async fn long_threads_stop_eager_loading_and_continue_on_demand() {
        history_fixture(false, false, 1, 12, true).await;
    }

    #[tokio::test]
    async fn shutdown_cancels_pending_initial_history() {
        history_fixture(true, false, 3, 3, true).await;
    }

    #[tokio::test]
    async fn reachable_server_with_failing_sync_keeps_offline_until_real_recovery() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/_matrix/client/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.11"]})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(".*/keys/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_keys":{}, "one_time_key_counts":{"signed_curve25519":50}
            })))
            .mount(&server)
            .await;
        let healthy = Arc::new(AtomicBool::new(false));
        let failures = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(tokio::sync::Notify::new());
        let responding = healthy.clone();
        let attempts = failures.clone();
        let notified = requests.clone();
        Mock::given(method("POST"))
            .and(path("/_matrix/client/unstable/org.matrix.simplified_msc3575/sync"))
            .respond_with(move |request: &wiremock::Request| {
                if !responding.load(Ordering::SeqCst) {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    notified.notify_one();
                    return ResponseTemplate::new(400)
                        .set_delay(Duration::from_millis(40))
                        .set_body_json(json!({"errcode":"M_UNKNOWN", "error":"sync unavailable"}));
                }
                let body: serde_json::Value = request.body_json().unwrap();
                // After one successful response per sync, leave long polls pending.
                // The first real room sync establishes recovery without waiting
                // for another long poll to finish.
                let delay = if body.get("pos").is_some() {
                    Duration::from_secs(60)
                } else {
                    Duration::from_millis(40)
                };
                ResponseTemplate::new(200).set_delay(delay).set_body_json(json!({
                    "pos":"recovered", "lists":{"all_rooms":{"count":0,"ops":[]}},
                    "rooms":{}, "extensions":{"e2ee":{"device_one_time_keys_count":{"signed_curve25519":50}}}
                }))
            }).mount(&server).await;
        let client = Client::builder()
            .homeserver_url(server.uri())
            .sliding_sync_version_builder(matrix_sdk::sliding_sync::VersionBuilder::Unstable)
            .request_config(matrix_sdk::config::RequestConfig::default().retry_limit(0))
            .build()
            .await
            .unwrap();
        client
            .matrix_auth()
            .restore_session(
                serde_json::from_value::<MatrixSession>(json!({
                    "user_id":"@test:example.org", "device_id":"TEST", "access_token":"fake"
                }))
                .unwrap(),
                Default::default(),
            )
            .await
            .unwrap();
        let sync = build_sync(client.clone()).await.unwrap();
        let (control, mut selection) = watch::channel(Selection::default());
        let (state, mut snapshots) = watch::channel(Model {
            authentication: None,
            ..Model::default()
        });
        let worker = tokio::spawn(async move {
            let result = connected(&client, &sync, &mut selection, &state).await;
            crate::sso::stop_with_deadline(sync.stop(), Duration::from_secs(5))
                .await
                .unwrap();
            result.unwrap();
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|s| s.status.starts_with("Offline")),
        )
        .await
        .unwrap()
        .unwrap();
        let until = failures.load(Ordering::SeqCst) + 8;
        tokio::time::timeout(Duration::from_secs(5), async {
            while failures.load(Ordering::SeqCst) < until {
                tokio::select! {
                    _ = requests.notified() => {},
                    result = snapshots.changed() => result.unwrap(),
                }
                let snapshot = snapshots.borrow_and_update();
                assert!(
                    snapshot.status.starts_with("Offline"),
                    "{}",
                    snapshot.status
                );
                assert!(snapshot.authentication.is_none());
            }
        })
        .await
        .unwrap();
        healthy.store(true, Ordering::SeqCst);
        tokio::time::timeout(
            Duration::from_secs(6),
            snapshots.wait_for(|s| s.status == "Connected"),
        )
        .await
        .unwrap()
        .unwrap();
        control.send_modify(|s| s.shutdown = true);
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn offline_views_recover_and_can_send_without_restarting_ui() {
        history_fixture(false, true, 3, 3, true).await;
    }

    #[tokio::test]
    async fn sqlite_restart_reads_encrypted_history_offline_and_reconciles() {
        cached_restart_fixture(true).await;
    }

    #[tokio::test]
    async fn sqlite_restart_reads_unencrypted_history_offline_and_reconciles() {
        cached_restart_fixture(false).await;
    }

    async fn cached_restart_fixture(encrypted: bool) {
        use matrix_sdk::{config::SyncSettings, ruma::room_id};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        async fn open(server: &MockServer, directory: &std::path::Path) -> Client {
            let client = Client::builder()
                .cross_process_store_config(
                    matrix_sdk_common::cross_process_lock::CrossProcessLockConfig::SingleProcess,
                )
                .homeserver_url(server.uri())
                .sliding_sync_version_builder(matrix_sdk::sliding_sync::VersionBuilder::Unstable)
                .with_threading_support(matrix_sdk::ThreadingSupport::Enabled {
                    with_subscriptions: false,
                })
                .request_config(matrix_sdk::config::RequestConfig::default().retry_limit(0))
                .sqlite_store(directory, Some("test-only-cache-passphrase"))
                .build()
                .await
                .unwrap();
            client
                .matrix_auth()
                .restore_session(
                    serde_json::from_value::<MatrixSession>(json!({
                        "user_id":"@test:example.org", "device_id":"TEST", "access_token":"fake"
                    }))
                    .unwrap(),
                    Default::default(),
                )
                .await
                .unwrap();
            client
        }

        let directory = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        let online = Arc::new(AtomicBool::new(true));
        let available = online.clone();
        Mock::given(method("GET"))
            .and(path("/_matrix/client/versions"))
            .respond_with(move |_: &wiremock::Request| {
                if available.load(Ordering::SeqCst) {
                    ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.11"]}))
                } else {
                    ResponseTemplate::new(503)
                }
            })
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(".*/keys/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_keys":{}, "one_time_key_counts":{"signed_curve25519":50}
            })))
            .mount(&server)
            .await;
        let member = json!({"type":"m.room.member", "state_key":"@test:example.org",
            "sender":"@test:example.org", "event_id":"$member", "origin_server_ts":1,
            "content":{"membership":"join"}});
        let mut required_state = vec![
            member.clone(),
            json!({"type":"m.room.name", "state_key":"", "sender":"@test:example.org",
                "event_id":"$name", "origin_server_ts":1, "content":{"name":"Cached room"}}),
        ];
        if encrypted {
            required_state.push(json!({"type":"m.room.encryption", "state_key":"",
                "sender":"@test:example.org", "event_id":"$encryption", "origin_server_ts":1,
                "content":{"algorithm":"m.megolm.v1.aes-sha2"}}));
        }
        Mock::given(method("GET"))
            .and(path_regex(".*/state/m.room.encryption/?"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "errcode":"M_NOT_FOUND", "error":"No encryption event"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(".*/members"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chunk":[member]})))
            .mount(&server)
            .await;
        let initial = Arc::new(std::sync::Mutex::new(json!({"next_batch":"seed",
            "rooms":{"join":{"!room:example.org":{
                "state":{"events":required_state},
                "timeline":{"events":[], "limited":false, "prev_batch":"older"}
            }}}
        })));
        let seed = initial.clone();
        Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/sync"))
            .respond_with(move |_: &wiremock::Request| {
                ResponseTemplate::new(200).set_body_json(seed.lock().unwrap().clone())
            })
            .mount(&server)
            .await;
        let send_count = AtomicUsize::new(0);
        Mock::given(method("PUT"))
            .and(path_regex(".*/send/.*"))
            .respond_with(move |_: &wiremock::Request| {
                let id = if send_count.fetch_add(1, Ordering::SeqCst) == 0 {
                    "$cached"
                } else {
                    "$fresh"
                };
                ResponseTemplate::new(200).set_body_json(json!({"event_id":id}))
            })
            .mount(&server)
            .await;

        let first = open(&server, directory.path()).await;

        first
            .sync_once(SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
        let room = first.get_room(room_id!("!room:example.org")).unwrap();
        let timeline = TimelineBuilder::new(&room).build().await.unwrap();
        let (_, updates) = timeline.subscribe().await;
        let mut updates = Box::pin(updates);
        for body in ["Cached message", "Arrived after restart"] {
            room.send(
                matrix_sdk::ruma::events::room::message::RoomMessageEventContent::text_plain(body),
            )
            .await
            .unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        let events: Vec<_> = requests
            .iter()
            .filter(|r| r.url.path().contains("/send/"))
            .enumerate()
            .map(|(index, request)| {
                let content: serde_json::Value = request.body_json().unwrap();
                if encrypted {
                    assert!(content.get("body").is_none());
                }
                json!({"type":if encrypted {"m.room.encrypted"} else {"m.room.message"},
                    "event_id":if index == 0 {"$cached"} else {"$fresh"},
                    "sender":"@test:example.org", "origin_server_ts":index + 2,
                    "content":content})
            })
            .collect();
        assert_eq!(events.len(), 2);
        *initial.lock().unwrap() = json!({"next_batch":"cached", "rooms":{"join":{
            "!room:example.org":{"timeline":{"events":[events[0]], "limited":false}}
        }}});
        first
            .sync_once(SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if timeline.items().await.iter().any(|item| {
                    item.as_event().is_some_and(|event| {
                        event.event_id().is_some_and(|id| id.as_str() == "$cached")
                    })
                }) {
                    break;
                }
                updates.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        // Release all first-client handles; the next client must read SQLite.
        drop(updates);
        drop(timeline);
        drop(room);
        drop(first);
        online.store(false, Ordering::SeqCst);
        let cached_event = events[0].clone();
        Mock::given(method("GET"))
            .and(path_regex(".*/messages"))
            .respond_with(ResponseTemplate::new(503).set_delay(Duration::from_secs(60)))
            .mount(&server)
            .await;
        let available = online.clone();
        Mock::given(method("POST"))
            .and(path("/_matrix/client/unstable/org.matrix.simplified_msc3575/sync"))
            .respond_with(move |_: &wiremock::Request| {
                if !available.load(Ordering::SeqCst) {
                    return ResponseTemplate::new(503);
                }
                ResponseTemplate::new(200).set_delay(Duration::from_millis(50)).set_body_json(json!({
                    "pos":"reconnected", "lists":{"all_rooms":{"count":1,"ops":[
                        {"op":"SYNC","range":[0,0],"room_ids":["!room:example.org"]}
                    ]}}, "rooms":{"!room:example.org":{"name":"Cached room", "initial":true,
                        "required_state":required_state, "timeline":events, "prev_batch":"older", "num_live":1}},
                    "extensions":{"e2ee":{"device_one_time_keys_count":{"signed_curve25519":50}}}
                }))
            })
            .mount(&server)
            .await;

        let restored = open(&server, directory.path()).await;
        if encrypted {
            // Decrypt the original ciphertext with the reopened store, rather
            // than relying only on already-decrypted cached timeline content.
            let event =
                matrix_sdk::ruma::serde::Raw::from_json_string(cached_event.to_string()).unwrap();
            let decrypted = restored
                .get_room(room_id!("!room:example.org"))
                .unwrap()
                .decrypt_event(&event, None)
                .await
                .unwrap();
            let content: serde_json::Value =
                serde_json::from_str(decrypted.raw().json().get()).unwrap();
            assert_eq!(content["content"]["body"], "Cached message");
        }
        let sync = build_sync(restored.clone()).await.unwrap();
        let (control, mut selection) = watch::channel(Selection {
            room: Some((1, "!room:example.org".into())),
            ..Default::default()
        });
        let (state, mut snapshots) = watch::channel(Model::default());
        let worker = tokio::spawn(async move {
            let result = connected(&restored, &sync, &mut selection, &state).await;
            crate::sso::stop_with_deadline(sync.stop(), Duration::from_secs(5))
                .await
                .unwrap();
            result.unwrap();
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|model| {
                model.rooms.iter().any(|r| r.name == "Cached room")
                    && model.room.as_ref().is_some_and(|pane| {
                        pane.rows.iter().any(|r| {
                            r.event_id.as_deref() == Some("$cached") && r.body == "Cached message"
                        })
                    })
            }),
        )
        .await
        .unwrap()
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(15),
            snapshots.wait_for(|s| s.status.starts_with("Offline")),
        )
        .await
        .unwrap()
        .unwrap();
        online.store(true, Ordering::SeqCst);
        let model = tokio::time::timeout(
            Duration::from_secs(15),
            snapshots.wait_for(|model| {
                model.status == "Connected"
                    && model.room.as_ref().is_some_and(|pane| {
                        pane.rows.iter().any(|r| {
                            r.event_id.as_deref() == Some("$fresh")
                                && r.body == "Arrived after restart"
                        })
                    })
            }),
        )
        .await
        .unwrap()
        .unwrap()
        .clone();
        let pane = model.room.unwrap();
        assert_eq!(
            pane.rows
                .iter()
                .filter(|r| r.event_id.as_deref() == Some("$cached"))
                .count(),
            1
        );
        assert!(pane.error.is_none());
        control.send_modify(|s| s.shutdown = true);
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn missing_profile_offers_login_without_network_and_can_close() {
        let parent = tempfile::tempdir().unwrap();
        let directory = parent.path().join("new-profile");
        let (control, selection) = watch::channel(Selection::default());
        let (state, mut snapshots) = watch::channel(Model::default());
        let (_requests, login) = mpsc::channel(1);
        let path = directory.to_str().unwrap().to_owned();
        let worker = tokio::spawn(run(path, selection, state, login));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                snapshots.changed().await.unwrap();
                if matches!(
                    snapshots.borrow().authentication,
                    Some(Authentication::SignIn { .. })
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(!directory.join("store").exists());
        control.send_modify(|s| s.shutdown = true);
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(snapshots.borrow().rooms.is_empty());
    }

    #[test]
    fn terminal_sync_errors_identify_revocation_without_a_session_notification() {
        use matrix_sdk::ruma::{
            api::error::{ErrorBody, FromHttpResponseError, StandardErrorBody},
            exports::http::StatusCode,
        };

        let revoked = || {
            let body = ErrorBody::Standard(StandardErrorBody::new(
                ErrorKind::UnknownToken(Default::default()),
                "revoked fixture session".into(),
            ));
            matrix_sdk::HttpError::from(FromHttpResponseError::Server(
                body.into_error(StatusCode::UNAUTHORIZED),
            ))
            .into()
        };
        assert!(sync_rejected_session(&sync_service::Error::RoomList(
            room_list_service::Error::SlidingSync(revoked()),
        )));
        assert!(sync_rejected_session(&sync_service::Error::EncryptionSync(
            encryption_sync_service::Error::SlidingSync(revoked()),
        )));
        assert!(!sync_rejected_session(&sync_service::Error::Supervisor));
    }

    #[tokio::test]
    async fn revoked_session_is_not_treated_as_a_network_outage() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/_matrix/client/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.11"],"unstable_features":{"org.matrix.simplified_msc3575":true}})))
            .mount(&server).await;
        Mock::given(method("POST"))
            .and(path_regex(".*/keys/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"device_keys":{},"one_time_key_counts":{"signed_curve25519":50}}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST")).and(path("/_matrix/client/unstable/org.matrix.simplified_msc3575/sync"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({"errcode":"M_UNKNOWN_TOKEN","error":"revoked fixture session","soft_logout":false})))
            .mount(&server).await;
        let client = Client::builder()
            .cross_process_store_config(
                matrix_sdk_common::cross_process_lock::CrossProcessLockConfig::SingleProcess,
            )
            .homeserver_url(server.uri())
            .sliding_sync_version_builder(matrix_sdk::sliding_sync::VersionBuilder::Unstable)
            .build()
            .await
            .unwrap();
        let session: MatrixSession = serde_json::from_value(
            json!({"user_id":"@test:example.org","device_id":"TEST","access_token":"fake"}),
        )
        .unwrap();
        client
            .matrix_auth()
            .restore_session(session, Default::default())
            .await
            .unwrap();
        let sync = build_sync(client.clone()).await.unwrap();
        let (_control, mut selection) = watch::channel(Selection::default());
        let (state, _snapshots) = watch::channel(Model::default());
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            connected(&client, &sync, &mut selection, &state),
        )
        .await
        .unwrap()
        .unwrap_err();
        crate::sso::stop_with_deadline(sync.stop(), Duration::from_secs(5))
            .await
            .unwrap();
        assert!(error.is::<SignInRequired>(), "unexpected error: {error:#}");
        assert!(error.to_string().contains("Sign-in is required"));
    }

    async fn request_page(snapshots: &mut watch::Receiver<Model>, thread: bool) -> Pane {
        let pane = if thread {
            snapshots.borrow().thread.clone()
        } else {
            snapshots.borrow().room.clone()
        }
        .unwrap();
        let revision = pane.history_revision;
        pane.load_older.unwrap().try_send(revision).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                snapshots.changed().await.unwrap();
                let pane = if thread {
                    snapshots.borrow_and_update().thread.clone()
                } else {
                    snapshots.borrow_and_update().room.clone()
                }
                .unwrap();
                if pane.history_revision > revision && !matches!(pane.history, History::Loading) {
                    return pane;
                }
            }
        })
        .await
        .unwrap()
    }

    // SDK pagination completion and timeline-content publication are separate
    // events. Await the actual content, including when parsing yields to a worker.
    async fn wait_for_row(
        snapshots: &mut watch::Receiver<Model>,
        thread: bool,
        body: &str,
    ) -> Pane {
        let model = tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|model| {
                let pane = if thread { &model.thread } else { &model.room };
                pane.as_ref()
                    .is_some_and(|pane| pane.rows.iter().any(|row| row.body == body))
            }),
        )
        .await
        .unwrap()
        .unwrap()
        .clone();
        if thread {
            model.thread.unwrap()
        } else {
            model.room.unwrap()
        }
    }

    async fn history_fixture(
        cancel_history: bool,
        reconnect: bool,
        cycles: u64,
        thread_pages: usize,
        encrypted: bool,
    ) {
        let server = MockServer::start().await;
        let online = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let versions_online = online.clone();
        let sync_online = online.clone();
        let root = json!({"type":"m.room.message", "event_id":"$root", "sender":"@test:example.org", "origin_server_ts":1, "content":{"msgtype":"m.text", "body":"fixture root", "format":"org.matrix.custom.html", "formatted_body":"<p><b>fixture root</b></p>"}});
        let mut required_state = vec![
            json!({"type":"m.room.member", "state_key":"@test:example.org", "sender":"@test:example.org", "event_id":"$member", "origin_server_ts":0,"content":{"membership":"join"}}),
        ];
        if encrypted {
            required_state.push(json!({"type":"m.room.encryption","state_key":"","sender":"@test:example.org","event_id":"$encryption","origin_server_ts":0,"content":{"algorithm":"m.megolm.v1.aes-sha2"}}));
        }
        Mock::given(method("GET")).and(path("/_matrix/client/versions"))
            .respond_with(move |_: &wiremock::Request| {
                if versions_online.load(std::sync::atomic::Ordering::SeqCst) {
                    ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.11"], "unstable_features":{"org.matrix.simplified_msc3575":true}}))
                } else { ResponseTemplate::new(503).set_body_json(json!({"errcode":"M_UNKNOWN", "error":"offline fixture"})) }
            }).mount(&server).await;
        Mock::given(method("POST")).and(path("/_matrix/client/unstable/org.matrix.simplified_msc3575/sync"))
            .respond_with(move |_: &wiremock::Request| {
                if !sync_online.load(std::sync::atomic::Ordering::SeqCst) {
                    return ResponseTemplate::new(503).set_body_json(json!({"errcode":"M_UNKNOWN", "error":"offline fixture"}));
                }
                ResponseTemplate::new(200).set_delay(Duration::from_millis(50)).set_body_json(json!({
                "pos":"test-pos", "lists":{"all_rooms":{"count":1,"ops":[{"op":"SYNC","range":[0,0],"room_ids":["!room:example.org"]}]}},
                "rooms":{"!room:example.org":{"name":"Fixture", "initial":true, "is_dm":false, "joined_count":1, "invited_count":0,
                    "required_state":required_state, "timeline":[],"prev_batch":"older","num_live":0}},
                "extensions":{"e2ee":{"device_one_time_keys_count":{"signed_curve25519":50},"device_unused_fallback_key_types":["signed_curve25519"]}}
            })) }).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/keys/upload"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"one_time_key_counts":{"signed_curve25519":50}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/_matrix/client/v3/keys/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"device_keys":{}})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(".*/messages"))
            .and(query_param("from", "older"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(if cancel_history {
                        Duration::from_secs(60)
                    } else {
                        Duration::ZERO
                    })
                    .set_body_json(json!({"start":"older","end":"before-root","chunk":[root.clone()],"state":[]})),
            )
            .mount(&server)
            .await;
        let reply = json!({"type":"m.room.message", "event_id":"$hidden", "sender":"@test:example.org", "origin_server_ts":0, "content":{"msgtype":"m.text", "body":"hidden reply", "m.relates_to":{"rel_type":"m.thread","event_id":"$root","is_falling_back":true,"m.in_reply_to":{"event_id":"$root"}}}});
        Mock::given(method("GET"))
            .and(path_regex(".*/messages"))
            .and(query_param("from", "before-root"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"start":"before-root","end":"before-reply","chunk":[reply],"state":[]}),
            ))
            .mount(&server)
            .await;
        let older = json!({"type":"m.room.message", "event_id":"$old", "sender":"@test:example.org", "origin_server_ts":0, "content":{"msgtype":"m.text", "body":"older visible message"}});
        Mock::given(method("GET"))
            .and(path_regex(".*/messages"))
            .and(query_param("from", "before-reply"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"start":"before-reply","chunk":[older],"state":[]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(".*/event/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(root))
            .mount(&server)
            .await;
        let relation_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let relation_count = relation_calls.clone();
        let replies_per_page = if thread_pages > 10 { 50 } else { 5 };
        Mock::given(method("GET"))
            .and(path_regex(".*/relations/.*"))
            .respond_with(move |request: &wiremock::Request| {
                relation_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let page = request.url.query_pairs().find(|(key, _)| key == "from")
                    .map_or(0, |(_, value)| value.parse::<usize>().unwrap());
                let chunk: Vec<_> = (0..replies_per_page).map(|i| {
                    let index = page * replies_per_page + i;
                    json!({"type":"m.room.message", "event_id":format!("$thread-{index}"), "sender":"@test:example.org", "origin_server_ts":(thread_pages * replies_per_page - index + 10), "content":{"msgtype":"m.text", "body":format!("thread history {index}"), "m.relates_to":{"rel_type":"m.thread","event_id":"$root","is_falling_back":true,"m.in_reply_to":{"event_id":"$root"}}}})
                }).collect();
                let mut response = json!({"chunk":chunk});
                if page + 1 < thread_pages {
                    response["next_batch"] = json!((page + 1).to_string());
                }
                ResponseTemplate::new(200).set_body_json(response)
            })
            .mount(&server)
            .await;
        Mock::given(method("GET")).and(path_regex(".*/members"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chunk":[{"type":"m.room.member","state_key":"@test:example.org","sender":"@test:example.org","event_id":"$member","origin_server_ts":0,"content":{"membership":"join"}}]})))
            .mount(&server).await;
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let send_attempts = attempts.clone();
        let sends_online = online.clone();
        let send_type = if encrypted {
            "m.room.encrypted"
        } else {
            "m.room.message"
        };
        Mock::given(method("PUT"))
            .and(path_regex(format!(".*/send/{send_type}/.*")))
            .respond_with(move |_: &wiremock::Request| {
                if !sends_online.load(std::sync::atomic::Ordering::SeqCst) {
                    return ResponseTemplate::new(503)
                        .set_body_json(json!({"errcode":"M_UNKNOWN", "error":"offline fixture"}));
                }
                let attempt = send_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if attempt == 0 {
                    ResponseTemplate::new(403)
                        .set_body_json(json!({"errcode":"M_FORBIDDEN","error":"test send failure"}))
                } else {
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"event_id":format!("$sent{attempt}")}))
                }
            })
            .mount(&server)
            .await;
        let client = Client::builder()
            .cross_process_store_config(
                matrix_sdk_common::cross_process_lock::CrossProcessLockConfig::SingleProcess,
            )
            .homeserver_url(server.uri())
            .request_config(matrix_sdk::config::RequestConfig::default().retry_limit(0))
            .with_threading_support(matrix_sdk::ThreadingSupport::Enabled {
                with_subscriptions: false,
            })
            .build()
            .await
            .unwrap();
        let session: MatrixSession = serde_json::from_value(
            json!({"user_id":"@test:example.org","device_id":"TEST","access_token":"fake"}),
        )
        .unwrap();
        client
            .matrix_auth()
            .restore_session(session, Default::default())
            .await
            .unwrap();
        let sync = build_sync(client.clone()).await.unwrap();
        crate::sso::start_and_wait(&sync).await.unwrap();
        let (navigation, mut selections) = watch::channel(Selection::default());
        let diagnostics = Arc::new(crate::diagnostics::Diagnostics::new(true));
        let (state, mut snapshots) = watch::channel(Model {
            diagnostics: diagnostics.clone(),
            ..Model::default()
        });
        let worker = tokio::spawn(async move {
            let result = connected(&client, &sync, &mut selections, &state).await;
            crate::sso::stop_with_deadline(sync.stop(), Duration::from_secs(5))
                .await
                .unwrap();
            result.unwrap();
        });
        if cancel_history {
            navigation.send_modify(|s| s.room = Some((1, "!room:example.org".into())));
            tokio::time::timeout(
                Duration::from_secs(5),
                snapshots.wait_for(|s| {
                    s.room
                        .as_ref()
                        .is_some_and(|p| matches!(p.history, History::Loading))
                }),
            )
            .await
            .unwrap()
            .unwrap();
            navigation.send_modify(|s| s.shutdown = true);
            tokio::time::timeout(Duration::from_secs(2), worker)
                .await
                .unwrap()
                .unwrap();
            return;
        }
        for generation in 1..=cycles {
            navigation.send_replace(Selection {
                room: Some((generation, "!room:example.org".into())),
                ..Default::default()
            });
            let model = tokio::time::timeout(
                Duration::from_secs(5),
                snapshots.wait_for(|s| {
                    s.room.as_ref().is_some_and(|p| {
                        p.generation == generation
                            && !matches!(p.history, History::Loading)
                            && p.rows.iter().any(|row| row.body == "fixture root")
                    })
                }),
            )
            .await
            .unwrap()
            .unwrap()
            .clone();
            let pane = model.room.unwrap();
            assert!(pane.error.is_none(), "{:?}", pane.error);
            let root_document = pane
                .rows
                .iter()
                .find(|r| r.body == "fixture root")
                .unwrap()
                .formatted
                .clone()
                .expect("formatted SDK content reaches the UI snapshot");
            assert!(root_document.blocks[0].runs[0].style.bold);
            if generation == 1 {
                request_page(&mut snapshots, false).await;
                let page = wait_for_row(&mut snapshots, false, "hidden reply").await;
                assert!(matches!(page.history, History::Ready));
                let cached = page
                    .rows
                    .iter()
                    .find(|r| r.body == "fixture root")
                    .unwrap()
                    .formatted
                    .as_ref()
                    .unwrap();
                assert!(
                    Arc::ptr_eq(&root_document, cached),
                    "unchanged HTML reuses its parsed document"
                );
                let reply = page.rows.iter().find(|r| r.body == "hidden reply").unwrap();
                assert_eq!(reply.thread_root.as_deref(), Some("$root"));
                assert!(!reply.is_live, "paginated replies must not count as new");
                assert!(reply.is_own);
                assert!(
                    page.load_older.is_some(),
                    "a reply-only page must allow further pagination"
                );
                request_page(&mut snapshots, false).await;
                let page = wait_for_row(&mut snapshots, false, "older visible message").await;
                assert!(matches!(page.history, History::End));
                assert!(page.load_older.is_none());
            }
            navigation.send_modify(|s| s.thread = Some((generation, "$root".into())));
            let model = tokio::time::timeout(
                Duration::from_secs(5),
                snapshots.wait_for(|s| {
                    s.thread.as_ref().is_some_and(|p| {
                        p.generation == generation && !matches!(p.history, History::Loading)
                    })
                }),
            )
            .await
            .unwrap()
            .unwrap()
            .clone();
            let thread_pane = model.thread.unwrap();
            assert!(thread_pane.error.is_none());
            if generation == 1 {
                assert_eq!(
                    relation_calls.load(std::sync::atomic::Ordering::SeqCst),
                    thread_pages.min(10)
                );
                if thread_pages > 10 {
                    assert!(matches!(thread_pane.history, History::Ready));
                    let page = request_page(&mut snapshots, true).await;
                    assert!(matches!(page.history, History::Ready));
                    let page = request_page(&mut snapshots, true).await;
                    assert!(matches!(page.history, History::End));
                } else {
                    assert!(matches!(thread_pane.history, History::End));
                }
                tokio::time::timeout(
                    Duration::from_secs(5),
                    snapshots.wait_for(|s| {
                        s.thread.as_ref().is_some_and(|p| {
                            p.rows
                                .iter()
                                .filter(|r| r.body.starts_with("thread history "))
                                .count()
                                == thread_pages * replies_per_page
                        })
                    }),
                )
                .await
                .unwrap()
                .unwrap();
                let room_composer = snapshots
                    .borrow()
                    .room
                    .as_ref()
                    .unwrap()
                    .composer
                    .clone()
                    .unwrap();
                room_composer
                    .send("room **send** fixture".into())
                    .await
                    .unwrap();
                let failed = tokio::time::timeout(
                    Duration::from_secs(10),
                    snapshots.wait_for(|s| {
                        s.room.as_ref().is_some_and(|p| {
                            p.rows
                                .iter()
                                .any(|r| r.body == "room **send** fixture" && r.retry.is_some())
                        })
                    }),
                )
                .await
                .unwrap()
                .unwrap()
                .clone();
                let retry = failed
                    .room
                    .unwrap()
                    .rows
                    .iter()
                    .find_map(|r| r.retry.clone())
                    .unwrap();
                retry.retry().await.unwrap();
                tokio::time::timeout(
                    Duration::from_secs(10),
                    snapshots.wait_for(|s| {
                        s.room.as_ref().is_some_and(|p| {
                            p.rows.iter().any(|r| {
                                r.body == "room **send** fixture" && r.send_state == "Sent"
                            })
                        })
                    }),
                )
                .await
                .unwrap()
                .unwrap();
                let thread_composer = thread_pane.composer.clone().unwrap();
                let decrypt_room = thread_composer.0.room().clone();
                thread_composer
                    .send("thread **send** fixture".into())
                    .await
                    .unwrap();
                tokio::time::timeout(
                    Duration::from_secs(10),
                    snapshots.wait_for(|s| {
                        s.thread.as_ref().is_some_and(|p| {
                            p.rows.iter().any(|r| {
                                r.body == "thread **send** fixture" && r.send_state == "Sent"
                            })
                        })
                    }),
                )
                .await
                .unwrap()
                .unwrap();
                let requests = server.received_requests().await.unwrap();
                let sends: Vec<_> = requests
                    .iter()
                    .filter(|r| r.url.path().contains("/send/"))
                    .collect();
                assert_eq!(
                    sends.len(),
                    3,
                    "failed send, same-transaction retry, then thread send"
                );
                assert_eq!(sends[0].url.path(), sends[1].url.path());
                for (request, threaded) in [(sends[1], false), (sends[2], true)] {
                    assert!(request.url.path().contains(&format!("/send/{send_type}/")));
                    let content: serde_json::Value = request.body_json().unwrap();
                    let content = if encrypted {
                        assert!(
                            content.get("body").is_none(),
                            "message must be encrypted on the wire"
                        );
                        let event = matrix_sdk::ruma::serde::Raw::from_json_string(json!({"type":"m.room.encrypted", "event_id":if threaded {"$sent2"} else {"$sent1"}, "sender":"@test:example.org", "origin_server_ts":2, "content":content}).to_string()).unwrap();
                        let decrypted = decrypt_room.decrypt_event(&event, None).await.unwrap();
                        let json: serde_json::Value =
                            serde_json::from_str(decrypted.raw().json().get()).unwrap();
                        json["content"].clone()
                    } else {
                        content
                    };
                    assert_eq!(
                        content["body"],
                        if threaded {
                            "thread **send** fixture"
                        } else {
                            "room **send** fixture"
                        }
                    );
                    assert_eq!(content["format"], "org.matrix.custom.html");
                    assert!(
                        content["formatted_body"]
                            .as_str()
                            .unwrap()
                            .contains("<strong>send</strong>")
                    );
                    if threaded {
                        assert_eq!(content["m.relates_to"]["rel_type"], "m.thread");
                        assert_eq!(content["m.relates_to"]["event_id"], "$root");
                    } else {
                        assert!(content.get("m.relates_to").is_none());
                    }
                }
            }
            drop(thread_pane);
            navigation.send_modify(|s| s.thread = None);
            let model = tokio::time::timeout(
                Duration::from_secs(5),
                snapshots.wait_for(|s| s.thread.is_none()),
            )
            .await
            .unwrap()
            .unwrap()
            .clone();
            assert_eq!(model.room.unwrap().generation, generation);
            assert_eq!(diagnostics.snapshot()["active_views"], json!([1, 0]));
            assert_eq!(diagnostics.snapshot()["peak_views"], json!([1, 1]));
            // Old GUI snapshots can retain timelines; release our snapshots before checking.
            drop(pane);
            assert_eq!(diagnostics.snapshot()["live_timelines"], 1);
        }
        if reconnect {
            online.store(false, std::sync::atomic::Ordering::SeqCst);
            let offline = tokio::time::timeout(
                Duration::from_secs(15),
                snapshots.wait_for(|s| s.status.starts_with("Offline")),
            )
            .await
            .unwrap()
            .unwrap()
            .clone();
            assert!(
                !worker.is_finished(),
                "offline must not terminate the UI backend"
            );
            let pane = offline.room.unwrap();
            assert_eq!(pane.generation, 3);
            pane.composer
                .unwrap()
                .send("queued during outage".into())
                .await
                .unwrap();
            let failed = tokio::time::timeout(
                Duration::from_secs(20),
                snapshots.wait_for(|s| {
                    s.room.as_ref().is_some_and(|p| {
                        p.rows
                            .iter()
                            .any(|r| r.body == "queued during outage" && r.retry.is_some())
                    })
                }),
            )
            .await
            .unwrap()
            .unwrap()
            .clone();
            let retry = failed
                .room
                .unwrap()
                .rows
                .iter()
                .find(|r| r.body == "queued during outage")
                .unwrap()
                .retry
                .clone()
                .unwrap();
            online.store(true, std::sync::atomic::Ordering::SeqCst);
            tokio::time::timeout(
                Duration::from_secs(20),
                snapshots.wait_for(|s| s.status == "Connected"),
            )
            .await
            .unwrap()
            .unwrap();
            retry.retry().await.unwrap();
            tokio::time::timeout(
                Duration::from_secs(15),
                snapshots.wait_for(|s| {
                    s.room.as_ref().is_some_and(|p| {
                        p.rows
                            .iter()
                            .any(|r| r.body == "queued during outage" && r.send_state == "Sent")
                    })
                }),
            )
            .await
            .unwrap()
            .unwrap();
            let composer = snapshots
                .borrow()
                .room
                .as_ref()
                .unwrap()
                .composer
                .clone()
                .unwrap();
            composer.send("after reconnect".into()).await.unwrap();
            tokio::time::timeout(
                Duration::from_secs(15),
                snapshots.wait_for(|s| {
                    s.room.as_ref().is_some_and(|p| {
                        p.rows
                            .iter()
                            .any(|r| r.body == "after reconnect" && r.send_state == "Sent")
                    })
                }),
            )
            .await
            .unwrap()
            .unwrap();
            // A second outage verifies shutdown interrupts SDK offline probes.
            online.store(false, std::sync::atomic::Ordering::SeqCst);
            tokio::time::timeout(
                Duration::from_secs(15),
                snapshots.wait_for(|s| s.status.starts_with("Offline")),
            )
            .await
            .unwrap()
            .unwrap();
        }
        // A UI that stops draining snapshots cannot block navigation or shutdown.
        navigation.send_modify(|s| s.shutdown = true);
        tokio::time::timeout(Duration::from_secs(6), worker)
            .await
            .unwrap()
            .unwrap();
        drop(snapshots);
        assert_eq!(diagnostics.snapshot()["active_views"], json!([0, 0]));
        assert_eq!(diagnostics.snapshot()["live_timelines"], 0);
        assert_eq!(
            diagnostics.snapshot()["view_starts"],
            json!([cycles, cycles])
        );
    }

    #[tokio::test]
    #[ignore = "100-cycle SDK lifecycle stress check; run explicitly"]
    async fn repeated_navigation_releases_timelines() {
        history_fixture(false, false, 100, 1, true).await;
    }
}

#[cfg(test)]
#[path = "connected/attachments_tests.rs"]
mod attachments_tests;

#[cfg(test)]
mod sign_in_cancellation_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn cancellation_waits_for_admitted_cleanup_and_rejects_queued_submissions() {
        let cancel = CancellationToken::new();
        let (sender, mut receiver) = mpsc::channel(4);
        sender
            .send(LoginRequest::SignIn {
                homeserver: "https://stale.invalid".into(),
                method: crate::session::LoginMethod::Browser,
            })
            .await
            .unwrap();
        sender.send(LoginRequest::Cancel).await.unwrap();
        let (_selection_sender, mut selection) = watch::channel(Selection::default());
        let finished = AtomicBool::new(false);
        let attempt = async {
            cancel.cancelled().await;
            // An admitted keyring operation may complete after cancellation.
            tokio::task::yield_now().await;
            finished.store(true, Ordering::SeqCst);
            Err(crate::session::SignInCancelled.into())
        };
        let error = await_sign_in(
            attempt,
            &cancel,
            &mut receiver,
            &mut selection,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(error.is::<crate::session::SignInCancelled>());
        assert!(finished.load(Ordering::SeqCst));
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn cancellation_cannot_abandon_a_successfully_authenticated_session() {
        let cancel = CancellationToken::new();
        let (sender, mut receiver) = mpsc::channel(1);
        sender.send(LoginRequest::Cancel).await.unwrap();
        let (_selection_sender, mut selection) = watch::channel(Selection::default());
        let persisted = AtomicBool::new(false);
        let attempt = async {
            cancel.cancelled().await;
            tokio::task::yield_now().await;
            persisted.store(true, Ordering::SeqCst);
            Ok(())
        };
        await_sign_in(
            attempt,
            &cancel,
            &mut receiver,
            &mut selection,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(persisted.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn timeout_requests_cooperative_cancellation_before_reporting_expiry() {
        let cancel = CancellationToken::new();
        let (_sender, mut receiver) = mpsc::channel(1);
        let (_selection_sender, mut selection) = watch::channel(Selection::default());
        let attempt = async {
            cancel.cancelled().await;
            tokio::task::yield_now().await;
            Err(crate::session::SignInCancelled.into())
        };
        let error = await_sign_in(
            attempt,
            &cancel,
            &mut receiver,
            &mut selection,
            Duration::ZERO,
        )
        .await
        .unwrap_err();
        assert!(error.is::<SignInTimedOut>());
    }
}
