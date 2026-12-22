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
#[allow(dead_code)]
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
    // A validation-only registry: never passed to key_component.
    assert_eq!(upload_api().openapi(&info), upload_api().openapi(&info));
    assert!(reg.contains("x"));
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
    assert!(
        body.contains("field_required") && body.contains("Idempotency-Key"),
        "{body}"
    );
    let (st, body) = call("/opt", Some("a b")).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("field_invalid"), "{body}");
}
