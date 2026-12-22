//! End-to-end tests against local TCP servers acting as origins and relays.
//! No external network access.
#![allow(clippy::unwrap_used, reason = "a failed test should panic")]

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

#[tokio::test]
async fn a_dead_https_destination_does_not_disable_its_relay() {
    // The relay answers and refuses the tunnel, as it does when it cannot reach the destination.
    let proxy = spawn(Mode::Respond("502 Bad Gateway", "")).await;
    let cfg = format!(
        "{}\n[default]\nroutes = [\"a\"]\n\n[breaker]\nfailure_threshold = 2\n",
        relay("a", proxy.addr, "alice", "pw-a"),
    );
    let e = egress(&cfg);
    for _ in 0..2 {
        let r = e.get("https://dead.example/").unwrap().send().await;
        assert_eq!(r.unwrap_err().kind(), ErrorKind::Connect);
    }
    let h = e.health();
    assert_eq!(h.len(), 1, "{h:?}");
    assert_eq!(h[0].scope, "a@dead.example");
    assert!(h[0].open, "{h:?}");
}

#[tokio::test]
async fn a_dead_port_does_not_disable_the_other_ports_of_its_host() {
    let proxy = spawn(Mode::Respond("502 Bad Gateway", "")).await;
    let cfg = format!(
        "{}\n[default]\nroutes = [\"a\"]\n\n[breaker]\nfailure_threshold = 1\n",
        relay("a", proxy.addr, "alice", "pw-a"),
    );
    let e = egress(&cfg);
    // A user's webhook URL with a port nobody listens on.
    let r = e.get("https://api.example:1/").unwrap().public_only();
    assert_eq!(r.send().await.unwrap_err().kind(), ErrorKind::Connect);
    let h = e.health();
    assert_eq!((h.len(), h[0].scope.as_str()), (1, "a@api.example:1"));
    let r = e.get("https://api.example/").unwrap().send().await;
    assert_eq!(r.unwrap_err().kind(), ErrorKind::Connect);
    let scopes: Vec<String> = e.health().into_iter().map(|h| h.scope).collect();
    assert_eq!(scopes, ["a@api.example", "a@api.example:1"]);
}

#[tokio::test]
async fn a_tunnel_that_hangs_counts_for_the_destination_and_a_dead_relay_for_all() {
    let hang = spawn(Mode::Hang).await;
    let dead = dead_addr().await;
    let cfg = format!(
        "{}{}\n[[rules]]\nhosts = [\"slow.example\"]\nroutes = [\"a\"]\nconnect_timeout_ms = 200\n\n[default]\nroutes = [\"b\"]\n",
        relay("a", hang.addr, "alice", "pw-a"),
        relay("b", dead, "bob", "pw-b"),
    );
    let e = egress(&cfg);
    for url in ["https://slow.example/", "https://any.example/"] {
        let r = e.get(url).unwrap().send().await;
        assert_eq!(r.unwrap_err().kind(), ErrorKind::Connect, "{url}");
    }
    let scopes: Vec<String> = e.health().into_iter().map(|h| h.scope).collect();
    assert_eq!(scopes, ["a@slow.example", "b"]);
}

#[tokio::test]
async fn a_dead_route_opens_the_breaker_when_the_total_timeout_is_the_shorter_one() {
    // The tunnel is never answered, so connecting hangs. Default connect timeout: 5 s.
    let hang = spawn(Mode::Hang).await;
    let cfg = format!(
        "{}\n[default]\nroutes = [\"a\"]\ntimeout_ms = 300\n\n[breaker]\nfailure_threshold = 1\n",
        relay("a", hang.addr, "alice", "pw-a"),
    );
    let e = egress(&cfg);
    let r = e.get("https://slow.example/").unwrap().send().await;
    assert_eq!(r.unwrap_err().kind(), ErrorKind::Connect);
    // The answer does not wait for the breaker once the time is up.
    while !e.health().iter().any(|h| h.open) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(e.health().len(), 1);
}

/// Following one would reach an address nobody checked, a private one after a `public_only` request too.
#[tokio::test]
async fn a_redirect_is_returned_not_followed() {
    let inner = spawn(Mode::Respond("200 OK", "secret")).await;
    let outer = spawn(Mode::Redirect(inner.addr)).await;
    let relayed = format!(
        "{}\n[[rules]]\nhosts = [\"blocked.example\"]\nroutes = [\"a\"]\n",
        relay("a", outer.addr, "alice", "pw-a"),
    );
    let direct = format!("http://{}/", outer.addr);
    for (cfg, url) in [
        ("", direct.as_str()),
        (relayed.as_str(), "http://blocked.example/"),
    ] {
        let resp = egress(cfg).get(url).unwrap().send().await.unwrap();
        assert_eq!(resp.status(), 302, "{url}");
    }
    assert_eq!((outer.hits(), inner.hits()), (2, 0));
}
