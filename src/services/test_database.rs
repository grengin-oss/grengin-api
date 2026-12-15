// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm::{ConnectionTrait, DatabaseConnection};
use uuid::Uuid;

// First-user provisioning needs an empty users table, which the shared security-test
// database cannot promise, so each DB-backed test migrates a database of its own.
pub struct FreshDatabase {
    server: DatabaseConnection,
    name: String,
    pub db: DatabaseConnection,
}

impl FreshDatabase {
    pub async fn create() -> Self {
        use migration::MigratorTrait;
        let raw = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            raw.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let server = sea_orm::Database::connect(&raw)
            .await
            .expect("test database server");
        let name = format!("grengin_security_test_fresh_{}", Uuid::new_v4().simple());
        server
            .execute_unprepared(&format!(r#"CREATE DATABASE "{name}""#))
            .await
            .expect("create fresh database");
        let mut url = url::Url::parse(&raw).expect("database URL");
        url.set_path(&format!("/{name}"));
        let db = sea_orm::Database::connect(url.as_str())
            .await
            .expect("fresh database");
        migration::Migrator::up(&db, None)
            .await
            .expect("migrate fresh database");
        Self { server, name, db }
    }

    // With one connection, code that asks the pool for another while it holds a transaction
    // waits for itself and fails, as it would on a busy server.
    pub async fn single_connection(&self) -> DatabaseConnection {
        let raw = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        let mut url = url::Url::parse(&raw).expect("database URL");
        url.set_path(&format!("/{}", self.name));
        let mut options = sea_orm::ConnectOptions::new(url.as_str());
        options
            .max_connections(1)
            .min_connections(0)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .sqlx_logging(false);
        sea_orm::Database::connect(options)
            .await
            .expect("single-connection pool")
    }

    pub async fn remove(self) {
        self.db.close().await.expect("close fresh database");
        self.server
            .execute_unprepared(&format!(r#"DROP DATABASE "{}" WITH (FORCE)"#, self.name))
            .await
            .expect("drop fresh database");
    }
}
