use sea_query::{
    extension::sqlite::SqliteExpr, Asterisk, BinOper, Cond, Expr, ExprTrait, Func, InsertStatement,
    LikeExpr, Order, Query, SelectStatement, UpdateStatement,
};
use wafer_block::db::{
    ColumnCompareOp, ColumnFilter, Filter, FilterOp, FilterTree, ListOptions, SortField,
};

use crate::{ident::DynCol, value::json_to_sea_value, Backend, SqlBuildError};

/// Render one [`Filter`] leaf to a sea-query predicate expression.
///
/// Field names reach sea-query via [`DynCol`], which quotes them, so this is
/// injection-safe without a separate identifier validation step. Malformed
/// operand shapes (`In` with a non-array, `Like`, `ContainsIgnoreCase` or
/// `StartsWith` with a non-string) render an always-false `1=0` predicate —
/// narrow, never widen (see the inline notes).
///
/// `backend` is the dialect the predicate will be rendered for: most
/// operators render the same SQL on every backend, but `In`,
/// `ContainsIgnoreCase` and `StartsWith` take a different form on each (see
/// their arms in [`predicate_on`]).
pub(crate) fn leaf_expr(filter: &Filter, backend: Backend) -> Expr {
    predicate_on(Expr::col(DynCol(filter.field.clone())), filter, backend)
}

/// [`leaf_expr`]'s predicate — `filter`'s operator and value — applied to an
/// arbitrary left-hand expression rather than the column `filter.field`
/// names. A grouped query's `HAVING` uses it to compare an aggregate's own
/// expression (`COUNT(*) > 0`): Postgres does not resolve an output alias in
/// `HAVING`, so the alias cannot stand in for it.
pub(crate) fn predicate_on(left: Expr, filter: &Filter, backend: Backend) -> Expr {
    let col = left;
    match filter.operator {
        FilterOp::IsNull => col.is_null(),
        FilterOp::IsNotNull => col.is_not_null(),
        FilterOp::In => match (&filter.value, backend) {
            // The unary `+` must stay: `value` itself is a column, and
            // comparing a TEXT `col` with it converts neither side, so a
            // number in the list would find no text. `+value` is an
            // expression, and takes `col`'s affinity. So do the values of a
            // bound list, except on a REAL `col`: they take NUMERIC, which
            // keeps an integer above 2^53 exact, while `+value` takes REAL,
            // which rounds it.
            (serde_json::Value::Array(list), Backend::Sqlite) if binds_as_json(list) => {
                Expr::cust_with_exprs(
                    "? IN (SELECT +value FROM json_each(?))",
                    [col, Expr::val(filter.value.to_string())],
                )
            }
            (serde_json::Value::Array(list), _) => {
                let values: Vec<sea_query::Value> = list.iter().map(json_to_sea_value).collect();
                col.is_in(values)
            }
            // Fail-safe: an `In` filter whose value isn't a JSON array is
            // malformed input. Emit an always-false predicate rather than
            // dropping the filter — narrowing the result set to nothing is
            // safe; widening it (by skipping the predicate) would leak rows
            // the caller meant to exclude.
            _ => Expr::cust("1=0"),
        },
        FilterOp::Equal => col.eq(json_to_sea_value(&filter.value)),
        FilterOp::NotEqual => col.ne(json_to_sea_value(&filter.value)),
        FilterOp::GreaterThan => col.gt(json_to_sea_value(&filter.value)),
        FilterOp::GreaterEqual => col.gte(json_to_sea_value(&filter.value)),
        FilterOp::LessThan => col.lt(json_to_sea_value(&filter.value)),
        FilterOp::LessEqual => col.lte(json_to_sea_value(&filter.value)),
        // Every character of the text is literal. Case: both sides go through
        // the same SQL `LOWER`, so whatever a backend folds, it folds on both
        // (ASCII on SQLite/D1, the locale's letters on Postgres). Lowering
        // the text here instead would fold by Rust's rules, which match
        // neither backend's.
        FilterOp::ContainsIgnoreCase => match (filter.value.as_str(), backend) {
            // `instr` searches for the text as it is, whatever its length; a
            // `LIKE` pattern would need escapes, and D1 takes 50 bytes of one.
            // It answers the 1-based position, 1 for an empty text, 0 for
            // none and NULL for a NULL `col`.
            (Some(text), Backend::Sqlite) => {
                Expr::cust_with_exprs("instr(lower(?), lower(?)) > 0", [col, Expr::val(text)])
            }
            // `LOWER(col) LIKE LOWER(?) ESCAPE '\'` with the bound pattern
            // `%<text, LIKE-escaped>%`. sea-query's `LikeExpr` only carries a
            // string pattern, so the `pattern ESCAPE char` operand it builds
            // is assembled here around `LOWER(pattern)`; the query builder
            // renders it exactly as it renders a `LikeExpr` with an escape.
            (Some(text), Backend::Postgres) => {
                let pattern = Func::lower(Expr::val(format!("%{}%", escape_like(text))));
                let escaped = Expr::Binary(
                    Box::new(pattern.into()),
                    BinOper::Escape,
                    Box::new(Expr::Constant('\\'.into())),
                );
                Expr::expr(Func::lower(col)).binary(BinOper::Like, escaped)
            }
            // Fail-safe, as for `Like`: a non-string value matches nothing.
            (None, _) => Expr::cust("1=0"),
        },
        FilterOp::StartsWith => match filter.value.as_str() {
            // A case-sensitive, literal prefix, in the form each planner can
            // serve from an index on `col`:
            // - SQLite/D1: a `GLOB` pattern, or for a long prefix the range
            //   it stands for (see [`starts_with_on_sqlite`]).
            // - PostgreSQL: `col LIKE ? ESCAPE '\'` binding
            //   `<text, LIKE-escaped>%`. PostgreSQL's LIKE is case-sensitive,
            //   and a locale collation does not order text by its characters,
            //   so a range would find other rows there.
            //   A custom plan, made for the bound pattern, turns its fixed
            //   prefix into an index range on an index with
            //   `text_pattern_ops` or the `C` collation. A generic plan
            //   cannot see the pattern and gets no range on `col`; under
            //   `plan_cache_mode = auto` a prepared statement may switch to
            //   one after its fifth execution.
            // An empty `text` is the pattern `*` / `%`, which starts with a
            // wildcard: every non-NULL row matches, with no index range on
            // `col` (SQLite's optimisation needs a literal head).
            // A NUL cannot be matched: PostgreSQL text cannot hold one, and
            // SQLite's GLOB stops reading a pattern at the first NUL, which
            // would cut the trailing `*` off. Such a value matches nothing.
            Some(text) if !text.contains('\0') => match backend {
                Backend::Sqlite => starts_with_on_sqlite(col, text),
                Backend::Postgres => {
                    col.like(LikeExpr::new(format!("{}%", escape_like(text))).escape('\\'))
                }
            },
            // Fail-safe, as for `Like`: a non-string value matches nothing.
            Some(_) | None => Expr::cust("1=0"),
        },
        FilterOp::Like => {
            if let Some(pattern) = filter.value.as_str() {
                // Explicit ESCAPE clause: SQLite/D1's LIKE has no default
                // escape character, so without this a caller's
                // backslash-escaped wildcards (`\%`, `\_`, `\\`) render as
                // inert literal backslashes and the escaping silently does
                // nothing. `\` is one well-defined escape char on both
                // backends.
                col.like(LikeExpr::new(pattern).escape('\\'))
            } else {
                // Fail-safe: a `Like` filter whose value isn't a JSON
                // string is malformed input. Emit an always-false predicate
                // rather than coercing to `LIKE ''` (which matches only
                // empty strings — a surprising, non-failing result). Same
                // narrow-never-widen rule as the `In` arm above.
                Expr::cust("1=0")
            }
        }
    }
}

/// `text` with every LIKE metacharacter — `%`, `_` and the escape character
/// `\` — prefixed by `\`, so under `ESCAPE '\'` each matches only itself.
fn escape_like(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `text` with every GLOB metacharacter — `*`, `?` and `[` — wrapped in a
/// one-character class (`[*]`, `[?]`, `[[]`), so each matches only itself.
/// SQLite's GLOB has no escape character; `]` outside a class is already
/// literal.
fn escape_glob(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '*' | '?' | '[') {
            out.push('[');
            out.push(c);
            out.push(']');
        } else {
            out.push(c);
        }
    }
    out
}

/// The number of values SQLite's planner takes `IN (SELECT …)` to hold,
/// whatever it really holds (`whereLoopAddBtreeIndex` in its `where.c`).
const PLANNER_SUBQUERY_VALUES: usize = 25;

/// Whether `list` reaches SQLite and D1 as one bound value, its JSON text,
/// rather than as one value per element. D1 takes 100 bound values in a
/// statement, and a list may be longer.
///
/// Two kinds of list stay one value per element:
///
/// - One of up to [`PLANNER_SUBQUERY_VALUES`] elements. The planner would take
///   the subquery that reads the JSON for longer than the list is, and could
///   scan the table where a few searches of an index are cheaper. A list of
///   one is even an `=` to it, so that an index on `(col, sort_key)` gives the
///   order as well.
/// - One with a number that is not a 64-bit integer, whatever its length.
///   SQLite 3.45 reads some decimals in a JSON text back as the number next to
///   them.
fn binds_as_json(list: &[serde_json::Value]) -> bool {
    list.len() > PLANNER_SUBQUERY_VALUES
        && !list
            .iter()
            .any(|element| matches!(element, serde_json::Value::Number(n) if !n.is_i64()))
}

/// The longest `LIKE` or `GLOB` pattern Cloudflare D1 takes, in bytes.
const D1_PATTERN_BYTES: usize = 50;

/// `col` starts with `prefix`, on SQLite and D1: every character is literal,
/// and letter case is significant whatever collation `col` is declared with.
///
/// Up to [`D1_PATTERN_BYTES`] of pattern:
///
/// ```sql
/// col GLOB ?
/// ```
///
/// binding `<prefix, GLOB-escaped>*`. GLOB compares characters exactly (plain
/// LIKE ignores ASCII case there, and `PRAGMA case_sensitive_like` is per
/// connection), and SQLite's LIKE/GLOB optimisation turns the literal head of
/// the pattern into a range scan on an index with the default `BINARY`
/// collation.
///
/// For a longer pattern, that range written out:
///
/// ```sql
/// col >= ? COLLATE BINARY AND col < ? COLLATE BINARY
/// AND substr(col, 1, length(?)) = ? COLLATE BINARY
/// ```
///
/// Its ends are `prefix` and the [`prefix_upper_bound`] with `U+0001` behind
/// it, or `prefix` alone when no text is above. `COLLATE BINARY` keeps case
/// significant on a column declared `NOCASE`. `substr` is the exact check: the
/// range also holds the upper bound itself, and more where it has one end or
/// where SQLite reads `prefix` as a number.
///
/// `U+0001` is there because no number holds it. SQLite compares a column of
/// numeric affinity (a date, an integer or a real one) with a text that looks
/// like a number as with the number, and orders every text above every number:
/// an upper end it could read as one would cut off all the texts.
fn starts_with_on_sqlite(col: Expr, prefix: &str) -> Expr {
    let pattern = format!("{}*", escape_glob(prefix));
    if pattern.len() <= D1_PATTERN_BYTES {
        return col.glob(Expr::val(pattern));
    }
    let mut sql = String::from("? >= ? COLLATE BINARY");
    let mut operands = vec![col.clone(), Expr::val(prefix)];
    if let Some(mut above) = prefix_upper_bound(prefix) {
        above.push('\u{1}');
        sql.push_str(" AND ? < ? COLLATE BINARY");
        operands.extend([col.clone(), Expr::val(above)]);
    }
    sql.push_str(" AND substr(?, 1, length(?)) = ? COLLATE BINARY");
    operands.extend([col, Expr::val(prefix), Expr::val(prefix)]);
    Expr::cust_with_exprs(sql, operands)
}

/// The smallest text above every text that starts with `prefix`, in the
/// order of SQLite's `BINARY` collation (by code point, for UTF-8), or `None`
/// when no text is above them all.
///
/// That is `prefix` with its last character raised by one code point.
/// `U+10FFFF` is the last code point, so a trailing one is dropped and the
/// character before it raised: the first text above every one that starts
/// with `a` and `U+10FFFF` is `b`.
pub(crate) fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut bound = prefix.to_string();
    while let Some(last) = bound.pop() {
        // A range of `char` steps over the surrogates, which no text holds.
        if let Some(raised) = (last..=char::MAX).nth(1) {
            bound.push(raised);
            return Some(bound);
        }
    }
    None
}

/// Render one [`ColumnFilter`] leaf — `field <op> column` — to a sea-query
/// predicate. Both columns reach sea-query via [`DynCol`], which quotes them.
fn column_compare_expr(filter: &ColumnFilter) -> Expr {
    let left = Expr::col(DynCol(filter.field.clone()));
    let right = Expr::col(DynCol(filter.column.clone()));
    match filter.operator {
        ColumnCompareOp::Equal => left.eq(right),
        ColumnCompareOp::NotEqual => left.ne(right),
        ColumnCompareOp::GreaterThan => left.gt(right),
        ColumnCompareOp::GreaterEqual => left.gte(right),
        ColumnCompareOp::LessThan => left.lt(right),
        ColumnCompareOp::LessEqual => left.lte(right),
    }
}

/// Convert a slice of Filters into a sea_query Cond (AND-combined), for
/// rendering in `backend`'s dialect. Returns None if filters is empty.
pub fn build_condition(filters: &[Filter], backend: Backend) -> Option<Cond> {
    if filters.is_empty() {
        return None;
    }
    let mut cond = Cond::all();
    for filter in filters {
        cond = cond.add(leaf_expr(filter, backend));
    }
    Some(cond)
}

/// Convert a predicate **tree** into a sea_query `Cond`. The top-level slice
/// is AND-combined; `All` nodes render `Cond::all()`, `Any` nodes
/// `Cond::any()`, value leaves render via [`leaf_expr`] and column-to-column
/// leaves as `field <op> column`, for rendering in `backend`'s dialect.
/// Empty slice → `None`.
///
/// Bounds (depth / node count) are enforced by the caller (the database
/// handler) before conversion, so this function assumes already-validated
/// input and cannot itself fail.
pub fn build_condition_tree(nodes: &[FilterTree], backend: Backend) -> Option<Cond> {
    if nodes.is_empty() {
        return None;
    }
    let mut cond = Cond::all();
    for node in nodes {
        cond = cond.add(node_to_cond(node, backend));
    }
    Some(cond)
}

/// Convert a predicate **tree** into a single boolean [`Expr`] — the
/// same AND/OR structure as [`build_condition_tree`], but as an expression
/// usable outside a `WHERE` clause: most notably the predicate of a
/// `SUM(CASE WHEN <expr> THEN 1 ELSE 0 END)` conditional count built via
/// [`crate::aggregate::AggregateColumn::case_when_sum`].
///
/// The conversion goes through [`build_condition_tree`] and sea-query's
/// `From<Condition> for Expr`, which folds the tree with `.and()` /
/// `.or()` exactly as the `WHERE`-clause path does — so a `WHERE` and a
/// `CASE WHEN` built from the same tree render identical predicates. An empty
/// forest folds to an always-true constant (an empty `AND`); callers that
/// require a non-empty predicate (the aggregate handler) reject empty input
/// upstream. Bounds are enforced before conversion, so this cannot fail. The
/// expression is for rendering in `backend`'s dialect.
#[must_use]
pub fn tree_to_simple_expr(nodes: &[FilterTree], backend: Backend) -> Expr {
    Expr::from(build_condition_tree(nodes, backend).unwrap_or_else(Cond::all))
}

fn node_to_cond(node: &FilterTree, backend: Backend) -> Cond {
    match node {
        FilterTree::Leaf(f) => Cond::all().add(leaf_expr(f, backend)),
        FilterTree::ColumnCompare(f) => Cond::all().add(column_compare_expr(f)),
        FilterTree::All(children) => {
            let mut c = Cond::all();
            for child in children {
                c = c.add(node_to_cond(child, backend));
            }
            c
        }
        FilterTree::Any(children) => {
            let mut c = Cond::any();
            for child in children {
                c = c.add(node_to_cond(child, backend));
            }
            c
        }
    }
}

/// Apply sort directives to a SelectStatement.
///
/// Emits exactly `sort`, nothing more — rows that tie on every sort key come
/// back in whatever order the backend produces. That is what a grouped
/// aggregate needs (its sort keys are group columns and aliases, and a column
/// outside the `GROUP BY` is not a valid sort key there), and it is why the
/// row-returning selects go through [`apply_order_with_unique_key`] instead.
pub fn apply_order(query: &mut SelectStatement, sort: &[SortField]) {
    for s in sort {
        let order = if s.desc { Order::Desc } else { Order::Asc };
        query.order_by(DynCol(s.field.clone()), order);
    }
}

/// Whether the row select for `opts` has an `ORDER BY` — it sorts, or it
/// pages with `limit`/`offset` — and therefore orders by the table's unique
/// key as its final terms (see [`apply_order_with_unique_key`]).
///
/// An executor looks the unique key up only when this is `true`, so an
/// unsorted, unpaged read pays for no introspection.
#[must_use]
pub fn orders_rows(opts: &ListOptions) -> bool {
    !opts.sort.is_empty() || opts.limit.is_some() || opts.offset > 0
}

/// Apply `sort`, then the columns of `unique_key` that `sort` does not already
/// name, so rows that tie on every sort key still come back in one order that
/// is the same on every query — which is what makes `limit`/`offset` pages
/// disjoint and complete.
///
/// `unique_key` is the table's primary key (all of its columns, in key
/// order). Its columns take the direction of the last sort term, so a
/// newest-first list breaks ties newest-key-first; with no sort they are
/// ascending. Nothing is emitted unless [`orders_rows`] holds — an unsorted,
/// unpaged select stays unordered. An empty `unique_key` (a table with no
/// primary key) appends nothing: such a table has no column set that
/// identifies a row, so its ties stay backend-ordered.
pub fn apply_order_with_unique_key(
    query: &mut SelectStatement,
    opts: &ListOptions,
    unique_key: &[&str],
) {
    if !orders_rows(opts) {
        return;
    }
    apply_order(query, &opts.sort);
    let order = if opts.sort.last().is_some_and(|s| s.desc) {
        Order::Desc
    } else {
        Order::Asc
    };
    for col in unique_key {
        if opts.sort.iter().any(|s| s.field == *col) {
            continue;
        }
        query.order_by(DynCol((*col).to_string()), order.clone());
    }
}

/// Check that `limit`/`offset` can be rendered: a zero limit is
/// [`SqlBuildError::ZeroLimit`] and a positive offset without a limit is
/// [`SqlBuildError::OffsetWithoutLimit`] (SQLite and D1 have no `OFFSET`
/// without `LIMIT`). [`apply_pagination`] applies the same check; an
/// executor calls this first so it refuses such a request before it spends a
/// schema-introspection round-trip on it.
pub fn check_pagination(limit: Option<u32>, offset: i64) -> Result<(), SqlBuildError> {
    match limit {
        Some(0) => Err(SqlBuildError::ZeroLimit),
        None if offset > 0 => Err(SqlBuildError::OffsetWithoutLimit { offset }),
        _ => Ok(()),
    }
}

/// Apply limit and offset to a SelectStatement, after [`check_pagination`].
///
/// `None` emits no `LIMIT`, so every matching row comes back. An offset of 0
/// or less emits no `OFFSET`.
pub fn apply_pagination(
    query: &mut SelectStatement,
    limit: Option<u32>,
    offset: i64,
) -> Result<(), SqlBuildError> {
    check_pagination(limit, offset)?;
    if let Some(n) = limit {
        query.limit(u64::from(n));
    }
    if offset > 0 {
        query.offset(offset as u64);
    }
    Ok(())
}

/// Build SELECT * FROM {table} with filters, sort, limit, offset.
///
/// `unique_key` is the table's primary key, appended to the `ORDER BY` so
/// ties resolve the same way on every query (see
/// [`apply_order_with_unique_key`]); pass `&[]` for a table that has none.
/// Fails when `opts.limit`/`opts.offset` cannot be rendered (see
/// [`apply_pagination`]).
pub fn build_select(
    table: &str,
    opts: &ListOptions,
    unique_key: &[&str],
    backend: Backend,
) -> Result<crate::Statement, SqlBuildError> {
    build_select_with_condition(table, opts, None, unique_key, backend)
}

/// Build SELECT * FROM {table} with filters, sort, limit, offset, plus an
/// optional extra sea-query `Cond` AND-ed with the filters clause.
///
/// Use this when you need a complex WHERE — most commonly an OR group —
/// alongside the flat AND-of-filters list, without giving up `SELECT *`.
/// See [`build_select_columns`] for the projection variant and an OR-group
/// example, and [`build_select`] for `unique_key`.
pub fn build_select_with_condition(
    table: &str,
    opts: &ListOptions,
    extra_condition: Option<Cond>,
    unique_key: &[&str],
    backend: Backend,
) -> Result<crate::Statement, SqlBuildError> {
    select_with_projection(table, None, opts, extra_condition, unique_key, backend)
}

/// Shared body of [`build_select_with_condition`] (`None` projection →
/// `SELECT *`) and [`build_select_columns`] (explicit column list).
fn select_with_projection(
    table: &str,
    columns: Option<&[&str]>,
    opts: &ListOptions,
    extra_condition: Option<Cond>,
    unique_key: &[&str],
    backend: Backend,
) -> Result<crate::Statement, SqlBuildError> {
    let mut query = Query::select();
    match columns {
        Some(cols) => {
            for col in cols {
                query.column(DynCol((*col).into()));
            }
        }
        None => {
            query.column(Asterisk);
        }
    }
    query.from(DynCol(table.into()));

    if let Some(cond) = build_condition(&opts.filters, backend) {
        query.cond_where(cond);
    }
    if let Some(extra) = extra_condition {
        query.cond_where(extra);
    }
    apply_order_with_unique_key(&mut query, opts, unique_key);
    apply_pagination(&mut query, opts.limit, opts.offset)?;

    let (sql, values) = crate::render_select(query, backend);
    Ok(crate::Statement::new(sql, values, table))
}

/// Build SELECT {columns} FROM {table} with filters, sort, limit, offset.
///
/// `extra_condition` is a sea-query `Cond` that is AND-ed with the
/// `opts.filters` clause. `unique_key` is as for [`build_select`]. Use
/// `extra_condition` for conditions that don't fit the flat AND-of-filters
/// model — for example, an OR group:
///
/// ```ignore
/// use sea_query::{Cond, Expr};
/// use wafer_sql_utils::{ident::DynCol, query, Backend};
/// use wafer_block::db::ListOptions;
///
/// let or_group = Cond::any()
///     .add(Expr::col(DynCol("email".into())).like("%alice%".to_string()))
///     .add(Expr::col(DynCol("id".into())).like("%alice%".to_string()));
///
/// let stmt = query::build_select_columns(
///     "users",
///     &["id", "email"],
///     &ListOptions::default(),
///     Some(or_group),
///     &["id"],
///     Backend::Sqlite,
/// )?;
/// ```
pub fn build_select_columns(
    table: &str,
    columns: &[&str],
    opts: &ListOptions,
    extra_condition: Option<Cond>,
    unique_key: &[&str],
    backend: Backend,
) -> Result<crate::Statement, SqlBuildError> {
    select_with_projection(
        table,
        Some(columns),
        opts,
        extra_condition,
        unique_key,
        backend,
    )
}

/// The `INSERT INTO {table} (cols) VALUES (vals)` both insert builders render.
fn insert_query(table: &str, data: &[(String, serde_json::Value)]) -> InsertStatement {
    let mut query = Query::insert();
    query.into_table(DynCol(table.into()));

    let cols: Vec<DynCol> = data.iter().map(|(k, _)| DynCol(k.clone())).collect();
    let vals: Vec<Expr> = data
        .iter()
        .map(|(_, v)| json_to_sea_value(v).into())
        .collect();

    query.columns(cols);
    query.values_panic(vals);
    query
}

/// Build INSERT INTO {table} (cols) VALUES (vals).
pub fn build_insert(
    table: &str,
    data: &[(String, serde_json::Value)],
    backend: Backend,
) -> crate::Statement {
    let (sql, values) = crate::render_insert(insert_query(table, data), backend);
    crate::Statement::new(sql, values, table)
}

/// Build INSERT INTO {table} (cols) VALUES (vals) RETURNING *.
///
/// The row comes back as the database stored it, including a key the table
/// generated itself (a SQLite rowid alias, a Postgres identity or `SERIAL`
/// column).
pub fn build_insert_returning(
    table: &str,
    data: &[(String, serde_json::Value)],
    backend: Backend,
) -> crate::Statement {
    let mut query = insert_query(table, data);
    query.returning_all();
    let (sql, values) = crate::render_insert(query, backend);
    crate::Statement::new(sql, values, table)
}

/// Build SELECT * FROM {table} WHERE id = {id}.
///
/// Caller-facing replacement for the `format!("SELECT * FROM {table}
/// WHERE id = ?1")` pattern. The placeholder syntax (`?1` for SQLite,
/// `$1` for Postgres) is selected from `backend`.
pub fn build_select_by_id(table: &str, id: &str, backend: Backend) -> crate::Statement {
    let mut query = Query::select();
    query
        .column(Asterisk)
        .from(DynCol(table.into()))
        .and_where(Expr::col(DynCol("id".into())).eq(id));
    let (sql, values) = crate::render_select(query, backend);
    crate::Statement::new(sql, values, table)
}

/// The `UPDATE {table} SET ... WHERE id = {id}` both by-id update builders
/// render.
fn update_by_id_query(
    table: &str,
    id: &str,
    data: &[(String, serde_json::Value)],
) -> UpdateStatement {
    let mut query = Query::update();
    query.table(DynCol(table.into()));

    for (col, val) in data {
        query.value(DynCol(col.clone()), json_to_sea_value(val));
    }
    query.and_where(Expr::col(DynCol("id".into())).eq(id));
    query
}

/// Build UPDATE {table} SET ... WHERE id = {id}.
pub fn build_update_by_id(
    table: &str,
    id: &str,
    data: &[(String, serde_json::Value)],
    backend: Backend,
) -> crate::Statement {
    let (sql, values) = crate::render_update(update_by_id_query(table, id, data), backend);
    crate::Statement::new(sql, values, table)
}

/// Build UPDATE {table} SET ... WHERE id = {id} RETURNING *.
///
/// Returns the updated row, or no row when `id` matched nothing.
pub fn build_update_by_id_returning(
    table: &str,
    id: &str,
    data: &[(String, serde_json::Value)],
    backend: Backend,
) -> crate::Statement {
    let mut query = update_by_id_query(table, id, data);
    query.returning_all();
    let (sql, values) = crate::render_update(query, backend);
    crate::Statement::new(sql, values, table)
}

/// Build UPDATE {table} SET ... WHERE {filters}.
pub fn build_update_where(
    table: &str,
    data: &[(String, serde_json::Value)],
    filters: &[Filter],
    backend: Backend,
) -> crate::Statement {
    let mut query = Query::update();
    query.table(DynCol(table.into()));

    for (col, val) in data {
        query.value(DynCol(col.clone()), json_to_sea_value(val));
    }
    if let Some(cond) = build_condition(filters, backend) {
        query.cond_where(cond);
    }

    let (sql, values) = crate::render_update(query, backend);
    crate::Statement::new(sql, values, table)
}

/// Build UPDATE {table} SET {col} = {col} + {delta} WHERE {filters}.
///
/// Generates a single-statement atomic increment of a numeric column, so
/// concurrent writers don't race on a read-modify-write of `col`. `delta`
/// is signed — pass a negative value to decrement. `delta = 0` is allowed
/// and produces a no-op UPDATE (callers should normally filter that out,
/// but we don't enforce it here so this stays a pure SQL builder).
///
/// Used by share-link / view-counter / quota-style counters where the new
/// value must be derived from the row's current value rather than supplied
/// by the caller. See `build_update_where` when the new value is a literal.
pub fn build_increment_field_where(
    table: &str,
    col: &str,
    delta: i64,
    filters: &[Filter],
    backend: Backend,
) -> crate::Statement {
    let mut query = Query::update();
    query.table(DynCol(table.into()));

    let col_dyn = DynCol(col.into());
    let increment_expr: Expr = Expr::col(col_dyn.clone()).add(delta);
    query.value(col_dyn, increment_expr);

    if let Some(cond) = build_condition(filters, backend) {
        query.cond_where(cond);
    }

    let (sql, values) = crate::render_update(query, backend);
    crate::Statement::new(sql, values, table)
}

/// Build DELETE FROM {table} WHERE id = {id}.
pub fn build_delete_by_id(table: &str, id: &str, backend: Backend) -> crate::Statement {
    let mut query = Query::delete();
    query
        .from_table(DynCol(table.into()))
        .and_where(Expr::col(DynCol("id".into())).eq(id));

    let (sql, values) = crate::render_delete(query, backend);
    crate::Statement::new(sql, values, table)
}

/// Build DELETE FROM {table} WHERE {filters}.
pub fn build_delete_where(table: &str, filters: &[Filter], backend: Backend) -> crate::Statement {
    let mut query = Query::delete();
    query.from_table(DynCol(table.into()));

    if let Some(cond) = build_condition(filters, backend) {
        query.cond_where(cond);
    }

    let (sql, values) = crate::render_delete(query, backend);
    crate::Statement::new(sql, values, table)
}

/// Build DELETE FROM {table} WHERE {filters} RETURNING *.
///
/// Sqlite 3.35+ and PostgreSQL both support this form. The caller is
/// responsible for ensuring the backend version requirement is met.
pub fn build_delete_where_returning(
    table: &str,
    filters: &[Filter],
    backend: Backend,
) -> crate::Statement {
    let mut query = Query::delete();
    query.from_table(DynCol(table.into()));

    if let Some(cond) = build_condition(filters, backend) {
        query.cond_where(cond);
    }

    query.returning_all();

    let (sql, values) = crate::render_delete(query, backend);
    crate::Statement::new(sql, values, table)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::sea_value_to_json;

    fn eq_filter(field: &str, value: serde_json::Value) -> Filter {
        Filter {
            field: field.into(),
            operator: FilterOp::Equal,
            value,
        }
    }

    #[test]
    fn test_build_select_sqlite() {
        let opts = ListOptions {
            filters: vec![eq_filter("name", serde_json::json!("alice"))],
            sort: vec![SortField {
                field: "created_at".into(),
                desc: true,
            }],
            limit: Some(10),
            offset: 0,
            skip_count: false,
            filter_tree: None,
            columns: None,
        };
        let stmt = build_select("users", &opts, &["id"], Backend::Sqlite).expect("renders");
        let sql = stmt.sql;
        let values = stmt.values;
        assert!(sql.contains("SELECT"));
        assert!(sql.contains("FROM"));
        assert!(sql.contains("WHERE"));
        assert!(sql.contains("ORDER BY"));
        assert!(sql.contains("LIMIT"));
        assert!(!values.is_empty()); // filter value + possibly limit
        assert_eq!(stmt.collection, "users");
    }

    #[test]
    fn test_build_select_postgres() {
        let opts = ListOptions {
            filters: vec![eq_filter("name", serde_json::json!("alice"))],
            sort: vec![],
            limit: None,
            offset: 0,
            skip_count: false,
            filter_tree: None,
            columns: None,
        };
        let stmt = build_select("users", &opts, &["id"], Backend::Postgres).expect("renders");
        let sql = stmt.sql;
        let values = stmt.values;
        assert!(sql.contains("$1"));
        assert_eq!(values.len(), 1);
        assert_eq!(stmt.collection, "users");
    }

    #[test]
    fn test_build_insert_sqlite() {
        let data = vec![
            ("id".to_string(), serde_json::json!("abc")),
            ("name".to_string(), serde_json::json!("alice")),
        ];
        let stmt = build_insert("users", &data, Backend::Sqlite);
        let sql = stmt.sql;
        let values = stmt.values;
        assert!(sql.contains("INSERT INTO"));
        assert_eq!(values.len(), 2);
        assert_eq!(stmt.collection, "users");
    }

    #[test]
    fn test_build_update_by_id() {
        let data = vec![("name".to_string(), serde_json::json!("bob"))];
        let stmt = build_update_by_id("users", "123", &data, Backend::Sqlite);
        let sql = stmt.sql;
        let values = stmt.values;
        assert!(sql.contains("UPDATE"));
        assert!(sql.contains("SET"));
        assert!(sql.contains("WHERE"));
        assert_eq!(values.len(), 2); // name + id
        assert_eq!(stmt.collection, "users");
    }

    #[test]
    fn test_build_delete_by_id() {
        let stmt = build_delete_by_id("users", "123", Backend::Sqlite);
        let sql = stmt.sql;
        let values = stmt.values;
        assert!(sql.contains("DELETE FROM"));
        assert!(sql.contains("WHERE"));
        assert_eq!(values.len(), 1);
        assert_eq!(stmt.collection, "users");
    }

    #[test]
    fn test_build_update_where() {
        let data = vec![("status".to_string(), serde_json::json!("active"))];
        let filters = vec![eq_filter("id", serde_json::json!("123"))];
        let stmt = build_update_where("users", &data, &filters, Backend::Postgres);
        let sql = stmt.sql;
        let values = stmt.values;
        assert!(sql.contains("UPDATE"));
        assert!(sql.contains("$1"));
        assert!(sql.contains("$2"));
        assert_eq!(values.len(), 2);
        assert_eq!(stmt.collection, "users");
    }

    #[test]
    fn insert_returning_renders_returning_on_both_backends() {
        let data = vec![("name".to_string(), serde_json::json!("a"))];
        for backend in [Backend::Sqlite, Backend::Postgres] {
            let stmt = build_insert_returning("items", &data, backend);
            assert!(stmt.sql.starts_with("INSERT INTO"), "{}", stmt.sql);
            assert!(stmt.sql.ends_with("RETURNING *"), "{}", stmt.sql);
            assert_eq!(stmt.values.len(), 1);
            let plain = build_insert("items", &data, backend);
            assert!(!plain.sql.contains("RETURNING"), "{}", plain.sql);
        }
    }

    #[test]
    fn update_by_id_returning_renders_returning_on_both_backends() {
        let data = vec![("name".to_string(), serde_json::json!("a"))];
        for backend in [Backend::Sqlite, Backend::Postgres] {
            let stmt = build_update_by_id_returning("items", "i1", &data, backend);
            assert!(stmt.sql.starts_with("UPDATE"), "{}", stmt.sql);
            assert!(stmt.sql.contains("WHERE"), "{}", stmt.sql);
            assert!(stmt.sql.ends_with("RETURNING *"), "{}", stmt.sql);
            assert_eq!(stmt.values.len(), 2, "the SET value and the id");
            let plain = build_update_by_id("items", "i1", &data, backend);
            assert!(!plain.sql.contains("RETURNING"), "{}", plain.sql);
        }
    }

    #[test]
    fn test_build_delete_where_returning_sqlite() {
        let filters = vec![eq_filter("code_hash", serde_json::json!("abc123"))];
        let stmt = build_delete_where_returning("cli_codes", &filters, Backend::Sqlite);
        let sql = stmt.sql;
        let values = stmt.values;
        assert!(sql.contains("DELETE FROM"));
        assert!(sql.contains("WHERE"));
        assert!(
            sql.contains("RETURNING"),
            "should contain RETURNING clause: {sql}"
        );
        assert_eq!(values.len(), 1);
        assert_eq!(stmt.collection, "cli_codes");
    }

    #[test]
    fn test_build_delete_where_returning_postgres() {
        let filters = vec![eq_filter("code_hash", serde_json::json!("abc123"))];
        let stmt = build_delete_where_returning("cli_codes", &filters, Backend::Postgres);
        let sql = stmt.sql;
        let values = stmt.values;
        assert!(sql.contains("DELETE FROM"));
        assert!(sql.contains("WHERE"));
        assert!(
            sql.contains("RETURNING"),
            "should contain RETURNING clause: {sql}"
        );
        assert!(sql.contains("$1"));
        assert_eq!(values.len(), 1);
        assert_eq!(stmt.collection, "cli_codes");
    }

    #[test]
    fn test_build_delete_where_returning_no_filters() {
        // No filters — should delete all rows and return them
        let stmt = build_delete_where_returning("items", &[], Backend::Sqlite);
        let sql = stmt.sql;
        let values = stmt.values;
        assert!(sql.contains("DELETE FROM"));
        assert!(!sql.contains("WHERE"));
        assert!(sql.contains("RETURNING"));
        assert!(values.is_empty());
        assert_eq!(stmt.collection, "items");
    }

    #[test]
    fn test_build_increment_field_where_sqlite() {
        let filters = vec![eq_filter("id", serde_json::json!("share-abc"))];
        let stmt =
            build_increment_field_where("shares", "access_count", 1, &filters, Backend::Sqlite);
        let sql = stmt.sql;
        let values = stmt.values;
        // SET col = col + ? — the delta is parameter-bound, the column
        // expression is `col + bind` (not `col = bind` — that would clobber).
        assert!(
            sql.contains("UPDATE \"shares\" SET \"access_count\" = \"access_count\" + ?"),
            "expected atomic increment, got: {sql}"
        );
        assert!(sql.contains("WHERE"));
        // Two bindings: delta (1) + filter value.
        assert_eq!(values.len(), 2);
        assert_eq!(stmt.collection, "shares");
    }

    #[test]
    fn test_build_increment_field_where_postgres() {
        let filters = vec![eq_filter("id", serde_json::json!("share-abc"))];
        let stmt =
            build_increment_field_where("shares", "access_count", 1, &filters, Backend::Postgres);
        let sql = stmt.sql;
        let values = stmt.values;
        // Postgres backend renders numbered placeholders.
        assert!(
            sql.contains("UPDATE \"shares\" SET \"access_count\" = \"access_count\" + $1"),
            "expected atomic increment with pg placeholder, got: {sql}"
        );
        assert!(sql.contains("$2"), "expected second pg placeholder: {sql}");
        assert_eq!(values.len(), 2);
        assert_eq!(stmt.collection, "shares");
    }

    #[test]
    fn test_build_increment_field_where_multi_filter() {
        let filters = vec![
            eq_filter("org_id", serde_json::json!("o1")),
            eq_filter("share_token", serde_json::json!("tok")),
        ];
        let stmt =
            build_increment_field_where("shares", "access_count", 1, &filters, Backend::Sqlite);
        let sql = stmt.sql;
        let values = stmt.values;
        assert!(sql.contains("SET \"access_count\" = \"access_count\" + ?"));
        // Two AND-ed filter conditions, both parameterized.
        assert!(sql.contains(" AND "), "expected AND in WHERE: {sql}");
        // delta + two filter values = three bindings.
        assert_eq!(values.len(), 3);
        assert_eq!(stmt.collection, "shares");
    }

    #[test]
    fn test_build_increment_field_where_negative_delta() {
        // Signed delta — decrement is just a negative i64. The delta is
        // bound (not inlined) so the SQL text doesn't distinguish sign;
        // it's the binding value that carries it.
        let filters = vec![eq_filter("id", serde_json::json!("q1"))];
        let stmt = build_increment_field_where(
            "quota_buckets",
            "remaining",
            -5,
            &filters,
            Backend::Sqlite,
        );
        let sql = stmt.sql;
        let values = stmt.values;
        assert!(
            sql.contains("\"remaining\" = \"remaining\" + ?"),
            "expected atomic add expression, got: {sql}"
        );
        // First binding is the delta; verify it's the negative we passed.
        assert_eq!(values[0], sea_query::Value::BigInt(Some(-5)));
        assert_eq!(stmt.collection, "quota_buckets");
    }

    #[test]
    fn test_build_increment_field_where_zero_delta_passthrough() {
        // We accept delta=0 as a no-op UPDATE — callers can filter if they
        // want, but the builder doesn't reject.
        let filters = vec![eq_filter("id", serde_json::json!("x"))];
        let stmt = build_increment_field_where("t", "c", 0, &filters, Backend::Sqlite);
        let sql = stmt.sql;
        let values = stmt.values;
        assert!(sql.contains("SET \"c\" = \"c\" + ?"), "got: {sql}");
        assert_eq!(values[0], sea_query::Value::BigInt(Some(0)));
        assert_eq!(stmt.collection, "t");
    }

    #[test]
    fn in_filter_with_non_array_value_emits_always_false_not_dropped() {
        // Malformed `In` filter (value is a scalar, not an array). The
        // predicate must NOT be dropped — that would widen the result set to
        // every row. Instead we emit an always-false `1=0` so the query
        // returns nothing (narrow, never widen).
        let filters = vec![Filter {
            field: "status".into(),
            operator: FilterOp::In,
            value: serde_json::json!("active"),
        }];
        for backend in [Backend::Sqlite, Backend::Postgres] {
            let stmt = build_delete_where("t", &filters, backend);
            assert_eq!(stmt.sql, r#"DELETE FROM "t" WHERE 1=0"#, "{backend:?}");
            // The malformed filter's value must not leak into bindings either.
            assert!(stmt.values.is_empty(), "{backend:?}: {:?}", stmt.values);
        }
    }

    /// `DELETE FROM "t" WHERE "status" IN …` for `list`.
    fn render_in(list: &[serde_json::Value], backend: Backend) -> crate::Statement {
        let filters = [Filter {
            field: "status".into(),
            operator: FilterOp::In,
            value: serde_json::json!(list),
        }];
        build_delete_where("t", &filters, backend)
    }

    /// `len` elements: a text with quotes, a number, a NULL, then plain texts.
    fn mixed_list(len: usize) -> Vec<serde_json::Value> {
        let head = [
            serde_json::json!("it's \"new\""),
            serde_json::json!(7),
            serde_json::Value::Null,
        ];
        let tail = (0..).map(|i| serde_json::json!(format!("s{i}")));
        head.into_iter().chain(tail).take(len).collect()
    }

    /// `list` bound one value per element.
    fn one_value_each(list: &[serde_json::Value]) -> Vec<sea_query::Value> {
        list.iter().map(json_to_sea_value).collect()
    }

    #[test]
    fn in_filter_binds_a_long_list_as_one_value_on_sqlite() {
        // Up to 25 elements, one value each.
        for len in [1, 3, 25] {
            let list = mixed_list(len);
            let stmt = render_in(&list, Backend::Sqlite);
            let marks = vec!["?"; len].join(", ");
            assert_eq!(
                stmt.sql,
                format!(r#"DELETE FROM "t" WHERE "status" IN ({marks})"#)
            );
            assert_eq!(stmt.values, one_value_each(&list), "{len} elements");
        }

        // Above that, one value whatever the length.
        for len in [26, 200] {
            let list = mixed_list(len);
            let stmt = render_in(&list, Backend::Sqlite);
            assert_eq!(
                stmt.sql,
                r#"DELETE FROM "t" WHERE "status" IN (SELECT +value FROM json_each(?))"#
            );
            let text = serde_json::json!(list).to_string();
            assert!(
                text.starts_with(r#"["it's \"new\"",7,null,"s0","#),
                "{text}"
            );
            assert_eq!(stmt.values, [sea_query::Value::from(text)]);
        }

        // Postgres always binds one value each.
        let list = mixed_list(26);
        let stmt = render_in(&list, Backend::Postgres);
        assert!(stmt.sql.ends_with("$25, $26)"), "{}", stmt.sql);
        assert_eq!(stmt.values, one_value_each(&list));
    }

    /// SQLite 3.45 reads some decimals in a JSON text back as the number next
    /// to them, so a list that holds one never becomes a JSON text.
    #[test]
    fn in_filter_binds_decimals_one_by_one_on_sqlite() {
        for decimal in [
            serde_json::json!(51.386768),
            // Beyond a 64-bit integer: SQLite reads it as a floating-point
            // number too.
            serde_json::json!(u64::MAX),
        ] {
            let mut list = mixed_list(200);
            list.push(decimal);
            let stmt = render_in(&list, Backend::Sqlite);
            assert!(!stmt.sql.contains("json_each"), "{}", stmt.sql);
            assert_eq!(stmt.values, one_value_each(&list));
        }
    }

    #[test]
    fn like_filter_with_non_string_value_emits_always_false_not_empty_like() {
        // Malformed `Like` filter (value is a number, not a string). Old
        // behaviour coerced this to `LIKE ''`, silently matching only empty
        // strings. Fail-safe behaviour is an always-false predicate.
        let filters = vec![Filter {
            field: "name".into(),
            operator: FilterOp::Like,
            value: serde_json::json!(42),
        }];
        let cond = build_condition(&filters, Backend::Sqlite)
            .expect("non-empty filters yield a condition");
        let stmt = build_delete_where_with(cond);
        assert!(
            stmt.contains("1 = 0") || stmt.contains("1=0"),
            "expected always-false predicate, got: {stmt}"
        );
        assert!(
            !stmt.to_uppercase().contains("LIKE"),
            "non-string Like must not render a LIKE clause: {stmt}"
        );
    }

    #[test]
    fn like_filter_with_string_value_still_renders_like() {
        // The happy path must be untouched by the fail-safe coercion.
        let filters = vec![Filter {
            field: "name".into(),
            operator: FilterOp::Like,
            value: serde_json::json!("%alice%"),
        }];
        let cond = build_condition(&filters, Backend::Sqlite)
            .expect("non-empty filters yield a condition");
        let stmt = build_delete_where_with(cond);
        assert!(
            stmt.to_uppercase().contains("LIKE"),
            "string Like should render a LIKE clause: {stmt}"
        );
    }

    #[test]
    fn like_filter_renders_explicit_escape_clause() {
        // SQLite/D1 LIKE has no default escape character, so a caller's
        // backslash-escaped wildcards (`\%`, `\_`, `\\`) are inert unless the
        // rendered SQL carries an explicit ESCAPE clause. Assert on the
        // literal clause text, not just presence of "LIKE".
        let filters = vec![Filter {
            field: "name".into(),
            operator: FilterOp::Like,
            value: serde_json::json!("a\\_b"),
        }];
        let cond = build_condition(&filters, Backend::Sqlite)
            .expect("non-empty filters yield a condition");
        let stmt = build_delete_where_with(cond);
        assert!(
            stmt.contains("ESCAPE '\\'"),
            "LIKE must emit ESCAPE '\\' so backslash-escaping works on SQLite/D1: {stmt}"
        );
    }

    #[test]
    fn like_filter_renders_escape_clause_on_postgres_too() {
        // One escaping contract on both backends — not just SQLite. Postgres
        // renders backslash-containing literals as `E'...'` (its standard
        // escape-string syntax), so the clause is `ESCAPE E'\\'` rather than
        // SQLite's `ESCAPE '\'` — both are valid SQL for "escape char is a
        // single backslash" on their respective backend.
        let filters = vec![Filter {
            field: "name".into(),
            operator: FilterOp::Like,
            value: serde_json::json!("a\\_b"),
        }];
        let cond = build_condition(&filters, Backend::Postgres)
            .expect("non-empty filters yield a condition");
        let mut query = Query::delete();
        query.from_table(DynCol("t".into())).cond_where(cond);
        let (sql, _) = crate::render_delete(query, Backend::Postgres);
        assert!(
            sql.contains("ESCAPE E'\\\\'"),
            "Postgres LIKE must also emit an explicit ESCAPE clause: {sql}"
        );
    }

    fn contains_ignore_case(value: serde_json::Value) -> Vec<Filter> {
        vec![Filter {
            field: "email".into(),
            operator: FilterOp::ContainsIgnoreCase,
            value,
        }]
    }

    fn render_contains(
        value: serde_json::Value,
        backend: Backend,
    ) -> (String, Vec<sea_query::Value>) {
        let cond = build_condition(&contains_ignore_case(value), backend)
            .expect("non-empty filters yield a condition");
        let mut query = Query::delete();
        query.from_table(DynCol("t".into())).cond_where(cond);
        crate::render_delete(query, backend)
    }

    #[test]
    fn contains_ignore_case_lowers_both_sides_on_each_backend() {
        // Both sides go through the same SQL `LOWER`, so whatever a backend
        // folds it folds on both sides; the text is bound, never inlined.
        let (sql, values) = render_contains(serde_json::json!("A_b"), Backend::Sqlite);
        assert_eq!(
            sql,
            r#"DELETE FROM "t" WHERE instr(lower("email"), lower(?)) > 0"#
        );
        assert_eq!(values, vec![sea_query::Value::from("A_b".to_string())]);

        let (sql, values) = render_contains(serde_json::json!("A_b"), Backend::Postgres);
        assert!(
            sql.contains(r#"LOWER("email") LIKE LOWER($1) ESCAPE E'\\'"#),
            "Postgres: {sql}"
        );
        assert_eq!(values, vec![sea_query::Value::from(r"%A\_b%".to_string())]);
    }

    #[test]
    fn contains_ignore_case_searches_for_like_metacharacters_as_text() {
        // `%`, `_` and the escape character itself are literal text: SQLite
        // binds them as they are, Postgres escaped inside its pattern.
        let text = r"100%_\x";
        let (_, values) = render_contains(serde_json::json!(text), Backend::Sqlite);
        assert_eq!(values, vec![sea_query::Value::from(text.to_string())]);
        let (_, values) = render_contains(serde_json::json!(text), Backend::Postgres);
        assert_eq!(
            values,
            vec![sea_query::Value::from(r"%100\%\_\\x%".to_string())]
        );
    }

    #[test]
    fn contains_ignore_case_with_non_string_value_matches_nothing() {
        for backend in [Backend::Sqlite, Backend::Postgres] {
            let (sql, values) = render_contains(serde_json::json!(42), backend);
            assert_eq!(sql, r#"DELETE FROM "t" WHERE 1=0"#, "{backend:?}");
            assert!(values.is_empty(), "{backend:?}: {values:?}");
        }
    }

    fn render_starts_with(
        value: serde_json::Value,
        backend: Backend,
    ) -> (String, Vec<sea_query::Value>) {
        let filters = vec![Filter {
            field: "key".into(),
            operator: FilterOp::StartsWith,
            value,
        }];
        let cond = build_condition(&filters, backend).expect("non-empty filters yield a condition");
        let mut query = Query::delete();
        query.from_table(DynCol("t".into())).cond_where(cond);
        crate::render_delete(query, backend)
    }

    #[test]
    fn starts_with_renders_glob_on_sqlite_and_like_on_postgres() {
        // SQLite: GLOB is case-sensitive (LIKE is not), every GLOB
        // metacharacter in the text sits in a one-character class, and `*`
        // ends the pattern. LIKE metacharacters are ordinary for GLOB.
        let (sql, values) = render_starts_with(serde_json::json!(r"a*?[]%_\B"), Backend::Sqlite);
        assert!(sql.contains(r#""key" GLOB ?"#), "SQLite: {sql}");
        assert!(!sql.to_uppercase().contains("LIKE"), "SQLite: {sql}");
        assert_eq!(
            values,
            vec![sea_query::Value::from(r"a[*][?][[]]%_\B*".to_string())]
        );

        // Postgres: LIKE is case-sensitive; LIKE metacharacters are escaped
        // and `%` ends the pattern. GLOB metacharacters are ordinary for LIKE.
        let (sql, values) = render_starts_with(serde_json::json!(r"a*?[]%_\B"), Backend::Postgres);
        assert!(
            sql.contains(r#""key" LIKE $1 ESCAPE E'\\'"#),
            "Postgres: {sql}"
        );
        assert_eq!(
            values,
            vec![sea_query::Value::from(r"a*?[]\%\_\\B%".to_string())]
        );
    }

    /// D1 takes a pattern of 50 bytes, its escapes and its `*` included. A
    /// longer one is written out as the range it stands for.
    #[test]
    fn starts_with_past_50_bytes_of_pattern_renders_a_range_on_sqlite() {
        let a = |n: usize| "a".repeat(n);
        // (a prefix whose pattern has 50 bytes, that pattern, a prefix whose
        // pattern has 51, the first text above all that start with it)
        let edges = [
            (a(49), a(49) + "*", a(50), a(49) + "b"),
            // `é` is one character of two bytes.
            (a(47) + "é", a(47) + "é*", a(48) + "é", a(48) + "ê"),
            // An escaped `*` is three bytes.
            (a(46) + "*", a(46) + "[*]*", a(47) + "*", a(47) + "+"),
            // Digits only: both ends of the range look like numbers.
            (
                "1".repeat(49),
                "1".repeat(49) + "*",
                "1".repeat(50),
                "1".repeat(49) + "2",
            ),
        ];
        for (short, pattern, long, above) in edges {
            assert_eq!(pattern.len(), 50, "{pattern}");
            let (sql, values) = render_starts_with(serde_json::json!(short), Backend::Sqlite);
            assert_eq!(sql, r#"DELETE FROM "t" WHERE "key" GLOB ?"#, "{short}");
            assert_eq!(values, [sea_query::Value::from(pattern)]);

            let (sql, values) = render_starts_with(serde_json::json!(long), Backend::Sqlite);
            assert_eq!(
                sql,
                r#"DELETE FROM "t" WHERE "key" >= ? COLLATE BINARY AND "key" < ? COLLATE BINARY AND substr("key", 1, length(?)) = ? COLLATE BINARY"#
            );
            assert_eq!(
                values,
                [long.clone(), above + "\u{1}", long.clone(), long].map(sea_query::Value::from)
            );
        }

        // No text is above this one, so its range has no upper end.
        let long = "\u{10FFFF}".repeat(13);
        let (sql, values) = render_starts_with(serde_json::json!(long), Backend::Sqlite);
        assert_eq!(
            sql,
            r#"DELETE FROM "t" WHERE "key" >= ? COLLATE BINARY AND substr("key", 1, length(?)) = ? COLLATE BINARY"#
        );
        assert_eq!(
            values,
            [long.clone(), long.clone(), long].map(sea_query::Value::from)
        );
    }

    #[test]
    fn prefix_upper_bound_is_the_first_text_above_every_match() {
        for (prefix, bound) in [
            ("a/b", Some("a/c")),
            ("aZ", Some("a[")),
            // No text holds a surrogate, so U+E000 is next after U+D7FF.
            ("x\u{D7FF}", Some("x\u{E000}")),
            // Nothing is above U+10FFFF, so the character before it is raised.
            ("a\u{10FFFF}", Some("b")),
            ("\u{10FFFF}", None),
            ("", None),
        ] {
            assert_eq!(prefix_upper_bound(prefix).as_deref(), bound, "{prefix:?}");
        }
    }

    /// `stmt`'s parameters, texts and integers, as SQLite binds them.
    fn sqlite_params(stmt: &crate::Statement) -> Vec<rusqlite::types::Value> {
        stmt.values
            .iter()
            .map(|v| match sea_value_to_json(v.clone()) {
                serde_json::Value::String(s) => s.into(),
                serde_json::Value::Number(n) => n.as_i64().expect("an integer").into(),
                other => panic!("only texts and integers expected: {other:?}"),
            })
            .collect()
    }

    /// The text at `index` of each row that `sql` answers.
    fn texts_at(
        index: usize,
        conn: &rusqlite::Connection,
        sql: &str,
        params: Vec<rusqlite::types::Value>,
    ) -> Vec<String> {
        conn.prepare(sql)
            .unwrap()
            .query_map(rusqlite::params_from_iter(params), |row| row.get(index))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// The `id`s of the rows of `t` whose `key` starts with `prefix`, in
    /// order.
    fn ids_with_prefix(conn: &rusqlite::Connection, prefix: &str) -> Vec<String> {
        let opts = ListOptions {
            filters: vec![Filter {
                field: "key".into(),
                operator: FilterOp::StartsWith,
                value: serde_json::json!(prefix),
            }],
            ..sorted(&[("id", false)], None, 0)
        };
        let stmt = build_select("t", &opts, &["id"], Backend::Sqlite).expect("renders");
        texts_at(0, conn, &stmt.sql, sqlite_params(&stmt))
    }

    /// Prefixes run on a real SQLite engine, in both forms: as they are, and
    /// behind a head of 60 bytes. Every character is literal, case is
    /// significant whatever the column's collation, and the index range cuts
    /// off nothing that starts with the prefix.
    #[test]
    fn starts_with_on_sqlite_finds_exactly_the_texts_with_the_prefix() {
        // (column type, prefix, texts that start with it, others)
        let cases: [(&str, &str, &[&str], &[&str]); 7] = [
            ("TEXT", "a*", &["a*", "a*b"], &["ab", "a+b"]),
            ("TEXT", "[ab]", &["[ab]/x"], &["[ab", "a", "b]"]),
            ("TEXT", "a_", &["a_", "a_b"], &["axb", "a`"]),
            (
                "TEXT",
                "a\u{10FFFF}",
                &["a\u{10FFFF}", "a\u{10FFFF}\u{10FFFF}z"],
                &["a\u{10FFFE}z", "b"],
            ),
            ("TEXT", "\u{10FFFF}", &["\u{10FFFF}a"], &["\u{10FFFE}", "z"]),
            (
                "TEXT",
                "x\u{D7FF}",
                &["x\u{D7FF}1"],
                &["x\u{D7FE}1", "x\u{E000}"],
            ),
            ("TEXT COLLATE NOCASE", "aZ", &["aZ1"], &["az1", "AZ1"]),
        ];
        for head in ["", &"photos/19/".repeat(6)] {
            for (column_type, prefix, found, others) in cases {
                let conn = rusqlite::Connection::open_in_memory().unwrap();
                conn.execute_batch(&format!(
                    "CREATE TABLE t (id TEXT, key {column_type}); CREATE INDEX t_key ON t (key);"
                ))
                .unwrap();
                for text in found.iter().chain(others) {
                    conn.execute(
                        "INSERT INTO t (id, key) VALUES (?1, ?2)",
                        [*text, &format!("{head}{text}")],
                    )
                    .unwrap();
                }
                assert_eq!(
                    ids_with_prefix(&conn, &format!("{head}{prefix}")),
                    found,
                    "{prefix:?} on {column_type} behind {head:?}"
                );
            }
        }
    }

    /// The range a long prefix becomes finds what the prefix's pattern finds,
    /// on a column of every type affinity: also where an end of the range
    /// looks like a number.
    #[test]
    fn a_long_prefix_on_sqlite_finds_what_its_pattern_finds() {
        let digits = "1234567890".repeat(6);
        let mut prefixes = vec![
            "photos/2026/".repeat(5),
            digits.clone(),
            "9".repeat(60),
            // `0` follows `/`.
            format!("{digits}/"),
            // Every other character a number is written with.
            format!(" -1.{digits}e+1"),
            format!("+1.{digits}E-1"),
        ];
        // The characters right below each one SQLite skips after a number:
        // `\t`, `\n`, `\x0b`, `\x0c`, `\r` and the space.
        for below in ['\u{8}', '\t', '\n', '\u{b}', '\u{c}', '\u{1f}'] {
            prefixes.push(format!("{digits}{below}"));
        }
        for column_type in ["TEXT", "DATETIME", "INTEGER", "REAL", "BLOB", ""] {
            let conn = rusqlite::Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!("CREATE TABLE t (id TEXT, key {column_type})"))
                .unwrap();
            let insert = |id: String, key: &str| {
                conn.execute("INSERT INTO t (id, key) VALUES (?1, ?2)", [&id, key])
                    .unwrap();
            };
            for (i, prefix) in prefixes.iter().enumerate() {
                insert(format!("{i} alone"), prefix);
                insert(format!("{i} and x"), &format!("{prefix}x"));
                insert(format!("{i} and /"), &format!("{prefix}/"));
                let above = prefix_upper_bound(prefix).expect("a text is above");
                insert(format!("{i} above"), &above);
                insert(format!("{i} above and x"), &format!("{above}x"));
                insert(format!("{i} below"), &prefix[..prefix.len() - 1]);
            }
            for other in ["", "!", "2026-01-01T00:00:00Z", "zzz"] {
                insert(other.to_string(), other);
            }
            for (i, prefix) in prefixes.iter().enumerate() {
                let found = ids_with_prefix(&conn, prefix);
                let of_pattern = texts_at(
                    0,
                    &conn,
                    "SELECT id FROM t WHERE key GLOB ?1 ORDER BY id",
                    vec![format!("{}*", escape_glob(prefix)).into()],
                );
                assert_eq!(found, of_pattern, "{prefix:?} on {column_type:?}");
                for wanted in [format!("{i} and x"), format!("{i} and /")] {
                    assert!(found.contains(&wanted), "{prefix:?} on {column_type:?}");
                }
            }
        }
    }

    #[test]
    fn starts_with_a_nul_or_a_non_string_value_matches_nothing() {
        for backend in [Backend::Sqlite, Backend::Postgres] {
            for value in [serde_json::json!("a\u{0}b"), serde_json::json!(7)] {
                let (sql, values) = render_starts_with(value, backend);
                assert!(sql.contains("1=0") || sql.contains("1 = 0"), "{sql}");
                assert!(values.is_empty(), "{values:?}");
            }
        }
    }

    /// The plan SQLite makes for listing `opts` from the table `t` that
    /// `schema` creates.
    fn sqlite_plan(schema: &str, opts: &ListOptions) -> Vec<String> {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(schema).unwrap();
        let stmt = build_select("t", opts, &[], Backend::Sqlite).expect("renders");
        let explain = format!("EXPLAIN QUERY PLAN {}", stmt.sql);
        texts_at(3, &conn, &explain, sqlite_params(&stmt))
    }

    #[test]
    fn starts_with_on_sqlite_is_served_by_an_index_range() {
        // The point of both forms over `substr(key, 1, n) = ?` alone:
        // SQLite's LIKE/GLOB optimisation turns the bound pattern's literal
        // head into a range on an index with the default BINARY collation
        // (the same plan a literal pattern gets), and the written-out range
        // is one.
        for prefix in [
            "photos/2026",
            &"photos/2026/".repeat(5),
            &"1234567890".repeat(6),
        ] {
            let plan = sqlite_plan(
                "CREATE TABLE t (id TEXT PRIMARY KEY, bucket TEXT, key TEXT);
                 CREATE INDEX t_bucket_key ON t (bucket, key);",
                &ListOptions {
                    filters: vec![
                        Filter {
                            field: "bucket".into(),
                            operator: FilterOp::Equal,
                            value: serde_json::json!("b1"),
                        },
                        Filter {
                            field: "key".into(),
                            operator: FilterOp::StartsWith,
                            value: serde_json::json!(prefix),
                        },
                    ],
                    ..Default::default()
                },
            );
            assert!(
                plan.iter()
                    .any(|step| step
                        .contains("USING INDEX t_bucket_key (bucket=? AND key>? AND key<?)")),
                "the prefix {prefix:?} must be an index range: {plan:?}"
            );
        }
    }

    /// 2,000 rows of 20 statuses, with an index that serves a page of one
    /// status, and the statistics `ANALYZE` makes of them.
    const ANALYZED_STATUSES: &str = "
        CREATE TABLE t (id TEXT PRIMARY KEY, status TEXT, created_at TEXT, note TEXT);
        CREATE INDEX t_status ON t (status, created_at, id);
        WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 1999)
        INSERT INTO t SELECT 'id-' || i, 's' || (i % 20), 'day-' || i, 'n' FROM n;
        ANALYZE;";

    /// The rows of [`ANALYZED_STATUSES`] whose status is one of `list`.
    fn of_status(list: &[&str]) -> ListOptions {
        ListOptions {
            filters: vec![Filter {
                field: "status".into(),
                operator: FilterOp::In,
                value: serde_json::json!(list),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_list_of_one_on_sqlite_takes_its_order_from_the_index() {
        let page = ListOptions {
            sort: sorted(&[("created_at", true), ("id", true)], None, 0).sort,
            limit: Some(50),
            ..of_status(&["s3"])
        };
        assert_eq!(
            sqlite_plan(ANALYZED_STATUSES, &page),
            ["SEARCH t USING INDEX t_status (status=?)"],
            "a page of one status is read in the order of the index, not sorted"
        );
    }

    #[test]
    fn a_short_list_on_sqlite_is_an_index_search_after_analyze() {
        assert_eq!(
            sqlite_plan(ANALYZED_STATUSES, &of_status(&["s3", "s7"])),
            ["SEARCH t USING INDEX t_status (status=?)"],
            "two of 20 statuses are a tenth of the table"
        );
    }

    #[test]
    fn a_long_list_on_sqlite_is_an_index_search() {
        // The list is a subquery, read once; each value it gives is then one
        // search of the index, not a comparison against every row.
        let ids: Vec<String> = (0..200).map(|i| format!("id-{i}")).collect();
        let by_id = ListOptions {
            filters: vec![Filter {
                field: "id".into(),
                operator: FilterOp::In,
                value: serde_json::json!(ids),
            }],
            ..Default::default()
        };
        let plan = sqlite_plan(ANALYZED_STATUSES, &by_id);
        assert!(
            plan.iter()
                .any(|step| step.contains("SEARCH t USING INDEX") && step.contains("(id=?)")),
            "each value must be an index search: {plan:?}"
        );
        assert!(
            plan.iter().any(|step| step.contains("json_each")),
            "200 values are one JSON text: {plan:?}"
        );
    }

    /// Render a standalone `DELETE FROM t WHERE <cond>` so the fail-safe tests
    /// can inspect the rendered predicate text directly.
    fn build_delete_where_with(cond: Cond) -> String {
        let mut query = Query::delete();
        query.from_table(DynCol("t".into())).cond_where(cond);
        let (sql, _) = crate::render_delete(query, Backend::Sqlite);
        sql
    }

    #[test]
    fn build_select_with_condition_appends_or_group() {
        let or_group = Cond::any()
            .add(Expr::col(DynCol("email".into())).like("%alice%".to_string()))
            .add(Expr::col(DynCol("id".into())).like("%alice%".to_string()));

        let stmt = build_select_with_condition(
            "users",
            &ListOptions {
                filters: vec![Filter {
                    field: "deleted_at".into(),
                    operator: FilterOp::IsNull,
                    value: serde_json::Value::Null,
                }],
                sort: vec![SortField {
                    field: "created_at".into(),
                    desc: true,
                }],
                limit: Some(20),
                offset: 0,
                ..Default::default()
            },
            Some(or_group),
            &["id"],
            Backend::Sqlite,
        )
        .expect("renders");
        let sql = stmt.sql;
        let values = stmt.values;

        assert!(sql.starts_with("SELECT * FROM \"users\""), "got: {sql}");
        assert!(sql.contains("IS NULL"));
        assert!(sql.contains(" OR "), "expected OR in clause, got: {sql}");
        assert!(sql.contains("LIKE"));
        assert!(sql.contains("ORDER BY"));
        assert!(sql.contains("LIMIT"));
        // At least the two LIKE bindings (sea-query may also parameterize
        // LIMIT / OFFSET depending on backend — we don't pin that here).
        assert!(values.len() >= 2, "expected ≥2 bindings, got {values:?}");
        assert_eq!(stmt.collection, "users");
    }

    #[test]
    fn build_condition_tree_empty_is_none() {
        assert!(build_condition_tree(&[], Backend::Sqlite).is_none());
    }

    #[test]
    fn build_condition_tree_flat_leaves_are_anded() {
        use wafer_block::db::{Filter, FilterOp, FilterTree};
        let tree = vec![
            FilterTree::Leaf(Filter {
                field: "status".into(),
                operator: FilterOp::Equal,
                value: serde_json::json!("active"),
            }),
            FilterTree::Leaf(Filter {
                field: "age".into(),
                operator: FilterOp::GreaterThan,
                value: serde_json::json!(18),
            }),
        ];
        let cond = build_condition_tree(&tree, Backend::Sqlite).expect("some");
        let mut q = sea_query::Query::select();
        q.column(sea_query::Asterisk)
            .from(crate::ident::DynCol("t".into()))
            .cond_where(cond);
        let (sql, _) = crate::render_select(q, Backend::Sqlite);
        assert!(sql.contains("\"status\""), "{sql}");
        assert!(sql.contains("AND"), "{sql}");
    }

    #[test]
    fn build_condition_tree_any_group_renders_or() {
        use wafer_block::db::{Filter, FilterOp, FilterTree};
        let tree = vec![FilterTree::Any(vec![
            FilterTree::Leaf(Filter {
                field: "email".into(),
                operator: FilterOp::Like,
                value: serde_json::json!("%a%"),
            }),
            FilterTree::Leaf(Filter {
                field: "id".into(),
                operator: FilterOp::Like,
                value: serde_json::json!("%a%"),
            }),
        ])];
        let cond = build_condition_tree(&tree, Backend::Sqlite).expect("some");
        let mut q = sea_query::Query::select();
        q.column(sea_query::Asterisk)
            .from(crate::ident::DynCol("t".into()))
            .cond_where(cond);
        let (sql, _) = crate::render_select(q, Backend::Sqlite);
        assert!(sql.contains(" OR "), "{sql}");
    }

    #[test]
    fn tree_to_simple_expr_leaf_renders_predicate() {
        use wafer_block::db::{Filter, FilterOp, FilterTree};
        let tree = vec![FilterTree::Leaf(Filter {
            field: "status".into(),
            operator: FilterOp::GreaterEqual,
            value: serde_json::json!(400),
        })];
        let expr = tree_to_simple_expr(&tree, Backend::Sqlite);
        let mut q = sea_query::Query::select();
        q.expr(expr).from(DynCol("t".into()));
        let (sql, _) = crate::render_select(q, Backend::Sqlite);
        assert!(sql.contains("\"status\""), "{sql}");
        assert!(sql.contains(">="), "{sql}");
    }

    #[test]
    fn tree_to_simple_expr_any_group_renders_or() {
        use wafer_block::db::{Filter, FilterOp, FilterTree};
        let tree = vec![FilterTree::Any(vec![
            FilterTree::Leaf(Filter {
                field: "a".into(),
                operator: FilterOp::Equal,
                value: serde_json::json!(1),
            }),
            FilterTree::Leaf(Filter {
                field: "b".into(),
                operator: FilterOp::Equal,
                value: serde_json::json!(2),
            }),
        ])];
        let expr = tree_to_simple_expr(&tree, Backend::Sqlite);
        let mut q = sea_query::Query::select();
        q.expr(expr).from(DynCol("t".into()));
        let (sql, _) = crate::render_select(q, Backend::Sqlite);
        assert!(sql.contains(" OR "), "{sql}");
    }

    #[test]
    fn tree_to_simple_expr_empty_folds_to_constant_and_does_not_panic() {
        // Empty forest → always-true constant (empty AND). Callers reject
        // empty upstream; this only guarantees totality.
        let expr = tree_to_simple_expr(&[], Backend::Sqlite);
        let mut q = sea_query::Query::select();
        q.expr(expr).from(DynCol("t".into()));
        let (sql, _) = crate::render_select(q, Backend::Sqlite);
        assert!(sql.starts_with("SELECT"), "{sql}");
    }

    #[test]
    fn build_condition_tree_nested_all_of_any() {
        use wafer_block::db::{Filter, FilterOp, FilterTree};
        let tree = vec![
            FilterTree::Leaf(Filter {
                field: "active".into(),
                operator: FilterOp::Equal,
                value: serde_json::json!(true),
            }),
            FilterTree::Any(vec![
                FilterTree::Leaf(Filter {
                    field: "role".into(),
                    operator: FilterOp::Equal,
                    value: serde_json::json!("admin"),
                }),
                FilterTree::Leaf(Filter {
                    field: "role".into(),
                    operator: FilterOp::Equal,
                    value: serde_json::json!("owner"),
                }),
            ]),
        ];
        let cond = build_condition_tree(&tree, Backend::Sqlite).expect("some");
        let mut q = sea_query::Query::select();
        q.column(sea_query::Asterisk)
            .from(crate::ident::DynCol("t".into()))
            .cond_where(cond);
        let (sql, _) = crate::render_select(q, Backend::Sqlite);
        assert!(sql.contains(" OR "), "{sql}");
        assert!(sql.contains("AND"), "{sql}");
    }

    #[test]
    fn column_compare_leaf_renders_both_sides_as_quoted_columns() {
        use wafer_block::db::{ColumnCompareOp, ColumnFilter, FilterTree};
        let cases = [
            (ColumnCompareOp::Equal, "="),
            (ColumnCompareOp::NotEqual, "<>"),
            (ColumnCompareOp::GreaterThan, ">"),
            (ColumnCompareOp::GreaterEqual, ">="),
            (ColumnCompareOp::LessThan, "<"),
            (ColumnCompareOp::LessEqual, "<="),
        ];
        for backend in [Backend::Sqlite, Backend::Postgres] {
            for (operator, sql_op) in cases {
                let tree = vec![FilterTree::ColumnCompare(ColumnFilter {
                    field: "refunded_total_cents".into(),
                    operator,
                    column: "total_cents".into(),
                })];
                let mut q = sea_query::Query::select();
                q.column(sea_query::Asterisk)
                    .from(crate::ident::DynCol("orders".into()))
                    .cond_where(build_condition_tree(&tree, backend).expect("some"));
                let (sql, values) = crate::render_select(q, backend);
                assert_eq!(
                    sql,
                    format!(
                        "SELECT * FROM \"orders\" WHERE \"refunded_total_cents\" {sql_op} \"total_cents\""
                    ),
                    "{backend:?} {operator:?}"
                );
                assert!(values.is_empty(), "a column operand binds no value");
            }
        }
    }

    fn sorted(sort: &[(&str, bool)], limit: Option<u32>, offset: i64) -> ListOptions {
        ListOptions {
            sort: sort
                .iter()
                .map(|(field, desc)| SortField {
                    field: (*field).into(),
                    desc: *desc,
                })
                .collect(),
            limit,
            offset,
            ..Default::default()
        }
    }

    #[test]
    fn a_sorted_select_ends_with_the_unique_key_in_the_last_sort_direction() {
        let opts = sorted(&[("created_at", true)], None, 0);
        let sqlite = build_select("t", &opts, &["id"], Backend::Sqlite)
            .expect("renders")
            .sql;
        assert_eq!(
            sqlite,
            r#"SELECT * FROM "t" ORDER BY "created_at" DESC, "id" DESC"#
        );
        let postgres = build_select("t", &opts, &["id"], Backend::Postgres)
            .expect("renders")
            .sql;
        assert_eq!(
            postgres,
            r#"SELECT * FROM "t" ORDER BY "created_at" DESC, "id" DESC"#
        );
        let asc = build_select(
            "t",
            &sorted(&[("created_at", false)], None, 0),
            &["id"],
            Backend::Sqlite,
        )
        .expect("renders")
        .sql;
        assert_eq!(
            asc,
            r#"SELECT * FROM "t" ORDER BY "created_at" ASC, "id" ASC"#
        );
    }

    #[test]
    fn a_paged_select_with_no_sort_orders_by_the_unique_key() {
        for (limit, offset) in [(Some(2), 0), (Some(2), 4)] {
            let sql = build_select("t", &sorted(&[], limit, offset), &["id"], Backend::Sqlite)
                .expect("renders")
                .sql;
            assert!(
                sql.starts_with(r#"SELECT * FROM "t" ORDER BY "id" ASC"#),
                "limit {limit:?} offset {offset}: {sql}"
            );
        }
        // Neither sorted nor paged: no ORDER BY at all.
        let sql = build_select("t", &sorted(&[], None, 0), &["id"], Backend::Sqlite)
            .expect("renders")
            .sql;
        assert_eq!(sql, r#"SELECT * FROM "t""#);
    }

    /// SQLite has no `OFFSET` without `LIMIT`: the rendered statement would be
    /// a syntax error there and a whole-table read after the offset on
    /// Postgres. Both backends refuse it instead.
    #[test]
    fn an_offset_without_a_limit_is_refused_on_every_backend() {
        for backend in [Backend::Sqlite, Backend::Postgres] {
            let err = build_select("t", &sorted(&[], None, 1), &["id"], backend)
                .expect_err("offset without limit");
            assert_eq!(
                err,
                SqlBuildError::OffsetWithoutLimit { offset: 1 },
                "{backend:?}"
            );
        }
    }

    /// `Some(0)` is a page size nobody set, not a request for an empty page;
    /// "every row" is `None`.
    #[test]
    fn a_zero_limit_is_refused_and_no_limit_emits_no_limit_clause() {
        for backend in [Backend::Sqlite, Backend::Postgres] {
            let err = build_select("t", &sorted(&[], Some(0), 0), &["id"], backend)
                .expect_err("zero limit");
            assert_eq!(err, SqlBuildError::ZeroLimit, "{backend:?}");
            let sql = build_select("t", &sorted(&[("id", false)], None, 0), &["id"], backend)
                .expect("renders")
                .sql;
            assert!(!sql.contains("LIMIT"), "{backend:?}: {sql}");
        }
    }

    #[test]
    fn the_unique_key_is_not_repeated_and_every_key_column_is_appended() {
        let sql = build_select(
            "t",
            &sorted(&[("id", true)], Some(5), 0),
            &["id"],
            Backend::Sqlite,
        )
        .expect("renders")
        .sql;
        assert!(
            sql.starts_with(r#"SELECT * FROM "t" ORDER BY "id" DESC LIMIT"#),
            "{sql}"
        );
        // A composite key: both columns, key order, minus any the sort names.
        let composite = &["user_id", "role_id"];
        let sql = build_select(
            "t",
            &sorted(&[("created_at", false)], None, 0),
            composite,
            Backend::Postgres,
        )
        .expect("renders")
        .sql;
        assert_eq!(
            sql,
            r#"SELECT * FROM "t" ORDER BY "created_at" ASC, "user_id" ASC, "role_id" ASC"#
        );
        let sql = build_select(
            "t",
            &sorted(&[("role_id", true)], None, 0),
            composite,
            Backend::Postgres,
        )
        .expect("renders")
        .sql;
        assert_eq!(
            sql,
            r#"SELECT * FROM "t" ORDER BY "role_id" DESC, "user_id" DESC"#
        );
        // No primary key: the sort alone.
        let sql = build_select(
            "t",
            &sorted(&[("created_at", true)], None, 0),
            &[],
            Backend::Sqlite,
        )
        .expect("renders")
        .sql;
        assert_eq!(sql, r#"SELECT * FROM "t" ORDER BY "created_at" DESC"#);
        // A projection is ordered the same way.
        let sql = build_select_columns(
            "t",
            &["name"],
            &sorted(&[("name", false)], None, 0),
            None,
            &["id"],
            Backend::Sqlite,
        )
        .expect("renders")
        .sql;
        assert_eq!(
            sql,
            r#"SELECT "name" FROM "t" ORDER BY "name" ASC, "id" ASC"#
        );
    }

    /// A grouped aggregate shares `apply_order` with the row select but must
    /// not gain a key column: `id` is not a `GROUP BY` term, which Postgres
    /// rejects. Passes before and after the unique-key change by design.
    #[test]
    fn a_grouped_aggregate_orders_by_its_sort_alone() {
        let stmt = crate::aggregate::build_grouped_query(
            &crate::aggregate::GroupedQueryConfig {
                table: "t".into(),
                select_columns: vec!["category".into()],
                aggregates: vec![crate::aggregate::AggregateColumn {
                    func: crate::aggregate::AggFunc::Count,
                    field: None,
                    alias: "cnt".into(),
                    cast_as: None,
                    inner_expr: None,
                }],
                filters: vec![],
                group_by: vec!["category".into()],
                date_buckets: vec![],
                order_by: vec![SortField {
                    field: "cnt".into(),
                    desc: true,
                }],
                limit: Some(5),
                having: vec![],
                offset: 0,
            },
            Backend::Postgres,
        )
        .expect("renders");
        assert!(
            stmt.sql.ends_with(r#"ORDER BY "cnt" DESC LIMIT $1"#),
            "{}",
            stmt.sql
        );
    }

    /// Five rows tie on the sort key and were inserted out of key order; pages
    /// of two must be disjoint, complete, and in key order — run on a real
    /// SQLite engine, which returns ties in insertion order when nothing
    /// breaks them.
    #[test]
    fn pages_over_a_tied_sort_key_are_disjoint_and_complete_in_sqlite() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE t (id TEXT PRIMARY KEY, created_at TEXT)", [])
            .unwrap();
        for id in ["c", "a", "e", "b", "d"] {
            conn.execute(
                "INSERT INTO t (id, created_at) VALUES (?1, '2026-01-01')",
                [id],
            )
            .unwrap();
        }
        let mut seen = Vec::new();
        for offset in [0, 2, 4] {
            let stmt = build_select(
                "t",
                &sorted(&[("created_at", true)], Some(2), offset),
                &["id"],
                Backend::Sqlite,
            )
            .expect("renders");
            let params: Vec<i64> = stmt
                .values
                .iter()
                .map(|v| match v {
                    sea_query::Value::BigUnsigned(Some(n)) => i64::try_from(*n).unwrap(),
                    sea_query::Value::BigInt(Some(n)) => *n,
                    other => panic!("unexpected bound value {other:?}"),
                })
                .collect();
            let mut q = conn.prepare(&stmt.sql).unwrap();
            let ids: Vec<String> = q
                .query_map(rusqlite::params_from_iter(params), |r| r.get("id"))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            seen.push(ids);
        }
        assert_eq!(
            seen,
            vec![vec!["e", "d"], vec!["c", "b"], vec!["a"]],
            "newest-first ties break id-descending"
        );
    }
}
