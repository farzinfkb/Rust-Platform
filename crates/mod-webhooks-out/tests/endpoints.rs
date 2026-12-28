//! Endpoints, their secrets, and what is left when a person or a workspace goes.

mod common;

use std::collections::BTreeSet;

use common::{FLAGGED, PAID, PERSON, SENT, World, key, refusal};
use kit_crypto::webhook;
use kit_crypto::webhook::standard::{self, Secret};
use kit_db::{new_id, sqlx};
use kit_egress::{Guard, GuardPolicy};
use kit_tenant::ScopeId;
use mod_webhooks_out::core::{HeaderNames, MAX_URL, Scheme};
use mod_webhooks_out::{
    EndpointPatch, MAX_ENDPOINTS, MESSAGES, OffReason, SecretVault, TABLES, Transport,
    WebhookError, WebhooksOut,
};
use ports::account::AccountDataPort;

const URL: &str = "https://shop.example/hook?token=letmein";

#[tokio::test]
async fn an_endpoint_is_made_changed_and_deleted() {
    let w = World::new().await;
    let (kinds, spaced) = ([SENT, PAID, SENT], format!(" {URL} "));
    let made = w.try_make(&spaced, &kinds, Scheme::Timestamped);
    let (endpoint, secret) = made.await.unwrap();
    assert_eq!(endpoint.url, URL);
    assert_eq!(endpoint.kinds, [PAID, SENT]);
    assert_eq!(endpoint.scheme, Scheme::Timestamped);
    assert_eq!(endpoint.created_by, Some(PERSON));
    assert!(secret.starts_with("whsec_") && Secret::parse(&secret).is_ok());
    let shown = format!("{endpoint:?} {:?}", w.app);
    assert!(!shown.contains("letmein"), "{shown}");

    let mut conn = w.conn().await;
    let patch = EndpointPatch {
        url: Some(w.app.check_url("https://shop.example/other").await.unwrap()),
        description: Some(String::new()),
        kinds: Some(vec![SENT.to_owned()]),
        scheme: Some(Scheme::Standard),
        on: None,
    };
    let changed = w.app.update(&mut conn, w.scope, endpoint.id, &patch).await;
    let changed = changed.unwrap();
    assert_eq!(changed.url, "https://shop.example/other");
    assert_eq!((&*changed.description, &*changed.kinds[0]), ("", SENT));
    assert_eq!(changed.scheme, Scheme::Standard);
    let nothing = EndpointPatch::default();
    let same = w.app.update(&mut conn, w.scope, endpoint.id, &nothing);
    let same = same.await.unwrap();
    assert_eq!((&same.url, same.off_reason), (&changed.url, None));
    assert_eq!(w.app.list(&mut conn, w.scope).await.unwrap(), [same]);

    let off = w.switch(endpoint.id, false).await;
    assert_eq!(off.off_reason, Some(OffReason::Person));
    assert_eq!(w.switch(endpoint.id, true).await.off_reason, None);

    // Nobody else finds it.
    let other = ScopeId::from_uuid(new_id());
    let (app, id, patch) = (&w.app, endpoint.id, EndpointPatch::default());
    let missing = "webhook_endpoint_not_found";
    assert_eq!(refusal(app.get(&mut conn, other, id).await), missing);
    assert_eq!(
        refusal(app.update(&mut conn, other, id, &patch).await),
        missing
    );
    assert_eq!(
        refusal(app.rotate_secret(&mut conn, other, id).await),
        missing
    );
    assert_eq!(refusal(app.delete(&mut conn, other, id).await), missing);
    assert_eq!(refusal(app.test(w.pool(), other, id).await), missing);
    let log = app.deliveries(&mut conn, other, id, None, None, 10).await;
    assert_eq!(refusal(log), missing);
    assert!(app.list(&mut conn, other).await.unwrap().is_empty());

    app.delete(&mut conn, w.scope, id).await.unwrap();
    assert_eq!(refusal(app.delete(&mut conn, w.scope, id).await), missing);
}

#[tokio::test]
async fn what_cannot_be_stored_is_refused() {
    let w = World::new().await;
    let long = format!("https://shop.example/{}", "a".repeat(MAX_URL));
    for url in [
        "http://shop.example",
        "https://localhost",
        "https://inner.example",
        &long,
    ] {
        let refused = w.try_make(url, &[PAID], Scheme::Standard).await;
        assert_eq!(refusal(refused), "webhook_url_invalid", "{url}");
    }
    for kinds in [&[][..], &["order.unknown"], &[PAID, FLAGGED]] {
        let refused = w.try_make(URL, kinds, Scheme::Standard).await;
        assert_eq!(refusal(refused), "field_invalid", "{kinds:?}");
    }
    let id = w.make(URL).await;
    let mut conn = w.conn().await;
    for description in ["x".repeat(201), "a\0b".to_owned(), "a\nb".to_owned()] {
        let patch = EndpointPatch {
            description: Some(description),
            ..EndpointPatch::default()
        };
        let refused = w.app.update(&mut conn, w.scope, id, &patch).await;
        assert_eq!(refusal(refused), "field_invalid");
    }
}

/// Two who make the last one at the same time: one of them does.
#[tokio::test]
async fn a_workspace_has_so_many() {
    let w = World::new().await;
    for _ in 1..MAX_ENDPOINTS {
        w.make(URL).await;
    }
    let make = || w.try_make(URL, &[PAID], Scheme::Standard);
    let (one, other) = tokio::join!(make(), make());
    let mut both = [refusal(one), refusal(other)];
    both.sort_unstable();
    assert_eq!(both, ["it went through", "webhook_endpoints_limit"]);
    assert_eq!(w.count("webhooks_out.endpoints").await, MAX_ENDPOINTS);
}

#[tokio::test]
async fn both_secrets_sign_after_a_rotation() {
    let w = World::new().await;
    let made = w.try_make(URL, &[PAID], Scheme::Standard).await;
    let (endpoint, old) = made.unwrap();
    let mut conn = w.conn().await;
    let new = w.app.rotate_secret(&mut conn, w.scope, endpoint.id).await;
    let new = new.unwrap();
    assert!(w.endpoint(endpoint.id).await.previous_until.is_some());
    let event = w.paid().await;
    w.work().await;
    let expired = "UPDATE webhooks_out.endpoints SET previous_until = now()";
    w.exec(expired).await;
    assert!(w.endpoint(endpoint.id).await.previous_until.is_none());
    w.paid().await;
    w.work().await;

    let sent = w.sent();
    let opens = |at: usize, secret: &str| {
        let request = &sent[at];
        let time = request.header(standard::TIMESTAMP_HEADER);
        let now = time.unwrap().parse().unwrap();
        standard::verify(
            &[&Secret::parse(secret).unwrap()],
            request.header(standard::ID_HEADER),
            time,
            request.header(standard::SIGNATURE_HEADER),
            request.body.as_bytes(),
            now,
        )
        .is_ok()
    };
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[0].header(standard::ID_HEADER),
        Some(&*event.to_string())
    );
    assert!(opens(0, &old) && opens(0, &new));
    assert!(!opens(1, &old) && opens(1, &new));

    // The old one does not stay for ever.
    let left = "webhooks_out.endpoints WHERE previous_secret IS NOT NULL";
    assert_eq!(w.count(left).await, 1);
    assert_eq!(w.app.prune(w.pool(), 10).await.unwrap(), 1);
    assert_eq!(w.count(left).await, 0);
}

/// The other scheme, as a receiver checks it: with the text of the secret, and the old one under its own header.
#[tokio::test]
async fn both_secrets_sign_the_time_and_the_body() {
    let w = World::new().await;
    let made = w.try_make(URL, &[PAID], Scheme::Timestamped).await;
    let (endpoint, old) = made.unwrap();
    let mut conn = w.conn().await;
    let new = w.app.rotate_secret(&mut conn, w.scope, endpoint.id).await;
    let new = new.unwrap();
    w.paid().await;
    w.work().await;
    let sent = w.sent().remove(0);
    let now = sent.header("X-Timestamp").unwrap().parse().unwrap();
    for (header, secret) in [("X-Signature", &*new), ("X-Signature-Previous", &old)] {
        let signature = webhook::sign(secret.as_bytes(), now, sent.body.as_bytes());
        assert_eq!(sent.header(header), Some(&*signature), "{header}");
    }
}

/// The transport that applications use refuses what is not public.
#[tokio::test]
async fn a_guard_is_a_transport() {
    let guard = Guard::new(GuardPolicy::any_public()).unwrap();
    let guard: &dyn Transport = &guard;
    let url = "https://127.0.0.1/hook";
    assert_eq!(guard.check(url).await, Err("not_public"));
    let refused = guard.post(url, &[], String::new()).await;
    assert_eq!(refused, Err("not_public"));
    let public = "https://8.8.8.8/hook";
    let headers = [("a b", String::new())];
    let refused = guard.post(public, &headers, String::new()).await;
    assert_eq!(refused, Err("invalid_header"));
}

#[tokio::test]
#[should_panic(expected = "not a user agent")]
async fn a_user_agent_is_a_header() {
    let w = World::new().await;
    let _ = w.app.clone().user_agent("a\nb");
}

#[tokio::test]
#[should_panic(expected = "is there twice")]
async fn headers_are_different() {
    let w = World::new().await;
    let _ = w.app.clone().header_names(HeaderNames {
        id: "x-signature",
        ..HeaderNames::default()
    });
}

#[tokio::test]
async fn headers_have_the_names_of_the_application() {
    let mut w = World::new().await;
    w.app = w
        .app
        .clone()
        .header_names(HeaderNames {
            signature: "X-Shop-Signature",
            ..HeaderNames::default()
        })
        .user_agent("Shop/2");
    let made = w.try_make(URL, &[PAID], Scheme::Timestamped).await;
    let endpoint = made.unwrap().0.id;
    let answer = w.app.test(w.pool(), w.scope, endpoint).await.unwrap();
    assert!(answer.arrived());
    let sent = w.sent().remove(0);
    assert!(sent.header("X-Shop-Signature").unwrap().starts_with("v1="));
    assert_eq!(sent.header("X-Signature"), None);
    assert_eq!(sent.header("user-agent"), Some("Shop/2"));
    assert_eq!(sent.header("content-type"), Some("application/json"));
}

/// The key changes while secrets are in use.
#[tokio::test]
async fn secrets_move_to_another_key() {
    let mut w = World::new().await;
    let endpoint = w.make(URL).await;
    let mut conn = w.conn().await;
    w.app
        .rotate_secret(&mut conn, w.scope, endpoint)
        .await
        .unwrap();
    let (old, new) = (key(1), key(2));
    for (dry_run, resealed) in [(true, 1), (false, 1), (false, 0)] {
        let report = w.app.reseal(w.test.db(), &old, &new, 10, dry_run).await;
        assert_eq!(report.unwrap().resealed, resealed);
    }
    let kinds = w.app.kinds().to_vec();
    w.app = WebhooksOut::new(std::sync::Arc::new(new), w.net.clone(), &kinds);
    let answer = w.app.test(w.pool(), w.scope, endpoint).await.unwrap();
    assert!(answer.arrived());

    // Each is sealed for its endpoint.
    let sealed = old.seal(endpoint, "x").unwrap();
    assert!(old.open(new_id(), &sealed).is_none());
    assert_eq!(old.open(endpoint, &sealed).unwrap().as_str(), "x");
}

#[tokio::test]
async fn a_person_and_a_workspace_go() {
    let w = World::new().await;
    let endpoint = w.make(URL).await;
    w.paid().await;
    w.work().await;
    let mut conn = w.conn().await;
    let sections = w.app.export(&mut conn, PERSON).await.unwrap();
    let text = sections[0].data.to_string();
    assert!(
        text.contains("The shop") && !text.contains("letmein"),
        "{text}"
    );
    w.app.anonymise(&mut conn, PERSON).await.unwrap();
    assert_eq!(w.endpoint(endpoint).await.created_by, None);

    let other = ScopeId::from_uuid(new_id());
    assert_eq!(w.app.delete_scope(&mut conn, other, 10).await.unwrap(), 0);
    assert_eq!(w.app.delete_scope(&mut conn, w.scope, 10).await.unwrap(), 1);
    assert_eq!(w.count("webhooks_out.endpoints").await, 1);
    assert_eq!(w.app.delete_scope(&mut conn, w.scope, 10).await.unwrap(), 0);
    for table in ["endpoints", "messages", "deliveries"] {
        assert_eq!(w.count(&format!("webhooks_out.{table}")).await, 0);
    }
}

/// The registry names every table, and every error has its texts.
#[tokio::test]
async fn nothing_is_forgotten_in_the_lists() {
    let w = World::new().await;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables
          WHERE table_schema = 'webhooks_out' AND table_name NOT LIKE '\\_%'",
    )
    .fetch_all(w.pool())
    .await
    .unwrap();
    let named: BTreeSet<&str> = TABLES.iter().map(|entry| entry.table).collect();
    assert_eq!(
        tables.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        named
    );

    let known: BTreeSet<&str> = MESSAGES.iter().map(|message| message.code).collect();
    use WebhookError as E;
    let all = [
        E::EndpointNotFound,
        E::DeliveryNotFound,
        E::InvalidUrl("private_address"),
        E::TooManyEndpoints,
        E::EndpointOff,
        E::NotRetryable,
        E::TooOften { retry_after: 1 },
    ];
    assert_eq!(known.len(), all.len());
    for error in all {
        let (status, code) = error.code();
        assert!(
            known.contains(code) && (400..500).contains(&status),
            "{code}"
        );
        assert!(format!("{error:?}").contains(code));
    }
    let quoted = sqlx::query("SELECT 'user@example.com'::text::integer");
    let database = WebhookError::from(quoted.execute(w.pool()).await.unwrap_err());
    assert_eq!(database.code(), (500, "internal"));
    assert!(!format!("{database:?}").contains("user@example.com"));
}
