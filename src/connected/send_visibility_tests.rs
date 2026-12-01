//! Offline checks of outgoing echoes and live arrivals without room navigation.
use super::*;
use matrix_sdk::{authentication::matrix::MatrixSession, config::SyncSettings};
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path, path_regex},
};

#[tokio::test]
async fn sent_message_remains_visible_before_and_after_remote_echo() {
    check_visibility(false, Traffic::Outgoing).await;
}

#[tokio::test]
async fn sqlite_sliding_sync_keeps_regular_sends_visible_without_navigation() {
    check_visibility(true, Traffic::Outgoing).await;
}

#[tokio::test]
async fn incoming_messages_remain_visible_without_navigation() {
    check_visibility(false, Traffic::Incoming).await;
}

#[tokio::test]
async fn sqlite_sliding_sync_keeps_incoming_messages_visible_without_navigation() {
    check_visibility(true, Traffic::Incoming).await;
}

enum Traffic {
    Outgoing,
    Incoming,
}

async fn check_visibility(persistent_sliding_sync: bool, traffic: Traffic) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/_matrix/client/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.11"]})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(".*/state/m.room.encryption/?"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "errcode":"M_NOT_FOUND", "error":"Not encrypted"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(".*/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chunk":[], "start":"end"})))
        .mount(&server)
        .await;
    let response = Arc::new(std::sync::Mutex::new(json!({
        "next_batch":"one", "rooms":{"join":{"!room:example.org":{
            "state":{"events":[
                {"type":"m.room.create","state_key":"","sender":"@test:example.org","event_id":"$create","origin_server_ts":0,"content":{"creator":"@test:example.org","room_version":"10"}},
                {"type":"m.room.member","state_key":"@test:example.org","sender":"@test:example.org","event_id":"$member","origin_server_ts":1,"content":{"membership":"join"}}
            ]},
            "timeline":{"events":[],"limited":false}
        }}}
    })));
    let sync_response = response.clone();
    Mock::given(method("GET"))
        .and(path("/_matrix/client/v3/sync"))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200).set_body_json(sync_response.lock().unwrap().clone())
        })
        .mount(&server)
        .await;
    let sync_response = response.clone();
    Mock::given(method("POST"))
        .and(path("/_matrix/client/unstable/org.matrix.simplified_msc3575/sync"))
        .respond_with(move |_: &wiremock::Request| {
            let response = sync_response.lock().unwrap();
            let room = &response["rooms"]["join"]["!room:example.org"];
            ResponseTemplate::new(200).set_delay(Duration::from_millis(50)).set_body_json(json!({
                "pos":response["next_batch"],
                "lists":{"all_rooms":{"count":1,"ops":[{"op":"SYNC","range":[0,0],"room_ids":["!room:example.org"]}]}},
                "rooms":{"!room:example.org":{
                    "name":"Fixture", "initial":true,"is_dm":false,"joined_count":1,"invited_count":0,
                    "required_state":room["state"]["events"].as_array().cloned().unwrap_or_default(),
                    "timeline":room["timeline"]["events"],"limited":false,"num_live":room["timeline"]["events"].as_array().unwrap().len()
                }},
                "extensions":{"e2ee":{"device_one_time_keys_count":{"signed_curve25519":50},"device_unused_fallback_key_types":["signed_curve25519"]}}
            }))
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/_matrix/client/v3/keys/upload"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"one_time_key_counts":{"signed_curve25519":50}})),
        )
        .mount(&server)
        .await;
    let (sent, mut sends) = mpsc::unbounded_channel();
    Mock::given(method("PUT"))
        .and(path_regex(".*/send/m.room.message/.*"))
        .respond_with(move |request: &wiremock::Request| {
            let transaction = request.url.path_segments().unwrap().next_back().unwrap();
            sent.send(transaction.to_owned()).unwrap();
            let response = ResponseTemplate::new(200)
                .set_body_json(json!({"event_id":format!("$sent-{transaction}")}));
            if request.body_json::<serde_json::Value>().unwrap()["body"] == "Outgoing fixture 0" {
                response
            } else {
                response.set_delay(Duration::from_secs(1))
            }
        })
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().unwrap();
    let mut builder = Client::builder()
        .homeserver_url(server.uri())
        .request_config(matrix_sdk::config::RequestConfig::default().retry_limit(0))
        .sliding_sync_version_builder(matrix_sdk::sliding_sync::VersionBuilder::Native)
        .cross_process_store_config(
            matrix_sdk_common::cross_process_lock::CrossProcessLockConfig::SingleProcess,
        );
    if persistent_sliding_sync {
        builder = builder.sqlite_store(directory.path(), Some("fixture-only-passphrase"));
    }
    let client = builder.build().await.unwrap();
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
    client.event_cache().subscribe().unwrap();
    let sync = if persistent_sliding_sync {
        let sync = build_sync(client.clone()).await.unwrap();
        crate::sso::start_and_wait(&sync).await.unwrap();
        Some(sync)
    } else {
        client
            .sync_once(SyncSettings::default().timeout(Duration::ZERO))
            .await
            .unwrap();
        None
    };
    let (control, mut selection) = watch::channel(Selection {
        room: Some((1, "!room:example.org".into())),
        ..Default::default()
    });
    let (state, mut snapshots) = watch::channel(Model::default());
    let worker_client = client.clone();
    let worker = tokio::spawn(async move {
        if let Some(sync) = sync {
            connected(&worker_client, &sync, &mut selection, &state)
                .await
                .unwrap();
            crate::sso::stop_with_deadline(sync.stop(), Duration::from_secs(5))
                .await
                .unwrap();
        } else {
            view(
                worker_client,
                "!room:example.org".into(),
                None,
                1,
                state,
                selection,
            )
            .await;
        }
    });
    let model = tokio::time::timeout(
        Duration::from_secs(5),
        snapshots.wait_for(|model| {
            model.room.as_ref().is_some_and(|pane| {
                pane.composer.is_some() && !matches!(pane.history, History::Loading)
            })
        }),
    )
    .await
    .unwrap()
    .unwrap()
    .clone();
    let composer = model.room.unwrap().composer.unwrap();
    if matches!(traffic, Traffic::Incoming) {
        check_incoming(
            &client,
            &response,
            &control,
            &mut snapshots,
            persistent_sliding_sync,
        )
        .await;
    } else {
        for index in 0..3 {
            let body = format!("Outgoing fixture {index}");
            composer.clone().send(body.clone()).await.unwrap();
            let transaction = tokio::time::timeout(Duration::from_secs(5), sends.recv())
                .await
                .unwrap()
                .unwrap();
            tokio::time::timeout(
                Duration::from_secs(5),
                snapshots.wait_for(|model| {
                    model.room.as_ref().is_some_and(|pane| {
                        pane.rows
                            .iter()
                            .any(|row| row.body == body && (index != 0 || row.send_state == "Sent"))
                    })
                }),
            )
            .await
            .expect("successful send must appear without navigating")
            .unwrap();
            *response.lock().unwrap() = json!({
                "next_batch":format!("echo-{index}"),"rooms":{"join":{"!room:example.org":{
                    "timeline":{"limited":false,"events":[{
                        "type":"m.room.message","event_id":format!("$sent-{transaction}"),
                        "sender":"@test:example.org","origin_server_ts":100+index,
                        "unsigned":if index == 2 { json!({}) } else { json!({"transaction_id":transaction}) },
                        "content":{"msgtype":"m.text","body":body}
                    }]}
                }}}
            });
            if !persistent_sliding_sync {
                client
                    .sync_once(SyncSettings::default().timeout(Duration::ZERO))
                    .await
                    .unwrap();
            }
            tokio::time::timeout(
                Duration::from_secs(5),
                snapshots.wait_for(|model| {
                    model.room.as_ref().is_some_and(|pane| {
                        pane.rows.iter().any(|row| row.body == body && row.is_live)
                    })
                }),
            )
            .await
            .expect("synced echo must remain visible without navigating")
            .unwrap();
            // Without a transaction ID the SDK may briefly retain both echoes until
            // the send response identifies the matching event.
            tokio::time::timeout(
                Duration::from_secs(5),
                snapshots.wait_for(|model| {
                    model.room.as_ref().is_some_and(|pane| {
                        pane.rows.len() == usize::try_from(index + 1).unwrap()
                            && pane.rows.iter().filter(|row| row.body == body).count() == 1
                    })
                }),
            )
            .await
            .expect("local and remote echoes must converge to one row")
            .unwrap();
        }
    }
    control.send_modify(|selection| selection.shutdown = true);
    tokio::time::timeout(Duration::from_secs(6), worker)
        .await
        .unwrap()
        .unwrap();
}

async fn check_incoming(
    client: &Client,
    response: &std::sync::Mutex<serde_json::Value>,
    control: &watch::Sender<Selection>,
    snapshots: &mut watch::Receiver<Model>,
    persistent_sliding_sync: bool,
) {
    let mut received = 0;
    for batch in 0..24 {
        // Focus changes wake the session worker without replacing the room view.
        control.send_modify(|selection| selection.conversation_visible = batch % 2 == 0);
        let count = if batch == 23 { 64 } else { 1 };
        let events: Vec<_> = (received..received + count)
            .map(|index| {
                json!({
                    "type":"m.room.message", "event_id":format!("$incoming-{index}"),
                    // Include another own device as well as messages from a peer.
                    "sender":if index % 2 == 0 { "@test:example.org" } else { "@peer:example.org" },
                    "origin_server_ts":100 + index,
                    "content":{"msgtype":"m.text","body":format!("Incoming fixture {index}")}
                })
            })
            .collect();
        received += count;
        let latest = format!("$incoming-{}", received - 1);
        *response.lock().unwrap() = json!({
            "next_batch":format!("incoming-{batch}"), "rooms":{"join":{"!room:example.org":{
                "timeline":{"limited":false,"events":events}
            }}}
        });
        if !persistent_sliding_sync {
            client
                .sync_once(SyncSettings::default().timeout(Duration::ZERO))
                .await
                .unwrap();
        }
        let model = tokio::time::timeout(
            Duration::from_secs(5),
            snapshots.wait_for(|model| {
                model.room.as_ref().is_some_and(|pane| {
                    pane.rows
                        .iter()
                        .any(|row| row.event_id.as_deref() == Some(&latest))
                })
            }),
        )
        .await
        .expect("incoming messages must reach the open room without navigating")
        .unwrap();
        let pane = model.room.as_ref().unwrap();
        assert_eq!(pane.generation, 1);
        assert!(pane.error.is_none());
        assert_eq!(pane.rows.len(), received);
        for index in 0..received {
            let id = format!("$incoming-{index}");
            let row = pane
                .rows
                .iter()
                .find(|row| row.event_id.as_deref() == Some(&id))
                .unwrap();
            assert_eq!(row.body, format!("Incoming fixture {index}"));
            assert_eq!(row.is_own, index % 2 == 0);
        }
    }
}
