// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum NotReadyReason {
    MigrationsPending,
    // Migrated after this process started: SSO stayed off until a restart.
    RestartRequired,
}

#[derive(Debug, Serialize)]
pub struct DeploymentHealth {
    pub status: &'static str,
    pub version: &'static str,
    pub migration_head: Option<String>,
    pub expected_migration_head: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_ready: Option<NotReadyReason>,
}

impl DeploymentHealth {
    pub fn is_ready(&self) -> bool {
        self.not_ready.is_none()
    }
}
