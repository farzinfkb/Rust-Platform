//! Calls for media, albums, chats and connected accounts, against a local server.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use std::time::Duration;

use common::{Req, err, message, ok, spawn, spawn_delayed};
use kit_telegram::{
    AlbumItem, AlbumKind, ChatRef, EditMessageCaption, EditMessageText, InputFile, PostStory,
    SendAlbum, SendContext, SendMedia, SendMessage, StoryContent, StoryPeriod, TelegramError,
};
use serde_json::{Value, json};

fn upload(data: &[u8]) -> InputFile {
    InputFile::Upload {
        filename: "a.bin".into(),
        mime: "application/octet-stream".into(),
        data: data.to_vec(),
    }
}

/// The text of the part `name` of a form.
fn part(r: &Req, name: &str) -> String {
    let body = String::from_utf8_lossy(&r.body).into_owned();
    let (_, rest) = body
        .split_once(&format!("name=\"{name}\""))
        .unwrap_or_else(|| panic!("no part {name}"));
    let (_, value) = rest.split_once("\r\n\r\n").unwrap();
    value.split("\r\n--").next().unwrap().to_owned()
}

/// A handler with many calls holds room for each, so what waits for the network must not be in them.
#[tokio::test]
async fn a_call_holds_little_of_the_stack_of_its_caller() {
    let mock = spawn(|_| ok(message(7, 1))).await;
    let c = mock.client();
    let (text, edit) = (SendMessage::new(7, "x"), EditMessageText::new(7, 1, "x"));
    let photo = SendMedia::new(7, upload(b"z"));
    for (call, held) in [
        ("send_message", size_of_val(&c.send_message(&text))),
        (
            "edit_message_text",
            size_of_val(&c.edit_message_text(&edit)),
        ),
        ("send_photo", size_of_val(&c.send_photo(&photo))),
        ("download", size_of_val(&c.download("f", 1))),
    ] {
        assert!(held <= 1024, "{call}: {held}");
    }
}

#[tokio::test]
async fn an_answer_names_its_message_topic_and_account() {
    let mock = spawn(|_| ok(message(7, 1))).await;
    let context = SendContext::new().reply_to(5).topic(3).business("c1");
    let c = mock.client();
    c.send_message(&SendMessage::new(7, "x").context(context.clone()))
        .await
        .unwrap();
    c.send_photo(&SendMedia::new(7, InputFile::FileId("f".into())).context(context.clone()))
        .await
        .unwrap();
    c.send_photo(&SendMedia::new(7, upload(b"z")).context(context))
        .await
        .unwrap();
    c.send_message(&SendMessage::new(7, "x")).await.unwrap();

    let r = mock.requests();
    let reply = json!({"message_id": 5, "allow_sending_without_reply": true});
    for j in [r[0].json(), r[1].json()] {
        assert_eq!(j["reply_parameters"], reply);
        assert_eq!(j["message_thread_id"], 3);
        assert_eq!(j["business_connection_id"], "c1");
    }
    let sent: Value = serde_json::from_str(&part(&r[2], "reply_parameters")).unwrap();
    assert_eq!(sent, reply);
    assert_eq!(part(&r[2], "business_connection_id"), "c1");
    assert_eq!(part(&r[2], "photo"), "z");
    assert_eq!(r[3].json(), json!({"chat_id": 7, "text": "x"}));
}

#[tokio::test]
async fn each_kind_of_file_has_its_call() {
    let mock = spawn(|_| ok(message(7, 1))).await;
    let c = mock.client();
    let m = SendMedia::new(7, InputFile::FileId("f".into()));
    c.send_video(&m).await.unwrap();
    c.send_video_note(&m).await.unwrap();
    c.send_animation(&m).await.unwrap();
    c.send_audio(&m).await.unwrap();
    c.send_sticker(&m).await.unwrap();
    let calls: Vec<_> = mock
        .requests()
        .iter()
        .map(|r| (r.method().to_owned(), r.json()))
        .collect();
    let want = [
        ("sendVideo", "video"),
        ("sendVideoNote", "video_note"),
        ("sendAnimation", "animation"),
        ("sendAudio", "audio"),
        ("sendSticker", "sticker"),
    ];
    for ((method, body), (name, field)) in calls.iter().zip(want) {
        assert_eq!(method, name);
        assert_eq!(*body, json!({"chat_id": 7, field: "f"}));
    }
}

#[tokio::test]
async fn an_album_uploads_its_files_in_one_call() {
    let mock = spawn(|_| ok(json!([message(7, 1), message(7, 2)]))).await;
    let album = SendAlbum::new(
        7,
        vec![
            AlbumItem::new(AlbumKind::Photo, upload(b"one"))
                .caption("<b>c</b>")
                .html(),
            AlbumItem::new(AlbumKind::Video, InputFile::FileId("f".into())),
        ],
    )
    .unwrap()
    .context(SendContext::new().topic(3));
    let sent = mock.client().send_album(&album).await.unwrap();
    assert_eq!(
        sent.iter().map(|m| m.message_id).collect::<Vec<_>>(),
        [1, 2]
    );

    let r = &mock.requests()[0];
    assert_eq!(r.method(), "sendMediaGroup");
    let media: Value = serde_json::from_str(&part(r, "media")).unwrap();
    assert_eq!(
        media,
        json!([
            {"type": "photo", "media": "attach://file0", "caption": "<b>c</b>", "parse_mode": "HTML"},
            {"type": "video", "media": "f"}
        ])
    );
    assert_eq!(part(r, "file0"), "one");
    assert_eq!(part(r, "message_thread_id"), "3");
}

#[tokio::test]
async fn edits_and_deletes_reach_a_connected_account() {
    let mock = spawn(|r| {
        if r.method() == "deleteBusinessMessages" {
            ok(json!(true))
        } else {
            ok(message(7, 4))
        }
    })
    .await;
    let c = mock.client();
    c.edit_message_text(&EditMessageText::new(7, 4, "n").business("c1"))
        .await
        .unwrap();
    c.edit_message_caption(&EditMessageCaption::new(7, 4, "n").html().business("c1"))
        .await
        .unwrap();
    c.edit_business_message_reply_markup("c1", 7, 4, None)
        .await
        .unwrap();
    c.delete_business_messages("c1", &[4, 5]).await.unwrap();
    for ids in [vec![], vec![1; 101]] {
        assert_eq!(
            c.delete_business_messages("c1", &ids).await,
            Err(TelegramError::BadRequest)
        );
    }
    let r = mock.requests();
    assert_eq!(r.len(), 4);
    assert!(r.iter().all(|r| r.json()["business_connection_id"] == "c1"));
    assert_eq!(r[1].json()["caption"], "n");
    assert_eq!(r[1].json()["parse_mode"], "HTML");
    assert_eq!(r[3].json()["message_ids"], json!([4, 5]));
}

#[tokio::test]
async fn a_story_is_uploaded_and_taken_down() {
    let mock = spawn(|r| {
        if r.method() == "postStory" {
            ok(json!({"id": 12, "chat": {"id": 7, "type": "private"}}))
        } else {
            ok(json!(true))
        }
    })
    .await;
    let c = mock.client();
    let story = PostStory::new("c1", StoryContent::Video(b"film"), StoryPeriod::Hours48)
        .caption("t")
        .html();
    assert!(!format!("{story:?}").contains("c1"));
    let id = c.post_story(&story).await.unwrap();
    assert_eq!(id, 12);
    c.delete_story("c1", id).await.unwrap();
    let r = mock.requests();
    let content: Value = serde_json::from_str(&part(&r[0], "content")).unwrap();
    assert_eq!(content, json!({"type": "video", "video": "attach://story"}));
    assert_eq!(part(&r[0], "active_period"), "172800");
    assert_eq!(part(&r[0], "caption"), "t");
    assert_eq!(part(&r[0], "parse_mode"), "HTML");
    assert_eq!(part(&r[0], "story"), "film");
    assert_eq!(
        r[1].json(),
        json!({"business_connection_id": "c1", "story_id": 12})
    );
}

#[tokio::test]
async fn the_bot_chats_and_pictures_are_looked_up() {
    let mock = spawn(|r| match r.method() {
        "getMe" => ok(
            json!({"id": 99, "is_bot": true, "first_name": "B", "username": "Example_Bot",
            "can_read_all_group_messages": true}),
        ),
        "getChat" => ok(json!({"id": -7, "type": "channel", "title": "T", "username": "chan"})),
        "getUserProfilePhotos" => ok(json!({"total_count": 1, "photos":
            [[{"file_id": "s", "file_unique_id": "u", "width": 1, "height": 1}]]})),
        "getBusinessConnection" => ok(json!({"id": "c1", "user": {"id": 5}, "is_enabled": true})),
        "deleteWebhook" => ok(json!(true)),
        other => panic!("{other} was called"),
    })
    .await;
    let c = mock.client();
    let me = c.get_me().await.unwrap();
    assert!(me.can_read_all_group_messages && !me.can_connect_to_business);
    assert_eq!(me.identity().id, 99);
    let chat = c.get_chat(ChatRef::username("@chan")).await.unwrap();
    assert_eq!(chat.title.as_deref(), Some("T"));
    c.get_chat(-7).await.unwrap();
    assert_eq!(c.get_profile_photo(5).await.unwrap()[0].file_id, "s");
    assert!(c.get_business_connection("c1").await.unwrap().is_enabled);
    c.delete_webhook(true).await.unwrap();
    let r = mock.requests();
    assert_eq!(r[1].json()["chat_id"], "@chan");
    assert_eq!(r[2].json()["chat_id"], -7);
    assert_eq!(r[5].json()["drop_pending_updates"], true);
}

#[tokio::test]
async fn a_person_without_a_picture_has_none() {
    let mock = spawn(|_| ok(json!({"total_count": 0, "photos": []}))).await;
    assert_eq!(mock.client().get_profile_photo(5).await.unwrap(), []);
}

#[tokio::test]
async fn a_file_is_downloaded_by_its_id_within_the_limit() {
    let mock = spawn(|r| {
        if r.method() == "getFile" {
            ok(json!({"file_id": "f", "file_unique_id": "u", "file_size": 4, "file_path": "v/a.ogg"}))
        } else {
            (200, b"data".to_vec())
        }
    })
    .await;
    let c = mock.client();
    assert_eq!(c.download("f", 4).await.unwrap(), b"data");
    // Known to be too large before anything is fetched.
    assert_eq!(c.download("f", 3).await, Err(TelegramError::TooLarge));
    assert_eq!(mock.requests().len(), 3);
}

#[tokio::test]
async fn a_file_telegram_does_not_give_to_bots_is_too_large() {
    let mock = spawn(|_| err(400, "Bad Request: file is too big", None)).await;
    let e = mock.client().download("f", u64::MAX).await.unwrap_err();
    assert_eq!(e, TelegramError::TooLarge);
}

#[tokio::test]
async fn a_message_that_is_gone_is_told_from_a_refusal() {
    let gone = "Bad Request: message to delete not found";
    let mock = spawn(move |_| err(400, gone, None)).await;
    let e = mock.client().delete_message(7, 1).await.unwrap_err();
    assert_eq!(e, TelegramError::MessageGone);
    assert!(!e.is_transient() && !e.may_have_arrived());
}

#[tokio::test]
async fn a_call_that_was_not_sent_is_told_from_one_without_an_answer() {
    let slow = spawn_delayed(Duration::from_secs(5), |_| ok(message(7, 1))).await;
    let m = SendMessage::new(7, "x");
    let c = slow.client().with_timeout(Duration::from_millis(200));
    let e = c.send_message(&m).await.unwrap_err();
    assert_eq!(e, TelegramError::Unreachable);
    assert!(e.may_have_arrived());

    // Nothing listens on the port of a listener that is gone.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let c = slow
        .client()
        .with_base_url(format!("http://127.0.0.1:{port}"));
    let e = c.send_message(&m).await.unwrap_err();
    assert_eq!(e, TelegramError::NotSent);
    assert!(e.is_transient() && !e.may_have_arrived());
}

#[tokio::test]
async fn an_upload_has_a_time_limit_of_its_own() {
    let mock = spawn_delayed(Duration::from_millis(600), |_| ok(message(7, 1))).await;
    let c = mock
        .client()
        .with_timeout(Duration::from_millis(100))
        .with_upload_timeout(Duration::from_secs(10));
    c.send_photo(&SendMedia::new(7, upload(b"z")))
        .await
        .unwrap();
    let e = c.send_message(&SendMessage::new(7, "x")).await.unwrap_err();
    assert_eq!(e, TelegramError::Unreachable);
}
