// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    dto::deployment::{DeploymentHealth, NotReadyReason},
    state::AppState,
};
use sea_orm::DatabaseConnection;

pub async fn load_deployment_health(app_state: &AppState) -> DeploymentHealth {
    let db = &app_state.database;
    let expected = migration::migration_head();
    let applied = migration::applied_migration_head(db).await;
    if let Err(error) = &applied {
        eprintln!("migration health lookup failed: {error}");
    }
    let not_ready = not_ready_reason(migrations_behind(db).await, app_state.oidc_providers_loaded);
    DeploymentHealth {
        status: if not_ready.is_none() {
            "Okay"
        } else {
            "Degraded"
        },
        version: env!("CARGO_PKG_VERSION"),
        migration_head: applied.ok().flatten(),
        expected_migration_head: expected,
        not_ready,
    }
}

fn not_ready_reason(migrations_behind: bool, sso_loaded: bool) -> Option<NotReadyReason> {
    if migrations_behind {
        Some(NotReadyReason::MigrationsPending)
    } else if !sso_loaded {
        Some(NotReadyReason::RestartRequired)
    } else {
        None
    }
}

pub async fn migrations_behind(db: &DatabaseConnection) -> bool {
    match migration::has_unapplied_migrations(db).await {
        Ok(behind) => behind,
        Err(error) => {
            eprintln!("migration status lookup failed, treating the schema as behind: {error}");
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{NotReadyReason, not_ready_reason};

    #[test]
    fn ready_only_with_every_migration_applied_and_sso_loaded_at_startup() {
        assert_eq!(not_ready_reason(false, true), None);
        assert_eq!(
            not_ready_reason(true, true),
            Some(NotReadyReason::MigrationsPending),
            "any unapplied migration, not only the newest"
        );
        assert_eq!(
            not_ready_reason(true, false),
            Some(NotReadyReason::MigrationsPending)
        );
        assert_eq!(
            not_ready_reason(false, false),
            Some(NotReadyReason::RestartRequired),
            "migrated in place after startup skipped SSO"
        );
    }
}
