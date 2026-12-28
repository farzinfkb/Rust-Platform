//! What an application declares once, asked for over HTTP and through a tool, against a real Postgres.
#![cfg(all(feature = "mcp", feature = "testing"))]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::http::StatusCode;
use kit_api::testing::probe_router;
use kit_api::{
    Access, Api, Args, Idem, McpBinding, Method, Operation, OperationBuilder, OperationCx,
    OperationRules, Principal, Route, ToolRequest,
};
use kit_http::ApiError;
use kit_idempotency::Owner;
use kit_mcp::{Confirm, RouteAccess, ToolHost as _, WriteHints, check_tool_routes};
use serde_json::{Value, json};
use support::{App, World, api, send};

const VIEW: &[&str] = &["items.view"];
const BOTH: &[&str] = &["items.view", "items.write"];

#[tokio::test]
async fn a_route_and_its_tool_ask_for_the_same() {
    let world = World::new().await;
    assert_eq!(world.api.validate(), Ok(()));
    let routes = world.api.inventory();
    let given: Vec<RouteAccess<'_>> = routes.iter().map(RouteAccess::from).collect();
    let tools = world.api.operation_tools(&world.app);
    check_tool_routes(tools.tools(), &given).unwrap();
    assert_eq!(probe_router(&routes, &world.http(BOTH)).await, [""; 0]);

    let named = async |permissions: &[&str]| -> Vec<String> {
        let list = world.rpc(permissions, "tools/list", json!({})).await;
        let tools = list["result"]["tools"].as_array().unwrap().iter();
        tools
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(named(VIEW).await, ["list_items", "count_items"]);
    assert_eq!(named(BOTH).await.len(), 5);
    let new = json!({"body": {"name": "a"}, "idempotency_key": "k"});
    let (status, body) = send(
        &world.http(VIEW),
        ("POST", "/items"),
        &[("idempotency-key", "k")],
        &new["body"],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "permission_denied");
    let refused = world.rpc(
        VIEW,
        "tools/call",
        json!({"name": "create_item", "arguments": new}),
    );
    let refused = refused.await["result"]["structuredContent"].take();
    assert_eq!(refused["error"]["code"], "insufficient_scope", "{refused}");
    assert_eq!(world.runs(), 0);
    world.close().await;
}

#[tokio::test]
async fn a_request_with_a_key_makes_its_change_once() {
    let world = World::new().await;
    let http = world.http(BOTH);
    let create = async |key: &[(&str, &str)], name: &str| {
        send(&http, ("POST", "/items"), key, &json!({"name": name})).await
    };
    let (status, body) = create(&[], "a").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "idempotency_key_required");
    let key = [("idempotency-key", "k-1")];
    let (status, first) = create(&key, "a").await;
    assert_eq!((status, &first["name"]), (StatusCode::CREATED, &json!("a")));
    assert_eq!(
        create(&key, "a").await,
        (StatusCode::CREATED, first.clone())
    );
    let (status, body) = create(&key, "b").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "idempotency_key_reused");
    // The tool is the same operation, so it knows the key as well.
    let args = json!({"body": {"name": "a"}, "idempotency_key": "k-1"});
    assert_eq!(world.call("create_item", args).await, first);
    assert_eq!((world.runs(), world.items().await), (1, 1));

    let heard = world.heard();
    let ended: Vec<_> = heard.iter().filter(|r| r.status.is_some()).collect();
    assert_eq!((heard.len(), ended.len()), (6, 3));
    assert_eq!(ended[0].operation, "createItem");
    // Only what the operation keeps.
    assert_eq!(ended[0].args, json!({"body": "kept out"}));
    assert_eq!((ended[0].replayed, ended[1].replayed), (false, true));
    assert_eq!(ended[2].error_code, Some("idempotency_key_reused"));
    world.close().await;
}

#[tokio::test]
async fn an_update_names_the_version_it_changes() {
    let world = World::new().await;
    let http = world.http(BOTH);
    let id = world.add("old").await;
    let path = format!("/items/{id}");
    let rename = async |version: &[(&str, &str)]| {
        let (status, body) = send(&http, ("PATCH", &path), version, &json!({"name": "new"})).await;
        (status.as_u16(), body)
    };
    let (status, body) = rename(&[]).await;
    assert_eq!(
        (status, &body["error"]["code"]),
        (428, &json!("precondition_required"))
    );
    let (status, body) = rename(&[("if-match", "\"7\"")]).await;
    assert_eq!(
        (status, &body["error"]["code"]),
        (412, &json!("precondition_failed"))
    );
    let (status, body) = rename(&[("if-match", "\"1\"")]).await;
    assert_eq!((status, &body["version"]), (200, &json!(2)));
    assert_eq!(body["header etag"], "\"2\"");

    // The key belongs to the version too: the same words for another one are another request.
    let key = ("idempotency-key", "k");
    let (status, body) = rename(&[("if-match", "\"2\""), key]).await;
    assert_eq!((status, &body["header etag"]), (200, &json!("\"3\"")));
    // By now the item can have another version than the one in the stored answer.
    let (status, body) = rename(&[("if-match", "\"2\""), key]).await;
    assert_eq!((status, body.get("header etag")), (200, None));
    assert_eq!(rename(&[("if-match", "\"3\""), key]).await.0, 422);

    let args = json!({"path": {"id": id}, "body": {"name": "newer"}, "if_match": "\"3\""});
    let renamed = world.call("rename_item", args.clone()).await;
    assert_eq!(
        (&renamed["version"], &renamed["etag"]),
        (&json!(4), &json!("\"4\""))
    );
    // The next change needs no other answer.
    let mut next = args.clone();
    next["if_match"] = renamed["etag"].clone();
    assert_eq!(world.call("rename_item", next).await["version"], 5);
    let stale = world.call("rename_item", args).await;
    assert_eq!(stale["error"]["code"], "precondition_failed");
    world.close().await;
}

#[tokio::test]
async fn what_cannot_be_undone_is_shown_first() {
    let world = World::new().await;
    let id = world.add("old").await;
    let args = json!({"path": {"id": id}});
    let shown = world.call("remove_item", args.clone()).await;
    assert_eq!(shown["preview"], json!({"removes": "old"}));
    assert_eq!((world.runs(), world.items().await), (0, 1));
    // Only what is done counts for the limit.
    assert_eq!(world.app.counted.load(Ordering::Relaxed), 0);

    let mut sure = args.clone();
    sure["confirm"] = true.into();
    sure["confirmToken"] = shown["confirmToken"].clone();
    let done = world.call("remove_item", sure.clone()).await;
    assert_eq!(done["name"], "old");
    // The answer was lost, and the client asks again.
    assert_eq!(world.call("remove_item", sure).await, done);
    assert_eq!((world.runs(), world.items().await), (1, 0));
    let record = world.calls().remove(3);
    assert_eq!(record.before, Some(json!({"name": "old"})));
    assert_eq!(record.target_id, Some(id.to_string()));

    let gone = world.call("remove_item", args).await;
    assert_eq!(gone["error"]["code"], "not_found");
    world.close().await;
}

#[tokio::test]
async fn a_limit_counts_both_ways_in() {
    let world = World::new().await;
    world.app.counted.store(4, Ordering::Relaxed);
    let args = |key: &str| json!({"body": {"name": "a"}, "idempotency_key": key});
    assert_eq!(world.call("create_item", args("1")).await["name"], "a");
    let refused = world.call("create_item", args("2")).await;
    assert_eq!(refused["error"]["code"], "too_many_requests");
    assert_eq!(refused["error"]["retry_after"], 30);
    let key = [("idempotency-key", "3")];
    let body = json!({"name": "a"});
    let (status, _) = send(&world.http(BOTH), ("POST", "/items"), &key, &body).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(world.runs(), 1);

    world.close().await;
}

#[tokio::test]
async fn an_operation_can_be_a_tool_only() {
    let world = World::new().await;
    world.add("a").await;
    assert_eq!(
        world.call("count_items", json!({})).await,
        json!({"items": 1})
    );
    let document = world.api.openapi(&support::info());
    assert!(!document.to_string().contains("countItems"));
    let (status, _) = send(&world.http(BOTH), ("POST", "/"), &[], &Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    world.close().await;
}

#[tokio::test]
async fn arguments_reach_the_route_as_they_are() {
    let world = World::new().await;
    for name in ["a&b=c", "50% + ü/?#", "z"] {
        world.add(name).await;
    }
    let find = async |args: Value| world.call("list_items", args).await;
    for name in ["a&b=c", "50% + ü/?#"] {
        let found = find(json!({"query": {"search": name}})).await;
        assert_eq!(found["items"], json!([name]));
    }
    assert_eq!(
        find(json!({"query": {"search": null}})).await["items"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    for (args, field) in [
        (json!({"query": {"search": ["a"]}}), "query.search"),
        (json!({"query": "a"}), "query"),
        (json!({"body": {}}), "body"),
        (json!({"path": {"id": "1"}}), "path.id"),
        (json!({"idempotency_key": "k"}), "idempotency_key"),
        (json!({"if_match": "\"1\""}), "if_match"),
    ] {
        let refused = find(args).await;
        assert_eq!(refused["error"]["code"], "validation_failed", "{refused}");
        assert!(refused["error"]["fields"][field].is_array(), "{refused}");
    }
    for id in [json!(".."), json!(""), json!(null)] {
        let args = json!({"path": {"id": id}, "body": {"name": "a"}, "if_match": "\"1\""});
        let refused = world.call("rename_item", args).await;
        assert!(
            refused["error"]["fields"]["path.id"].is_array(),
            "{refused}"
        );
    }
    world.close().await;
}

#[tokio::test]
async fn an_error_is_told_in_the_language_of_the_caller() {
    let world = World::new().await;
    let args = json!({"path": {"id": kit_db::new_id()}, "body": {}, "if_match": "\"1\""});
    let refused = world.call("rename_item", args).await;
    let key = [("if-match", "\"1\""), ("accept-language", "en")];
    let path = format!("/items/{}", kit_db::new_id());
    let (_, body) = send(&world.http(BOTH), ("PATCH", &path), &key, &json!({})).await;
    assert_eq!(refused["error"]["message"], body["error"]["message"]);
    assert_eq!(refused["error"]["fields"], body["error"]["fields"]);
    assert!(refused["error"]["fields"]["body"].is_array(), "{refused}");
    world.close().await;
}

fn plain(binding: McpBinding) -> OperationBuilder {
    OperationBuilder::new("x", Access::Perm("a.b")).tool(binding)
}

fn done(builder: OperationBuilder) -> Operation<()> {
    let builder = builder.doc("t", "s").returns(200, || json!(1));
    builder.run(async |_: (), _: OperationCx, _: Args| Ok::<_, ApiError>(1))
}

async fn nothing(_: (), _: OperationCx, _: Args) -> Result<Value, ApiError> {
    Ok(Value::Null)
}

#[test]
fn what_does_not_fit_together_is_told() {
    let reads = || McpBinding::new("x", "X", "X.");
    let writes = || reads().writes(WriteHints::default());
    let asks = || writes().confirm(Confirm::Always);
    let bare = |access| OperationBuilder::new("x", access);
    let perm = Access::Perm("a.b");
    for (operation, problem) in [
        (done(bare(perm)), Some("neither a route nor a tool")),
        (done(bare(perm).rest(Method::Post, "/x")), None),
        (done(plain(reads())), None),
        (
            done(plain(writes()).idempotency(Idem::Optional)),
            Some("no place for keys"),
        ),
        (done(plain(writes()).rate_class("send")), Some("no limiter")),
        (
            done(bare(Access::Authenticated).tool(reads())),
            Some("one permission"),
        ),
        (
            done(OperationBuilder::new("showSecret", perm).tool(reads())),
            Some("secrets"),
        ),
        (
            done(plain(McpBinding::new("show_secret", "X", "X."))),
            Some("secrets"),
        ),
        (
            plain(reads()).run(async |_: (), _: OperationCx, args: Args<String>| {
                Ok::<_, ApiError>(args.path)
            }),
            Some("no route has them"),
        ),
        (done(plain(asks())), Some("has no preview")),
        (done(plain(asks())).preview(nothing), None),
        (
            done(plain(writes())).preview(nothing),
            Some("asks for no confirm"),
        ),
        (
            done(bare(perm).rest(Method::Post, "/x")).preview(nothing),
            Some("no tool that shows it"),
        ),
        (
            done(plain(reads().confirm(Confirm::Always))).preview(nothing),
            Some("changes nothing"),
        ),
        (
            done(plain(reads()).rest(Method::Delete, "/x")),
            Some("does not say so"),
        ),
        (
            done(plain(writes()).rest(Method::Get, "/x")),
            Some("its route is a GET"),
        ),
        (
            done(plain(writes()).rest(Method::Delete, "/x")),
            Some("asks for no confirm"),
        ),
        (
            done(plain(reads().writes(WriteHints {
                destructive: true,
                ..WriteHints::default()
            }))),
            Some("takes something away"),
        ),
        (
            done(plain(writes().at_once()).rest(Method::Delete, "/x")),
            None,
        ),
        (
            done(plain(reads().flat(|(): ()| Ok(ToolRequest::default()))).keep_args(|_| json!(1))),
            Some("which are kept"),
        ),
    ] {
        let told = Api::new()
            .operations(vec![operation], &OperationRules::new())
            .validate();
        match problem {
            None => assert_eq!(told, Ok(())),
            Some(problem) => {
                let told = told.unwrap_err();
                assert!(told.contains(problem), "{told:?} instead of {problem:?}");
            }
        }
    }
}

#[tokio::test]
async fn keys_need_an_owner() {
    let world = World::new().await;
    let rules = OperationRules::new().idempotency(world.keys());
    let open = OperationBuilder::new("x", Access::Public)
        .rest(Method::Post, "/x")
        .idempotency(Idem::Optional);
    let told = Api::new().operations(vec![done(open)], &rules).validate();
    assert!(told.unwrap_err().contains("nobody owns its keys"));
    world.close().await;
}

#[test]
fn names_are_told_apart_across_routes_and_tools() {
    let told = |operations| {
        let api: Api<()> = Api::new().operations(operations, &OperationRules::new());
        api.validate().unwrap_err()
    };
    let tool = |id, name| {
        let tool = McpBinding::new(name, "X", "X.");
        done(OperationBuilder::new(id, Access::Perm("a.b")).tool(tool))
    };
    let route = OperationBuilder::new("x", Access::Perm("a.b")).rest(Method::Post, "/x");
    assert_eq!(
        told(vec![done(route), tool("x", "x")]),
        "duplicate operationId x"
    );
    assert_eq!(
        told(vec![tool("x", "same"), tool("y", "same")]),
        "duplicate tool same"
    );
}

#[tokio::test]
async fn the_catalogue_knows_what_operations_say() {
    let world = World::new().await;
    let all = world.api.catalog();
    let said = |id: &str| {
        let entry = all.iter().find(|entry| entry.operation_id == id).unwrap();
        (entry.idempotent, entry.dangerous)
    };
    assert_eq!(said("listItems"), (false, false));
    assert_eq!(said("createItem"), (true, false));
    assert_eq!(said("removeItem"), (true, true));
    world.close().await;
}

#[tokio::test]
async fn a_probe_tells_what_it_cannot_see() {
    let api = Api::<()>::new().module(vec![
        Route::new(
            Method::Get,
            "/a",
            "a",
            Access::Authenticated,
            axum::routing::get(async || ()),
        )
        .doc("a", "A"),
    ]);
    let refuse =
        axum::middleware::from_fn(async |_: axum::extract::Request, _| StatusCode::UNAUTHORIZED);
    let told = probe_router(&api.inventory(), &axum::Router::new().layer(refuse.clone())).await;
    assert_eq!(told.len(), 1, "{told:?}");
    let behind = api.router().fallback(async || ()).layer(refuse);
    let told = probe_router(&api.inventory(), &behind).await;
    assert!(told[0].contains("nobody can tell"), "{told:?}");
    let told = probe_router(&api.inventory(), &api.router()).await;
    assert_eq!(told, [""; 0]);
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Find {
    text: String,
}

#[tokio::test]
async fn a_tool_can_have_arguments_of_its_own() {
    let mut world = World::new().await;
    world.add("a").await;
    world.add("b").await;
    let binding = || {
        McpBinding::new("find", "Find", "Finds.").flat(|find: Find| {
            let query = json!({"search": find.text});
            let query = query.as_object().cloned().unwrap_or_default();
            Ok(ToolRequest {
                query,
                ..ToolRequest::default()
            })
        })
    };
    let own = |binding| Api::new().operations(vec![support::list(binding)], &OperationRules::new());
    world.api = own(binding());
    assert_eq!(world.api.validate(), Ok(()));
    assert_eq!(
        world.call("find", json!({"text": "b"})).await["items"],
        json!(["b"])
    );
    assert_eq!(
        world.call("find", json!({"words": "b"})).await["error"]["code"],
        "validation_failed"
    );
    let schema = |api: &Api<App>| {
        api.operation_tools(&world.app).tools()[0]
            .input_schema
            .clone()
    };
    let built = schema(&world.api);
    assert_eq!(built["required"], json!(["text"]));
    assert!(built.get("title").is_none() && built.get("$schema").is_none());
    let pinned = own(binding().pinned(|| json!({"type": "object", "description": "As it was"})));
    assert_eq!(schema(&pinned)["description"], "As it was");
    world.close().await;
}

#[tokio::test]
async fn the_routes_of_a_table_can_be_tools_as_well() {
    let world = World::new().await;
    let id = world.add("old").await;
    let table = Api::<()>::new().module(vec![
        Route::new(
            Method::Delete,
            "/shelves/{id}/{*rest}",
            "removeShelf",
            Access::Perm("items.write"),
            axum::routing::delete(
                async |kit_http::Path(at): kit_http::Path<(String, String)>| {
                    axum::Json(json!({"removed": at}))
                },
            ),
        )
        .doc("shelves", "Remove a shelf"),
        Route::new(
            Method::Get,
            "/shelves",
            "listShelves",
            Access::Perm("items.view"),
            axum::routing::get(async || axum::Json(json!([1]))),
        )
        .doc("shelves", "List the shelves"),
        Route::new(
            Method::Post,
            "/shelves/{id}",
            "tidyShelf",
            Access::Perm("items.write"),
            axum::routing::post(async |body: String| axum::Json(json!({"sent": body}))),
        )
        .doc("shelves", "Tidy a shelf")
        .optional_body::<Value>(),
        Route::new(
            Method::Get,
            "/drafts/{{x}}{id}",
            "drainDraft",
            Access::Perm("items.write"),
            axum::routing::get(async |kit_http::Path(id): kit_http::Path<String>| {
                kit_http::etag::with_etag(StatusCode::OK, 3, id)
            }),
        )
        .doc("drafts", "Take a draft")
        .if_match()
        .dangerous(true),
        // Not a tool, and in the way of the one before.
        Route::new(
            Method::Post,
            "/shelves/secret",
            "showSecret",
            Access::Perm("items.write"),
            axum::routing::post(async || axum::Json(json!("secret"))),
        )
        .doc("shelves", "Show it"),
    ]);
    let layers = Arc::new(AtomicU32::new(0));
    let seen = Arc::clone(&layers);
    let catalog = table.catalog_tools(&()).layered(move |router| {
        let seen = Arc::clone(&seen);
        router.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                seen.fetch_add(1, Ordering::Relaxed);
                next.run(request)
            },
        ))
    });
    let all = Arc::new(world.api.operation_tools(&world.app).join(catalog));
    // The path has a brace in it, the route is a GET that takes something, and the tag comes along.
    let own: Vec<_> = all
        .tools()
        .iter()
        .filter(|t| t.name.contains("Dra"))
        .cloned()
        .collect();
    let inventory = table.inventory();
    let routes: Vec<_> = inventory.iter().map(Into::into).collect();
    check_tool_routes(&own, &routes).unwrap();
    assert!(
        !own[0].description.contains("DANGEROUS"),
        "{}",
        own[0].description
    );
    let args = json!({"path": {"id": "7"}});
    let refused = support::call(&all, BOTH, "drainDraft", args).await;
    assert!(
        refused["error"]["fields"]["if_match"].is_array(),
        "{refused}"
    );
    let args = json!({"path": {"id": "7"}, "if_match": null});
    let refused = support::call(&all, BOTH, "drainDraft", args).await;
    assert!(refused["error"]["fields"]["if_match"].is_array());
    let mut args = json!({"path": {"id": "7"}, "if_match": "\"3\""});
    let shown = support::call(&all, BOTH, "drainDraft", args.clone()).await;
    args["confirm"] = true.into();
    args["confirmToken"] = shown["confirmToken"].clone();
    let drained = support::call(&all, BOTH, "drainDraft", args).await;
    assert_eq!(drained, json!({"result": "7", "etag": "\"3\""}));
    layers.store(0, Ordering::Relaxed);
    let call = async |name, args| support::call(&all, BOTH, name, args).await;
    let listed = call("listShelves", json!({})).await;
    assert_eq!(listed, json!({"result": [1]}));
    assert_eq!(layers.load(Ordering::Relaxed), 1);
    // The name of another route is an id like any other, and no body is not the same as null.
    for (body, sent) in [(json!({}), ""), (json!({"body": null}), "null")] {
        let mut args = body;
        args["path"] = json!({"id": "secret"});
        assert_eq!(call("tidyShelf", args).await, json!({"sent": sent}));
    }
    let args = json!({"path": {"id": "a b", "rest": "c/d e"}});
    let mut shown = call("removeShelf", args.clone()).await;
    assert_eq!(shown["preview"]["request"], "DELETE /shelves/a%20b/c/d%20e");
    let mut sure = args;
    sure["confirm"] = true.into();
    sure["confirmToken"] = shown["confirmToken"].take();
    let done = call("removeShelf", sure.clone()).await;
    assert_eq!(done, json!({"removed": ["a b", "c/d e"]}));
    // Such a route may not know that it did this before.
    assert_eq!(
        call("removeShelf", sure).await["error"]["code"],
        "confirm_used"
    );
    let shown = call("remove_item", json!({"path": {"id": id}})).await;
    assert_eq!(shown["preview"], json!({"removes": "old"}));
    world.close().await;
}

#[tokio::test]
async fn a_yes_is_good_after_the_wait() {
    let mut world = World::new().await;
    // It has no key, so nothing but the token stands for the yes.
    let sweep = OperationBuilder::new("sweepItems", Access::Perm("items.write"))
        .rate_class("write")
        .tool(
            McpBinding::new("sweep_items", "Sweep", "Sweeps.")
                .writes(WriteHints::default())
                .confirm(Confirm::Always),
        )
        .run(async |app: App, _: OperationCx, _: Args| {
            app.runs.fetch_add(1, Ordering::Relaxed);
            Ok::<_, ApiError>("swept")
        })
        .preview(async |_: App, _: OperationCx, _: Args| Ok(json!("sweeps")));
    let limiter = support::limiter(&world.app);
    let rules = OperationRules::new().limiter(limiter);
    world.api = Api::new().operations(vec![sweep], &rules);

    let shown = world.call("sweep_items", json!({})).await;
    let sure = json!({"confirm": true, "confirmToken": shown["confirmToken"]});
    world.app.counted.store(100, Ordering::Relaxed);
    let refused = world.call("sweep_items", sure.clone()).await;
    assert_eq!(refused["error"]["code"], "too_many_requests");
    world.app.counted.store(0, Ordering::Relaxed);
    let done = world.call("sweep_items", sure.clone()).await;
    assert_eq!(done["result"], "swept");
    // It counts once.
    assert!(world.call("sweep_items", sure).await["error"].is_object());
    assert_eq!(world.runs(), 1);
    world.close().await;
}

#[tokio::test]
async fn a_public_operation_does_not_see_whose_token_it_is() {
    let whose = OperationBuilder::new("whose", Access::Public)
        .rest(Method::Get, "/whose")
        .run(async |_: (), cx: OperationCx, _: Args| Ok::<_, ApiError>(cx.owner.is_some()));
    let api = Api::new().operations(vec![whose], &OperationRules::new());
    let owner = Owner {
        scope: kit_tenant::ScopeId::from_uuid(kit_db::new_id()),
        id: kit_db::new_id(),
    };
    for via_token in [true, false] {
        let principal = Principal {
            via_token,
            ..Principal::default()
        };
        let router = api.router().with_state(());
        let router = router
            .layer(axum::Extension(owner))
            .layer(axum::Extension(principal));
        let (_, seen) = send(&router, ("GET", "/whose"), &[], &Value::Null).await;
        assert_eq!(seen, json!(!via_token));
    }
}

#[test]
fn the_catalog_leaves_operations_to_their_tools() {
    let api = api(&OperationRules::new());
    assert!(api.mcp_tools().is_empty());
}
