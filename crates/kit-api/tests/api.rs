//! Route tables end to end: access checks, the OpenAPI document and the conditional headers.

use axum::{
    Json,
    body::Body,
    http::{Request, StatusCode},
    routing::{delete, get, post},
};
use http_body_util::BodyExt;
use kit_api::{Access, Api, ApiInfo, ErrorSpec, Method, Principal, Route};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tower::ServiceExt;

#[derive(Serialize, Deserialize, JsonSchema)]
struct Product {
    id: String,
    title: String,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code, reason = "only its schema is used")]
struct ListQuery {
    /// 1-based page number
    page: Option<u32>,
    search: Option<String>,
}

const NOT_FOUND: &[ErrorSpec] = &[ErrorSpec {
    status: 404,
    code: "product_not_found",
}];

fn api() -> Api<()> {
    Api::new().module(vec![
        Route::new(
            Method::Get,
            "/api/v1/products",
            "listProducts",
            Access::Public,
            get(|| async { Json(json!([])) }),
        )
        .doc("catalog", "List products")
        .query::<ListQuery>()
        .returns::<Vec<Product>>(200, || json!([{"id": "p1", "title": "Netflix"}])),
        Route::new(
            Method::Post,
            "/api/v1/products",
            "createProduct",
            Access::Perm("products.create"),
            post(|| async { StatusCode::CREATED }),
        )
        .doc("catalog", "Create a product")
        .body::<Product>()
        .returns::<Product>(201, || json!({"id": "p1", "title": "Netflix"}))
        .errors(NOT_FOUND)
        .idempotent(),
    ])
}

#[test]
fn validates_and_documents() {
    let api = api();
    api.validate().expect("valid");
    let doc = api.openapi(&ApiInfo {
        title: "t",
        version: "1",
        description: "",
    });
    let list = &doc["paths"]["/api/v1/products"]["get"];
    assert_eq!(list["operationId"], "listProducts");
    assert!(
        list["parameters"]
            .as_array()
            .expect("params")
            .iter()
            .any(|p| p["name"] == "page")
    );
    assert!(list["responses"]["200"]["content"]["application/json"]["example"].is_array());
    let create = &doc["paths"]["/api/v1/products"]["post"];
    assert_eq!(create["x-permissions"][0], "products.create");
    assert_eq!(
        create["responses"]["404"]["x-error-codes"][0],
        "product_not_found"
    );
    assert!(doc["components"]["schemas"]["Product"].is_object());
    let codes = doc["components"]["schemas"]["ErrorCode"]["enum"]
        .as_array()
        .expect("codes");
    assert!(codes.iter().any(|c| c == "product_not_found"));
    assert_eq!(doc["x-permissions"][0], "products.create");
}

#[test]
fn rejects_missing_example() {
    let api: Api<()> = Api::new().module(vec![
        Route::new(
            Method::Get,
            "/x",
            "x",
            Access::Public,
            get(|| async { "x" }),
        )
        .doc("t", "s"),
    ]);
    assert!(api.validate().is_ok());
    let mut r = Route::new(
        Method::Get,
        "/y",
        "y",
        Access::Public,
        get(|| async { "y" }),
    )
    .doc("t", "s");
    r.response = Some(kit_api_schema);
    let api: Api<()> = Api::new().module(vec![r]);
    assert!(api.validate().is_err());
}

fn kit_api_schema(g: &mut schemars::SchemaGenerator) -> schemars::Schema {
    g.subschema_for::<Product>()
}

#[tokio::test]
async fn access_checks() {
    let app = api().router();
    let anon = app
        .clone()
        .oneshot(
            Request::post("/api/v1/products")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
    let body = anon.into_body().collect().await.expect("body").to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(v["error"]["code"], "not_authenticated");

    let mut req = Request::post("/api/v1/products")
        .body(Body::empty())
        .expect("req");
    req.extensions_mut().insert(Principal {
        user_id: Some("u1".into()),
        ..Default::default()
    });
    assert_eq!(
        app.clone().oneshot(req).await.expect("resp").status(),
        StatusCode::FORBIDDEN
    );

    let mut req = Request::post("/api/v1/products")
        .body(Body::empty())
        .expect("req");
    req.extensions_mut().insert(Principal {
        user_id: Some("u1".into()),
        permissions: ["products.create".to_string()].into(),
        ..Default::default()
    });
    assert_eq!(
        app.clone().oneshot(req).await.expect("resp").status(),
        StatusCode::CREATED
    );

    let pub_req = Request::get("/api/v1/products")
        .body(Body::empty())
        .expect("req");
    assert_eq!(
        app.oneshot(pub_req).await.expect("resp").status(),
        StatusCode::OK
    );
}

/// A token principal carries scopes only: refused on `Authenticated`, anonymous on `Public`,
/// allowed on a `Perm` route it holds.
#[tokio::test]
async fn token_principals_only_reach_permission_routes() {
    use axum::{Extension, routing::get};
    let who = |p: Option<Extension<Principal>>| async move {
        Json(json!({"user": p.and_then(|Extension(p)| p.user_id)}))
    };
    let app = Api::<()>::new()
        .module(vec![
            Route::new(Method::Get, "/pub", "pub", Access::Public, get(who))
                .doc("t", "public that reads the caller")
                .returns::<serde_json::Value>(200, || json!({})),
            Route::new(
                Method::Get,
                "/auth",
                "auth",
                Access::Authenticated,
                get(|| async { StatusCode::OK }),
            )
            .doc("t", "any signed-in user"),
            Route::new(
                Method::Get,
                "/perm",
                "perm",
                Access::Perm("a.b"),
                get(|| async { StatusCode::OK }),
            )
            .doc("t", "needs a.b"),
        ])
        .router();
    let call = |path: &'static str, via_token: bool| {
        let app = app.clone();
        async move {
            let mut req = Request::get(path).body(Body::empty()).expect("req");
            req.extensions_mut().insert(Principal {
                user_id: Some("u1".into()),
                permissions: ["a.b".to_string()].into(),
                via_token,
            });
            let resp = app.oneshot(req).await.expect("resp");
            let status = resp.status();
            let body = resp.into_body().collect().await.expect("body").to_bytes();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default(),
            )
        }
    };
    // Session principal: unchanged behaviour.
    assert_eq!(call("/auth", false).await.0, StatusCode::OK);
    assert_eq!(call("/pub", false).await.1["user"], "u1");
    // Token principal.
    let (st, v) = call("/auth", true).await;
    assert_eq!(
        (st, v["error"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("session_required"))
    );
    assert!(
        call("/pub", true).await.1["user"].is_null(),
        "anonymous on public routes"
    );
    assert_eq!(call("/perm", true).await.0, StatusCode::OK);
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Purpose {
    Avatar,
    Other,
}

#[derive(Serialize, JsonSchema)]
struct Upload {
    purpose: Purpose,
}

fn upload_api() -> Api<()> {
    Api::new().module(vec![
        Route::new(
            Method::Get,
            "/api/v1/upload",
            "getUpload",
            Access::Public,
            get(|| async { Json(json!({"purpose": "avatar"})) }),
        )
        .doc("media", "Get an upload")
        .returns::<Upload>(200, || json!({"purpose": "avatar"})),
    ])
}

#[test]
fn key_component_replaces_an_existing_component_only() {
    let info = ApiInfo {
        title: "t",
        version: "1",
        description: "",
    };
    let mut reg = kit_api::KeyRegistry::new("Purpose");
    reg.add("avatar", ()).add("catalog_image", ());
    let api = upload_api().key_component(&reg);
    api.validate_components(&info).expect("component exists");
    let doc = api.openapi(&info);
    assert_eq!(
        doc["components"]["schemas"]["Purpose"]["enum"],
        json!(["avatar", "catalog_image"])
    );

    let missing = kit_api::KeyRegistry::<()>::new("NoSuchComponent");
    let api = upload_api().key_component(&missing);
    assert!(api.validate_components(&info).is_err());
    assert!(
        api.openapi(&info)["components"]["schemas"]
            .get("NoSuchComponent")
            .is_none()
    );
}

#[test]
fn without_key_component_the_document_is_unchanged() {
    let info = ApiInfo {
        title: "t",
        version: "1",
        description: "",
    };
    let mut reg = kit_api::KeyRegistry::new("Purpose");
    reg.add("x", ());
    // A validation-only registry changes nothing: the enum is the Rust type's own.
    let mut plain = upload_api().openapi(&info);
    let own = json!(["avatar", "other"]);
    assert_eq!(plain["components"]["schemas"]["Purpose"]["enum"], own);
    // Passed to key_component it changes that component and nothing else.
    let mut keyed = upload_api().key_component(&reg).openapi(&info);
    assert_ne!(plain, keyed);
    for doc in [&mut plain, &mut keyed] {
        doc["components"]["schemas"]["Purpose"] = json!(null);
    }
    assert_eq!(plain, keyed);
}

#[test]
fn example_text_replaces_whole_strings_in_examples_only() {
    let info = ApiInfo {
        title: "t",
        version: "1",
        description: "",
    };
    let doc = upload_api().example_text("avatar", "logo").openapi(&info);
    let s = doc.to_string();
    assert!(s.contains(r#""purpose":"logo""#), "{s}");
    // The schema enum is not an example and keeps its value.
    assert_eq!(
        doc["components"]["schemas"]["Purpose"]["enum"],
        json!(["avatar", "other"])
    );
}

#[test]
fn long_doc_text_splits_into_summary_and_description() {
    let long = "Delete a product. Its variants go too; orders keep their copy";
    let api: Api<()> = Api::new().module(vec![
        Route::new(
            Method::Delete,
            "/api/v1/products/{id}",
            "deleteProduct",
            Access::Perm("products.delete"),
            delete(|| async { StatusCode::NO_CONTENT }),
        )
        .doc("catalog", long)
        .no_content()
        .if_match_optional(),
        Route::new(
            Method::Get,
            "/api/v1/products/{id}",
            "getProduct",
            Access::Public,
            get(|| async { Json(json!({"id": "p1", "title": "Netflix"})) }),
        )
        .doc("catalog", "One product")
        .describe("One product with its variants and prices")
        .returns::<Product>(200, || json!({"id": "p1", "title": "Netflix"})),
    ]);
    let doc = api.openapi(&ApiInfo {
        title: "t",
        version: "1",
        description: "",
    });
    let del = &doc["paths"]["/api/v1/products/{id}"]["delete"];
    assert_eq!(del["summary"], "Delete a product");
    assert_eq!(del["description"], long);
    assert_eq!(
        del["responses"]["412"]["x-error-codes"][0],
        "precondition_failed"
    );
    assert!(del["responses"]["428"].is_null());
    let one = &doc["paths"]["/api/v1/products/{id}"]["get"];
    assert_eq!(one["summary"], "One product");
    assert_eq!(
        one["description"],
        "One product with its variants and prices"
    );
    let list = &api_doc_list();
    assert_eq!(list["summary"], "List products");
    assert!(list.get("description").is_none());
}

fn api_doc_list() -> serde_json::Value {
    api().openapi(&ApiInfo {
        title: "t",
        version: "1",
        description: "",
    })["paths"]["/api/v1/products"]["get"]
        .clone()
}

#[test]
fn required_idempotency_and_conditional_get_are_documented() {
    let api: Api<()> = Api::new().module(vec![
        Route::new(
            Method::Post,
            "/api/v1/pay",
            "pay",
            Access::Perm("pay.create"),
            post(|| async { StatusCode::CREATED }),
        )
        .doc("pay", "Pay")
        .returns::<Product>(201, || json!({"id": "p1", "title": "Netflix"}))
        .idempotent_required(),
        Route::new(
            Method::Get,
            "/api/v1/catalog",
            "catalog",
            Access::Public,
            get(|| async { Json(json!([])) }),
        )
        .doc("catalog", "Catalog")
        .returns::<Vec<Product>>(200, || json!([]))
        .conditional_get(),
    ]);
    api.validate().expect("valid");
    let doc = api.openapi(&ApiInfo {
        title: "t",
        version: "1",
        description: "",
    });
    let pay = &doc["paths"]["/api/v1/pay"]["post"];
    let params = pay["parameters"].as_array().expect("params");
    assert!(
        params
            .iter()
            .any(|p| p["$ref"] == "#/components/parameters/IdempotencyKeyRequired")
    );
    assert!(
        !params
            .iter()
            .any(|p| p["$ref"] == "#/components/parameters/IdempotencyKey")
    );
    assert_eq!(
        pay["responses"]["422"]["x-error-codes"][0],
        "validation_failed"
    );
    assert_eq!(
        doc["components"]["parameters"]["IdempotencyKeyRequired"]["required"],
        true
    );
    let tool = api
        .mcp_tools()
        .into_iter()
        .find(|t| t.name == "pay")
        .expect("tool");
    assert!(tool.idempotency_required);

    let cat = &doc["paths"]["/api/v1/catalog"]["get"];
    assert!(
        cat["parameters"]
            .as_array()
            .expect("params")
            .iter()
            .any(|p| p["$ref"] == "#/components/parameters/IfNoneMatch")
    );
    assert_eq!(cat["responses"]["304"]["description"], "Not Modified");
    assert!(cat["responses"]["304"].get("content").is_none());
    assert!(cat["responses"]["200"]["headers"]["ETag"].is_object());
}

#[test]
fn a_declared_412_is_listed_once_on_optional_if_match() {
    static PRE: &[ErrorSpec] = &[ErrorSpec {
        status: 412,
        code: "precondition_failed",
    }];
    let api: Api<()> = Api::new().module(vec![
        Route::new(
            Method::Delete,
            "/api/v1/x/{id}",
            "deleteX",
            Access::Perm("x.delete"),
            delete(|| async { StatusCode::NO_CONTENT }),
        )
        .doc("x", "Delete x")
        .no_content()
        .errors(PRE)
        .if_match_optional(),
    ]);
    let doc = api.openapi(&ApiInfo {
        title: "t",
        version: "1",
        description: "",
    });
    assert_eq!(
        doc["paths"]["/api/v1/x/{id}"]["delete"]["responses"]["412"]["x-error-codes"],
        json!(["precondition_failed"])
    );
}

#[tokio::test]
async fn idempotency_extractors_reject_with_422() {
    use kit_api::{IdempotencyKey, RequiredIdempotencyKey};
    let app: axum::Router = axum::Router::new()
        .route(
            "/opt",
            post(|IdempotencyKey(k): IdempotencyKey| async move { k.unwrap_or_default() }),
        )
        .route(
            "/req",
            post(|RequiredIdempotencyKey(k): RequiredIdempotencyKey| async move { k }),
        );
    let call = |uri: &'static str, key: Option<&'static str>| {
        let app = app.clone();
        async move {
            let mut b = axum::http::Request::post(uri);
            if let Some(k) = key {
                b = b.header("Idempotency-Key", k);
            }
            let res = app
                .oneshot(b.body(axum::body::Body::empty()).expect("ok"))
                .await
                .expect("ok");
            let status = res.status();
            let body = res.into_body().collect().await.expect("ok").to_bytes();
            (status, String::from_utf8(body.to_vec()).expect("ok"))
        }
    };
    assert_eq!(call("/opt", None).await, (StatusCode::OK, String::new()));
    assert_eq!(
        call("/req", Some(" k1 ")).await,
        (StatusCode::OK, "k1".into())
    );
    let (st, body) = call("/req", None).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let text = |code| kit_http::i18n::lookup(code, kit_http::i18n::Locale::Fa).expect("registered");
    assert!(
        body.contains(text("field_required")) && body.contains("Idempotency-Key"),
        "{body}"
    );
    let (st, body) = call("/opt", Some("a b")).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains(text("field_invalid")), "{body}");
}

#[test]
fn implied_errors_and_catch_all_parameters_are_documented() {
    let api: Api<()> = Api::new().module(vec![
        Route::new(
            Method::Post,
            "/api/v1/notes",
            "createNote",
            Access::Public,
            post(|| async {}),
        )
        .doc("t", "Create a note")
        .body::<Product>()
        .no_content(),
        Route::new(
            Method::Post,
            "/api/v1/notes/{id}/send",
            "sendNote",
            Access::Public,
            post(|| async {}),
        )
        .doc("t", "Send a note")
        .no_content()
        .idempotent(),
        Route::new(
            Method::Get,
            "/api/v1/files/{*rest}",
            "getFile",
            Access::Perm("files.view"),
            get(|| async {}),
        )
        .doc("t", "One file")
        .no_content(),
    ]);
    api.validate().expect("valid");
    let doc = api.openapi(&ApiInfo {
        title: "t",
        version: "1",
        description: "",
    });
    let create = &doc["paths"]["/api/v1/notes"]["post"]["responses"];
    assert_eq!(create["413"]["x-error-codes"], json!(["payload_too_large"]));
    let send = &doc["paths"]["/api/v1/notes/{id}/send"]["post"]["responses"];
    assert_eq!(send["422"]["x-error-codes"], json!(["validation_failed"]));
    assert!(send["413"].is_null(), "no body, nothing to be too large");

    let file = &doc["paths"]["/api/v1/files/{rest}"]["get"];
    assert_eq!(file["parameters"][0]["name"], "rest");
    assert!(file["responses"]["413"].is_null() && file["responses"]["422"].is_null());
    let tools = api.mcp_tools();
    assert_eq!(tools[0].path_params, ["rest"]);
    // The router keeps the axum spelling.
    assert_eq!(tools[0].path, "/api/v1/files/{*rest}");
}

#[tokio::test]
async fn any_of_needs_one_of_its_permissions_and_says_so() {
    let ok = || get(|| async { StatusCode::OK });
    let api = Api::<()>::new().module(vec![
        Route::new(
            Method::Get,
            "/any",
            "any",
            Access::AnyOf(&["a.b", "c.d"]),
            ok(),
        )
        .doc("t", "either"),
        Route::new(Method::Get, "/none", "none", Access::AnyOf(&[]), ok()).doc("t", "nobody"),
    ]);
    let doc = api.openapi(&ApiInfo {
        title: "t",
        version: "1",
        description: "d",
    });
    let op = &doc["paths"]["/any"]["get"];
    assert_eq!(op["x-permissions-any"], serde_json::json!(["a.b", "c.d"]));
    assert!(op["x-permissions"].is_null(), "not both are required");
    assert_eq!(doc["x-permissions"], serde_json::json!(["a.b", "c.d"]));
    assert!(op["responses"]["403"].is_object() && op["responses"]["401"].is_object());
    assert_eq!(api.catalog()[0].permission, None);
    assert!(api.mcp_tools().is_empty());
    let codes = &doc["components"]["schemas"]["ErrorCode"]["enum"];
    assert!(
        codes
            .as_array()
            .is_some_and(|c| c.contains(&"ambiguous_credentials".into()))
    );

    let app = api.router();
    let call = |path: &'static str, user: Option<&str>, perms: &[&str]| {
        let mut req = Request::get(path).body(Body::empty()).expect("req");
        req.extensions_mut().insert(Principal {
            user_id: user.map(str::to_owned),
            permissions: perms.iter().map(|p| (*p).to_owned()).collect(),
            ..Principal::default()
        });
        let app = app.clone();
        async move { app.oneshot(req).await.expect("resp").status() }
    };
    assert_eq!(call("/any", Some("u"), &["c.d"]).await, StatusCode::OK);
    assert_eq!(call("/any", Some("u"), &["a.b"]).await, StatusCode::OK);
    assert_eq!(
        call("/any", Some("u"), &["x.y"]).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(call("/any", None, &[]).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        call("/none", Some("u"), &["a.b"]).await,
        StatusCode::FORBIDDEN
    );
}

#[test]
fn every_code_the_kits_emit_is_declared_and_field_codes_are_not() {
    let empty = Api::<()>::new();
    let declared = empty.error_codes();
    for m in kit_http::i18n::KIT_MESSAGES {
        assert!(declared.contains(m.code), "{}", m.code);
    }
    // Emitted by the kits' own code, whatever the message list says.
    for code in [
        kit_http::ApiError::not_found().code,
        kit_http::ApiError::method_not_allowed().code,
        kit_http::ApiError::account_deleted().code,
        kit_http::ApiError::validation().code,
        kit_http::ApiError::internal().code,
        "ambiguous_credentials",
        "csrf_failed",
        "idempotency_conflict",
        "idempotency_mismatch",
        "not_authenticated",
        "payload_too_large",
        "permission_denied",
        "precondition_failed",
        "precondition_required",
        "rate_limited",
        "session_required",
    ] {
        assert!(declared.contains(code), "{code}");
    }
    for m in kit_http::i18n::KIT_FIELD_MESSAGES {
        assert!(!declared.contains(m.code), "{} is no error.code", m.code);
    }
}

#[test]
fn paths_the_router_cannot_tell_apart_are_an_error() {
    let api = |other: &'static str| -> Api<()> {
        let route = |method, path, id| {
            let handler = if method == Method::Get {
                get(|| async {})
            } else {
                delete(|| async {})
            };
            Route::new(method, path, id, Access::Public, handler).doc("t", "s")
        };
        Api::new().module(vec![
            route(Method::Get, "/a/{id}", "one"),
            route(Method::Delete, other, "two"),
        ])
    };
    let e = api("/a/{slug}").validate().expect_err("two names");
    assert!(e.contains("/a/{slug}") && e.contains("/a/{id}"), "{e}");
    assert!(api("/a/{*rest}").validate().is_err());
    for fine in ["/a/{id}", "/a/new", "/a/{slug}/x"] {
        api(fine).validate().expect(fine);
        let _ = api(fine).router();
    }
}

#[test]
fn a_query_documents_its_422_and_no_csrf_drops_the_header() {
    let hook = |id| {
        Route::<()>::new(
            Method::Post,
            "/api/v1/hook",
            id,
            Access::Public,
            post(|| async {}),
        )
        .doc("t", "Hook")
        .no_content()
    };
    let document = |route| {
        let doc = Api::new().module(vec![route]).openapi(&ApiInfo {
            title: "t",
            version: "1",
            description: "",
        });
        doc["paths"]["/api/v1/hook"]["post"].clone()
    };
    let with_query = document(hook("a").query::<Product>());
    assert_eq!(
        with_query["responses"]["422"]["x-error-codes"],
        json!(["validation_failed"])
    );
    assert!(document(hook("b"))["responses"]["422"].is_null());

    assert!(with_query.to_string().contains("CsrfToken"));
    assert_eq!(
        with_query["responses"]["403"]["x-error-codes"],
        json!(["csrf_failed"])
    );
    let signed = document(hook("c").no_csrf());
    assert!(!signed.to_string().contains("CsrfToken"));
    assert!(signed["responses"]["403"].is_null());
}

#[test]
fn a_signed_in_only_get_documents_the_refusal_of_api_tokens() {
    let mine = Route::<()>::new(
        Method::Get,
        "/me",
        "me",
        Access::Authenticated,
        axum::routing::get(|| async {}),
    )
    .doc("t", "me");
    let doc = Api::new().module(vec![mine]).openapi(&ApiInfo {
        title: "t",
        version: "1",
        description: "d",
    });
    let responses = &doc["paths"]["/me"]["get"]["responses"];
    assert!(responses["401"].is_object(), "{responses}");
    let refused = &responses["403"];
    assert!(
        refused.to_string().contains("session_required"),
        "{refused}"
    );
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Shared {
    note: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Filter {
    state: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct Answer {
    always: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sometimes: Option<String>,
    parts: Vec<Part>,
    shared: Shared,
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[allow(dead_code, reason = "only its schema is used")]
enum Part {
    Text { text: String, lang: Option<String> },
}

#[test]
fn an_answer_requires_the_fields_the_server_always_sends() {
    let route = |id, path| {
        Route::<()>::new(
            Method::Post,
            path,
            id,
            Access::Public,
            post(|| async { StatusCode::OK }),
        )
        .doc("t", "T")
    };
    let api = Api::new().module(vec![
        route("a", "/a").returns::<Answer>(200, || json!({})),
        route("b", "/b").body::<Shared>(),
        route("c", "/c").query::<Filter>(),
    ]);
    let doc = api.openapi(&INFO);
    let schemas = &doc["components"]["schemas"];
    assert_eq!(
        schemas["Answer"]["required"],
        json!(["always", "parts", "shared"])
    );
    let part = &schemas["Part"]["oneOf"][0]["required"];
    assert_eq!(part, &json!(["kind", "text", "lang"]));
    // Also a request body: there the field may be left out.
    assert!(schemas["Shared"].get("required").is_none());
    assert!(schemas["Filter"].get("required").is_none());
}

#[test]
fn the_names_of_the_error_envelope_are_taken() {
    #[derive(Serialize, JsonSchema)]
    struct Error {
        own: bool,
    }
    let api = Api::<()>::new().module(vec![
        Route::new(
            Method::Get,
            "/a",
            "a",
            Access::Public,
            get(|| async { StatusCode::OK }),
        )
        .doc("t", "T")
        .returns::<Error>(200, || json!({"own": true})),
    ]);
    let e = api.validate_components(&INFO).expect_err("name taken");
    assert!(e.contains("Error"), "{e}");
}

#[test]
fn pages_are_documented_as_html() {
    let page = |id, path| {
        Route::<()>::new(
            Method::Get,
            path,
            id,
            Access::Public,
            get(|| async { StatusCode::OK }),
        )
        .doc("t", "T")
        .errors(NOT_FOUND)
        .html_page()
    };
    let api = Api::new().module(vec![
        page("a", "/a"),
        page("b", "/b").returns::<Product>(200, || json!({})),
    ]);
    let doc = api.openapi(&INFO);
    let types = |path: &str, status: &str| {
        let content = &doc["paths"][path]["get"]["responses"][status]["content"];
        let types: Vec<&String> = content.as_object().expect("content").keys().collect();
        format!("{types:?}")
    };
    assert_eq!(types("/a", "200"), r#"["text/html"]"#);
    assert_eq!(types("/a", "404"), r#"["text/html"]"#);
    assert_eq!(types("/b", "200"), r#"["application/json", "text/html"]"#);
    assert_eq!(types("/b", "404"), r#"["application/json"]"#);
}

const INFO: ApiInfo = ApiInfo {
    title: "t",
    version: "1",
    description: "",
};

#[test]
fn an_example_must_fit_its_schema() {
    let check = |example: fn() -> serde_json::Value| {
        Api::<()>::new()
            .module(vec![
                Route::new(
                    Method::Get,
                    "/a",
                    "getA",
                    Access::Public,
                    get(|| async { StatusCode::OK }),
                )
                .doc("t", "T")
                .returns::<Answer>(200, example),
            ])
            .validate_examples(&INFO)
    };
    let fine = || {
        json!({"always": null, "shared": {"note": "n"},
               "parts": [{"kind": "text", "text": "t", "lang": null}]})
    };
    check(fine).expect("fits");
    let e = check(|| json!({"parts": [], "shared": {}})).expect_err("a field is missing");
    assert_eq!(e, "getA: example has no always");
    let e = check(|| json!({"always": null, "parts": [{"kind": "x"}], "shared": {}}));
    assert!(e.expect_err("no such variant").contains("example.parts[0]"));
    let e = check(|| json!({"always": 1, "parts": [], "shared": {}}));
    assert!(e.expect_err("a number").contains("example.always"));
}

#[test]
fn an_example_of_a_map_or_a_tuple_must_fit_too() {
    #[derive(serde::Serialize, schemars::JsonSchema)]
    struct Mixed {
        counts: std::collections::HashMap<String, i64>,
        pair: (String, i64),
    }
    let check = |example: fn() -> serde_json::Value| {
        let handler = get(|| async { StatusCode::OK });
        Api::<()>::new()
            .module(vec![
                Route::new(Method::Get, "/m", "getM", Access::Public, handler)
                    .doc("t", "T")
                    .returns::<Mixed>(200, example),
            ])
            .validate_examples(&INFO)
    };
    check(|| json!({"counts": {"a": 1}, "pair": ["x", 2]})).expect("fits");
    for (example, place) in [
        (
            (|| json!({"counts": {"a": "x"}, "pair": ["x", 2]})) as fn() -> serde_json::Value,
            "example.counts.a",
        ),
        (|| json!({"counts": {}, "pair": [1, 2]}), "example.pair[0]"),
        (|| json!({"counts": {}, "pair": ["x"]}), "example.pair has"),
        (
            || json!({"counts": {}, "pair": ["x", 2, 3]}),
            "example.pair",
        ),
    ] {
        let e = check(example).expect_err(place);
        assert!(e.contains(place), "{e}");
    }
}
