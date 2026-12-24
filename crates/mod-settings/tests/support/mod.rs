//! A small catalog for the module's own tests: two groups with typed documents.
#![allow(
    dead_code,
    reason = "shared by several test binaries, not all use everything"
)]

use async_trait::async_trait;
use kit_http::ApiError;
use mod_settings::{GroupDocs, PublicView, SavedListMeta, SavedLists, SettingsCatalog};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ToyGroup {
    General,
    Flags,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct General {
    pub(crate) title: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Flags {
    pub(crate) maintenance: bool,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub(crate) enum ToyBody {
    General(General),
    Flags(Flags),
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ToyAdmin {
    pub(crate) general: General,
    pub(crate) general_version: i32,
    pub(crate) general_by: Option<String>,
    pub(crate) flags: Flags,
    pub(crate) flags_version: i32,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ToyPublic {
    pub(crate) title: String,
    pub(crate) maintenance: bool,
}

pub(crate) struct Toy;

fn invalid() -> ApiError {
    ApiError::validation().field("body", "setting_invalid")
}

fn norm<T: Serialize + for<'de> Deserialize<'de>>(v: Value) -> Result<Value, ApiError> {
    let t: T = serde_json::from_value(v).map_err(|_| invalid())?;
    serde_json::to_value(t).map_err(|_| ApiError::internal())
}

#[async_trait]
impl SettingsCatalog for Toy {
    type Group = ToyGroup;
    type Body = ToyBody;
    type Admin = ToyAdmin;
    type Public = ToyPublic;

    fn groups() -> &'static [ToyGroup] {
        &[ToyGroup::General, ToyGroup::Flags]
    }

    fn key(g: ToyGroup) -> &'static str {
        match g {
            ToyGroup::General => "general",
            ToyGroup::Flags => "flags",
        }
    }

    fn normalize(g: ToyGroup, stored: Value) -> Result<Value, ApiError> {
        match g {
            ToyGroup::General => norm::<General>(stored),
            ToyGroup::Flags => norm::<Flags>(stored),
        }
    }

    async fn validate(
        &self,
        _: &mut PgConnection,
        g: ToyGroup,
        body: Value,
    ) -> Result<Value, ApiError> {
        let v = Self::normalize(g, body)?;
        if g == ToyGroup::General && v["title"].as_str().is_some_and(|t| t.len() > 20) {
            return Err(ApiError::validation().field("title", "setting_too_long"));
        }
        Ok(v)
    }

    async fn admin(&self, _: &mut PgConnection, d: GroupDocs) -> Result<ToyAdmin, ApiError> {
        Ok(ToyAdmin {
            general: d.typed("general")?,
            general_version: d.get("general").version,
            general_by: d.get("general").updated_by_name.clone(),
            flags: d.typed("flags")?,
            flags_version: d.get("flags").version,
        })
    }

    async fn public(
        &self,
        _: &mut PgConnection,
        d: GroupDocs,
    ) -> Result<PublicView<ToyPublic>, ApiError> {
        let g: General = d.typed("general")?;
        let f: Flags = d.typed("flags")?;
        Ok(PublicView {
            etag: format!(
                "\"t{}.{}\"",
                d.get("general").version,
                d.get("flags").version
            ),
            body: ToyPublic {
                title: g.title,
                maintenance: f.maintenance,
            },
        })
    }

    fn admin_example() -> Value {
        json!({"general": {"title": ""}, "general_version": 1, "general_by": null, "flags": {"maintenance": false}, "flags_version": 1})
    }
    fn public_example() -> Value {
        json!({"title": "", "maintenance": false})
    }
    fn audit_example() -> Value {
        json!({"results": [], "count": 0})
    }
}

/// The lists the source app uses, with their view permissions.
pub(crate) fn lists() -> SavedLists {
    let mut r = SavedListMeta::registry();
    for (k, p) in [
        ("tickets", "tickets.view"),
        ("customers", "users.view"),
        ("products", "catalog.view"),
        ("orders", "orders.view"),
        ("invoices", "invoices.view"),
    ] {
        r.add(k, SavedListMeta { view_permission: p });
    }
    r
}
