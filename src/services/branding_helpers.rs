// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::Utc;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, IntoActiveModel};
use uuid::Uuid;

use crate::{
    auth::{
        error::AuthError,
        permissions::{PERMISSION_AI_PLATFORM_MANAGE, PERMISSION_AI_PLATFORM_VIEW},
    },
    dto::branding::Branding,
    models::branding,
    services::authorization::{AuthorizationService, PermissionScopeMode},
    state::SharedState,
};

pub fn create_default_branding() -> branding::Model {
    branding::Model {
        id: Uuid::new_v4(),
        name: "Grengin".into(),
        logo_url: None,
        color_primary: "#4079c5".into(),
        color_accent: "#2d906b".into(),
        font_family: "Coustard".into(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

pub fn model_to_response(model: &branding::Model) -> Branding {
    Branding {
        name: model.name.clone(),
        logo_url: model.logo_url.clone(),
        color_primary: model.color_primary.clone(),
        color_accent: model.color_accent.clone(),
        font_family: model.font_family.clone(),
    }
}

// A custom role may hold ai_platform:manage without ai_platform:view, and must keep its access.
pub async fn ensure_branding_viewable(
    db: &DatabaseConnection,
    actor_id: Uuid,
) -> Result<(), AuthError> {
    let authz = AuthorizationService::new(db);
    if authz
        .holds_org_wide(actor_id, PERMISSION_AI_PLATFORM_MANAGE)
        .await?
    {
        return Ok(());
    }
    authz
        .ensure_permission(
            actor_id,
            PERMISSION_AI_PLATFORM_VIEW,
            None,
            PermissionScopeMode::RequireOrgWide,
            None,
        )
        .await
}

pub async fn get_or_create_branding(app_state: &SharedState) -> Result<branding::Model, AuthError> {
    let branding_model = branding::Entity::find()
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("branding query error: {e}");
            AuthError::DbTimeout
        })?;

    if let Some(model) = branding_model {
        Ok(model)
    } else {
        let default_branding = create_default_branding();
        default_branding
            .clone()
            .into_active_model()
            .insert(&app_state.database)
            .await
            .map_err(|e| {
                eprintln!("branding insert error: {e}");
                AuthError::DbTimeout
            })?;
        Ok(default_branding)
    }
}
