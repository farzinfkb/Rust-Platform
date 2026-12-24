//! Staff API for editable bot texts (`bot_texts.manage`).

use axum::{
    Json,
    extract::{FromRef, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use kit_api::{Access, Caller, ErrorSpec, Method, Page, PageQuery, Route};
use kit_db::{Redacted, Uuid};
use kit_http::{ApiError, JsonBody, Path, Query};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::core::{
    label::LabelError,
    template::TemplateError,
    texts::{Lang, TextDef, TextError},
};
use crate::text_store::{Override, Texts, TextsError};

/// Permission of all three routes.
pub const PERMISSION: &str = "bot_texts.manage";
/// Permissions this module adds to the role catalogue.
pub const PERMISSIONS: &[&str] = &[PERMISSION];

/// One language of a text, as the panel edits it.
#[allow(
    missing_docs,
    reason = "a doc comment is part of the published schema, which stays as it is"
)]
#[derive(Clone, Serialize, JsonSchema)]
pub struct BotTextTranslation {
    /// `fa`, `ar` or `en`.
    pub lang: String,
    pub default: String,
    /// The staff-edited text, absent while the default is in use.
    #[serde(rename = "override")]
    pub override_body: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
    pub updated_by: Option<Uuid>,
}

/// An editable bot text with all its languages.
#[allow(
    missing_docs,
    reason = "a doc comment is part of the published schema, which stays as it is"
)]
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct BotText {
    pub key: String,
    /// `half` or `full` when the text is a button label (length rule applies), else absent.
    pub label_width: Option<String>,
    /// Set for a text that is not a message (a command description): plain text without HTML, at
    /// most this many characters.
    pub plain_max: Option<u16>,
    /// Placeholders the text may use, as `{name}`.
    pub vars: Vec<String>,
    pub translations: Vec<BotTextTranslation>,
}

/// Filter and paging of the text list.
#[allow(
    missing_docs,
    reason = "a doc comment is part of the published schema, which stays as it is"
)]
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct BotTextQuery {
    #[serde(flatten)]
    pub page: PageQuery,
    /// Only keys starting with this.
    pub prefix: Option<String>,
}

/// New text of one key in one language.
#[allow(
    missing_docs,
    reason = "a doc comment is part of the published schema, which stays as it is"
)]
#[derive(Clone, Deserialize, JsonSchema)]
pub struct BotTextBody {
    pub body: String,
}

crate::core::debug_only! {
    BotTextTranslation { lang, updated_at, updated_by }
    BotTextBody {}
}

fn view(def: &TextDef, overrides: &[Override]) -> BotText {
    BotText {
        key: def.key.0.to_owned(),
        label_width: def.label.map(|w| w.as_str().to_owned()),
        plain_max: def.plain_max,
        vars: def.vars.iter().map(|v| (*v).to_owned()).collect(),
        translations: Lang::ALL
            .iter()
            .map(|&lang| {
                let o = overrides
                    .iter()
                    .find(|o| o.key == def.key.0 && o.lang == lang.code());
                BotTextTranslation {
                    lang: lang.code().to_owned(),
                    default: def.default_for(lang).to_owned(),
                    override_body: o.map(|o| o.body.clone()),
                    updated_at: o.map(|o| o.updated_at),
                    updated_by: o.and_then(|o| o.updated_by),
                }
            })
            .collect(),
    }
}

fn example() -> Value {
    json!({
        "key": "menu.buy",
        "label_width": "half",
        "plain_max": null,
        "vars": [],
        "translations": [
            {"lang": "fa", "default": "🛒 خرید", "override": null, "updated_at": null, "updated_by": null},
            {"lang": "ar", "default": "🛒 شراء", "override": "🛒 اشترِ", "updated_at": "2026-12-20T09:00:00Z",
             "updated_by": "0198a4c2-0000-7000-8000-000000000001"},
            {"lang": "en", "default": "🛒 Buy", "override": null, "updated_at": null, "updated_by": null}
        ]
    })
}

fn page_example() -> Value {
    json!({"results": [example()], "count": 1})
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "passed to `map_err` directly"
)]
fn db_err(e: sqlx::Error) -> ApiError {
    ApiError::logged("bot texts database error", Redacted(&e))
}

fn text_err(e: TextsError) -> ApiError {
    match e {
        TextsError::UnknownKey => ApiError::not_found(),
        TextsError::Db(e) => db_err(e),
        TextsError::Invalid(t) => {
            let code = match t {
                TextError::Empty => "bot_text_empty",
                TextError::TooLong => "bot_text_too_long",
                TextError::PlainTooLong => "bot_text_command_too_long",
                TextError::Template(TemplateError::UnknownPlaceholders(_)) => {
                    "bot_text_unknown_placeholder"
                }
                TextError::Html => "bot_text_bad_html",
                TextError::Label(LabelError::Empty) => "bot_text_label_empty",
                TextError::Label(LabelError::TooLong { .. }) => "bot_text_label_too_long",
            };
            ApiError::validation().field("body", code)
        }
    }
}

async fn list<S>(
    State(state): State<S>,
    Query(q): Query<BotTextQuery>,
) -> Result<Json<Page<BotText>>, ApiError>
where
    Texts: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let texts = Texts::from_ref(&state);
    let overrides = texts.load().await.map_err(db_err)?;
    let prefix = q.prefix.as_deref().unwrap_or_default();
    let all: Vec<BotText> = texts
        .registry()
        .iter()
        .filter(|d| d.key.0.starts_with(prefix))
        .map(|d| view(d, &overrides))
        .collect();
    let count = i64::try_from(all.len()).map_err(|_| ApiError::internal())?;
    if q.page.is_past_end(count) {
        return Err(ApiError::not_found());
    }
    let results = all
        .into_iter()
        .skip(usize::try_from(q.page.offset()).unwrap_or(0))
        .take(usize::try_from(q.page.limit()).unwrap_or(0))
        .collect();
    Ok(Json(Page::new(results, count)))
}

fn parse_lang(lang: &str) -> Result<Lang, ApiError> {
    Lang::parse(lang).ok_or_else(ApiError::not_found)
}

async fn one(texts: &Texts, key: &str) -> Result<BotText, ApiError> {
    let def = texts.registry().get(key).ok_or_else(ApiError::not_found)?;
    let overrides = texts.load_key(key).await.map_err(db_err)?;
    Ok(view(def, &overrides))
}

async fn put<S>(
    State(state): State<S>,
    caller: Caller,
    Path((key, lang)): Path<(String, String)>,
    JsonBody(body): JsonBody<BotTextBody>,
) -> Result<Json<BotText>, ApiError>
where
    Texts: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let actor = caller.user()?;
    let texts = Texts::from_ref(&state);
    let lang = parse_lang(&lang)?;
    texts
        .set(&key, lang, &body.body, Some(actor))
        .await
        .map_err(text_err)?;
    tracing::info!(%actor, key = %key, lang = lang.code(), "bot text changed");
    Ok(Json(one(&texts, &key).await?))
}

async fn reset<S>(
    State(state): State<S>,
    caller: Caller,
    Path((key, lang)): Path<(String, String)>,
) -> Result<StatusCode, ApiError>
where
    Texts: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    let actor = caller.user()?;
    let texts = Texts::from_ref(&state);
    let lang = parse_lang(&lang)?;
    texts.reset(&key, lang).await.map_err(text_err)?;
    tracing::info!(%actor, key = %key, lang = lang.code(), "bot text reset");
    Ok(StatusCode::NO_CONTENT)
}

const fn err(status: u16, code: &'static str) -> ErrorSpec {
    ErrorSpec { status, code }
}

const LIST_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(422, "validation_failed")];
const PUT_ERRORS: &[ErrorSpec] = &[err(404, "not_found"), err(422, "validation_failed")];
const RESET_ERRORS: &[ErrorSpec] = &[err(404, "not_found")];

/// Routes of the staff API; `Texts` must be extractable from the app state.
pub fn routes<S>() -> Vec<Route<S>>
where
    Texts: FromRef<S>,
    S: Clone + Send + Sync + 'static,
{
    use axum::routing::{delete, get, put as put_route};
    vec![
        Route::new(
            Method::Get,
            "/api/v1/admin/bot-texts",
            "adminListBotTexts",
            Access::Perm(PERMISSION),
            get(list::<S>),
        )
        .doc(
            "admin-bot-texts",
            "Every editable bot text with its default and override per language (fa, ar, en); optional key prefix filter",
        )
        .query::<BotTextQuery>()
        .returns::<Page<BotText>>(200, page_example)
        .errors(LIST_ERRORS),
        Route::new(
            Method::Put,
            "/api/v1/admin/bot-texts/{key}/{lang}",
            "adminPutBotText",
            Access::Perm(PERMISSION),
            put_route(put::<S>),
        )
        .doc(
            "admin-bot-texts",
            "Override one text in one language; the body must be valid Telegram HTML (error bot_text_bad_html), placeholders must be ones the text allows and button labels follow the length rule",
        )
        .body::<BotTextBody>()
        .returns::<BotText>(200, example)
        .errors(PUT_ERRORS)
        .dangerous(false),
        Route::new(
            Method::Delete,
            "/api/v1/admin/bot-texts/{key}/{lang}",
            "adminResetBotText",
            Access::Perm(PERMISSION),
            delete(reset::<S>),
        )
        .doc(
            "admin-bot-texts",
            "Remove the override of one text in one language (back to the default)",
        )
        .no_content()
        .dangerous(false)
        .errors(RESET_ERRORS),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_shows_no_text() {
        let body = BotTextBody {
            body: "PRIVATE".into(),
        };
        let text = BotTextTranslation {
            lang: "en".into(),
            default: "Buy".into(),
            override_body: Some("PRIVATE".into()),
            updated_at: None,
            updated_by: None,
        };
        let shown = format!("{body:?} {text:?}");
        assert!(!shown.contains("PRIVATE"), "{shown}");
    }
}
