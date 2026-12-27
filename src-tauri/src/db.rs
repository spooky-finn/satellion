use diesel::{prelude::*, r2d2::ConnectionManager};
use diesel_migrations::{EmbeddedMigrations, MigrationHarness, embed_migrations};

use crate::system::paths;

// Nice mapping of Diesel to Rust types:
// https://kotiri.com/2018/01/31/postgresql-diesel-rust-types.html
pub type Pool = r2d2::Pool<diesel::r2d2::ConnectionManager<diesel::SqliteConnection>>;

// Embed migrations
pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations");

pub fn initialize() {
    paths::ensure_data_dir().expect("cannot create data dir");
    // SQLite creates a missing database when opening the connection.
    let db_path = paths::database();

    let mut conn = SqliteConnection::establish(&db_path.to_string_lossy())
        .expect("cannot create db connection");

    conn.run_pending_migrations(MIGRATIONS)
        .expect("Failed to run migrations");
}

pub fn connect() -> Pool {
    let manager = ConnectionManager::<SqliteConnection>::new(
        paths::database().to_string_lossy().into_owned(),
    );
    Pool::builder()
        .max_size(4)
        .build(manager)
        .expect("Error creating DB pool")
}
