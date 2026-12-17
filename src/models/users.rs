// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::{DateTime, Utc};
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use utoipa::ToSchema;

/// One linked external identity, keyed in [`IdentityMap`] by the auth provider
/// slug (matches `auth_providers.provider`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProviderIdentity {
    pub subject: String,
    // Microsoft only. Unlike the subject, which Microsoft issues per app, these two stay the same
    // when the provider moves to another app; see [`MicrosoftIds`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    // Whether the provider verified `email` at the last sign-in; absent on older links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_at: Option<DateTime<Utc>>,
}

impl ProviderIdentity {
    /// The stored Microsoft tenant and object IDs, when both are present and well formed.
    pub fn microsoft_ids(&self) -> Option<MicrosoftIds> {
        MicrosoftIds::new(self.tenant_id.as_deref()?, self.object_id.as_deref()?)
    }
}

/// A Microsoft account's tenant (`tid`) and object (`oid`) IDs. Microsoft issues each app its own
/// `sub` for a person, but documents `oid` as the same for every app and the pair as the key for
/// services that share users, so it finds the account again after the provider moves between
/// Grengin's SSO proxy and the organization's own app. An object ID means nothing outside its
/// tenant: the two are only ever compared together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicrosoftIds {
    pub tenant_id: String,
    pub object_id: String,
}

impl MicrosoftIds {
    /// Both must be canonical lowercase GUIDs; anything else counts as absent.
    pub fn new(tenant_id: &str, object_id: &str) -> Option<Self> {
        let canonical = |value: &str| {
            Uuid::try_parse(value).is_ok_and(|parsed| parsed.hyphenated().to_string() == value)
        };
        (canonical(tenant_id) && canonical(object_id)).then(|| Self {
            tenant_id: tenant_id.to_string(),
            object_id: object_id.to_string(),
        })
    }

    /// The `identities @>` document for an account with these IDs.
    pub fn identities_match(&self) -> serde_json::Value {
        serde_json::json!({
            "azure": { "tenantId": self.tenant_id, "objectId": self.object_id }
        })
    }
}

/// Contents of `users.identities`. Keyed by provider slug so a runtime-configured
/// provider needs no schema change, unlike the fixed google_id/azure_id columns.
pub type IdentityMap = HashMap<String, ProviderIdentity>;

/// Onboarding tour-guide progress, stored under the `tourGuide` key of
/// `users.metadata`, written with defaults when an account is created.
/// `first_login_at` is when the user was first granted tokens and `first_login`
/// stays true until the next granted login; both are backend-owned and never
/// accepted from a client. Only `guide_page_count` is client-writable.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TourGuideMetadata {
    #[serde(default)]
    pub first_login: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_login_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub guide_page_count: i32,
}

impl TourGuideMetadata {
    /// Builds the full `users.metadata` value with this struct set at the
    /// "tourGuide" key; every other key already in `existing` is preserved,
    /// since the column is a shared catch-all across features.
    pub fn merge_into(&self, existing: Option<&serde_json::Value>) -> Option<serde_json::Value> {
        let mut map = match existing {
            Some(serde_json::Value::Object(map)) => map.clone(),
            _ => serde_json::Map::new(),
        };
        map.insert("tourGuide".to_string(), serde_json::to_value(self).ok()?);
        Some(serde_json::Value::Object(map))
    }

    /// Applies a login that was granted tokens; returns false when nothing changed.
    pub fn record_granted_login(&mut self) -> bool {
        if self.first_login_at.is_none() {
            self.first_login = true;
            self.first_login_at = Some(Utc::now());
        } else if self.first_login {
            self.first_login = false;
        } else {
            return false;
        }
        true
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, EnumIter, DeriveActiveEnum, Serialize, Deserialize, ToSchema,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "lowercase"
)]
#[serde(rename_all = "lowercase")]
pub enum UserStatus {
    Active,
    Deactivated,
    Deleted,
    Suspended,
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "users", rename_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub struct Model {
    #[sea_orm(primary_key, unique, indexed)]
    pub id: Uuid,
    pub status: UserStatus,
    pub picture: Option<String>,
    #[sea_orm(column_type = "Text", indexed)]
    pub email: String,
    pub email_verified: bool,
    pub name: Option<String>,
    pub password: Option<String>,
    #[sea_orm(column_type = "Text", unique, indexed, nullable)]
    pub google_id: Option<String>,
    #[sea_orm(column_type = "Text", unique, indexed, nullable)]
    pub azure_id: Option<String>,
    pub mfa_enabled: bool,
    pub mfa_secret: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_login_at: DateTime<Utc>,
    pub password_changed_at: Option<DateTime<Utc>>,
    pub hd: Option<String>,          //hosted domain of user email/website
    pub department_id: Option<Uuid>, // previously department Option<String>
    pub is_independent: bool,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub effective_permissions: Option<serde_json::Value>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub metadata: Option<serde_json::Value>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub identities: Option<serde_json::Value>,
}

impl Model {
    pub fn identity_map(&self) -> IdentityMap {
        self.identities
            .as_ref()
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default()
    }

    pub fn identity_for(&self, provider: &str) -> Option<ProviderIdentity> {
        self.identity_map().remove(provider)
    }

    pub fn tour_guide_metadata(&self) -> Option<TourGuideMetadata> {
        self.metadata
            .as_ref()
            .and_then(|value| value.get("tourGuide"))
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(has_many = "super::conversations::Entity")]
    Conversations,
    #[sea_orm(has_many = "super::files::Entity")]
    Files,
    #[sea_orm(
        belongs_to = "super::departments::Entity",
        from = "Column::DepartmentId",
        to = "super::departments::Column::Id"
    )]
    Departments,
}

impl Related<super::conversations::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Conversations.def()
    }
}

impl Related<super::files::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Files.def()
    }
}

impl Related<super::departments::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Departments.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

#[cfg(test)]
mod tests {
    use super::*;

    const TENANT: &str = "11111111-2222-4333-8444-555555555555";
    const OBJECT: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";

    #[test]
    fn microsoft_ids_accept_only_canonical_lowercase_guids() {
        assert!(MicrosoftIds::new(TENANT, OBJECT).is_some());
        for malformed in [
            OBJECT.to_uppercase(),
            format!("{{{TENANT}}}"),
            TENANT.replace('-', ""),
            format!(" {TENANT}"),
            "not-a-guid".to_string(),
        ] {
            assert_eq!(MicrosoftIds::new(&malformed, OBJECT), None, "{malformed:?}");
            assert_eq!(MicrosoftIds::new(TENANT, &malformed), None, "{malformed:?}");
        }
    }

    // Stored in every account that signed in with Microsoft: a renamed field loses the IDs.
    #[test]
    fn stored_identity_uses_the_contract_names() {
        let stored = serde_json::json!({
            "subject": "pairwise-subject",
            "tenantId": TENANT,
            "objectId": OBJECT,
            "email": "ada@acme.com",
            "emailVerified": true,
            "linkedAt": "2026-12-12T10:00:00Z"
        });
        let identity: ProviderIdentity =
            serde_json::from_value(stored.clone()).expect("stored identity");
        assert_eq!(identity.microsoft_ids(), MicrosoftIds::new(TENANT, OBJECT));
        assert_eq!(serde_json::to_value(&identity).expect("serialized"), stored);
    }
}
