//! End-to-end tests against local TCP servers acting as origins and relays.
//! No external network access.
#![allow(clippy::unwrap_used)]

mod common;

use common::{Mode, body, dead_addr, egress, relay, spawn};
use kit_egress::ErrorKind;

#[tokio::test]
async fn get_fails_over_from_dead_relay_to_live_relay_with_auth() {
    let b = spawn(Mode::Respond("200 OK", "via-b")).await;
    let a = dead_addr().await;
    let cfg = format!(
        "{}{}\n[[rules]]\nhosts = [\"blocked.example\"]\nroutes = [\"a\", \"b\"]\n",
        relay("a", a, "alice", "pw-a"),
        relay("b", b.addr, "bob", "pw-b"),
    );
    let e = egress(&cfg);
    let resp = e
        .get("http://blocked.example/path?token=SECRET")
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(body(resp).await, "via-b");
    let head = b.last_head();
    assert!(
        head.starts_with("get http://blocked.example/path?token=secret"),
        "{head}"
    );
    assert!(
        head.contains("proxy-authorization: basic ym9ionb3lwi="),
        "{head}"
    );
    let health = e.health();
    assert_eq!(health.len(), 1);
    assert_eq!(health[0].scope, "a");
    assert_eq!(health[0].consecutive_failures, 1);
}

#[tokio::test]
async fn post_only_fails_over_when_marked_retryable() {
    let b = spawn(Mode::Respond("200 OK", "via-b")).await;
    let a = dead_addr().await;
    let cfg = format!(
        "{}{}\n[[rules]]\nhosts = [\"blocked.example\"]\nroutes = [\"a\", \"b\"]\n",
        relay("a", a, "alice", "pw-a"),
        relay("b", b.addr, "bob", "pw-b"),
    );
    let e = egress(&cfg);

    let err = e
        .post("http://blocked.example/pay")
        .unwrap()
        .body("x=1")
        .send()
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Connect);
    assert_eq!(b.hits(), 0, "non-idempotent POST must not be replayed");

    let resp = e
        .post("http://blocked.example/pay")
        .unwrap()
        .body("x=1")
        .retryable(true)
        .send()
        .await
        .unwrap();
    assert_eq!(body(resp).await, "via-b");
    assert_eq!(b.hits(), 1);
}

#[tokio::test]
async fn direct_route_bypasses_relays() {
    let origin = spawn(Mode::Respond("200 OK", "origin")).await;
    let relay_srv = spawn(Mode::Respond("200 OK", "via-relay")).await;
    let cfg = format!(
        "{}\n[[rules]]\nhosts = [\"127.0.0.1\"]\nroutes = [\"direct\"]\n\n[default]\nroutes = [\"a\"]\n",
        relay("a", relay_srv.addr, "alice", "pw-a"),
    );
    let e = egress(&cfg);
    let resp = e
        .get(&format!("http://{}/ping", origin.addr))
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(body(resp).await, "origin");
    assert_eq!(origin.hits(), 1);
    assert_eq!(relay_srv.hits(), 0);

    // An unmatched host takes the default (relay) route.
    let resp = e
        .get("http://other.example/")
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(body(resp).await, "via-relay");
    assert_eq!(relay_srv.hits(), 1);
}

#[tokio::test]
async fn breaker_opens_after_consecutive_connect_failures() {
    let b = spawn(Mode::Respond("200 OK", "via-b")).await;
    let a = dead_addr().await;
    let cfg = format!(
        "{}{}\n[[rules]]\nhosts = [\"blocked.example\"]\nroutes = [\"a\", \"b\"]\n\n[breaker]\nfailure_threshold = 2\ncooldown_secs = 60\n",
        relay("a", a, "alice", "pw-a"),
        relay("b", b.addr, "bob", "pw-b"),
    );
    let e = egress(&cfg);
    for _ in 0..2 {
        e.get("http://blocked.example/")
            .unwrap()
            .send()
            .await
            .unwrap();
    }
    let h = e.health();
    assert_eq!(h.len(), 1);
    assert!(h[0].open && h[0].consecutive_failures == 2, "{h:?}");
    // Still served (by b) while a is skipped; a's failure count does not grow.
    e.get("http://blocked.example/")
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(e.health()[0].consecutive_failures, 2);
    assert_eq!(b.hits(), 3);
}

#[tokio::test]
async fn connect_tunnel_refusal_sends_connect_with_auth_and_is_a_connect_error() {
    let proxy = spawn(Mode::Respond("403 Forbidden", "")).await;
    let cfg = format!(
        "{}\n[[rules]]\nhosts = [\"secure.example\"]\nroutes = [\"a\"]\n",
        relay("a", proxy.addr, "alice", "pw-a"),
    );
    let e = egress(&cfg);
    let err = e
        .get("https://secure.example/x?token=SECRET")
        .unwrap()
        .send()
        .await
        .unwrap_err();
    let head = proxy.last_head();
    assert!(head.starts_with("connect secure.example:443 "), "{head}");
    assert!(head.contains("proxy-authorization: basic "), "{head}");
    assert_eq!(err.kind(), ErrorKind::Connect, "{err:?}");
    let shown = format!("{err} {err:?}");
    assert!(
        !shown.contains("SECRET") && !shown.contains("pw-a"),
        "{shown}"
    );
}

#[tokio::test]
async fn total_timeout_fails_over_for_get_but_not_for_plain_post() {
    let hang = spawn(Mode::Hang).await;
    let b = spawn(Mode::Respond("200 OK", "via-b")).await;
    let cfg = format!(
        "{}{}\n[[rules]]\nhosts = [\"blocked.example\"]\nroutes = [\"a\", \"b\"]\ntimeout_ms = 300\n\n[breaker]\nfailure_threshold = 5\n",
        relay("a", hang.addr, "alice", "pw-a"),
        relay("b", b.addr, "bob", "pw-b"),
    );
    let e = egress(&cfg);
    let resp = e
        .get("http://blocked.example/")
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(body(resp).await, "via-b");
    // A total timeout is not a connect failure: the breaker stays untouched.
    assert!(e.health().is_empty());

    let err = e
        .post("http://blocked.example/")
        .unwrap()
        .send()
        .await
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Timeout);
}

#[tokio::test]
async fn http_error_status_is_returned_not_retried() {
    let a = spawn(Mode::Respond("500 Internal Server Error", "boom")).await;
    let b = spawn(Mode::Respond("200 OK", "via-b")).await;
    let cfg = format!(
        "{}{}\n[[rules]]\nhosts = [\"blocked.example\"]\nroutes = [\"a\", \"b\"]\n",
        relay("a", a.addr, "alice", "pw-a"),
        relay("b", b.addr, "bob", "pw-b"),
    );
    let e = egress(&cfg);
    let resp = e
        .get("http://blocked.example/")
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 500);
    assert_eq!(b.hits(), 0);
}
