// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{fmt, path::Path, time::Duration};

use chrono::Utc;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use serde_json::json;

use crate::{
    auth::permissions::PERMISSION_SYSTEM_MAINTAIN,
    error::AppError,
    models::notifications,
    services::{
        notifications::{NotificationDraft, deliver, org_wide_permission_holders},
        system_metrics::disk_space,
    },
    state::SharedState,
};

const CHECK_EVERY: Duration = Duration::from_secs(5 * 60);
// A level alerts again only after usage has dropped this far below its threshold, so a disk
// hovering at 75% or 90% does not alert on every check.
const REARM_MARGIN_PERCENT: f64 = 5.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StorageLevel {
    Normal,
    NearFull,
    Critical,
}

impl StorageLevel {
    const ALERTING: [StorageLevel; 2] = [StorageLevel::NearFull, StorageLevel::Critical];

    fn from_used_percent(used_percent: f64) -> Self {
        if used_percent >= StorageLevel::Critical.threshold_percent() {
            StorageLevel::Critical
        } else if used_percent >= StorageLevel::NearFull.threshold_percent() {
            StorageLevel::NearFull
        } else {
            StorageLevel::Normal
        }
    }

    fn threshold_percent(self) -> f64 {
        match self {
            StorageLevel::Normal => 0.0,
            StorageLevel::NearFull => 75.0,
            StorageLevel::Critical => 90.0,
        }
    }
}

impl fmt::Display for StorageLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            StorageLevel::Normal => "storage.normal",
            StorageLevel::NearFull => "storage.near_full",
            StorageLevel::Critical => "storage.critical",
        })
    }
}

impl TryFrom<String> for StorageLevel {
    type Error = String;

    fn try_from(kind: String) -> Result<Self, Self::Error> {
        [
            StorageLevel::Normal,
            StorageLevel::NearFull,
            StorageLevel::Critical,
        ]
        .into_iter()
        .find(|level| level.to_string() == kind)
        .ok_or(kind)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct StorageUsage {
    total_bytes: u64,
    available_bytes: u64,
}

impl StorageUsage {
    fn read(root: &Path) -> Option<Self> {
        let (total_bytes, available_bytes) = disk_space(root.to_str()?)?;
        Some(Self {
            total_bytes,
            available_bytes,
        })
    }

    fn used_bytes(self) -> u64 {
        self.total_bytes.saturating_sub(self.available_bytes)
    }

    fn used_percent(self) -> f64 {
        self.used_bytes() as f64 * 100.0 / self.total_bytes.max(1) as f64
    }

    fn draft(self, level: StorageLevel) -> NotificationDraft {
        let used = self.used_percent().floor();
        let free = format!("{:.1} GiB", self.available_bytes as f64 / GIB);
        let (title, body) = match level {
            StorageLevel::Critical => (
                "File storage is almost full".to_string(),
                format!(
                    "The disk that stores uploaded files is {used}% full, with {free} free. Uploads will fail when it runs out: free up space or add capacity now."
                ),
            ),
            _ => (
                "File storage is filling up".to_string(),
                format!(
                    "The disk that stores uploaded files is {used}% full, with {free} free. Free up space or add capacity before it runs out."
                ),
            ),
        };
        NotificationDraft {
            department_id: None,
            kind: level.to_string(),
            title,
            body,
            payload: json!({
                "kind": level.to_string(),
                "threshold_percent": level.threshold_percent(),
                "used_percent": (self.used_percent() * 10.0).round() / 10.0,
                "used_bytes": self.used_bytes(),
                "available_bytes": self.available_bytes,
                "total_bytes": self.total_bytes,
            }),
            period_start: Utc::now(),
        }
    }
}

#[derive(Debug)]
struct StorageAlertMonitor {
    alerted: StorageLevel,
    resumed: bool,
}

impl StorageAlertMonitor {
    // Starts from the last alert sent. Whether usage fell and re-armed it before the restart is not
    // recorded, so on the first reading every level the disk is below counts as re-armed.
    fn resume(alerted: StorageLevel) -> Self {
        Self {
            alerted,
            resumed: true,
        }
    }

    fn observe(&mut self, used_percent: f64) -> Option<StorageLevel> {
        let margin = if std::mem::take(&mut self.resumed) {
            0.0
        } else {
            REARM_MARGIN_PERCENT
        };
        self.alerted = self
            .alerted
            .min(StorageLevel::from_used_percent(used_percent + margin));
        let level = StorageLevel::from_used_percent(used_percent);
        (level > self.alerted).then_some(level)
    }

    // A level counts as alerted only once someone received it, so an admin who appears later
    // still gets the alert while usage stays high.
    fn delivered(&mut self, level: StorageLevel, recipients: usize) {
        if recipients > 0 {
            self.alerted = level;
        }
    }
}

pub fn spawn_storage_alerts(state: SharedState) {
    tokio::spawn(async move {
        let mut monitor = StorageAlertMonitor::resume(last_alerted_level(&state.database).await);
        let mut ticker = tokio::time::interval(CHECK_EVERY);
        loop {
            ticker.tick().await;
            // statvfs can block for a long time on a stalled network mount.
            let root = state.settings.file_storage_root.clone();
            let Ok(Some(usage)) =
                tokio::task::spawn_blocking(move || StorageUsage::read(&root)).await
            else {
                continue;
            };
            let Some(level) = monitor.observe(usage.used_percent()) else {
                continue;
            };
            match alert_admins(&state, usage.draft(level)).await {
                Ok(recipients) => monitor.delivered(level, recipients),
                Err(error) => eprintln!("storage alert delivery failed: {error:?}"),
            }
        }
    });
}

async fn alert_admins(state: &SharedState, draft: NotificationDraft) -> Result<usize, AppError> {
    let admins = org_wide_permission_holders(&state.database, PERMISSION_SYSTEM_MAINTAIN).await?;
    deliver(state, admins, draft).await
}

// Seeds the monitor after a restart so a disk that is still full does not alert again.
async fn last_alerted_level<C: ConnectionTrait>(db: &C) -> StorageLevel {
    let kinds = StorageLevel::ALERTING.map(|level| level.to_string());
    match notifications::Entity::find()
        .select_only()
        .column(notifications::Column::Kind)
        .filter(notifications::Column::Kind.is_in(kinds))
        .order_by_desc(notifications::Column::CreatedAt)
        .into_tuple::<String>()
        .one(db)
        .await
    {
        Ok(kind) => kind
            .and_then(|kind| StorageLevel::try_from(kind).ok())
            .unwrap_or(StorageLevel::Normal),
        Err(error) => {
            eprintln!("storage alert history lookup failed: {error}");
            StorageLevel::Normal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(used_percent: u64) -> StorageUsage {
        StorageUsage {
            total_bytes: 100 * GIB as u64,
            available_bytes: (100 - used_percent) * GIB as u64,
        }
    }

    #[test]
    fn levels_start_at_75_and_90_percent() {
        assert_eq!(StorageLevel::from_used_percent(74.9), StorageLevel::Normal);
        assert_eq!(
            StorageLevel::from_used_percent(75.0),
            StorageLevel::NearFull
        );
        assert_eq!(
            StorageLevel::from_used_percent(89.9),
            StorageLevel::NearFull
        );
        assert_eq!(
            StorageLevel::from_used_percent(90.0),
            StorageLevel::Critical
        );
        assert_eq!(
            StorageLevel::from_used_percent(100.0),
            StorageLevel::Critical
        );
    }

    #[test]
    fn each_level_alerts_once_until_usage_drops_well_below_it() {
        let mut monitor = StorageAlertMonitor::resume(StorageLevel::Normal);
        let mut alerts = Vec::new();
        for used in [
            50.0, 76.0, 80.0, 74.0, 76.0, 91.0, 88.0, 91.0, 84.0, 91.0, 60.0, 75.0,
        ] {
            if let Some(level) = monitor.observe(used) {
                monitor.delivered(level, 1);
                alerts.push((used, level));
            }
        }
        assert_eq!(
            alerts,
            [
                (76.0, StorageLevel::NearFull),
                (91.0, StorageLevel::Critical),
                (91.0, StorageLevel::Critical),
                (75.0, StorageLevel::NearFull),
            ]
        );
    }

    #[test]
    fn a_jump_past_both_thresholds_sends_only_the_critical_alert() {
        let mut monitor = StorageAlertMonitor::resume(StorageLevel::Normal);
        assert_eq!(monitor.observe(95.0), Some(StorageLevel::Critical));
    }

    #[test]
    fn an_undelivered_alert_is_retried_on_the_next_check() {
        let mut monitor = StorageAlertMonitor::resume(StorageLevel::Normal);
        assert_eq!(monitor.observe(80.0), Some(StorageLevel::NearFull));
        assert_eq!(monitor.observe(80.0), Some(StorageLevel::NearFull));
    }

    #[test]
    fn an_alert_nobody_received_is_sent_again_once_someone_can_receive_it() {
        let mut monitor = StorageAlertMonitor::resume(StorageLevel::Normal);
        let level = monitor.observe(92.0).expect("critical alert");
        monitor.delivered(level, 0);
        let level = monitor.observe(92.0).expect("still owed to an admin");
        monitor.delivered(level, 1);
        assert_eq!(monitor.observe(92.0), None);
    }

    #[test]
    fn a_restart_while_still_full_does_not_alert_again() {
        let mut monitor = StorageAlertMonitor::resume(StorageLevel::Critical);
        assert_eq!(monitor.observe(92.0), None);
        assert_eq!(monitor.observe(80.0), None);
        assert_eq!(monitor.observe(91.0), Some(StorageLevel::Critical));
    }

    #[test]
    fn a_level_the_disk_is_below_after_a_restart_alerts_again() {
        let mut monitor = StorageAlertMonitor::resume(StorageLevel::Critical);
        assert_eq!(monitor.observe(87.0), None);
        assert_eq!(monitor.observe(91.0), Some(StorageLevel::Critical));

        let mut monitor = StorageAlertMonitor::resume(StorageLevel::NearFull);
        assert_eq!(monitor.observe(72.0), None);
        assert_eq!(monitor.observe(76.0), Some(StorageLevel::NearFull));
    }

    #[test]
    fn kinds_round_trip_and_reject_other_kinds() {
        for level in StorageLevel::ALERTING {
            assert_eq!(StorageLevel::try_from(level.to_string()), Ok(level));
        }
        assert!(StorageLevel::try_from("budget.low".to_string()).is_err());
    }

    #[test]
    fn the_alert_states_usage_and_free_space() {
        let draft = usage(78).draft(StorageLevel::NearFull);
        assert_eq!(draft.kind, "storage.near_full");
        assert_eq!(draft.department_id, None);
        assert_eq!(draft.title, "File storage is filling up");
        assert!(draft.body.contains("78% full, with 22.0 GiB free"));
        assert_eq!(draft.payload["threshold_percent"], 75.0);
        assert_eq!(draft.payload["used_percent"], 78.0);
        assert_eq!(draft.payload["available_bytes"], 22 * GIB as u64);

        let draft = usage(93).draft(StorageLevel::Critical);
        assert_eq!(draft.kind, "storage.critical");
        assert_eq!(draft.title, "File storage is almost full");
        assert!(draft.body.contains("93% full, with 7.0 GiB free"));
    }

    #[test]
    fn the_storage_root_reports_usage() {
        let usage = StorageUsage::read(Path::new("/")).expect("root filesystem usage");
        assert!(usage.total_bytes > 0);
        assert!((0.0..=100.0).contains(&usage.used_percent()));
    }

    #[tokio::test]
    #[ignore = "requires DB_URL pointing at the isolated grengin_security_test database"]
    async fn storage_alerts_reach_active_org_wide_maintainers_only() {
        use crate::models::{
            permissions, role_permissions, roles, user_role_assignments,
            users::{self, UserStatus},
        };
        use crate::services::notifications::insert_notifications;
        use sea_orm::{ActiveModelTrait, Database, PaginatorTrait, Set, TransactionTrait};
        use uuid::Uuid;

        let url = std::env::var("DB_URL").expect("test DB URL");
        assert_eq!(
            url::Url::parse(&url).unwrap().path(),
            "/grengin_security_test"
        );
        let db = Database::connect(url).await.unwrap();
        let txn = db.begin().await.unwrap();
        let now = Utc::now();
        let department_id = Uuid::new_v4();
        // Raw SQL: `path` is an ltree column, which the ORM cannot write.
        txn.execute_unprepared(&format!(
            r#"INSERT INTO departments (id, name, path, depth, "createdAt", "updatedAt") VALUES ('{department_id}', 'storage-alert-test', 'd{}', 0, now(), now())"#,
            department_id.simple()
        ))
        .await
        .unwrap();
        let maintain = permissions::Entity::find()
            .filter(permissions::Column::Domain.eq("system"))
            .filter(permissions::Column::Action.eq("maintain"))
            .one(&txn)
            .await
            .unwrap()
            .expect("system:maintain permission");
        let role = roles::ActiveModel {
            id: Set(Uuid::new_v4()),
            name: Set(format!("storage-alert-test-{}", Uuid::new_v4())),
            is_system: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&txn)
        .await
        .unwrap();
        role_permissions::ActiveModel {
            role_id: Set(role.id),
            permission_id: Set(maintain.id),
        }
        .insert(&txn)
        .await
        .unwrap();

        let user = |status: UserStatus| users::ActiveModel {
            id: Set(Uuid::new_v4()),
            status: Set(status),
            email: Set(format!("storage-alert-{}@example.test", Uuid::new_v4())),
            email_verified: Set(true),
            mfa_enabled: Set(false),
            is_independent: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            last_login_at: Set(now),
            ..Default::default()
        };
        let org_wide = user(UserStatus::Active).insert(&txn).await.unwrap();
        let scoped = user(UserStatus::Active).insert(&txn).await.unwrap();
        let suspended = user(UserStatus::Suspended).insert(&txn).await.unwrap();
        let unassigned = user(UserStatus::Active).insert(&txn).await.unwrap();
        for (holder, scope) in [
            (&org_wide, None),
            (&scoped, Some(department_id)),
            (&suspended, None),
        ] {
            user_role_assignments::ActiveModel {
                id: Set(Uuid::new_v4()),
                user_id: Set(holder.id),
                role_id: Set(role.id),
                scope_department_id: Set(scope),
                assigned_by: Set(org_wide.id),
                created_at: Set(now),
                updated_at: Set(now),
            }
            .insert(&txn)
            .await
            .unwrap();
        }

        let holders = org_wide_permission_holders(&txn, PERMISSION_SYSTEM_MAINTAIN)
            .await
            .unwrap();
        assert!(holders.contains(&org_wide.id));
        for excluded in [&scoped, &suspended, &unassigned] {
            assert!(!holders.contains(&excluded.id));
        }

        let draft = usage(80).draft(StorageLevel::NearFull);
        let events = insert_notifications(&txn, [org_wide.id, org_wide.id], &draft)
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        let stored = notifications::Entity::find()
            .filter(notifications::Column::UserId.eq(org_wide.id))
            .filter(notifications::Column::Kind.eq("storage.near_full"))
            .count(&txn)
            .await
            .unwrap();
        assert_eq!(stored, 1);
        assert_eq!(last_alerted_level(&txn).await, StorageLevel::NearFull);
        txn.rollback().await.unwrap();
    }
}
