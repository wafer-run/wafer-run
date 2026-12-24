//! Runs the shared, backend-agnostic [`DatabaseService`] conformance suite
//! against the SQLite backend.
//!
//! This is the reference invocation of
//! [`wafer_core::interfaces::database::conformance::run_conformance`]. The same
//! suite is what impresspress's D1 and browser-WASM adapters use to prove they
//! have not drifted from the native backends — if any op there silently
//! no-ops or fails open, the corresponding assertion in the shared suite
//! fails. Those two are reached through JavaScript and answer a few things
//! differently for it; [`declared_differences`] is the reference for such a
//! backend.
//!
//! [`DatabaseService`]: wafer_core::interfaces::database::service::DatabaseService

use wafer_block_sqlite::service::{SQLiteDatabaseService, StatementLimits};
use wafer_core::interfaces::database::conformance::{
    run_conformance, run_existence_probe_conformance, run_two_instance_conformance,
};

/// The SQLite `DatabaseService` implementation must satisfy every op in the
/// shared conformance suite.
#[tokio::test]
async fn sqlite_database_service_is_conformant() {
    let svc = SQLiteDatabaseService::open_in_memory().expect("open in-memory sqlite");
    run_conformance(&svc).await;
}

/// The shared table-existence probe reads "absent" only from the one row
/// with `present` `0` that SQLite's driver decodes; no row, `NULL`, text or
/// another number is an error.
#[tokio::test]
async fn sqlite_existence_probe_is_strict() {
    let svc = SQLiteDatabaseService::open_in_memory().expect("open in-memory sqlite");
    run_existence_probe_conformance(&svc).await;
}

/// Unique on-disk DB path; minimal tempfile stand-in (no new dev-dep) — the
/// same pattern `wafer-block-sqlite`'s own `service.rs` unit tests use for
/// their file-backed cases.
fn tempdb_path(tag: &str) -> std::path::PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "wafer-sqlite-conformance-{tag}-{}-{nonce}.db",
        std::process::id()
    ))
}

/// Same suite, same assertions, but against a **file-backed** service with
/// real read-only reader connections — the split-connection configuration
/// every production file-backed deployment runs, and the one
/// `sqlite_database_service_is_conformant` above never exercises:
/// `open_in_memory()` opens zero readers, so every "read" op there falls
/// back to the write worker and the read/write split never actually
/// happens. That gap is exactly how the `take_where` read/write-path bug
/// (`DELETE … RETURNING` dispatched through the read-only path) shipped
/// with a fully green conformance suite — the suite was never run against
/// the configuration the bug lived in. Asserting `reader_count() > 0`
/// guards against this test silently degrading back to that gap (e.g. if
/// reader connections fail to open in some environment).
#[tokio::test]
async fn sqlite_database_service_is_conformant_file_backed() {
    let path = tempdb_path("conformance");
    let svc = SQLiteDatabaseService::open(path.to_str().unwrap()).expect("open file-backed sqlite");
    assert!(
        svc.reader_count() > 0,
        "file-backed service must open reader workers, or this test exercises \
         the same single-connection configuration as the in-memory suite above"
    );
    run_conformance(&svc).await;
    let _ = std::fs::remove_file(&path);
}

/// Same suite, on a service that refuses what Cloudflare D1 refuses: more
/// than 100 bound values, a `LIKE` or `GLOB` pattern of more than 50 bytes, a
/// value of more than 2,000,000 bytes and a statement of more than 100,000.
/// Every op of the suite must stay within them.
#[tokio::test]
async fn sqlite_is_conformant_under_d1s_limits() {
    let svc = SQLiteDatabaseService::open_in_memory_with_limits(StatementLimits::D1)
        .expect("open in-memory sqlite with D1's limits");
    run_conformance(&svc).await;
}

/// [`sqlite_is_conformant_under_d1s_limits`] with real reader connections,
/// each held to the same limits.
#[tokio::test]
async fn sqlite_is_conformant_under_d1s_limits_file_backed() {
    let path = tempdb_path("d1-limits");
    let svc = SQLiteDatabaseService::open_with_limits(path.to_str().unwrap(), StatementLimits::D1)
        .expect("open file-backed sqlite with D1's limits");
    assert!(
        svc.reader_count() > 0,
        "file-backed service must open reader workers"
    );
    run_conformance(&svc).await;
    let _ = std::fs::remove_file(&path);
}

/// The suite on a backend that differs because of what it is reached through,
/// and says so.
mod declared_differences {
    use wafer_block_sqlite::service::{SQLiteDatabaseService, StatementLimits};
    use wafer_core::interfaces::database::{
        codec::JsonColumns,
        conformance::{run_conformance_with, DeclaredDifferences, WholeNumbers},
        exec::{DbExec, TxOp, TxResult},
        schema_cache::SchemaCache,
        service::{Column, DatabaseError, Record, TransactionError},
    };
    use wafer_sql_utils::Backend;

    /// SQLite reached through JavaScript, as Cloudflare D1 and sql.js are.
    struct ThroughJavaScript {
        sqlite: SQLiteDatabaseService,
        /// Whether a whole number is bound as an integer. Every other number
        /// is bound as floating point.
        binds_as_an_integer: fn(i64) -> bool,
        /// Whether a failed transaction names the statement that failed.
        names_the_failed_statement: bool,
    }

    /// What [`ThroughJavaScript::d1`] has to declare.
    const D1: DeclaredDifferences = DeclaredDifferences {
        names_no_failed_statement: true,
        binds_as_floating_point: WholeNumbers::All,
    };

    /// What [`ThroughJavaScript::sql_js`] has to declare.
    const SQL_JS: DeclaredDifferences = DeclaredDifferences {
        names_no_failed_statement: false,
        binds_as_floating_point: WholeNumbers::Beyond32Bits,
    };

    impl ThroughJavaScript {
        /// As a Worker reaches Cloudflare D1: under D1's limits, with every
        /// number bound as floating point, and with a failed transaction that
        /// names no statement.
        fn d1() -> Self {
            Self {
                sqlite: SQLiteDatabaseService::open_in_memory_with_limits(StatementLimits::D1)
                    .expect("open in-memory sqlite with D1's limits"),
                binds_as_an_integer: |_| false,
                names_the_failed_statement: false,
            }
        }

        /// As a page reaches sql.js: with a number bound as an integer when it
        /// is one of 32 bits.
        fn sql_js() -> Self {
            Self {
                sqlite: SQLiteDatabaseService::open_in_memory().expect("open in-memory sqlite"),
                binds_as_an_integer: |n| i32::try_from(n).is_ok(),
                names_the_failed_statement: true,
            }
        }

        /// `params` as the database has them after JavaScript has held them.
        fn bound(&self, params: &[serde_json::Value]) -> Vec<serde_json::Value> {
            params
                .iter()
                .map(|value| {
                    let (whole, number) = match value {
                        serde_json::Value::Bool(b) => (Some(i64::from(*b)), Some(f64::from(*b))),
                        serde_json::Value::Number(n) => (n.as_i64(), n.as_f64()),
                        other => return other.clone(),
                    };
                    match whole {
                        Some(n) if (self.binds_as_an_integer)(n) => serde_json::json!(n),
                        _ => serde_json::json!(number),
                    }
                })
                .collect()
        }
    }

    #[wafer_block::wafer_async_trait]
    impl DbExec for ThroughJavaScript {
        const BACKEND: Backend = Backend::Sqlite;

        fn schema_cache(&self) -> Option<&SchemaCache> {
            self.sqlite.schema_cache()
        }

        async fn run_fetch(
            &self,
            sql: &str,
            params: &[serde_json::Value],
            json: &JsonColumns,
        ) -> Result<Vec<Record>, DatabaseError> {
            self.sqlite.run_fetch(sql, &self.bound(params), json).await
        }

        async fn run_fetch_one(
            &self,
            sql: &str,
            params: &[serde_json::Value],
            json: &JsonColumns,
        ) -> Result<Record, DatabaseError> {
            self.sqlite
                .run_fetch_one(sql, &self.bound(params), json)
                .await
        }

        async fn run_execute(
            &self,
            sql: &str,
            params: &[serde_json::Value],
        ) -> Result<i64, DatabaseError> {
            self.sqlite.run_execute(sql, &self.bound(params)).await
        }

        async fn run_execute_returning(
            &self,
            sql: &str,
            params: &[serde_json::Value],
            json: &JsonColumns,
        ) -> Result<Vec<Record>, DatabaseError> {
            self.sqlite
                .run_execute_returning(sql, &self.bound(params), json)
                .await
        }

        async fn run_scalar_i64(
            &self,
            sql: &str,
            params: &[serde_json::Value],
        ) -> Result<i64, DatabaseError> {
            self.sqlite.run_scalar_i64(sql, &self.bound(params)).await
        }

        async fn run_scalar_f64(
            &self,
            sql: &str,
            params: &[serde_json::Value],
        ) -> Result<f64, DatabaseError> {
            self.sqlite.run_scalar_f64(sql, &self.bound(params)).await
        }

        async fn run_transaction(
            &self,
            ops: &[TxOp<'_>],
        ) -> Result<Vec<TxResult>, TransactionError> {
            let bound: Vec<_> = ops
                .iter()
                .map(|op| match op {
                    TxOp::Execute { params, .. } | TxOp::Returning { params, .. } => {
                        self.bound(params)
                    }
                })
                .collect();
            let ops: Vec<_> = ops
                .iter()
                .zip(&bound)
                .map(|(op, params)| match *op {
                    TxOp::Execute { sql, .. } => TxOp::Execute { sql, params },
                    TxOp::Returning { sql, json, .. } => TxOp::Returning { sql, params, json },
                })
                .collect();
            self.sqlite.run_transaction(&ops).await.map_err(|failed| {
                if self.names_the_failed_statement {
                    failed
                } else {
                    TransactionError::whole(failed.error)
                }
            })
        }
    }

    wafer_core::forward_database_service! {
        impl DatabaseService for ThroughJavaScript {
            forward_to DbExec;

            ops {
                get: forward,
                list: forward,
                create: forward,
                create_many: forward,
                update: forward,
                delete: forward,
                count: forward,
                sum: forward,
                query_raw: forward,
                exec_raw: forward,
                exec_raw_transaction: forward,
                delete_where: forward,
                delete_where_count: forward,
                take_where: forward,
                update_where: forward,
                update_where_count: forward,
                increment_field_where: forward,
                upsert: forward,
                aggregate: forward,
                batch: forward,
                insert_guarded: forward,
                update_guarded: forward,
                ensure_schema_table: forward,
                ensure_schema_tables: inherit,
                schema_table_exists: forward,
                schema_columns: forward,
                schema_drop_table: custom,
                schema_add_column: custom,
                catalog_tables: forward,
                catalog_columns: forward,
                catalog_row_count: forward,
            }

            async fn schema_drop_table(&self, name: &str) -> Result<(), DatabaseError> {
                self.sqlite.schema_drop_table(name).await
            }

            async fn schema_add_column(
                &self,
                table: &str,
                column: &Column,
            ) -> Result<(), DatabaseError> {
                self.sqlite.schema_add_column(table, column).await
            }
        }
    }

    /// Everything a backend does not declare, it answers as the others do.
    #[tokio::test]
    async fn a_backend_reached_as_d1_is_conformant() {
        run_conformance_with(&ThroughJavaScript::d1(), D1).await;
    }

    #[tokio::test]
    async fn a_backend_reached_as_sql_js_is_conformant() {
        run_conformance_with(&ThroughJavaScript::sql_js(), SQL_JS).await;
    }

    /// The suite fails on a difference that is not declared, each on its own.
    #[tokio::test]
    #[should_panic(expected = "the fifth statement failed")]
    async fn a_failed_statement_without_a_name_has_to_be_declared() {
        let numbers_only = DeclaredDifferences {
            names_no_failed_statement: false,
            ..D1
        };
        run_conformance_with(&ThroughJavaScript::d1(), numbers_only).await;
    }

    #[tokio::test]
    #[should_panic(expected = "4 elements")]
    async fn numbers_bound_as_floating_point_have_to_be_declared() {
        let statements_only = DeclaredDifferences {
            binds_as_floating_point: WholeNumbers::None,
            ..D1
        };
        run_conformance_with(&ThroughJavaScript::d1(), statements_only).await;
    }

    #[tokio::test]
    #[should_panic(expected = "for the number 1766000000000")]
    async fn large_numbers_bound_as_floating_point_have_to_be_declared() {
        let nothing = DeclaredDifferences::default();
        run_conformance_with(&ThroughJavaScript::sql_js(), nothing).await;
    }

    /// The suite fails on a declaration the backend does not live up to, so
    /// one that has become untrue does not stay.
    #[tokio::test]
    #[should_panic(expected = "the fifth statement failed")]
    async fn a_backend_that_names_the_failed_statement_cannot_declare_otherwise() {
        let svc = SQLiteDatabaseService::open_in_memory().expect("open in-memory sqlite");
        let declared = DeclaredDifferences {
            names_no_failed_statement: true,
            ..DeclaredDifferences::default()
        };
        run_conformance_with(&svc, declared).await;
    }

    #[tokio::test]
    #[should_panic(expected = "4 elements")]
    async fn a_backend_that_binds_whole_numbers_cannot_declare_otherwise() {
        let svc = SQLiteDatabaseService::open_in_memory().expect("open in-memory sqlite");
        let declared = DeclaredDifferences {
            binds_as_floating_point: WholeNumbers::All,
            ..DeclaredDifferences::default()
        };
        run_conformance_with(&svc, declared).await;
    }

    #[tokio::test]
    #[should_panic(expected = "for the number 1766000000000")]
    async fn a_backend_that_binds_large_whole_numbers_cannot_declare_otherwise() {
        let svc = SQLiteDatabaseService::open_in_memory().expect("open in-memory sqlite");
        let declared = DeclaredDifferences {
            binds_as_floating_point: WholeNumbers::Beyond32Bits,
            ..DeclaredDifferences::default()
        };
        run_conformance_with(&svc, declared).await;
    }
}

/// Two services opened on one file — two processes' worth of connections and
/// schema caches — must not hide each other's schema changes: a table one
/// saw missing and the other created is visible to the first.
#[tokio::test]
async fn two_sqlite_services_on_one_file_see_each_others_tables() {
    let path = tempdb_path("two-instance");
    let a = SQLiteDatabaseService::open(path.to_str().unwrap()).expect("open first service");
    let b = SQLiteDatabaseService::open(path.to_str().unwrap()).expect("open second service");
    run_two_instance_conformance(&a, &b).await;
    drop((a, b));
    let _ = std::fs::remove_file(&path);
}

/// An `id` key that is not SQLite's rowid alias is an ordinary column, which
/// a rowid table lets hold `NULL`: `create` without an id must not leave the
/// row keyed `NULL` and report SQLite's internal rowid as its id. Covers the
/// declarations whose type merely contains `INT` (`INT`, `BIGINT`), a
/// composite key and a `WITHOUT ROWID` table — integer ids nothing fills, so
/// a row without one is refused and nothing is written — against the one
/// that is the alias (`INTEGER PRIMARY KEY`, numbered by SQLite) and a text
/// key (a minted id).
#[tokio::test]
async fn only_the_rowid_alias_numbers_its_own_rows() {
    use std::collections::HashMap;

    use wafer_core::interfaces::database::service::{DatabaseError, DatabaseService};

    let svc = SQLiteDatabaseService::open_in_memory().expect("open in-memory sqlite");
    let caller_supplied = [
        (
            "t_int",
            "CREATE TABLE t_int (id INT PRIMARY KEY, name TEXT, \
             created_at TEXT, updated_at TEXT)",
        ),
        (
            "t_bigint",
            "CREATE TABLE t_bigint (id BIGINT PRIMARY KEY, name TEXT, \
             created_at TEXT, updated_at TEXT)",
        ),
        (
            "t_composite",
            "CREATE TABLE t_composite (id INTEGER, name TEXT, created_at TEXT, \
             updated_at TEXT, PRIMARY KEY (id, name))",
        ),
        (
            "t_no_rowid",
            "CREATE TABLE t_no_rowid (id INTEGER PRIMARY KEY, name TEXT, created_at TEXT, \
             updated_at TEXT) WITHOUT ROWID",
        ),
    ];
    let filled = [
        (
            "t_alias",
            "CREATE TABLE t_alias (id INTEGER PRIMARY KEY, name TEXT, \
             created_at TEXT, updated_at TEXT)",
        ),
        (
            "t_text",
            "CREATE TABLE t_text (id TEXT PRIMARY KEY, name TEXT, \
             created_at TEXT, updated_at TEXT)",
        ),
    ];
    for (_, ddl) in caller_supplied.iter().chain(&filled) {
        svc.exec_raw(ddl, &[]).await.expect(ddl);
    }
    let named = |table: &str| HashMap::from([("name".to_string(), serde_json::json!(table))]);
    let rows = |table: &'static str| {
        let svc = &svc;
        async move {
            svc.query_raw(&format!("SELECT id, name FROM {table}"), &[])
                .await
                .expect("query")
        }
    };

    for (table, _) in caller_supplied {
        let err = svc
            .create(table, named(table))
            .await
            .expect_err("an integer id nothing fills must be supplied");
        assert!(
            matches!(&err, DatabaseError::InvalidArgument(msg) if msg.contains(table)),
            "{table}: {err:?}"
        );
        assert!(rows(table).await.is_empty(), "{table}: nothing is written");
        let mut with_id = named(table);
        with_id.insert("id".to_string(), serde_json::json!(7));
        let created = svc.create(table, with_id).await.expect("a supplied id");
        let got = svc.get(table, &created.id).await.expect("get");
        assert_eq!(got.data["name"], serde_json::json!(table));
    }

    for (table, _) in filled {
        let created = svc
            .create(table, named(table))
            .await
            .unwrap_or_else(|e| panic!("create in {table}: {e}"));
        let got = svc
            .get(table, &created.id)
            .await
            .unwrap_or_else(|e| panic!("{table}: get({:?}): {e}", created.id));
        assert_eq!(got.data["name"], serde_json::json!(table));
        if table == "t_alias" {
            assert_eq!(
                created.data["id"],
                serde_json::json!(1),
                "SQLite numbers the alias"
            );
        } else {
            assert!(
                created.data["id"].is_string(),
                "a minted id: {:?}",
                created.data
            );
        }
    }
}

/// The repair the CHANGELOG gives for an `id INT PRIMARY KEY` table written
/// by the executor that took any `INT` key for the rowid alias: those rows
/// hold a `NULL` id, and `create` reported each row's rowid as its id. Setting
/// the id to the rowid makes the ids callers were given find their rows.
#[tokio::test]
async fn the_changelog_repair_gives_null_id_rows_the_ids_callers_were_given() {
    use wafer_core::interfaces::database::service::DatabaseService;

    let svc = SQLiteDatabaseService::open_in_memory().expect("open in-memory sqlite");
    svc.exec_raw("CREATE TABLE legacy (id INT PRIMARY KEY, name TEXT)", &[])
        .await
        .expect("create");
    // What the old `create` wrote, and the ids it returned (the rowids).
    for name in ["first", "second"] {
        svc.exec_raw(&format!("INSERT INTO legacy (name) VALUES ('{name}')"), &[])
            .await
            .expect("a legacy row");
    }
    let before = svc
        .query_raw("SELECT COUNT(*) AS n FROM legacy WHERE id IS NULL", &[])
        .await
        .expect("count");
    assert_eq!(
        before[0].data["n"],
        serde_json::json!(2),
        "the detection query"
    );

    svc.exec_raw("UPDATE legacy SET id = rowid WHERE id IS NULL", &[])
        .await
        .expect("the repair");
    for (id, name) in [("1", "first"), ("2", "second")] {
        let got = svc
            .get("legacy", id)
            .await
            .expect("the id the caller was given");
        assert_eq!(got.data["name"], serde_json::json!(name));
    }
}
