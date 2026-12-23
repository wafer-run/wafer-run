//! Schema introspection queries.
//!
//! # Which table a name means on Postgres
//!
//! The statement builders spell every table unqualified (`"users"`), so
//! Postgres resolves it through the session's `search_path`. Introspection
//! must resolve the name the same way, or it describes a different table
//! than the statements touch — or none, and the executor then treats a
//! present table as missing. Every Postgres query here therefore identifies a
//! table by `to_regclass(quote_ident($1))`, which is exactly that lookup (a
//! `NULL` for a name that resolves to nothing), and lists tables with
//! `pg_table_is_visible`, which is true for the tables an unqualified name
//! reaches. None of them names a schema.

use crate::{
    ident::validate_ident, query::prefix_upper_bound, vector::escape_like, Backend, SqlBuildError,
};

/// The Postgres relation kinds an unqualified table name in a statement can
/// read from: ordinary, partitioned and foreign tables, and views — the set
/// `information_schema.tables` lists.
const PG_TABLE_KINDS: &str = "('r','p','f','v')";

/// The Postgres `WHERE` conjunct that leaves out the system schemas, whose
/// relations are the engine's catalog rather than the database's tables
/// (`pg_catalog` is searched first by every `search_path`, so an unqualified
/// `pg_class` resolves there). Every catalog read here applies it, so what
/// [`build_list_tables`] lists is exactly what [`build_table_info`] describes.
const PG_NOT_SYSTEM_SCHEMA: &str = "n.nspname NOT IN ('pg_catalog', 'information_schema')";

/// Table-name prefixes that an engine speaking the SQLite dialect reserves
/// for its own internal tables. [`Backend::Sqlite`] is the dialect of every
/// SQLite engine wafer runs on — the native and in-browser SQLite libraries
/// and Cloudflare D1 — so a table under a prefix any of them reserves belongs
/// to the engine, not to the schema, and the listings below leave it out:
///
/// - `sqlite_`: SQLite's own (`sqlite_sequence`, `sqlite_stat1`, …). SQLite
///   refuses to create a table under it, matching the prefix without regard
///   to ASCII case.
/// - `_cf_`: Cloudflare D1's (`_cf_KV`, `_cf_METADATA`). D1 lists them in
///   `sqlite_master` like any table but answers a read of one with
///   `SQLITE_AUTH`, so a caller that lists the tables and then reads each one
///   (a row count, a schema browser) fails on the first of them.
///
/// Each prefix is matched as a literal (its `_` is escaped, not a LIKE
/// wildcard) and, like SQLite's own check, without regard to ASCII case.
const SQLITE_RESERVED_TABLE_PREFIXES: &[&str] = &["sqlite_", "_cf_"];

/// The SQLite `WHERE` conjuncts that drop every table named under one of the
/// [`SQLITE_RESERVED_TABLE_PREFIXES`], each starting with ` AND `.
fn sqlite_not_reserved() -> String {
    SQLITE_RESERVED_TABLE_PREFIXES
        .iter()
        .map(|prefix| format!(" AND name NOT LIKE '{}%' ESCAPE '\\'", escape_like(prefix)))
        .collect()
}

/// Build query to list all user tables (excludes system tables).
///
/// SQLite: the `type='table'` rows of `sqlite_master` whose name is not under
/// a prefix a SQLite-dialect engine reserves for its internal tables —
/// SQLite's `sqlite_` and Cloudflare D1's `_cf_` — matched literally and
/// without regard to ASCII case.
/// Postgres: the tables an unqualified name reaches through the session's
/// `search_path` (see the module docs), outside the system schemas.
pub fn build_list_tables(backend: Backend) -> String {
    match backend {
        Backend::Sqlite => format!(
            "SELECT name FROM sqlite_master WHERE type='table'{} ORDER BY name",
            sqlite_not_reserved()
        ),
        Backend::Postgres => format!(
            "SELECT c.relname::text AS name FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN {PG_TABLE_KINDS} AND pg_catalog.pg_table_is_visible(c.oid) \
             AND {PG_NOT_SYSTEM_SCHEMA} ORDER BY c.relname"
        ),
    }
}

/// Build query to list tables whose name starts with `prefix`, letter case
/// significant.
///
/// Returns `(sql, params)`. The prefix is matched literally, so `app_` does
/// not also match `appx…`. On both dialects the candidates are the ones
/// [`build_list_tables`] lists, so a prefix never reaches an engine's
/// internal tables.
///
/// SQLite: the names from the prefix (`?1`) up to the first text above every
/// name that starts with it (`?2`). When no text is above them all, as for an
/// empty prefix, the range has no upper end and there is one parameter.
/// Postgres: one parameter, the `LIKE` pattern, with the prefix's `_`, `%`
/// and `\\` escaped.
pub fn build_list_tables_like(prefix: &str, backend: Backend) -> (String, Vec<serde_json::Value>) {
    match backend {
        Backend::Sqlite => {
            let mut range = "name >= ?1".to_string();
            let mut params = vec![serde_json::Value::String(prefix.to_string())];
            if let Some(above) = prefix_upper_bound(prefix) {
                range.push_str(" AND name < ?2");
                params.push(serde_json::Value::String(above));
            }
            (
                format!(
                    "SELECT name FROM sqlite_master WHERE type='table'{} AND {range} ORDER BY name",
                    sqlite_not_reserved()
                ),
                params,
            )
        }
        Backend::Postgres => (
            format!(
                "SELECT c.relname::text AS name FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN {PG_TABLE_KINDS} AND pg_catalog.pg_table_is_visible(c.oid) \
                 AND {PG_NOT_SYSTEM_SCHEMA} AND c.relname LIKE $1 ESCAPE E'\\\\' ORDER BY c.relname"
            ),
            vec![serde_json::Value::String(format!(
                "{}%",
                escape_like(prefix)
            ))],
        ),
    }
}

/// Build query to check whether a table exists.
///
/// Returns `(sql, params)`. The result is a single row with one integer
/// column `present`, `1` or `0` on both dialects, so it decodes the same way
/// everywhere — the shared executor's `table_exists` refuses any other
/// answer (no row, `NULL`, a non-integer, any other number) rather than read
/// it as "absent".
///
/// SQLite: `SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1) AS present`
/// Postgres: whether the name resolves, through the session's `search_path`,
/// to a table a statement can read (see the module docs).
///
/// The table name is parameter-bound in both dialects, so this builder is
/// infallible — no identifier validation needed.
pub fn build_table_exists(table: &str, backend: Backend) -> (String, Vec<serde_json::Value>) {
    let params = vec![serde_json::Value::String(table.to_string())];
    match backend {
        Backend::Sqlite => (
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1) AS present"
                .to_string(),
            params,
        ),
        Backend::Postgres => (
            format!(
                "SELECT CASE WHEN EXISTS(SELECT 1 FROM pg_catalog.pg_class c \
                 WHERE c.oid = to_regclass(quote_ident($1)) AND c.relkind IN {PG_TABLE_KINDS}) \
                 THEN 1::int8 ELSE 0::int8 END AS present"
            ),
            params,
        ),
    }
}

/// Build query to list a table's columns with their declared types.
///
/// Returns `(sql, params)`. The result shape is identical across dialects —
/// one row per table column, in declaration order, with a `name` column and a
/// `decl_type` column (the type as the schema declares it; decide JSON-ness
/// with [`is_json_decl_type`]). [`build_table_info`] describes each column
/// in full (nullability, default, key position); this is the narrow read the
/// executor's column checks need. A missing table yields zero rows (not an
/// error) in both dialects.
///
/// SQLite: `SELECT name, type AS decl_type FROM pragma_table_info(?1) ORDER BY
/// cid` (the table-valued pragma function, available since SQLite 3.16, which —
/// unlike `PRAGMA table_info(...)` — accepts a bound parameter).
/// Postgres: the live columns of the table the name resolves to (see the
/// module docs) from `pg_catalog.pg_attribute`, in `attnum` order, with the
/// type name `format_type` gives (`jsonb`, `text`, `integer`, ...).
///
/// The table name is parameter-bound in both dialects, so this builder is
/// infallible — no identifier validation needed.
pub fn build_list_columns(table: &str, backend: Backend) -> (String, Vec<serde_json::Value>) {
    let params = vec![serde_json::Value::String(table.to_string())];
    match backend {
        Backend::Sqlite => (
            "SELECT name, type AS decl_type FROM pragma_table_info(?1) ORDER BY cid".to_string(),
            params,
        ),
        Backend::Postgres => (
            "SELECT a.attname::text AS name, pg_catalog.format_type(a.atttypid, NULL) AS decl_type \
             FROM pg_catalog.pg_attribute a \
             WHERE a.attrelid = to_regclass(quote_ident($1)) AND a.attnum > 0 \
             AND NOT a.attisdropped ORDER BY a.attnum"
                .to_string(),
            params,
        ),
    }
}

/// Whether a column declared with `decl_type` (a [`build_list_columns`]
/// `decl_type` value) holds JSON.
///
/// SQLite has no JSON storage class: a JSON column holds JSON text, and is one
/// declared [`JSON TEXT`](crate::ddl::SQLITE_JSON_TYPE) — what the DDL builders
/// emit for [`DataType::Json`](wafer_schema::DataType::Json), and which
/// earlier builds' lazily added columns got when first written with an
/// object or array — or `JSON`, which earlier builds emitted (NUMERIC
/// affinity, so still read as JSON but best migrated). Postgres reports its
/// native `json` and `jsonb` types. Any other declaration, `TEXT` included,
/// holds plain values: a string stored there is never read back as JSON,
/// however it looks.
#[must_use]
pub fn is_json_decl_type(decl_type: &str) -> bool {
    let decl = decl_type.trim();
    ["json", "jsonb", crate::ddl::SQLITE_JSON_TYPE]
        .iter()
        .any(|json| decl.eq_ignore_ascii_case(json))
}

/// Build query to list the columns of a table's primary key.
///
/// Returns `(sql, params)`. One `name` column per key column, in key order
/// (the order of the `PRIMARY KEY (...)` list), in both dialects. A table
/// with no primary key, or no such table, yields zero rows.
///
/// SQLite: `SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk`
/// (`pk` is the column's 1-based position in the key, `0` off it).
/// Postgres: the key columns of the table's `indisprimary` index in
/// `pg_catalog.pg_index`, in `indkey` order, for the table the name resolves
/// to (see the module docs), as [`build_list_columns`] reads it.
/// `to_regclass` is `NULL` for a missing table, so that case is zero rows
/// rather than an error. `indkey` also lists
/// a `PRIMARY KEY (...) INCLUDE (...)` index's non-key columns after its
/// `indnkeyatts` key columns; those are cut off, since they do not identify
/// a row.
///
/// Postgres reads the system catalog rather than
/// `information_schema.table_constraints`: the information schema shows a
/// constraint only to a role that owns the table or holds a privilege other
/// than `SELECT` on it, so a read-only role would see no key at all and
/// every list would silently lose its tiebreak. `pg_catalog` is readable by
/// every role.
///
/// Names come back as the catalog spells them (not lowercased), so a caller
/// can quote them straight back into SQL. The table name is parameter-bound,
/// so this builder is infallible.
pub fn build_list_primary_key(table: &str, backend: Backend) -> (String, Vec<serde_json::Value>) {
    let params = vec![serde_json::Value::String(table.to_string())];
    match backend {
        Backend::Sqlite => (
            "SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk".to_string(),
            params,
        ),
        Backend::Postgres => (
            "SELECT a.attname::text AS name FROM pg_catalog.pg_index i \
             CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord) \
             JOIN pg_catalog.pg_attribute a \
             ON a.attrelid = i.indrelid AND a.attnum = k.attnum \
             WHERE i.indisprimary AND k.ord <= i.indnkeyatts \
             AND i.indrelid = to_regclass(quote_ident($1)) \
             ORDER BY k.ord"
                .to_string(),
            params,
        ),
    }
}

/// Where the `id` of a row inserted without one comes from, as
/// [`build_id_policy`] reports it for a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdPolicy {
    /// The caller's executor mints one: the table's `id` column holds text
    /// (or the table has no `id` column yet).
    Mint,
    /// The database fills it: a SQLite rowid alias, a Postgres identity or
    /// sequence-backed column.
    Database,
    /// `id` is declared to hold integers and nothing fills it, so the insert
    /// must carry one. A minted string id does not fit such a column:
    /// Postgres refuses it, and SQLite would store a string among integers.
    Caller,
}

impl IdPolicy {
    /// The policy a [`build_id_policy`] result code names: `0` [`Mint`],
    /// `1` [`Database`], `2` [`Caller`]; `None` for any other code.
    ///
    /// [`Mint`]: IdPolicy::Mint
    /// [`Database`]: IdPolicy::Database
    /// [`Caller`]: IdPolicy::Caller
    #[must_use]
    pub const fn from_code(code: i64) -> Option<Self> {
        match code {
            0 => Some(Self::Mint),
            1 => Some(Self::Database),
            2 => Some(Self::Caller),
            _ => None,
        }
    }
}

/// What [`build_id_policy`] reports for a table: its [`IdPolicy`], or that
/// no such table exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdPolicyProbe {
    /// The table exists, and this is where a created row's `id` comes from.
    Table(IdPolicy),
    /// No table by that name exists (by the test [`build_table_exists`]
    /// applies).
    NoTable,
}

impl IdPolicyProbe {
    /// The answer a [`build_id_policy`] result code names: `0`, `1` and `2`
    /// are a table's policy (see [`IdPolicy::from_code`]), `3` is
    /// [`NoTable`](Self::NoTable); `None` for any other code.
    #[must_use]
    pub const fn from_code(code: i64) -> Option<Self> {
        match code {
            3 => Some(Self::NoTable),
            _ => match IdPolicy::from_code(code) {
                Some(policy) => Some(Self::Table(policy)),
                None => None,
            },
        }
    }
}

/// Build query asking where a table's `id` comes from when an insert leaves
/// it out (see [`IdPolicy`]).
///
/// Returns `(sql, params)`. The result is a single row with one integer
/// column `id_policy` — `0` mint, `1` database, `2` caller, `3` no such
/// table, decoded by [`IdPolicyProbe::from_code`] — in both dialects, so
/// callers can read it as an `i64` scalar. A table is missing exactly when
/// [`build_table_exists`] would answer false for it, so one probe tells a
/// caller both whether the table exists and, when it does, its policy.
///
/// Database-filled — SQLite: `id` is the table's rowid alias — the sole
/// primary-key column of a rowid table, declared exactly `INTEGER` — whose
/// value SQLite assigns. Of the tables whose sole key column is `id`, the
/// rowid alias is the one for which SQLite builds no primary-key index
/// (`pragma_index_list` origin `pk`): `INT`, `BIGINT` or `TEXT` keys, a
/// column-level `INTEGER PRIMARY KEY DESC`, a composite key and a `WITHOUT
/// ROWID` table all get one. Any other `id` key is an ordinary column, which
/// a rowid table even lets hold `NULL`. Postgres: the `id` column of the
/// table the name resolves to (see the module docs) is an identity column,
/// or its default draws from a sequence (`nextval(...)`, what `SERIAL` and
/// `BIGSERIAL` declare).
///
/// Caller-supplied — otherwise, an `id` column of integer type: on SQLite a
/// declared type with INTEGER affinity (one containing `INT`), on Postgres
/// `smallint`, `integer` or `bigint`.
///
/// The table name is parameter-bound in both dialects, so this builder is
/// infallible.
pub fn build_id_policy(table: &str, backend: Backend) -> (String, Vec<serde_json::Value>) {
    let params = vec![serde_json::Value::String(table.to_string())];
    match backend {
        Backend::Sqlite => (
            "SELECT CASE \
             WHEN NOT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1) \
             THEN 3 \
             WHEN EXISTS(SELECT 1 FROM pragma_table_info(?1) \
             WHERE pk = 1 AND name = 'id' COLLATE NOCASE) \
             AND NOT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE pk > 1) \
             AND NOT EXISTS(SELECT 1 FROM pragma_index_list(?1) WHERE origin = 'pk') \
             THEN 1 \
             WHEN EXISTS(SELECT 1 FROM pragma_table_info(?1) \
             WHERE name = 'id' COLLATE NOCASE AND upper(type) LIKE '%INT%') \
             THEN 2 ELSE 0 END AS id_policy"
                .to_string(),
            params,
        ),
        Backend::Postgres => (
            format!(
                "SELECT CASE \
             WHEN NOT EXISTS(SELECT 1 FROM pg_catalog.pg_class c \
             WHERE c.oid = to_regclass(quote_ident($1)) AND c.relkind IN {PG_TABLE_KINDS}) \
             THEN 3::int8 \
             WHEN a.attidentity <> '' \
             OR pg_catalog.pg_get_expr(d.adbin, d.adrelid) LIKE 'nextval(%' THEN 1::int8 \
             WHEN a.atttypid IN ('int2'::regtype, 'int4'::regtype, 'int8'::regtype) \
             THEN 2::int8 ELSE 0::int8 END AS id_policy \
             FROM (SELECT 1) AS one \
             LEFT JOIN pg_catalog.pg_attribute a \
             ON a.attrelid = to_regclass(quote_ident($1)) AND a.attname = 'id' \
             AND NOT a.attisdropped \
             LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum"
            ),
            params,
        ),
    }
}

/// Build query to describe a table's columns, for a table named as the
/// catalog spells it — a row of [`build_list_tables`], or a plain identifier.
///
/// Returns `(sql, params)`. The result shape is identical across dialects:
/// one row per column, in declaration order, with
///
/// - `name`: the column's name as the catalog spells it;
/// - `decl_type`: its type as the schema declares it (SQLite's declared type
///   text, which may be empty; Postgres's `format_type`, such as `integer` or
///   `character varying(20)`);
/// - `not_null`: `1` when the engine holds the column to `NOT NULL`, else
///   `0` — on SQLite, when it was declared so; on Postgres, also for a
///   primary-key column declared without it (the key implies it there);
/// - `default_value`: the text of its default expression, or `NULL` — also
///   `NULL` for a generated column, whose expression is not a default;
/// - `pk`: its 1-based position in the primary key, `0` when it is not part
///   of it.
///
/// Generated columns (`GENERATED ALWAYS AS (…)`) are listed on both
/// dialects; a virtual table's hidden columns are not.
///
/// A table [`build_list_tables`] would not list yields zero rows (not an
/// error) — a missing table, and on Postgres also an index, a sequence or a
/// relation in a system schema, which `to_regclass` resolves too.
/// [`build_catalog_table_exists`] tells a missing table from one with no
/// columns.
///
/// SQLite: `pragma_table_xinfo(?1)`, the table-valued pragma function that
/// takes the name as a bound parameter and, unlike `pragma_table_info`,
/// includes generated columns (its `hidden` is 2 or 3 for them, 1 for a
/// virtual table's hidden column). D1 serves it.
/// Postgres: the live columns of the table the name resolves to (see the
/// module docs), kept to the relation kinds and schemas the listing keeps,
/// from `pg_catalog.pg_attribute`, in `attnum` order, the type
/// `format_type` gives, the default `pg_get_expr` renders (none for a
/// generated column), and the position in the key of the table's
/// `indisprimary` index (its `INCLUDE` columns excluded), read as
/// [`build_list_primary_key`] reads it.
///
/// The name is bound, never interpolated, so any name a catalog holds is
/// accepted: `Foo`, `a-b` and `a"b` included. Returns
/// [`SqlBuildError::InvalidIdentifier`] only for a name no catalog holds (an
/// empty one, or one containing a NUL byte).
pub fn build_table_info(
    table: &str,
    backend: Backend,
) -> Result<(String, Vec<serde_json::Value>), SqlBuildError> {
    let name = validate_catalog_name(table)?;
    let params = vec![serde_json::Value::String(name.to_string())];
    Ok(match backend {
        Backend::Sqlite => (
            "SELECT name, type AS decl_type, \"notnull\" AS not_null, \
             dflt_value AS default_value, pk FROM pragma_table_xinfo(?1) \
             WHERE hidden <> 1 ORDER BY cid"
                .to_string(),
            params,
        ),
        Backend::Postgres => (
            format!(
                "SELECT a.attname::text AS name, \
                 pg_catalog.format_type(a.atttypid, a.atttypmod) AS decl_type, \
                 CASE WHEN a.attnotnull THEN 1::int8 ELSE 0::int8 END AS not_null, \
                 CASE WHEN a.attgenerated = '' \
                 THEN pg_catalog.pg_get_expr(d.adbin, d.adrelid) END AS default_value, \
                 COALESCE((SELECT k.ord FROM pg_catalog.pg_index i \
                 CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord) \
                 WHERE i.indrelid = a.attrelid AND i.indisprimary \
                 AND k.ord <= i.indnkeyatts AND k.attnum = a.attnum), 0)::int8 AS pk \
                 FROM pg_catalog.pg_attribute a \
                 JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 WHERE a.attrelid = to_regclass(quote_ident($1)) \
                 AND c.relkind IN {PG_TABLE_KINDS} AND {PG_NOT_SYSTEM_SCHEMA} \
                 AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
            ),
            params,
        ),
    })
}

/// Build query to check whether [`build_list_tables`] would list a table,
/// for a table named as the catalog spells it — the existence test behind
/// [`build_table_info`]'s zero rows, which on Postgres can also mean a table
/// declared with no columns (`CREATE TABLE t ()`).
///
/// Returns `(sql, params)`: one row, one integer column `present`, `1` or
/// `0` on both dialects, the shape [`build_table_exists`] answers in. Unlike
/// [`build_table_exists`], which asks
/// whether a statement's table resolves, this keeps to what the listing
/// keeps: SQLite's tables outside the engines' reserved prefixes; Postgres's
/// tables and views outside the system schemas.
///
/// Returns [`SqlBuildError::InvalidIdentifier`] only for a name no catalog
/// holds (an empty one, or one containing a NUL byte).
pub fn build_catalog_table_exists(
    table: &str,
    backend: Backend,
) -> Result<(String, Vec<serde_json::Value>), SqlBuildError> {
    let name = validate_catalog_name(table)?;
    let params = vec![serde_json::Value::String(name.to_string())];
    Ok(match backend {
        Backend::Sqlite => (
            format!(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table'{} \
                 AND name=?1) AS present",
                sqlite_not_reserved()
            ),
            params,
        ),
        Backend::Postgres => (
            format!(
                "SELECT CASE WHEN EXISTS(SELECT 1 FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.oid = to_regclass(quote_ident($1)) \
                 AND c.relkind IN {PG_TABLE_KINDS} AND {PG_NOT_SYSTEM_SCHEMA}) \
                 THEN 1::int8 ELSE 0::int8 END AS present"
            ),
            params,
        ),
    })
}

/// `table` when it is a name a catalog can hold: not empty and free of NUL
/// bytes, which neither SQLite nor PostgreSQL accepts in an identifier.
/// Anything else is a name a table could carry — a migration, a console or
/// another tool can create `Foo`, `a-b` or `a"b` — so it is accepted as is.
fn validate_catalog_name(table: &str) -> Result<&str, SqlBuildError> {
    if table.is_empty() || table.contains('\0') {
        return Err(SqlBuildError::InvalidIdentifier {
            value: table.to_string(),
        });
    }
    Ok(table)
}

/// Build query to count rows in a table the database layer can name.
///
/// For a name a caller supplies (a URL path, a form field): returns
/// [`SqlBuildError::InvalidIdentifier`] if `table` is not a plain identifier
/// ([`wafer_block::db::is_plain_ident`]: lowercase ASCII letters, digits and
/// `_`) — rejected rather than silently rewritten. A name read back from the
/// catalog takes [`build_catalog_table_row_count`] instead.
pub fn build_table_row_count(table: &str, _backend: Backend) -> Result<String, SqlBuildError> {
    let safe = validate_ident(table)?;
    Ok(format!("SELECT COUNT(*) AS cnt FROM \"{safe}\""))
}

/// Build query to count rows in a table whose name was read from the catalog
/// — a row of [`build_list_tables`] or [`build_list_tables_like`].
///
/// The catalog lists every table the database holds, not only the ones the
/// database layer created: a migration, a console or another tool can
/// create `Foo`, `a-b` or `a"b`, none of which is a plain identifier, so
/// [`build_table_row_count`] would refuse to count a table the listing just
/// returned. This builder quotes the name as a delimited identifier instead
/// — wrapped in `"`, each embedded `"` doubled, the same rule on SQLite and
/// PostgreSQL — so the statement names exactly the catalog's table, and no
/// name can end the identifier early.
///
/// Returns [`SqlBuildError::InvalidIdentifier`] only for a name no catalog
/// holds: an empty one, or one containing a NUL byte (which neither engine
/// accepts in an identifier).
pub fn build_catalog_table_row_count(
    table: &str,
    _backend: Backend,
) -> Result<String, SqlBuildError> {
    let quoted = validate_catalog_name(table)?.replace('"', "\"\"");
    Ok(format!("SELECT COUNT(*) AS cnt FROM \"{quoted}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_list_tables_sqlite() {
        let sql = build_list_tables(Backend::Sqlite);
        assert!(sql.contains("sqlite_master"));
    }

    /// Create `tables` in a fresh in-memory SQLite database and return what
    /// `build_list_tables` / `build_list_tables_like` list there.
    fn listed_on_sqlite(tables: &[&str], like_prefix: Option<&str>) -> Vec<String> {
        let conn = rusqlite::Connection::open_in_memory().expect("open sqlite");
        for t in tables {
            conn.execute_batch(&format!("CREATE TABLE \"{t}\" (id INTEGER PRIMARY KEY)"))
                .expect("create table");
        }
        // An AUTOINCREMENT key makes SQLite create its own `sqlite_sequence`.
        conn.execute_batch("CREATE TABLE \"auto\" (id INTEGER PRIMARY KEY AUTOINCREMENT)")
            .expect("create autoincrement table");
        let (sql, params) = match like_prefix {
            None => (build_list_tables(Backend::Sqlite), Vec::new()),
            Some(prefix) => build_list_tables_like(prefix, Backend::Sqlite),
        };
        let params: Vec<String> = params
            .iter()
            .map(|p| p.as_str().expect("text param").to_string())
            .collect();
        let mut stmt = conn.prepare(&sql).expect("prepare listing");
        stmt.query_map(rusqlite::params_from_iter(params), |row| row.get(0))
            .expect("run listing")
            .collect::<Result<_, _>>()
            .expect("read listing")
    }

    /// D1 keeps its own tables (`_cf_KV`, `_cf_METADATA`) in `sqlite_master`
    /// and refuses to read them (`SQLITE_AUTH`), so listing one hands every
    /// caller that reads the listed tables a failure. Plain SQLite stands in
    /// for D1 here: it lets the tables be created, and the listing must still
    /// leave them out.
    #[test]
    fn list_tables_sqlite_omits_engine_reserved_tables() {
        let listed = listed_on_sqlite(&["_cf_KV", "_cf_METADATA", "users"], None);
        assert_eq!(listed, ["auto", "users"], "{listed:?}");
    }

    /// The reserved prefixes match literally: `_` in them is not a LIKE
    /// wildcard, so a table that merely has some character where the prefix
    /// has `_` stays listed.
    #[test]
    fn list_tables_sqlite_keeps_names_that_only_resemble_a_reserved_prefix() {
        let lookalikes = ["acf_orders", "xcfxdata", "sqlitex_data", "sqlite1"];
        let listed = listed_on_sqlite(&lookalikes, None);
        assert_eq!(
            listed,
            ["acf_orders", "auto", "sqlite1", "sqlitex_data", "xcfxdata"],
            "{listed:?}"
        );
    }

    /// Like SQLite's own reservation of `sqlite_`, the prefixes are matched
    /// without regard to ASCII case.
    #[test]
    fn list_tables_sqlite_matches_reserved_prefixes_case_insensitively() {
        let listed = listed_on_sqlite(&["_CF_kv", "_Cf_Other", "users"], None);
        assert_eq!(listed, ["auto", "users"], "{listed:?}");
    }

    /// The prefix listing draws from the same candidates as the full one: a
    /// prefix that covers a reserved table does not bring it back.
    #[test]
    fn list_tables_like_sqlite_omits_engine_reserved_tables() {
        let tables = ["_cf_KV", "_cart"];
        assert_eq!(listed_on_sqlite(&tables, Some("_c")), ["_cart"]);
        assert!(listed_on_sqlite(&tables, Some("_cf_")).is_empty());
        assert!(listed_on_sqlite(&tables, Some("sqlite_")).is_empty());
    }

    #[test]
    fn test_list_tables_postgres() {
        let sql = build_list_tables(Backend::Postgres);
        assert!(sql.contains("pg_table_is_visible"), "{sql}");
        assert!(!sql.contains("public"), "no schema is named: {sql}");
    }

    #[test]
    fn test_list_tables_like() {
        let (sql, params) = build_list_tables_like("custom_", Backend::Sqlite);
        assert!(
            sql.ends_with(" AND name >= ?1 AND name < ?2 ORDER BY name"),
            "{sql}"
        );
        assert_eq!(params, ["custom_", "custom`"].map(serde_json::Value::from));

        // Every name is above an empty prefix, and no text is above them all.
        let (sql, params) = build_list_tables_like("", Backend::Sqlite);
        assert!(sql.ends_with(" AND name >= ?1 ORDER BY name"), "{sql}");
        assert_eq!(params, [""].map(serde_json::Value::from));

        let (sql, params) = build_list_tables_like("custom_", Backend::Postgres);
        assert!(sql.contains("c.relname LIKE $1 ESCAPE"), "{sql}");
        assert_eq!(params, [r"custom\_%"].map(serde_json::Value::from));
    }

    #[test]
    fn test_table_info_binds_the_name() {
        for backend in [Backend::Sqlite, Backend::Postgres] {
            let (sql, params) = build_table_info("users", backend).expect("a catalog name");
            assert_eq!(params, [serde_json::json!("users")], "{sql}");
            assert!(
                !sql.contains("users"),
                "the name is bound, not in the text: {sql}"
            );
        }
    }

    #[test]
    fn test_table_info_refuses_only_names_no_catalog_holds() {
        for backend in [Backend::Sqlite, Backend::Postgres] {
            for bad in ["", "a\0b"] {
                let err = build_table_info(bad, backend).expect_err("no catalog holds it");
                assert!(matches!(err, SqlBuildError::InvalidIdentifier { .. }));
            }
            for odd in ["Foo", "a-b", "a\"b", "users\"); DROP TABLE x;--"] {
                let (_, params) = build_table_info(odd, backend).expect("a catalog name");
                assert_eq!(params, [serde_json::json!(odd)]);
            }
        }
    }

    /// `build_table_info` on a real SQLite engine: every column in
    /// declaration order with its declared type, `NOT NULL`, default and key
    /// position, for a table whose name is no plain identifier and whose key
    /// spans two columns; and no rows for a missing table.
    #[test]
    fn test_table_info_executes_in_sqlite() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"CREATE TABLE "Odd-""Name" (b TEXT NOT NULL DEFAULT 'x', a INTEGER, note,
               g INTEGER GENERATED ALWAYS AS (a * 2) VIRTUAL, PRIMARY KEY (a, b))"#,
        )
        .unwrap();
        type Row = (String, String, i64, Option<String>, i64);
        let info = |table: &str| -> Vec<Row> {
            let (sql, params) = build_table_info(table, Backend::Sqlite).unwrap();
            let mut stmt = conn.prepare(&sql).unwrap();
            stmt.query_map([params[0].as_str().unwrap()], |r| {
                Ok((
                    r.get("name")?,
                    r.get("decl_type")?,
                    r.get("not_null")?,
                    r.get("default_value")?,
                    r.get("pk")?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };
        assert_eq!(
            info("Odd-\"Name"),
            [
                ("b".into(), "TEXT".into(), 1, Some("'x'".into()), 2),
                ("a".into(), "INTEGER".into(), 0, None, 1),
                ("note".into(), String::new(), 0, None, 0),
                ("g".into(), "INTEGER".into(), 0, None, 0),
            ]
        );
        assert!(info("no_such_table").is_empty());

        let exists = |table: &str| -> i64 {
            let (sql, params) = build_catalog_table_exists(table, Backend::Sqlite).unwrap();
            conn.query_row(&sql, [params[0].as_str().unwrap()], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(exists("Odd-\"Name"), 1);
        assert_eq!(exists("no_such_table"), 0);
        conn.execute_batch("CREATE TABLE auto (id INTEGER PRIMARY KEY AUTOINCREMENT)")
            .unwrap();
        assert_eq!(
            exists("sqlite_sequence"),
            0,
            "an engine's own table is not one the listing lists"
        );
    }

    #[test]
    fn test_table_row_count() {
        let sql = build_table_row_count("users", Backend::Sqlite).expect("valid identifier");
        assert_eq!(sql, "SELECT COUNT(*) AS cnt FROM \"users\"");
    }

    /// Create `tables` (each holding `rows` rows) in a fresh in-memory SQLite
    /// database, list them, and count each listed table with
    /// [`build_catalog_table_row_count`].
    fn counted_on_sqlite(tables: &[(&str, i64)]) -> Vec<(String, i64)> {
        let conn = rusqlite::Connection::open_in_memory().expect("open sqlite");
        for (name, rows) in tables {
            let quoted = name.replace('"', "\"\"");
            conn.execute_batch(&format!(
                "CREATE TABLE \"{quoted}\" (id INTEGER PRIMARY KEY)"
            ))
            .expect("create table");
            for id in 0..*rows {
                conn.execute(&format!("INSERT INTO \"{quoted}\" (id) VALUES (?1)"), [id])
                    .expect("insert row");
            }
        }
        let mut list = conn
            .prepare(&build_list_tables(Backend::Sqlite))
            .expect("prepare listing");
        let listed: Vec<String> = list
            .query_map([], |row| row.get(0))
            .expect("run listing")
            .collect::<Result<_, _>>()
            .expect("read listing");
        listed
            .into_iter()
            .map(|name| {
                let sql = build_catalog_table_row_count(&name, Backend::Sqlite)
                    .unwrap_or_else(|e| panic!("count {name:?}: {e}"));
                let n = conn
                    .query_row(&sql, [], |row| row.get(0))
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
                (name, n)
            })
            .collect()
    }

    /// Every table the listing returns can be counted, whatever its name: a
    /// table created outside the database layer need not be a plain
    /// identifier, and the count must reach exactly that table.
    #[test]
    fn catalog_row_count_counts_every_listed_table() {
        let counted = counted_on_sqlite(&[
            ("Foo", 2),
            ("foo_bar", 1),
            ("a-b", 3),
            ("a\"b", 4),
            ("with space", 0),
        ]);
        let expected: Vec<(String, i64)> = [
            ("Foo", 2),
            ("a\"b", 4),
            ("a-b", 3),
            ("foo_bar", 1),
            ("with space", 0),
        ]
        .into_iter()
        .map(|(n, c)| (n.to_string(), c))
        .collect();
        assert_eq!(counted, expected);
    }

    /// An embedded `"` is doubled, so it cannot end the identifier: the
    /// statement counts the table of that exact name and nothing else runs.
    #[test]
    fn catalog_row_count_quotes_embedded_quotes() {
        let sql = build_catalog_table_row_count("x\" ; DROP TABLE t; --", Backend::Sqlite)
            .expect("a catalog name");
        assert_eq!(
            sql,
            "SELECT COUNT(*) AS cnt FROM \"x\"\" ; DROP TABLE t; --\""
        );
        let sql = build_catalog_table_row_count("Foo", Backend::Postgres).expect("a catalog name");
        assert_eq!(sql, "SELECT COUNT(*) AS cnt FROM \"Foo\"");
    }

    #[test]
    fn catalog_row_count_rejects_names_no_catalog_holds() {
        for bad in ["", "a\0b"] {
            let err = build_catalog_table_row_count(bad, Backend::Sqlite)
                .expect_err("not a catalog name");
            assert!(matches!(err, SqlBuildError::InvalidIdentifier { .. }));
        }
    }

    /// The prefix is matched literally: `_` and `%` in it are not wildcards,
    /// and a letter matches only itself in the same case.
    #[test]
    fn list_tables_like_sqlite_matches_the_prefix_literally() {
        let tables = ["app_users", "appxusers", "app%x", "apply", "APP_jobs"];
        assert_eq!(listed_on_sqlite(&tables, Some("app_")), ["app_users"]);
        assert_eq!(listed_on_sqlite(&tables, Some("APP_")), ["APP_jobs"]);
        assert_eq!(listed_on_sqlite(&tables, Some("app%")), ["app%x"]);
    }

    /// An empty prefix lists what [`build_list_tables`] lists.
    #[test]
    fn list_tables_like_sqlite_with_an_empty_prefix_lists_every_table() {
        let tables = ["users", "Zed", "\u{10FFFF}last"];
        let all = listed_on_sqlite(&tables, None);
        assert_eq!(all.len(), 4, "the three and `auto`: {all:?}");
        assert_eq!(listed_on_sqlite(&tables, Some("")), all);
    }

    #[test]
    fn test_table_row_count_rejects_non_identifier() {
        let err = build_table_row_count("users; DROP TABLE", Backend::Sqlite)
            .expect_err("non-identifier table name must be rejected");
        assert!(matches!(err, SqlBuildError::InvalidIdentifier { .. }));
    }

    #[test]
    fn test_table_exists_sqlite() {
        let (sql, params) = build_table_exists("users", Backend::Sqlite);
        assert!(sql.contains("sqlite_master"), "{sql}");
        assert!(sql.contains("AS present"), "{sql}");
        assert!(sql.contains("?1"), "table name must be bound: {sql}");
        assert_eq!(params, vec![serde_json::json!("users")]);
    }

    #[test]
    fn test_table_exists_postgres() {
        let (sql, params) = build_table_exists("users", Backend::Postgres);
        assert!(sql.contains("to_regclass(quote_ident($1))"), "{sql}");
        assert!(
            sql.contains("THEN 1::int8 ELSE 0::int8 END AS present"),
            "present is an integer, as on SQLite: {sql}"
        );
        assert!(sql.contains("$1"), "table name must be bound: {sql}");
        assert_eq!(params, vec![serde_json::json!("users")]);
    }

    #[test]
    fn test_list_columns_sqlite() {
        let (sql, params) = build_list_columns("users", Backend::Sqlite);
        assert!(sql.contains("pragma_table_info(?1)"), "{sql}");
        assert!(sql.contains("AS decl_type"), "{sql}");
        assert!(sql.contains("ORDER BY cid"), "{sql}");
        assert_eq!(params, vec![serde_json::json!("users")]);
    }

    #[test]
    fn only_the_json_type_names_declare_a_json_column() {
        for decl in [
            "JSON TEXT",
            "json text",
            "JSON",
            "json",
            " Json ",
            "jsonb",
            "JSONB",
        ] {
            assert!(is_json_decl_type(decl), "{decl:?} declares JSON");
        }
        for decl in [
            "TEXT",
            "text",
            "",
            "VARCHAR",
            "TEXT JSON",
            "JSONTEXT",
            "character varying",
        ] {
            assert!(!is_json_decl_type(decl), "{decl:?} does not declare JSON");
        }
    }

    #[test]
    fn test_list_columns_postgres() {
        let (sql, params) = build_list_columns("users", Backend::Postgres);
        assert!(sql.contains("to_regclass(quote_ident($1))"), "{sql}");
        assert!(sql.contains("AS name"), "{sql}");
        assert!(sql.contains("AS decl_type"), "{sql}");
        assert!(sql.contains("ORDER BY a.attnum"), "{sql}");
        assert_eq!(params, vec![serde_json::json!("users")]);
    }

    // Defense-in-depth: run the parameter-bound introspection SQL against a
    // real SQLite engine. `pragma_table_info(?1)` is the table-valued pragma
    // function form — prove the engine shipped with the workspace accepts a
    // bound table name, since that's the whole point of the builder.
    #[test]
    fn test_table_exists_and_list_columns_execute_in_sqlite() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE widgets (id TEXT PRIMARY KEY, name TEXT, created_at TEXT, meta JSON TEXT, legacy JSON)",
            [],
        )
        .unwrap();

        let (sql, params) = build_table_exists("widgets", Backend::Sqlite);
        let present: i64 = conn
            .query_row(&sql, [params[0].as_str().unwrap()], |r| r.get(0))
            .unwrap();
        assert_eq!(present, 1);
        let (sql, params) = build_table_exists("no_such_table", Backend::Sqlite);
        let present: i64 = conn
            .query_row(&sql, [params[0].as_str().unwrap()], |r| r.get(0))
            .unwrap();
        assert_eq!(present, 0);

        let (sql, params) = build_list_columns("widgets", Backend::Sqlite);
        let mut stmt = conn.prepare(&sql).unwrap();
        let cols: Vec<(String, String)> = stmt
            .query_map([params[0].as_str().unwrap()], |r| {
                Ok((r.get("name")?, r.get("decl_type")?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let names: Vec<&str> = cols.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["id", "name", "created_at", "meta", "legacy"]);
        let json: Vec<&str> = cols
            .iter()
            .filter(|(_, t)| is_json_decl_type(t))
            .map(|(n, _)| n.as_str())
            .collect();
        assert_eq!(
            json,
            vec!["meta", "legacy"],
            "only the JSON-declared columns hold JSON"
        );

        // Missing table: zero rows, not an error.
        let (sql, params) = build_list_columns("no_such_table", Backend::Sqlite);
        let mut stmt = conn.prepare(&sql).unwrap();
        let cols: Vec<String> = stmt
            .query_map([params[0].as_str().unwrap()], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(cols.is_empty());
    }

    // Which `id` keys SQLite fills itself, on a real SQLite engine: only the
    // rowid alias. Each "no" is proven by inserting without an id and reading
    // back NULL (or a NOT NULL refusal for WITHOUT ROWID). Then which of the
    // rest hold integers the caller must supply.
    #[test]
    fn test_id_policy_executes_in_sqlite() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE alias (id INTEGER PRIMARY KEY, n TEXT);
             CREATE TABLE alias_lower (id integer, n TEXT, PRIMARY KEY (id));
             CREATE TABLE alias_autoinc (id INTEGER PRIMARY KEY AUTOINCREMENT, n TEXT);
             CREATE TABLE alias_table_desc (id INTEGER, n TEXT, PRIMARY KEY (id DESC));
             CREATE TABLE int_key (id INT PRIMARY KEY, n TEXT);
             CREATE TABLE bigint_key (id BIGINT PRIMARY KEY, n TEXT);
             CREATE TABLE column_desc (id INTEGER PRIMARY KEY DESC, n TEXT);
             CREATE TABLE composite (id INTEGER, n TEXT, PRIMARY KEY (id, n));
             CREATE TABLE no_rowid (id INTEGER PRIMARY KEY, n TEXT) WITHOUT ROWID;
             CREATE TABLE text_key (id TEXT PRIMARY KEY, n TEXT);
             CREATE TABLE other_alias (n INTEGER PRIMARY KEY, id TEXT);
             CREATE TABLE keyless (id INTEGER, n TEXT);",
        )
        .unwrap();
        let probe = |table: &str| -> IdPolicyProbe {
            let (sql, params) = build_id_policy(table, Backend::Sqlite);
            let code = conn
                .query_row(&sql, [params[0].as_str().unwrap()], |r| r.get::<_, i64>(0))
                .unwrap();
            IdPolicyProbe::from_code(code).unwrap()
        };
        let policy = |table: &str| -> IdPolicy {
            match probe(table) {
                IdPolicyProbe::Table(policy) => policy,
                IdPolicyProbe::NoTable => panic!("{table} exists"),
            }
        };
        let generated = |table: &str| policy(table) == IdPolicy::Database;
        for table in ["alias", "alias_lower", "alias_autoinc", "alias_table_desc"] {
            assert!(generated(table), "{table} fills id");
            conn.execute(&format!("INSERT INTO {table} DEFAULT VALUES"), [])
                .unwrap();
            let id: Option<i64> = conn
                .query_row(&format!("SELECT id FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(id, Some(1), "{table}");
        }
        for table in [
            "int_key",
            "bigint_key",
            "column_desc",
            "composite",
            "text_key",
            "other_alias",
            "keyless",
        ] {
            assert!(!generated(table), "{table} does not fill id");
            conn.execute(&format!("INSERT INTO {table} DEFAULT VALUES"), [])
                .unwrap();
            let id: Option<i64> = conn
                .query_row(&format!("SELECT id FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(id, None, "{table} leaves id NULL");
        }
        assert!(!generated("no_rowid"));
        conn.execute("INSERT INTO no_rowid DEFAULT VALUES", [])
            .expect_err("a WITHOUT ROWID key is NOT NULL and never filled");
        // Of the tables that do not fill `id`, the ones whose `id` holds
        // integers need the caller's; the rest take a minted string.
        for table in [
            "int_key",
            "bigint_key",
            "column_desc",
            "composite",
            "no_rowid",
            "keyless",
        ] {
            assert_eq!(policy(table), IdPolicy::Caller, "{table}");
        }
        for table in ["text_key", "other_alias"] {
            assert_eq!(policy(table), IdPolicy::Mint, "{table}");
        }
        // A missing table is its own answer, not a mint policy, so a caller
        // can tell "mint for this table" from "there is no table yet". On
        // SQLite a view is not a table, as `build_table_exists` has it.
        conn.execute_batch("CREATE VIEW text_view AS SELECT * FROM text_key;")
            .unwrap();
        for table in ["no_such_table", "text_view"] {
            assert_eq!(probe(table), IdPolicyProbe::NoTable, "{table}");
        }
    }

    #[test]
    fn test_list_primary_key_postgres() {
        let (sql, params) = build_list_primary_key("users", Backend::Postgres);
        assert!(sql.contains("i.indisprimary"), "{sql}");
        assert!(
            !sql.contains("information_schema"),
            "the information schema hides keys from read-only roles: {sql}"
        );
        assert!(sql.contains("$1"), "table name must be bound: {sql}");
        assert!(sql.contains("ORDER BY k.ord"), "{sql}");
        assert!(
            sql.contains("k.ord <= i.indnkeyatts"),
            "INCLUDE columns are not key columns: {sql}"
        );
        assert_eq!(params, vec![serde_json::json!("users")]);
    }

    // The key columns, in key order rather than declaration order, for a
    // single-column key, a composite key, an INTEGER PRIMARY KEY, a table with
    // no key, and a missing table — on a real SQLite engine.
    #[test]
    fn test_list_primary_key_executes_in_sqlite() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE single (token_hash TEXT PRIMARY KEY, id TEXT);
             CREATE TABLE composite (role_id TEXT, user_id TEXT, created_at TEXT,
                 PRIMARY KEY (user_id, role_id));
             CREATE TABLE rowid_key (n INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT);
             CREATE TABLE keyless (a TEXT, b TEXT);",
        )
        .unwrap();
        let key = |table: &str| -> Vec<String> {
            let (sql, params) = build_list_primary_key(table, Backend::Sqlite);
            let mut stmt = conn.prepare(&sql).unwrap();
            stmt.query_map([params[0].as_str().unwrap()], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(key("single"), vec!["token_hash"]);
        assert_eq!(key("composite"), vec!["user_id", "role_id"]);
        assert_eq!(key("rowid_key"), vec!["n"]);
        assert!(key("keyless").is_empty());
        assert!(key("no_such_table").is_empty());
    }
}
