//! One connection owns the SDK's complete room-list subscription set.
use std::{collections::BTreeSet, future::pending, sync::Arc};

use matrix_sdk::{Client, ruma::OwnedRoomId};
use matrix_sdk_ui::room_list_service::RoomListService;
use tokio::sync::watch;

use super::Selection;

type Rooms = BTreeSet<OwnedRoomId>;

pub(super) fn displayed_rooms(client: &Client, selection: &Selection) -> anyhow::Result<Rooms> {
    let mut rooms: Rooms = selection
        .bookmark_rooms
        .iter()
        .filter_map(|room| room.parse::<OwnedRoomId>().ok())
        .filter(|id| {
            client
                .get_room(id)
                .is_none_or(|room| !crate::bookmarks::is_bookmarks_room(&room))
        })
        .collect();
    if let Some((_, room)) = &selection.room {
        rooms.insert(room.parse()?);
    }
    Ok(rooms)
}

struct Demand {
    displayed: watch::Receiver<Rooms>,
    storage: Option<watch::Receiver<Option<OwnedRoomId>>>,
}

impl Demand {
    async fn next(&mut self, applied: &Rooms) -> Option<Rooms> {
        loop {
            let mut rooms = self.displayed.borrow_and_update().clone();
            if let Some(storage) = &mut self.storage {
                rooms.extend(storage.borrow_and_update().iter().cloned());
            }
            if &rooms != applied {
                return Some(rooms);
            }
            tokio::select! {
                result = self.displayed.changed() => result.ok()?,
                result = async {
                    match &mut self.storage {
                        Some(storage) => storage.changed().await,
                        None => pending().await,
                    }
                } => if result.is_err() { self.storage = None; }
            }
        }
    }
}

struct Applied {
    room_list: Arc<RoomListService>,
    rooms: Rooms,
}

impl Drop for Applied {
    fn drop(&mut self) {
        let ids: Vec<_> = self.rooms.iter().map(|room| room.as_ref()).collect();
        self.room_list.remove_room_subscriptions(&ids);
    }
}

pub(super) async fn run(
    room_list: Arc<RoomListService>,
    displayed: watch::Receiver<Rooms>,
    storage: Option<watch::Receiver<Option<OwnedRoomId>>>,
) {
    let mut demand = Demand { displayed, storage };
    let mut applied = Applied {
        room_list,
        rooms: Rooms::new(),
    };
    while let Some(rooms) = demand.next(&applied.rooms).await {
        let ids: Vec<_> = rooms.iter().map(|room| room.as_ref()).collect();
        // Changes arriving during this call are retained by the two watch channels.
        // The SDK replaces its set synchronously after its final await.
        applied.room_list.set_room_subscriptions(&ids).await;
        applied.rooms = rooms;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::futures::FutureExt;
    use matrix_sdk::ruma::room_id;

    #[tokio::test]
    async fn subscriptions_preserve_every_owner_and_coalesce_changes_during_an_update() {
        let open = room_id!("!open:example.org").to_owned();
        let preview = room_id!("!preview:example.org").to_owned();
        let saved = room_id!("!saved:example.org").to_owned();
        let replacement = room_id!("!new-saved:example.org").to_owned();
        let (display, displayed) = watch::channel(Rooms::from([open.clone()]));
        let (storage, requested) = watch::channel(None);
        let mut demand = Demand {
            displayed,
            storage: Some(requested),
        };

        let first = demand.next(&Rooms::new()).await.unwrap();
        assert_eq!(first, Rooms::from([open.clone()]));
        // Simulate demand arriving while the owner is still applying the first set.
        storage.send_replace(Some(saved.clone()));
        display.send_replace(Rooms::from([open.clone(), preview.clone()]));
        let combined = demand.next(&first).await.unwrap();
        assert_eq!(
            combined,
            Rooms::from([open.clone(), preview.clone(), saved.clone()])
        );

        // Closing the preview removes just its room. Storage may also be displayed.
        display.send_replace(Rooms::from([open.clone(), saved.clone()]));
        let both = demand.next(&combined).await.unwrap();
        assert_eq!(both, Rooms::from([open.clone(), saved.clone()]));
        storage.send_replace(None);
        assert!(demand.next(&both).now_or_never().is_none());

        storage.send_replace(Some(replacement.clone()));
        display.send_replace(Rooms::from([open.clone()]));
        let switched = demand.next(&both).await.unwrap();
        assert_eq!(switched, Rooms::from([open.clone(), replacement]));
        storage.send_replace(None);
        assert_eq!(demand.next(&switched).await.unwrap(), Rooms::from([open]));
    }
}
