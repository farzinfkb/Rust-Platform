//! The Bot API client against a local server.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use common::{TOKEN, err, message, ok, spawn};
use kit_egress::{Egress, EgressConfig, Secret};
use kit_telegram::{
    BotClient, EditMessageText, InputFile, Keyboard, SendMedia, SendMessage, TelegramError,
    core::types::{BotCommand, InlineKeyboardButton},
};
use serde_json::json;

#[tokio::test]
async fn send_message_posts_json_to_the_token_path() {
    let mock = spawn(|_| ok(message(7, 55))).await;
    let kb = Keyboard::new()
        .row([InlineKeyboardButton::callback("a", "buy:1")])
        .build()
        .unwrap();
    let m = SendMessage::new(7, "سلام").html().markup(kb).no_preview();
    let sent = mock.client().send_message(&m).await.unwrap();
    assert_eq!(sent.message_id, 55);

    let r = &mock.requests()[0];
    assert_eq!(r.path, format!("/bot{TOKEN}/sendMessage"));
    assert_eq!(r.content_type, "application/json");
    let j = r.json();
    assert_eq!(j["chat_id"], 7);
    assert_eq!(j["text"], "سلام");
    assert_eq!(j["parse_mode"], "HTML");
    assert_eq!(
        j["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
        "buy:1"
    );
    assert_eq!(j["link_preview_options"]["is_disabled"], true);
    assert!(j.get("disable_notification").is_none());
}

#[tokio::test]
async fn rate_limit_is_retried_once() {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let mock = spawn(move |_| {
        if h.fetch_add(1, Ordering::SeqCst) == 0 {
            err(429, "Too Many Requests: retry after 0", Some(0))
        } else {
            ok(message(1, 2))
        }
    })
    .await;
    mock.client()
        .send_message(&SendMessage::new(1, "x"))
        .await
        .unwrap();
    assert_eq!(mock.requests().len(), 2);
}

#[tokio::test]
async fn second_429_is_returned_and_long_waits_are_not_retried() {
    let mock = spawn(|_| err(429, "Too Many Requests", Some(0))).await;
    let e = mock
        .client()
        .send_message(&SendMessage::new(1, "x"))
        .await
        .unwrap_err();
    assert_eq!(e, TelegramError::RateLimited { retry_after: 0 });
    assert_eq!(mock.requests().len(), 2);

    let mock = spawn(|_| err(429, "Too Many Requests", Some(120))).await;
    let e = mock
        .client()
        .with_max_retry_wait(Duration::from_secs(5))
        .send_message(&SendMessage::new(1, "x"))
        .await
        .unwrap_err();
    assert_eq!(e, TelegramError::RateLimited { retry_after: 120 });
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn errors_map_to_the_enum() {
    let cases = [
        (
            err(403, "Forbidden: bot was blocked by the user", None),
            TelegramError::Forbidden,
        ),
        (err(401, "Unauthorized", None), TelegramError::Unauthorized),
        (
            err(400, "Bad Request: chat not found", None),
            TelegramError::BadRequest,
        ),
        (
            err(
                400,
                "Bad Request: message is not modified: specified new message content",
                None,
            ),
            TelegramError::NotModified,
        ),
        (
            err(502, "Bad Gateway", None),
            TelegramError::Api { code: 502 },
        ),
    ];
    for (reply, want) in cases {
        let r = reply.clone();
        let mock = spawn(move |_| r.clone()).await;
        let e = mock
            .client()
            .send_message(&SendMessage::new(1, "x"))
            .await
            .unwrap_err();
        assert_eq!(e, want);
    }
    assert!(TelegramError::Api { code: 502 }.is_transient());
    assert!(!TelegramError::Forbidden.is_transient());
    assert!(!TelegramError::BadRequest.is_transient());
}

#[tokio::test]
async fn non_json_body_is_bad_response_or_http_error() {
    let mock = spawn(|_| (200, b"<html>".to_vec())).await;
    let e = mock
        .client()
        .send_message(&SendMessage::new(1, "x"))
        .await
        .unwrap_err();
    assert_eq!(e, TelegramError::BadResponse);
    let mock = spawn(|_| (503, b"down".to_vec())).await;
    let e = mock
        .client()
        .send_message(&SendMessage::new(1, "x"))
        .await
        .unwrap_err();
    assert_eq!(e, TelegramError::Api { code: 503 });
}

#[tokio::test]
async fn token_never_appears_in_errors_or_debug() {
    // Nothing listens on this port.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    let c = BotClient::new(
        Egress::new(EgressConfig::default()).unwrap(),
        Secret::new(TOKEN),
    )
    .with_base_url(format!("http://{addr}"));
    let e = c
        .send_message(&SendMessage::new(1, "secret text"))
        .await
        .unwrap_err();
    assert_eq!(e, TelegramError::Unreachable);
    let shown = format!("{e} {e:?} {c:?}");
    assert!(
        !shown.contains("SECRET-TOKEN") && !shown.contains("secret text"),
        "{shown}"
    );
}

#[tokio::test]
async fn edit_answer_delete_copy_member_commands_webhook() {
    let mock = spawn(|r| match r.method() {
        "getChatMember" => {
            let status = if r.json()["user_id"] == 1 {
                "member"
            } else {
                "left"
            };
            ok(json!({"status": status, "user": {"id": r.json()["user_id"]}}))
        }
        "copyMessage" => ok(json!({"message_id": 99})),
        "editMessageText" | "editMessageReplyMarkup" => ok(message(1, 5)),
        _ => ok(json!(true)),
    })
    .await;
    let c = mock.client();

    c.edit_message_text(&EditMessageText::new(1, 5, "new"))
        .await
        .unwrap();
    c.edit_message_reply_markup(1, 5, None).await.unwrap();
    c.answer_callback_query("cb1", Some("done"), true)
        .await
        .unwrap();
    c.answer_callback_query("cb2", None, false).await.unwrap();
    c.delete_message(1, 5).await.unwrap();
    assert_eq!(c.copy_message(2, 1, 5).await.unwrap().message_id, 99);
    assert!(c.is_member(-100, 1).await.unwrap());
    assert!(!c.is_member(-100, 2).await.unwrap());
    c.set_my_commands(
        &[BotCommand {
            command: "start".into(),
            description: "شروع".into(),
        }],
        Some("fa"),
    )
    .await
    .unwrap();
    c.set_webhook(
        "https://example.org/hook",
        &Secret::new("wh"),
        &["message", "callback_query"],
    )
    .await
    .unwrap();

    let reqs = mock.requests();
    let by = |m: &str| reqs.iter().find(|r| r.method() == m).unwrap().json();
    assert_eq!(by("editMessageText")["message_id"], 5);
    assert!(by("editMessageReplyMarkup").get("reply_markup").is_none());
    assert_eq!(by("answerCallbackQuery")["show_alert"], true);
    // No text: the key is absent (a JSON null would show the toast «null»).
    let bare = reqs
        .iter()
        .filter(|r| r.method() == "answerCallbackQuery")
        .map(common::Req::json)
        .find(|j| j["callback_query_id"] == "cb2")
        .unwrap();
    assert!(bare.get("text").is_none() && bare.get("show_alert").is_none());
    assert_eq!(by("copyMessage")["from_chat_id"], 1);
    assert_eq!(by("setMyCommands")["language_code"], "fa");
    assert_eq!(by("setMyCommands")["commands"][0]["command"], "start");
    assert_eq!(by("setWebhook")["secret_token"], "wh");
    assert_eq!(by("setWebhook")["allowed_updates"][1], "callback_query");
}

#[tokio::test]
async fn photo_by_file_id_is_json_and_upload_is_multipart() {
    let mock = spawn(|_| ok(message(3, 8))).await;
    let c = mock.client();
    let mut m = SendMedia::new(3, InputFile::FileId("FILEID".into()));
    m.caption = Some("cap".into());
    c.send_photo(&m).await.unwrap();
    let r = &mock.requests()[0];
    assert!(r.path.ends_with("/sendPhoto"));
    assert_eq!(r.json()["photo"], "FILEID");
    assert_eq!(r.json()["caption"], "cap");

    let mut m = SendMedia::new(
        3,
        InputFile::Upload {
            filename: "a\"b.pdf".into(),
            mime: "application/pdf".into(),
            data: b"%PDF-bytes".to_vec(),
        },
    );
    m.caption = Some("cap2".into());
    c.send_document(&m).await.unwrap();
    let r = &mock.requests()[1];
    assert!(r.path.ends_with("/sendDocument"));
    assert!(r.content_type.starts_with("multipart/form-data; boundary="));
    let body = String::from_utf8_lossy(&r.body);
    assert!(body.contains("name=\"chat_id\"\r\n\r\n3\r\n"), "{body}");
    assert!(body.contains("name=\"caption\"\r\n\r\ncap2\r\n"));
    assert!(body.contains("name=\"document\"; filename=\"ab.pdf\""));
    assert!(body.contains("Content-Type: application/pdf\r\n\r\n%PDF-bytes\r\n"));
}

#[tokio::test]
async fn get_file_and_download() {
    let mock = spawn(|r| {
        if r.path.contains("/file/") {
            (200, b"0123456789".to_vec())
        } else {
            ok(json!({"file_id": "f", "file_size": 10, "file_path": "photos/p.jpg"}))
        }
    })
    .await;
    let c = mock.client();
    let f = c.get_file("f").await.unwrap();
    assert_eq!(f.file_path.as_deref(), Some("photos/p.jpg"));
    let bytes = c.download_file("photos/p.jpg", 100).await.unwrap();
    assert_eq!(bytes, b"0123456789");
    assert_eq!(
        mock.requests().last().unwrap().path,
        format!("/file/bot{TOKEN}/photos/p.jpg")
    );
    assert_eq!(
        c.download_file("photos/p.jpg", 5).await,
        Err(TelegramError::TooLarge)
    );
    assert_eq!(
        c.download_file("../x", 5).await,
        Err(TelegramError::BadRequest)
    );
    assert_eq!(
        c.download_file("/x", 5).await,
        Err(TelegramError::BadRequest)
    );
}

#[tokio::test]
async fn download_of_missing_file_is_not_found() {
    let mock = spawn(|_| (404, b"nope".to_vec())).await;
    assert_eq!(
        mock.client().download_file("a/b", 10).await,
        Err(TelegramError::NotFound)
    );
}

#[tokio::test]
async fn an_oversized_answer_is_not_read() {
    let mock = spawn(|_| {
        let mut m = message(1, 2);
        m["text"] = "x".repeat(2 * 1024 * 1024).into();
        ok(m)
    })
    .await;
    let e = mock
        .client()
        .send_message(&SendMessage::new(1, "x"))
        .await
        .unwrap_err();
    assert_eq!(e, TelegramError::BadResponse);
}

/// Without a `Content-Length` the limit holds while the body arrives.
#[tokio::test]
async fn an_oversized_answer_of_unknown_length_is_cut_off() {
    use axum::{Router, body::Body, body::Bytes};
    use http_body_util::{BodyExt, Full};

    let app = Router::new().fallback(|| async {
        let mut m = message(1, 2);
        m["text"] = "x".repeat(2 * 1024 * 1024).into();
        let (_, body) = ok(m);
        // A mapped frame reports no size, so the answer goes out chunked.
        Body::new(Full::new(Bytes::from(body)).map_frame(|f| f))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = BotClient::new(
        Egress::new(EgressConfig::default()).unwrap(),
        Secret::new(TOKEN),
    )
    .with_base_url(url);
    let e = client
        .send_message(&SendMessage::new(1, "x"))
        .await
        .unwrap_err();
    assert_eq!(e, TelegramError::BadResponse);
}

#[tokio::test]
async fn a_retried_upload_sends_the_whole_file_again() {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let mock = spawn(move |_| {
        if h.fetch_add(1, Ordering::SeqCst) == 0 {
            err(429, "Too Many Requests", Some(0))
        } else {
            ok(message(1, 2))
        }
    })
    .await;
    let file = InputFile::Upload {
        filename: "a.txt".into(),
        mime: "text/plain".into(),
        data: b"the-whole-file".to_vec(),
    };
    mock.client()
        .send_document(&SendMedia::new(1, file))
        .await
        .unwrap();
    let sent = mock.requests();
    assert_eq!(sent.len(), 2);
    for r in sent {
        let body = String::from_utf8(r.body).unwrap();
        assert!(body.contains("the-whole-file"), "{body}");
        let boundary = r.content_type.split("boundary=").nth(1).unwrap();
        assert!(body.ends_with(&format!("--{boundary}--\r\n")), "{body}");
    }
}
