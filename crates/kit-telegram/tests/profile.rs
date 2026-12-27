//! The bot's own name, descriptions and picture, against a local server.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use std::time::Duration;

use common::{Req, err, ok, spawn};
use kit_telegram::TelegramError;
use serde_json::json;

#[tokio::test]
async fn texts_are_set_for_one_language_or_for_all() {
    let mock = spawn(|_| ok(json!(true))).await;
    let bot = mock.client();
    bot.set_my_name("Shop", None).await.unwrap();
    bot.set_my_name("", Some("fa")).await.unwrap();
    bot.set_my_description("Buy here", Some("en"))
        .await
        .unwrap();
    bot.set_my_short_description("A shop", None).await.unwrap();
    bot.remove_my_profile_photo().await.unwrap();

    let sent: Vec<_> = mock
        .requests()
        .iter()
        .map(|r| (r.method().to_owned(), r.json()))
        .collect();
    let want = [
        ("setMyName", json!({"name": "Shop"})),
        ("setMyName", json!({"name": "", "language_code": "fa"})),
        (
            "setMyDescription",
            json!({"description": "Buy here", "language_code": "en"}),
        ),
        (
            "setMyShortDescription",
            json!({"short_description": "A shop"}),
        ),
        ("removeMyProfilePhoto", json!({})),
    ]
    .map(|(m, p)| (m.to_owned(), p));
    assert_eq!(sent, want);
}

#[tokio::test]
async fn texts_are_read_for_one_language_or_the_default() {
    let mock = spawn(|r: &Req| {
        let of = r.json()["language_code"].as_str().map(str::to_owned);
        let text = of.unwrap_or_else(|| "default".into());
        match r.method() {
            "getMyName" => ok(json!({"name": text})),
            "getMyDescription" => ok(json!({"description": text})),
            "getMyShortDescription" => ok(json!({"short_description": text})),
            _ => err(404, "Not Found", None),
        }
    })
    .await;
    let bot = mock.client();
    assert_eq!(bot.get_my_name(None).await.unwrap(), "default");
    assert_eq!(bot.get_my_name(Some("fa")).await.unwrap(), "fa");
    assert_eq!(bot.get_my_description(Some("ar")).await.unwrap(), "ar");
    assert_eq!(bot.get_my_short_description(None).await.unwrap(), "default");
}

#[tokio::test]
async fn the_picture_is_uploaded_and_named_in_the_photo_parameter() {
    let mock = spawn(|_| ok(json!(true))).await;
    let jpeg = [0xFF, 0xD8, 0xFF, 0x00, b'\r', b'\n', 0xD9];
    mock.client().set_my_profile_photo(&jpeg).await.unwrap();

    let r = &mock.requests()[0];
    assert_eq!(r.method(), "setMyProfilePhoto");
    let boundary = r
        .content_type
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    let mut want = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"photo\"\r\n\r\n\
         {}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"picture\"; filename=\"picture.jpg\"\r\n\
         Content-Type: image/jpeg\r\n\r\n",
        json!({"type": "static", "photo": "attach://picture"})
    )
    .into_bytes();
    want.extend_from_slice(&jpeg);
    want.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    assert_eq!(r.body, want);
}

#[tokio::test]
async fn a_long_wait_is_returned_at_once() {
    let mock = spawn(|_| err(429, "Too Many Requests: retry after 7200", Some(7200))).await;
    let bot = mock.client().with_max_retry_wait(Duration::ZERO);
    let limited = TelegramError::RateLimited { retry_after: 7200 };
    assert_eq!(bot.set_my_name("Shop", None).await.unwrap_err(), limited);
    assert_eq!(bot.set_my_profile_photo(&[1]).await.unwrap_err(), limited);
    assert_eq!(mock.requests().len(), 2, "neither call was repeated");
}
