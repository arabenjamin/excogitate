//! The lake tests' fixture (tests/lake.rs's header): a fresh catalog in the
//! Postgres `LAKE_TEST_PG` names, with its writer and reader roles, and a
//! data directory.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use lake::Settings;

static NEXT: AtomicU32 = AtomicU32::new(0);

fn setting(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn extensions() -> PathBuf {
    setting("EXTENSION_DIR").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.cache/duckdb-extensions"),
        PathBuf::from,
    )
}

/// A fresh catalog database with its two roles, and a data directory; none if
/// there's no Postgres to make it in.
pub fn fresh() -> Option<(Settings, tempfile_dir::Dir)> {
    let Some(pg) = setting("LAKE_TEST_PG") else {
        assert!(
            setting("LAKE_TEST_REQUIRED").is_none(),
            "LAKE_TEST_REQUIRED is set, and LAKE_TEST_PG isn't"
        );
        eprintln!("skipped: LAKE_TEST_PG isn't set");
        return None;
    };
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    // The time too: a container's process ids repeat, and a catalog kept
    // from an earlier run would make the name clash.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let db = format!("lake_t{}_{nanos}_{n}", std::process::id());
    let admin = duckdb::Connection::open_in_memory().unwrap();
    let ext = extensions();
    admin
        .execute_batch(&format!(
            "SET extension_directories=['{}']; SET autoinstall_known_extensions=false; LOAD postgres_scanner;",
            ext.display()
        ))
        .unwrap();
    admin
        .execute_batch(&format!(
            "ATTACH '{pg} user=postgres dbname=postgres' AS pg (TYPE postgres);"
        ))
        .unwrap();
    // Roles are cluster-wide: made once, whichever test gets there first.
    admin
        .execute_batch(
            "CALL postgres_execute('pg', 'DO $$ BEGIN
               IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = ''lake_w'') THEN CREATE ROLE lake_w LOGIN; END IF;
               IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = ''lake_r'') THEN CREATE ROLE lake_r LOGIN; END IF;
             END $$');",
        )
        .ok();
    admin
        .execute_batch(&format!(
            "CALL postgres_execute('pg', 'CREATE DATABASE {db} OWNER lake_w', use_transaction := false);"
        ))
        .unwrap();
    admin
        .execute_batch(&format!(
            "ATTACH '{pg} user=postgres dbname={db}' AS cat (TYPE postgres);
             CALL postgres_execute('cat', 'GRANT USAGE ON SCHEMA public TO lake_r');
             CALL postgres_execute('cat', 'ALTER DEFAULT PRIVILEGES FOR ROLE lake_w IN SCHEMA public GRANT SELECT ON TABLES TO lake_r');"
        ))
        .unwrap();
    let dir = tempfile_dir::Dir::new();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let settings = Settings {
        extensions: ext,
        writer_catalog: format!("postgres:{pg} user=lake_w dbname={db}"),
        reader_catalog: format!("postgres:{pg} user=lake_r dbname={db}"),
        data,
        tables: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/tables"),
        transforms: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/transforms"),
        memory_limit: "2560MB".to_owned(),
        threads: 4,
        async_threads: 8,
        temp_directory_size: "20GB".to_owned(),
    };
    Some((settings, dir))
}

/// A temporary directory, removed when dropped (no extra crate).
pub mod tempfile_dir {
    use std::path::{Path, PathBuf};

    pub struct Dir(PathBuf);

    impl Dir {
        pub fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "lake-test-{}-{}",
                std::process::id(),
                super::NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
