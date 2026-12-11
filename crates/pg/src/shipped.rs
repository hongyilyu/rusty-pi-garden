//! The rule that a shipped migration's text never changes, as one assertion each app's unit test
//! calls with its own migrator and its own pins.

use sqlx::migrate::Migrator;

/// Panics unless every `(version, sha384_hex)` in `shipped` names a migration of `migrator` whose
/// checksum, the SHA-384 sqlx records in `_sqlx_migrations`, is that lowercase hex.
///
/// A database that ran a migration refuses to start under a release whose copy differs
/// ([`OpenError::EditedMigration`](crate::OpenError::EditedMigration), exit 65), so a schema
/// change is a new file. A release appends its own pins.
///
/// # Panics
///
/// At the caller's line, with `migration {version} shipped, so it stays` when the migrator lacks
/// a pinned version, and `migration {version} shipped in a release, so its text may not change;
/// put the change in a new migration` when its checksum differs.
#[track_caller]
pub fn assert_shipped(migrator: &Migrator, shipped: &[(i64, &str)]) {
    for &(version, pinned) in shipped {
        let Some(migration) = migrator.iter().find(|m| m.version == version) else {
            panic!("migration {version} shipped, so it stays");
        };
        let checksum: String = migration
            .checksum
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            checksum, pinned,
            "migration {version} shipped in a release, so its text may not change; put the \
             change in a new migration"
        );
    }
}

#[cfg(test)]
mod tests {
    use sqlx::SqlStr;
    use sqlx::migrate::{Migration, MigrationType};

    use super::*;

    /// SHA-384 of `CREATE TABLE first (id int);`, from `sha384sum`.
    const FIRST: &str = "550aef523e90c656a06e01b3066a175c060acfc08fbaad9ddd7a333c1882e7c694cc4591d670064fd041f44d2eace39b";

    /// SHA-384 of `CREATE TABLE second (id int);`.
    const SECOND: &str = "75cc33e72d6606ac9c930399e726b601dc13492892310ec15fd56df3c8120628b53789b7116e07cfa48ecfcda450f19f";

    fn migrator(sql: &'static [&'static str]) -> Migrator {
        Migrator::with_migrations(
            (1..)
                .zip(sql)
                .map(|(version, sql)| {
                    Migration::new(
                        version,
                        "test".into(),
                        MigrationType::Simple,
                        SqlStr::from_static(sql),
                        false,
                    )
                })
                .collect(),
        )
    }

    #[test]
    fn pinned_migrations_with_their_text_pass_and_unpinned_ones_may_follow() {
        let shipped = migrator(&[
            "CREATE TABLE first (id int);",
            "CREATE TABLE second (id int);",
            "CREATE TABLE third (id int);",
        ]);
        assert_shipped(&shipped, &[(1, FIRST), (2, SECOND)]);
    }

    #[test]
    #[should_panic(expected = "migration 2 shipped, so it stays")]
    fn a_missing_shipped_migration_panics_naming_it() {
        assert_shipped(
            &migrator(&["CREATE TABLE first (id int);"]),
            &[(1, FIRST), (2, SECOND)],
        );
    }

    #[test]
    #[should_panic(
        expected = "migration 1 shipped in a release, so its text may not change; put the change \
                    in a new migration"
    )]
    fn an_edited_shipped_migration_panics_naming_the_fix() {
        assert_shipped(
            &migrator(&["CREATE TABLE first (id bigint);"]),
            &[(1, FIRST)],
        );
    }
}
