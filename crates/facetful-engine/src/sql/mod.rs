//! The SQL layer: lexer -> parser -> (binder -> planner, arriving next).
//! Design decisions and error-message philosophy: docs/sql-parser.sv.

pub mod ast;
pub mod binder;
pub mod exec;
pub mod keyset;
pub mod lexer;
pub mod parser;
pub mod span;

pub use parser::{parse_expr, parse_query};

/// The statement with each parameter (`:name`, `@name`, `$name`, `?NNN`,
/// `?`) replaced by the SQL literal its name maps to in `values` (bare `?`s
/// are numbered from 1). The literal is SQL text the caller formats —
/// `'it''s'`, `42`, `(-1.5)`, `true`, `null` — so a parameter is exactly the
/// literal written in its place: it types, folds and caches like one. The
/// statement may be one only DuckDB reads (`[1, ?]`): what is no token here
/// is passed over.
#[cfg_attr(feature = "small", optimize(size))]
pub fn bind_params(src: &str, values: &[(&str, &str)]) -> Result<String, Diagnostic> {
    let (toks, all) = param_tokens(src)?;
    let mut out = String::with_capacity(src.len());
    let mut at = 0;
    for t in &toks {
        if let lexer::Tok::Param(name) = &t.tok {
            let value = values.iter().find(|(n, _)| n == name);
            // `a[1:2]` and `a[1:n]` are DuckDB's slices, not `:2` and `:n`
            if !all && src[t.span.start..].starts_with(':') && (value.is_none() || name.bytes().all(|c| c.is_ascii_digit())) {
                continue;
            }
            let Some((_, lit)) = value else {
                return Err(Diagnostic::new(format!("no value for the parameter '{}'", &src[t.span.start..t.span.end]), t.span).users());
            };
            // one literal and nothing else: a value never becomes SQL
            let lit_toks = lexer::lex(lit).map(|v| v.into_iter().map(|t| t.tok).collect::<Vec<_>>());
            use lexer::Tok as T;
            let one_literal = match lit_toks.as_deref() {
                Ok([T::Number(..) | T::Double(_) | T::Str(_) | T::Null | T::True | T::False, T::Eof]) => true,
                Ok([T::LParen, T::Minus, T::Number(..) | T::Double(_), T::RParen, T::Eof]) => true,
                _ => false,
            };
            if !one_literal {
                return Err(Diagnostic::new(format!("the value of '{name}' is not one SQL literal"), t.span));
            }
            out.push_str(&src[at..t.span.start]);
            out.push_str(lit);
            at = t.span.end;
        }
    }
    out.push_str(&src[at..]);
    Ok(out)
}

/// The statement's tokens, and whether that is all of it: a character that
/// starts none here is skipped, and the count of bare `?`s carried over it.
#[cfg_attr(feature = "small", optimize(size))]
fn param_tokens(src: &str) -> Result<(Vec<lexer::SpannedTok>, bool), Diagnostic> {
    let first = match lexer::lex(src) {
        Ok(toks) => return Ok((toks, true)),
        Err(d) if !d.unsupported || src.contains("$$") => return Err(d),
        Err(d) => d,
    };
    let (mut toks, mut from, mut end, mut last) = (Vec::new(), 0, first.span, 0u32);
    loop {
        // up to what could not be read, which is then left out
        let stop = from + end.start.min(src.len() - from);
        let mut some = lexer::lex(&src[from..stop]).unwrap_or_default();
        let mut skip = (from + end.end).max(stop + 1).min(src.len());
        while !src.is_char_boundary(skip) {
            skip += 1;
        }
        let rest = lexer::lex(&src[skip..]);
        let (offset, next) = match rest {
            Ok(more) => {
                push_tokens(&mut toks, core::mem::take(&mut some), from, src, &mut last);
                push_tokens(&mut toks, more, skip, src, &mut last);
                return Ok((toks, false));
            }
            Err(d) if !d.unsupported => return Err(d),
            Err(d) => (skip, d.span),
        };
        push_tokens(&mut toks, some, from, src, &mut last);
        (from, end) = (offset, next);
    }
}

#[cfg_attr(feature = "small", optimize(size))]
fn push_tokens(to: &mut Vec<lexer::SpannedTok>, toks: Vec<lexer::SpannedTok>, by: usize, src: &str, last: &mut u32) {
    for mut t in toks {
        t.span = span::Span::new(t.span.start + by, t.span.end + by);
        if let (lexer::Tok::Param(name), true) = (&mut t.tok, src[t.span.start..].starts_with('?')) {
            if t.span.end == t.span.start + 1 {
                *name = (*last + 1).to_string();
            }
            *last = (*last).max(name.parse().unwrap_or(u32::MAX));
        }
        to.push(t);
    }
}

use crate::format::read::ReadAt;
use crate::Table;

/// Other tables a query may name: in the browser, the worker's registry of
/// loaded tables; in the CLI and tests, a `TableSet`. The query's own table
/// is not looked up here.
pub trait Catalog<S: ReadAt> {
    /// A table by name, with an identity stable for its lifetime (part of
    /// derived-table cache keys, so a table reloaded under the same name
    /// does not serve a stale join).
    fn table(&mut self, name: &str) -> Option<(&mut Table<S>, u64)>;
    /// Whether `name` is the query's own table — a join to it would alias.
    #[cfg_attr(feature = "small", optimize(size))]
    fn is_self(&self, _name: &str) -> bool {
        false
    }
    /// Whether `name`, which is no table here, is an error in a FROM or JOIN:
    /// it was dropped, or the query's own table is in the catalog under a
    /// name and names are strict. Otherwise an unknown name is taken to be
    /// another spelling of the query's own table.
    #[cfg_attr(feature = "small", optimize(size))]
    fn is_none(&self, _name: &str) -> bool {
        false
    }
}

/// No other tables.
pub struct NoCatalog;

impl<S: ReadAt> Catalog<S> for NoCatalog {
    #[cfg_attr(feature = "small", optimize(size))]
    fn table(&mut self, _name: &str) -> Option<(&mut Table<S>, u64)> {
        None
    }
}

/// Named tables held in memory: the CLI's `--table name=path` and the tests.
pub struct TableSet<S: ReadAt> {
    pub tables: Vec<(String, Table<S>)>,
}

impl<S: ReadAt> Catalog<S> for TableSet<S> {
    #[cfg_attr(feature = "small", optimize(size))]
    fn table(&mut self, name: &str) -> Option<(&mut Table<S>, u64)> {
        self.tables
            .iter_mut()
            .enumerate()
            .find(|(_, (n, _))| n == name)
            .map(|(i, (_, t))| (t, i as u64 + 1))
    }
}

/// Parse, bind and execute one SQL query against a table.
#[cfg_attr(feature = "small", optimize(size))]
pub fn run_query<S: ReadAt>(
    table: &mut Table<S>,
    src: &str,
) -> Result<exec::QueryResult, Diagnostic> {
    execute_sql_with(table, src, &mut NoCatalog).map(|(_, r)| r)
}

/// `run_query` with other tables in scope for `JOIN` and `FROM`.
#[cfg_attr(feature = "small", optimize(size))]
pub fn run_query_with<S: ReadAt>(
    table: &mut Table<S>,
    src: &str,
    cat: &mut dyn Catalog<S>,
) -> Result<exec::QueryResult, Diagnostic> {
    execute_sql_with(table, src, cat).map(|(_, r)| r)
}

/// Probe the whole batch before touching any rows. A miss can be retried
/// through run_batch_with after loading General, including its diagnostics.
#[cfg(feature = "facet-base")]
#[cfg_attr(feature = "small", optimize(size))]
pub fn try_facets<S: ReadAt>(
    table: &mut Table<S>,
    srcs: &[&str],
    cat: &mut dyn Catalog<S>,
    single: bool,
) -> Option<Vec<exec::QueryResult>> {
    let schema = table.catalog().schema.clone();
    let mut bound = Vec::with_capacity(srcs.len());
    for src in srcs {
        let q = parse_query(src).ok()?;
        if !q.with.is_empty() || q.from_subquery.is_some() || !q.joins.is_empty() || q.no_from
            || resolve_name(&q.from, &[], cat) != Some(Target::Base)
        {
            return None;
        }
        bound.push(binder::Binder::for_facets(&schema).bind_query(&q).ok()?);
    }
    crate::udf::take_error();
    let done = exec::try_family(table, &bound, single);
    // a sum went past 64 bits: run again the ordinary way, it says so
    if crate::udf::take_error().is_some() {
        table.masks().clear();
        return None;
    }
    done
}

/// Several statements at once (design.sv d59): the ones the fused kernel can
/// run — single-table, at most one dictionary GROUP BY key, count/sum items,
/// any WHERE — share masks and lanes and run as one pass each; the others
/// run one by one as `run_query_with` would. Results come back in order,
/// each with its own diagnostic on failure.
#[cfg_attr(feature = "small", optimize(size))]
pub fn run_batch_with<S: ReadAt>(
    table: &mut Table<S>,
    srcs: &[&str],
    cat: &mut dyn Catalog<S>,
) -> Vec<Result<exec::QueryResult, Diagnostic>> {
    #[cfg_attr(feature = "small", optimize(size))]
    fn has_in(e: &ast::Expr) -> bool {
        match e {
            ast::Expr::InSubquery { .. } => true,
            ast::Expr::Call { args, .. } => args.iter().any(has_in),
            ast::Expr::Unary { expr, .. } => has_in(expr),
            ast::Expr::Binary { lhs, rhs, .. } => has_in(lhs) || has_in(rhs),
            _ => false,
        }
    }
    let mut out: Vec<Option<Result<exec::QueryResult, Diagnostic>>> = (0..srcs.len()).map(|_| None).collect();
    // parse and bind what may fuse: plain single-table statements
    let schema = table.catalog().schema.clone();
    let mut bound: Vec<(usize, binder::BoundQuery, span::Span)> = Vec::new();
    for (i, src) in srcs.iter().enumerate() {
        let q = match parse_query(src) {
            Ok(q) => flatten_from(&q, &mut hidden_in(table, &[], cat)).unwrap_or(q),
            Err(d) => {
                out[i] = Some(Err(d));
                continue;
            }
        };
        let base = q.with.is_empty() && q.from_subquery.is_none() && q.joins.is_empty() && resolve_name(&q.from, &[], cat) == Some(Target::Base);
        // an IN that becomes a value set leaves a plain single-table query,
        // which fuses like any other; one that needs a join runs alone
        let q = if base && q.filter.as_ref().is_some_and(has_in) {
            match expand_in_subqueries(table, &q, src, &mut Vec::new(), cat) {
                Ok(Some(rq)) if rq.joins.is_empty() => rq,
                _ => continue,
            }
        } else {
            q
        };
        let simple = base && !q.no_from && !q.filter.as_ref().is_some_and(has_in);
        if simple {
            // (one that does not bind runs alone, and says what is wrong)
            let q = strip_own_alias(&q).unwrap_or(q);
            if let Ok(b) = binder::Binder::new(&schema).bind_query(&q) {
                bound.push((i, b, q.span));
            }
        }
    }
    let refs: Vec<&binder::BoundQuery> = bound.iter().map(|(_, b, _)| b).collect();
    crate::udf::take_error();
    match exec::execute_batch(table, &refs) {
        Ok(results) => {
            // one of them failed mid-scan: each runs alone, and that one says so
            if crate::udf::take_error().is_some() {
                table.masks().clear();
            } else {
                for ((i, ..), r) in bound.iter().zip(results) {
                    out[*i] = r.map(Ok);
                }
            }
        }
        Err(e) => {
            for (i, _, sp) in &bound {
                out[*i] = Some(Err(Diagnostic::new(format!("execution error: {e}"), *sp)));
            }
        }
    }
    // everything else, in order, the ordinary way
    out.into_iter()
        .enumerate()
        .map(|(i, r)| r.unwrap_or_else(|| run_query_with(table, srcs[i], cat)))
        .collect()
}

/// search()'s suggestions for query `q` over text columns `cols` (see
/// `exec::search_suggest`), with `filter` (a WHERE condition, e.g. the
/// app's facets) limiting the rows they are counted on.
#[cfg(feature = "search")]
#[cfg_attr(feature = "small", optimize(size))]
pub fn search_suggest<S: ReadAt>(
    table: &mut Table<S>,
    cols: &[usize],
    q: &str,
    filter: Option<&str>,
    opts: &exec::SuggestOptions,
) -> Result<exec::Suggestions, Diagnostic> {
    let rows = match filter.map(str::trim).filter(|f| !f.is_empty()) {
        Some(f) => {
            let src = format!("select 1 from t where {f}");
            let q = parse_query(&src)?;
            let schema = table.catalog().schema.clone();
            let b = binder::Binder::new(&schema).bind_query(&q)?;
            crate::udf::take_error();
            let rows = exec::filter_rows(table, &b).map_err(|e| Diagnostic::new(format!("execution error: {e}"), q.span))?;
            if let Some(e) = crate::udf::take_error() {
                table.masks().clear();
                return Err(raised(e, q.span));
            }
            Some(rows)
        }
        None => None,
    };
    exec::search_suggest(table, cols, q, rows.as_deref(), opts)
        .map_err(|e| Diagnostic::new(format!("execution error: {e}"), span::Span::new(0, 0)))
}

/// `run_batch_with` over the table alone.
#[cfg_attr(feature = "small", optimize(size))]
pub fn run_batch<S: ReadAt>(table: &mut Table<S>, srcs: &[&str]) -> Vec<Result<exec::QueryResult, Diagnostic>> {
    run_batch_with(table, srcs, &mut NoCatalog)
}

/// `run_query`, also returning the final query as bound — its column names,
/// types and ORDER BY are what `materialize` records about the result.
#[cfg_attr(feature = "small", optimize(size))]
pub fn execute_sql<S: ReadAt>(
    table: &mut Table<S>,
    src: &str,
) -> Result<(binder::BoundQuery, exec::QueryResult), Diagnostic> {
    execute_sql_with(table, src, &mut NoCatalog)
}

#[cfg_attr(feature = "small", optimize(size))]
pub fn execute_sql_with<S: ReadAt>(
    table: &mut Table<S>,
    src: &str,
    cat: &mut dyn Catalog<S>,
) -> Result<(binder::BoundQuery, exec::QueryResult), Diagnostic> {
    let q = parse_query(src)?;
    exec_query(table, &q, src, &[], cat).map_err(|d| other_reading(d, &q, false))
}

/// Names in scope: each CTE and the cache key of its derived table.
type Scope = [(String, String)];

/// Where a query (or a join side) reads from.
#[derive(Clone, Debug, PartialEq)]
enum Target {
    /// the query's own table
    Base,
    /// a derived table in the base table's cache
    Derived(String),
    /// another loaded table, by name
    Catalog(String),
}

#[cfg(feature = "write")]
/// A target's identity for cache keys.
#[cfg_attr(feature = "small", optimize(size))]
fn target_key<S: ReadAt>(t: &Target, cat: &mut dyn Catalog<S>) -> String {
    match t {
        Target::Base => String::new(),
        Target::Derived(k) => k.clone(),
        Target::Catalog(n) => {
            let id = cat.table(n).map(|(_, id)| id).unwrap_or(0);
            format!("cat:{n}:{id}")
        }
    }
}

/// Resolve `WITH`, `FROM (subquery)` and `JOIN`s by materializing each into
/// the table's derived cache — the optimization fence, and the only mode —
/// then bind and run the query itself against whichever table it ends up
/// reading: a CTE in scope, a catalog table, a joined table, else this one.
#[cfg_attr(feature = "small", optimize(size))]
fn exec_query<S: ReadAt>(
    table: &mut Table<S>,
    q: &ast::Query,
    src: &str,
    scope: &Scope,
    cat: &mut dyn Catalog<S>,
) -> Result<(binder::BoundQuery, exec::QueryResult), Diagnostic> {
    let (target, q) = resolve(table, q, src, scope, cat)?;
    let q = &q;
    let exec_err = |e: crate::format::FormatError| {
        Diagnostic::new(format!("execution error: {e}"), span::Span::new(0, 0))
    };
    let run = |t: &mut Table<S>| -> Result<(binder::BoundQuery, exec::QueryResult), Diagnostic> {
        let schema = t.catalog().schema.clone();
        let bound = binder::Binder::new(&schema).bind_query(q)?;
        crate::udf::take_error();
        let r = exec::execute(t, &bound).map_err(exec_err)?;
        // a user-defined function body failed mid-scan: the query fails, and
        // nothing evaluated with it may stay cached
        if let Some(e) = crate::udf::take_error() {
            t.masks().clear();
            return Err(raised(e, q.span));
        }
        Ok((bound, r))
    };
    match target {
        Target::Base => run(table),
        Target::Derived(key) => {
            run(table.derived_table(&key).expect("a derived table was just materialized or found"))
        }
        Target::Catalog(name) => run(cat.table(&name).expect("resolved a moment ago").0),
    }
}

/// What `q` reads once its `WITH`, `FROM (subquery)`, `IN (select …)` and
/// `JOIN`s are materialized, and the query to bind and run against that.
#[cfg_attr(feature = "small", optimize(size))]
fn resolve<S: ReadAt>(
    table: &mut Table<S>,
    q: &ast::Query,
    src: &str,
    scope: &Scope,
    cat: &mut dyn Catalog<S>,
) -> Result<(Target, ast::Query), Diagnostic> {
    // its one row is the table's first
    if q.no_from && table.catalog().total_rows == 0 {
        return Err(Diagnostic::new("a query with no FROM reads the table's first row, and this one is empty", q.span));
    }
    let flat = flatten_from(q, &mut hidden_in(table, scope, cat));
    let q = flat.as_ref().unwrap_or(q);
    let mut scope: Vec<(String, String)> = scope.to_vec();
    for cte in &q.with {
        let key = derive(table, &cte.query, cte.body_span, src, &scope, cat)?;
        scope.push((cte.name.clone(), key));
    }
    let target = match &q.from_subquery {
        Some(sub) => Target::Derived(derive(table, sub, q.from_span, src, &scope, cat)?),
        None => resolve_name(&q.from, &scope, cat).ok_or_else(|| unknown_table(&q.from, q.from_span))?,
    };
    // `IN (select …)` in WHERE becomes a synthetic LEFT JOIN + IS [NOT] NULL
    let expanded = expand_in_subqueries(table, q, src, &mut scope, cat)?;
    let q = expanded.as_ref().unwrap_or(q);
    if q.joins.is_empty() {
        Ok((target, strip_own_alias(q).unwrap_or_else(|| q.clone())))
    } else {
        resolve_joins(table, q, src, &scope, cat, target)
    }
}

/// A query's result retained for paging (docs/result-handles.sv): a grid
/// asks for blocks of rows and re-sorts without the result ever being built
/// whole.
pub struct Prepared {
    src: String,
    /// `src[..tail]` is the statement up to its ORDER BY; its LIMIT/OFFSET
    tail: usize,
    limit: Option<u64>,
    offset: Option<u64>,
    columns: Vec<String>,
    col_types: Vec<binder::Ty>,
    kind: PreparedKind,
}

enum PreparedKind {
    /// a plain SELECT over the table itself: its rows as ids, gathered and
    /// evaluated a page at a time
    Rows { query: ast::Query, bound: binder::BoundQuery, set: exec::RowSet },
    /// anything else (grouped, joined, from a derived or another table): not
    /// rows of the table, so the computed result, sliced
    Kept(exec::QueryResult),
}

/// Run `src` and retain its result: `page` then gives any block of its rows.
#[cfg_attr(feature = "small", optimize(size))]
pub fn prepare_with<S: ReadAt>(table: &mut Table<S>, src: &str, cat: &mut dyn Catalog<S>) -> Result<Prepared, Diagnostic> {
    let parsed = parse_query(src)?;
    let kind = prepare_kind(table, &parsed, src, None, cat)?;
    let (columns, col_types) = match &kind {
        PreparedKind::Rows { bound, .. } => {
            (bound.select.iter().map(|s| s.name.clone()).collect(), bound.select.iter().map(|s| s.expr.ty()).collect())
        }
        PreparedKind::Kept(r) => (r.columns.clone(), r.col_types.clone()),
    };
    Ok(Prepared { src: src.to_string(), tail: parsed.tail, limit: parsed.limit, offset: parsed.offset, columns, col_types, kind })
}

/// `prepare_with` over the table alone.
#[cfg_attr(feature = "small", optimize(size))]
pub fn prepare<S: ReadAt>(table: &mut Table<S>, src: &str) -> Result<Prepared, Diagnostic> {
    prepare_with(table, src, &mut NoCatalog)
}

/// Retain `parsed`'s result. `seed`: the rows and resolved query of the same
/// statement under another ORDER BY, so its WHERE is not evaluated again.
#[cfg_attr(feature = "small", optimize(size))]
fn prepare_kind<S: ReadAt>(
    table: &mut Table<S>,
    parsed: &ast::Query,
    src: &str,
    seed: Option<(&ast::Query, &exec::RowSet)>,
    cat: &mut dyn Catalog<S>,
) -> Result<PreparedKind, Diagnostic> {
    let exec_err = |e: crate::format::FormatError| Diagnostic::new(format!("execution error: {e}"), span::Span::new(0, 0));
    let resolved = match seed {
        // the statement resolved to the table itself before: only its ORDER BY is new
        Some((q, _)) => {
            let q = ast::Query { order_by: parsed.order_by.clone(), ..q.clone() };
            Some(strip_own_alias(&q).unwrap_or(q))
        }
        None => match resolve(table, parsed, src, &[], cat)? {
            (Target::Base, q) => Some(q),
            _ => None,
        },
    };
    if let Some(query) = resolved {
        let schema = table.catalog().schema.clone();
        let bound = binder::Binder::new(&schema).bind_query(&query)?;
        // (the binder does not look for aggregates in ORDER BY)
        if seed.is_some() && (bound.is_aggregate || bound.order_by.iter().any(|(e, _)| exec::has_aggregate(e))) {
            return Err(Diagnostic::new("a retained result of rows cannot be sorted by an aggregate", parsed.span));
        }
        if !bound.is_aggregate {
            crate::udf::take_error();
            let set = exec::RowSet::build(table, &bound, seed.map(|s| s.1)).map_err(exec_err)?;
            if let Some(e) = crate::udf::take_error() {
                table.masks().clear();
                return Err(raised(e, parsed.span));
            }
            return Ok(PreparedKind::Rows { query, bound, set });
        }
    }
    let (_, r) = exec_query(table, parsed, src, &[], cat).map_err(|d| other_reading(d, parsed, false))?;
    Ok(PreparedKind::Kept(r))
}

impl Prepared {
    /// Rows in the result.
    #[cfg_attr(feature = "small", optimize(size))]
    pub fn rows(&self) -> usize {
        match &self.kind {
            PreparedKind::Rows { bound, set, .. } => set.len(bound),
            PreparedKind::Kept(r) => if r.cols.is_some() { r.out_rows } else { r.rows.len() },
        }
    }

    #[cfg_attr(feature = "small", optimize(size))]
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    #[cfg_attr(feature = "small", optimize(size))]
    pub fn col_types(&self) -> &[binder::Ty] {
        &self.col_types
    }

    /// Whether the result is rows of the table, gathered a page at a time
    /// (false: a computed result kept whole).
    #[cfg_attr(feature = "small", optimize(size))]
    pub fn is_rows(&self) -> bool {
        matches!(self.kind, PreparedKind::Rows { .. })
    }

    /// Whether row ids are held for it (not for an unfiltered, unsorted
    /// SELECT, nor a kept result).
    #[cfg_attr(feature = "small", optimize(size))]
    pub fn has_row_ids(&self) -> bool {
        matches!(&self.kind, PreparedKind::Rows { set, .. } if set.has_ids())
    }

    /// Rows `start..end` (clamped to the result) of the named columns, or of
    /// every column: the rows the statement itself gives there. `table` is
    /// the table it was prepared on.
    #[cfg_attr(feature = "small", optimize(size))]
    pub fn page<S: ReadAt>(
        &self,
        table: &mut Table<S>,
        start: usize,
        end: usize,
        columns: Option<&[&str]>,
    ) -> Result<exec::QueryResult, String> {
        let which: Vec<usize> = match columns {
            None => (0..self.columns.len()).collect(),
            Some(names) => names
                .iter()
                .map(|n| self.columns.iter().position(|c| c == n).ok_or_else(|| format!("page: no result column '{n}'")))
                .collect::<Result<_, _>>()?,
        };
        match &self.kind {
            PreparedKind::Kept(r) => Ok(exec::slice_result(r, &which, start, end)),
            PreparedKind::Rows { bound, set, .. } => {
                crate::udf::take_error();
                let r = set.page(table, bound, &which, start, end).map_err(|e| format!("execution error: {e}"))?;
                match crate::udf::take_error() {
                    Some(e) => Err(e),
                    None => Ok(r),
                }
            }
        }
    }

    /// Re-order the result: what the statement gives with `order_by` (the
    /// text after ORDER BY; empty for none) in place of its own, under the
    /// same LIMIT/OFFSET. Rows of the table are re-sorted by reading the key
    /// columns only, ties in table order; a kept result runs again. On an
    /// error (rendered) the result is as it was.
    #[cfg_attr(feature = "small", optimize(size))]
    pub fn sort<S: ReadAt>(&mut self, table: &mut Table<S>, order_by: &str, cat: &mut dyn Catalog<S>) -> Result<(), String> {
        let mut src = self.src[..self.tail].trim_end().to_string();
        if !order_by.trim().is_empty() {
            src.push_str(" order by ");
            src.push_str(order_by.trim());
        }
        if let Some(l) = self.limit {
            src.push_str(&format!(" limit {l}"));
        }
        if let Some(o) = self.offset {
            src.push_str(&format!(" offset {o}"));
        }
        let kind = parse_query(&src).and_then(|parsed| {
            if parsed.limit != self.limit || parsed.offset != self.offset {
                return Err(Diagnostic::new("sort takes the text after ORDER BY: expressions, each with an optional ASC or DESC", parsed.span));
            }
            let seed = match &self.kind {
                PreparedKind::Rows { query, set, .. } => Some((query, set)),
                PreparedKind::Kept(_) => None,
            };
            prepare_kind(table, &parsed, &src, seed, cat)
        });
        match kind {
            Ok(kind) => {
                self.kind = kind;
                Ok(())
            }
            Err(d) => Err(d.render(&src)),
        }
    }
}

/// A FROM / JOIN name: a CTE in scope first, then another loaded table, else
/// the query's own table (whatever it is called).
/// What a FROM or JOIN name reads; None for a name the catalog says is no
/// table (see `Catalog::is_none`).
#[cfg_attr(feature = "small", optimize(size))]
fn resolve_name<S: ReadAt>(name: &str, scope: &Scope, cat: &mut dyn Catalog<S>) -> Option<Target> {
    if let Some((_, k)) = scope.iter().rev().find(|(n, _)| n == name) {
        return Some(Target::Derived(k.clone()));
    }
    // no FROM at all reads the table's first row
    if name.is_empty() || cat.is_self(name) {
        return Some(Target::Base);
    }
    if cat.table(name).is_some() {
        return Some(Target::Catalog(name.to_string()));
    }
    (!cat.is_none(name)).then_some(Target::Base)
}

#[cfg_attr(feature = "small", optimize(size))]
fn unknown_table(name: &str, span: span::Span) -> Diagnostic {
    Diagnostic::new(format!("unknown table '{name}'"), span)
        .with_hint("FROM and JOIN read CTEs of this query and tables loaded under a name")
        .users()
}

#[cfg(feature = "write")]
#[cfg_attr(feature = "small", optimize(size))]
fn schema_names<S: ReadAt>(
    table: &mut Table<S>,
    t: &Target,
    cat: &mut dyn Catalog<S>,
) -> Vec<String> {
    let names = |t: &Table<S>| t.catalog().schema.columns.iter().map(|c| c.name.clone()).collect();
    match t {
        Target::Base => names(table),
        Target::Derived(k) => table.derived_table(k).map(|t| names(t)).unwrap_or_default(),
        Target::Catalog(n) => cat.table(n).map(|(t, _)| names(t)).unwrap_or_default(),
    }
}

#[cfg(feature = "write")]
/// Apply the joins left to right, each a cached materialization onto the
/// running table, carrying only the right-side columns the query touches;
/// then rewrite the query onto the joined table: qualified names resolve
/// through the aliases, right columns that clashed take `alias_column`.
#[cfg_attr(feature = "small", optimize(size))]
fn resolve_joins<S: ReadAt>(
    table: &mut Table<S>,
    q: &ast::Query,
    src: &str,
    scope: &Scope,
    cat: &mut dyn Catalog<S>,
    from: Target,
) -> Result<(Target, ast::Query), Diagnostic> {
    // alias → (original column, name in the running joined table)
    let mut aliases: Vec<(String, Vec<(String, String)>)> = Vec::new();
    let mut cur_names = schema_names(table, &from, cat);
    let base_alias = q.from_alias.clone().unwrap_or_else(|| q.from.clone());
    aliases.push((base_alias, cur_names.iter().map(|n| (n.clone(), n.clone())).collect()));
    let mut left = from;
    // what `*` stands for: each column as the joined table has it, and its name
    let mut starred: Vec<(String, String)> = cur_names.iter().map(|n| (n.clone(), n.clone())).collect();

    // every column the query itself references (not the ON clauses); a
    // top-level `select *` carries everything — `count(*)` does not
    let mut referenced: Vec<String> = Vec::new();
    let star = q.select.iter().any(|s| matches!(s.expr, ast::Expr::Star(_)));
    // USING has one column for the two; ON keeps both, and one is not carried
    // (`__in…`: an IN or EXISTS, as a join)
    let using = |j: &ast::Join| j.alias.as_deref().is_some_and(|a| a.starts_with("__in")) || j.on.iter().all(|(a, b)| matches!((a, b), (ast::Expr::Column(a, _), ast::Expr::Column(b, _)) if a == b));
    if let (true, Some(j)) = (star, q.joins.iter().find(|j| !using(j))) {
        return Err(Diagnostic::new("'*' over JOIN … ON is not supported", j.span).with_hint("name the columns, or join with USING (key)"));
    }
    for e in q.select.iter().map(|s| &s.expr).chain(q.filter.iter()).chain(q.group_by.iter()).chain(q.having.iter()).chain(q.order_by.iter().map(|o| &o.expr)) {
        collect_names(e, &mut referenced);
    }

    for j in &q.joins {
        let right = match &j.source {
            ast::JoinSource::Subquery(sub, span) => Target::Derived(derive(table, sub, *span, src, scope, cat)?),
            ast::JoinSource::Table(name) => {
                if cat.is_self(name) && !scope.iter().any(|(n, _)| n == name) {
                    return Err(Diagnostic::new(
                        format!("cannot join '{name}' to itself yet"),
                        j.span,
                    ));
                }
                match resolve_name(name, scope, cat) {
                    Some(Target::Base) | None => return Err(unknown_table(name, j.span)),
                    Some(t) => t,
                }
            }
        };
        let right_alias = j.alias.clone().unwrap_or_else(|| match &j.source {
            ast::JoinSource::Table(n) => n.clone(),
            ast::JoinSource::Subquery(..) => "subquery".to_string(),
        });
        let right_names = schema_names(table, &right, cat);
        let synthetic = right_alias.starts_with("__in");

        // key pairs: each side a plain or qualified column; either order
        let mut keys: Vec<(String, String)> = Vec::new();
        for (a, b) in &j.on {
            let (an, asp) = column_name(a)?;
            let (bn, _) = column_name(b)?;
            let left_of = |n: &str| -> Option<String> { lookup(&aliases, &cur_names, n) };
            let right_of = |n: &str| -> Option<String> {
                let (alias, col) = split_qualified(n);
                match alias {
                    Some(al) if al != right_alias => None,
                    _ => right_names.iter().find(|c| *c == col).cloned(),
                }
            };
            let pair = match (left_of(&an), right_of(&bn)) {
                (Some(l), Some(r)) => (l, r),
                _ => match (left_of(&bn), right_of(&an)) {
                    (Some(l), Some(r)) => (l, r),
                    _ => {
                        return Err(Diagnostic::new(
                            format!("join condition '{an} = {bn}' must compare a column of the left side with a column of '{right_alias}'"),
                            asp,
                        ))
                    }
                },
            };
            keys.push(pair);
        }

        // a bare name that both sides have, and are not joined on, is
        // DuckDB's to complain of (an alias may have the name too)
        let one = |n: &String| keys.iter().any(|(l, r)| l == n && r == n) || q.select.iter().any(|s| s.alias.as_ref().is_some_and(|a| a.eq_ignore_ascii_case(n)));
        if let Some(n) = referenced.iter().find(|n| !synthetic && cur_names.contains(n) && right_names.contains(n) && !one(n)) {
            return Err(Diagnostic::new(format!("'{n}' is a column of both sides of the join: qualify it"), j.span));
        }
        // right columns the query touches: `alias.col`, or a bare name the
        // left side doesn't have; `*` carries every non-key right column
        let mut carried: Vec<String> = Vec::new();
        for n in &referenced {
            let (alias, col) = split_qualified(n);
            let take = match alias {
                Some(al) => al == right_alias && right_names.iter().any(|c| c == col),
                None => !cur_names.contains(&col.to_string()) && right_names.iter().any(|c| c == col),
            };
            if take && !carried.iter().any(|c| c == col) {
                carried.push(col.to_string());
            }
        }
        if star && !synthetic {
            for c in &right_names {
                if !keys.iter().any(|(_, r)| r == c) && !carried.contains(c) {
                    carried.push(c.clone());
                }
            }
        }
        crate::sort_small(&mut carried);
        // left columns the query touches, plus this join's left keys; `*` = all
        let left_carried: Option<Vec<String>> = if star {
            None
        } else {
            let mut v: Vec<String> = keys.iter().map(|(l, _)| l.clone()).collect();
            for n in &referenced {
                if let Some(j) = lookup(&aliases, &cur_names, n) {
                    if !v.contains(&j) {
                        v.push(j);
                    }
                }
            }
            crate::sort_small(&mut v);
            Some(v)
        };
        let renames: Vec<(String, String)> = carried
            .iter()
            .filter(|c| cur_names.contains(*c))
            .map(|c| (c.clone(), format!("{right_alias}_{c}")))
            .collect();
        let kind = match j.kind {
            ast::JoinKind::Left => crate::join::JoinKind::Left,
            ast::JoinKind::Inner => crate::join::JoinKind::Inner,
        };
        let spec = crate::join::JoinSpec {
            keys: keys.clone(),
            left_columns: left_carried.clone(),
            columns: Some(carried.clone()),
            renames: renames.clone(),
            kind,
            matched: false,
        };
        let prefix = format!(
            "join\u{1}{}\u{1}{}\u{1}{}\u{1}{}\u{1}",
            target_key(&left, cat),
            target_key(&right, cat),
            match kind {
                crate::join::JoinKind::Left => "Left",
                crate::join::JoinKind::Inner => "Inner",
            },
            keys.iter().map(|(l, r)| format!("{l}={r}")).collect::<Vec<_>>().join(",")
        );
        // right columns are keyed as stored: `col` or `col>alias_col`
        let stored = |c: &String| -> String {
            match renames.iter().find(|(o, _)| o == c) {
                Some((_, r)) => format!("{c}>{r}"),
                None => c.clone(),
            }
        };
        let exact_key = format!(
            "{prefix}{}\u{1}{}",
            left_carried.as_ref().map(|v| v.join(",")).unwrap_or_else(|| "*".into()),
            carried.iter().map(stored).collect::<Vec<_>>().join(",")
        );
        // Superset matching: a cached join of the same sides, kind and keys
        // that carries at least these columns serves this query too. Its
        // column set is the one the joined table has, so the running names
        // and the stored names of clash-renamed right columns follow it.
        let (key, left_carried, renames) = match superset_join(table, &prefix, &left_carried, &carried, &cur_names) {
            Some((k, lc, rn)) => (k, lc, rn),
            None => (exact_key, left_carried, renames),
        };
        if table.derived_get(&key).is_none() {
            let spec = crate::join::JoinSpec { left_columns: left_carried.clone(), renames: renames.clone(), ..spec };
            let image = join_targets(table, &left, &right, &spec, cat)
                .map_err(|e| Diagnostic::new(e, j.span))?;
            table.derived_insert(&key, image).map_err(|e| Diagnostic::new(format!("derived table: {e}"), j.span))?;
        }
        let joined: Vec<(String, String)> = carried
            .iter()
            .map(|c| (c.clone(), renames.iter().find(|(o, _)| o == c).map(|(_, r)| r.clone()).unwrap_or_else(|| c.clone())))
            .collect();
        if star && !synthetic {
            for c in right_names.iter().filter(|c| !keys.iter().any(|(_, r)| r == *c)) {
                let stored = joined.iter().find(|(o, _)| o == c).map_or(c, |(_, s)| s);
                starred.push((stored.clone(), c.clone()));
            }
        }
        // the running table now holds the carried left columns
        if let Some(lc) = &left_carried {
            cur_names.retain(|n| lc.contains(n));
            for (_, cols) in aliases.iter_mut() {
                cols.retain(|(_, j)| lc.contains(j));
            }
        }
        cur_names.extend(joined.iter().map(|(_, n)| n.clone()));
        aliases.push((right_alias, joined));
        left = Target::Derived(key);
    }

    // the query, onto the joined table
    let mut rq = q.clone();
    rq.with.clear();
    rq.joins.clear();
    rq.from_subquery = None;
    rq.from_alias = None;
    if star {
        let mut select = Vec::new();
        for s in core::mem::take(&mut rq.select) {
            let ast::Expr::Star(sp) = s.expr else {
                select.push(s);
                continue;
            };
            let is = |n: &str, c: &str| n.eq_ignore_ascii_case(c);
            if let Some((n, sp)) = s.exclude.iter().find(|(n, _)| !starred.iter().any(|(_, c)| is(n, c))) {
                return Err(Diagnostic::new(format!("unknown column '{n}'"), *sp).users());
            }
            select.extend(starred.iter().filter(|(_, c)| !s.exclude.iter().any(|(n, _)| is(n, c))).map(|(stored, c)| ast::SelectItem {
                expr: ast::Expr::Column(stored.clone(), sp),
                alias: Some(c.clone()),
                exclude: Vec::new(),
            }));
        }
        rq.select = select;
        // (GROUP BY `*`, which is how DISTINCT and GROUP BY ALL say it)
        if rq.group_by.iter().any(|g| matches!(g, ast::Expr::Star(_))) {
            return Err(Diagnostic::new("DISTINCT or GROUP BY ALL of a joined '*' is not supported", q.span));
        }
    }
    let fix = |e: &mut ast::Expr| -> Result<(), Diagnostic> { rewrite_names(e, &aliases, &cur_names) };
    for s in &mut rq.select {
        fix(&mut s.expr)?;
    }
    if let Some(f) = &mut rq.filter {
        fix(f)?;
    }
    for g in rq.group_by.iter_mut().chain(rq.having.iter_mut()) {
        fix(g)?;
    }
    for o in &mut rq.order_by {
        fix(&mut o.expr)?;
    }
    Ok((left, rq))
}

#[cfg(feature = "write")]
/// A cached join under `prefix` whose left and right column sets contain
/// `left_need` (None = all) and `right_need`: its key, its left column set,
/// and the renames of the right columns we need as that table stores them
/// (a clash rename carries the alias of the query that built it).
/// `all_left` only sizes the "all left columns" case when picking the
/// narrowest fit.
#[cfg_attr(feature = "small", optimize(size))]
fn superset_join<S: ReadAt>(
    table: &Table<S>,
    prefix: &str,
    left_need: &Option<Vec<String>>,
    right_need: &[String],
    all_left: &[String],
) -> Option<(String, Option<Vec<String>>, Vec<(String, String)>)> {
    type Hit = (String, Option<Vec<String>>, Vec<(String, String)>, usize);
    let mut best: Option<Hit> = None;
    for k in table.derived_keys() {
        let Some(rest) = k.strip_prefix(prefix) else { continue };
        let Some((lc, rc)) = rest.split_once('\u{1}') else { continue };
        let lc: Option<Vec<String>> = if lc == "*" { None } else { Some(lc.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect()) };
        let rc: Vec<(&str, Option<&str>)> = rc
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| match s.split_once('>') {
                Some((o, r)) => (o, Some(r)),
                None => (s, None),
            })
            .collect();
        let left_ok = match (&lc, left_need) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(have), Some(need)) => need.iter().all(|n| have.contains(n)),
        };
        if !left_ok || !right_need.iter().all(|n| rc.iter().any(|(o, _)| *o == n)) {
            continue;
        }
        // prefer the narrowest fit
        let width = lc.as_ref().map_or(all_left.len(), |v| v.len()) + rc.len();
        if best.as_ref().map_or(true, |(_, _, _, w)| width < *w) {
            let renames = rc
                .iter()
                .filter_map(|(o, r)| r.map(|r| (o.to_string(), r.to_string())))
                .filter(|(o, _)| right_need.iter().any(|n| n == o))
                .collect();
            best = Some((k, lc, renames, width));
        }
    }
    best.map(|(k, lc, rn, _)| (k, lc, rn))
}

#[cfg(feature = "write")]
/// Run the join with both sides borrowed at once: a derived side is taken
/// out of the cache for the duration.
#[cfg_attr(feature = "small", optimize(size))]
fn join_targets<S: ReadAt>(
    table: &mut Table<S>,
    left: &Target,
    right: &Target,
    spec: &crate::join::JoinSpec,
    cat: &mut dyn Catalog<S>,
) -> Result<Vec<u8>, String> {
    let gt = 65_536;
    match (left, right) {
        (Target::Base, Target::Catalog(n)) => {
            let (r, _) = cat.table(n).ok_or_else(|| format!("unknown table '{n}'"))?;
            crate::join::join(table, r, spec, gt)
        }
        (Target::Base, Target::Derived(rk)) => {
            let (mut r, bytes) = table.derived_take(rk).ok_or("derived table vanished")?;
            let out = crate::join::join(table, &mut r, spec, gt);
            table.derived_put(rk, r, bytes);
            out
        }
        (Target::Derived(lk), Target::Catalog(n)) => {
            let (mut l, bytes) = table.derived_take(lk).ok_or("derived table vanished")?;
            let out = match cat.table(n) {
                Some((r, _)) => crate::join::join(&mut l, r, spec, gt),
                None => Err(format!("unknown table '{n}'")),
            };
            table.derived_put(lk, l, bytes);
            out
        }
        (Target::Derived(lk), Target::Derived(rk)) => {
            let (mut l, lb) = table.derived_take(lk).ok_or("derived table vanished")?;
            let out = match table.derived_take(rk) {
                Some((mut r, rb)) => {
                    let out = crate::join::join(&mut l, &mut r, spec, gt);
                    table.derived_put(rk, r, rb);
                    out
                }
                None => Err("derived table vanished".to_string()),
            };
            table.derived_put(lk, l, lb);
            out
        }
        (Target::Derived(lk), Target::Base) => {
            let (mut l, bytes) = table.derived_take(lk).ok_or("derived table vanished")?;
            let out = crate::join::join(&mut l, table, spec, gt);
            table.derived_put(lk, l, bytes);
            out
        }
        (Target::Catalog(_), _) | (Target::Base, Target::Base) => Err(
            "joins start from this query's own table or a CTE; to join from another loaded table, run the query against it"
                .to_string(),
        ),
    }
}

/// `(a, b) IN (select x, y …)` (and `NOT IN`) in WHERE, as a semi-join with
/// exact three-valued semantics and no new executor code: the inner query
/// materializes, its distinct key set materializes over that, a synthetic
/// LEFT JOIN on (a = x, b = y) carries the right key, and the predicate is
/// `key IS NOT NULL` — for NOT IN, `key IS NULL AND a IS NOT NULL AND …`,
/// or constant FALSE when the inner set holds a NULL (SQL's rule).
#[cfg_attr(feature = "small", optimize(size))]
fn expand_in_subqueries<S: ReadAt>(
    table: &mut Table<S>,
    q: &ast::Query,
    src: &str,
    scope: &mut Vec<(String, String)>,
    cat: &mut dyn Catalog<S>,
) -> Result<Option<ast::Query>, Diagnostic> {
    #[cfg_attr(feature = "small", optimize(size))]
    fn has_in(e: &ast::Expr) -> bool {
        match e {
            ast::Expr::InSubquery { .. } => true,
            ast::Expr::Call { args, .. } => args.iter().any(has_in),
            ast::Expr::Unary { expr, .. } => has_in(expr),
            ast::Expr::Binary { lhs, rhs, .. } => has_in(lhs) || has_in(rhs),
            _ => false,
        }
    }
    let Some(filter) = &q.filter else { return Ok(None) };
    if !has_in(filter) {
        return Ok(None);
    }
    #[cfg(not(feature = "write"))]
    {
        let _ = (table, src, scope, cat);
        return Err(not_in_lite(q.span));
    }
    #[cfg(feature = "write")]
    {
    let mut rq = q.clone();
    let mut n = 0usize;
    let mut filter = rq.filter.take().expect("checked above");
    let outer = q.from_alias.clone().unwrap_or_else(|| q.from.clone());
    expand_in_expr(table, &mut filter, src, scope, cat, &mut rq.joins, &mut n, false, &outer)?;
    rq.filter = Some(filter);
    Ok(Some(rq))
    }
}

/// Without the `write` feature (the lite build) a query reads one table:
/// joins, CTEs and subqueries all go through derived tables, which are
/// images written on the fly.
#[cfg(not(feature = "write"))]
#[cfg_attr(feature = "small", optimize(size))]
fn not_in_lite(span: span::Span) -> Diagnostic {
    Diagnostic::new("joins, CTEs and subqueries are not in this build (lite): use the sql or full build".to_string(), span)
}

#[cfg(not(feature = "write"))]
#[cfg_attr(feature = "small", optimize(size))]
fn derive<S: ReadAt>(
    _table: &mut Table<S>,
    _q: &ast::Query,
    body: span::Span,
    _src: &str,
    _scope: &Scope,
    _cat: &mut dyn Catalog<S>,
) -> Result<String, Diagnostic> {
    Err(not_in_lite(body))
}

#[cfg(not(feature = "write"))]
#[cfg_attr(feature = "small", optimize(size))]
fn resolve_joins<S: ReadAt>(
    _table: &mut Table<S>,
    q: &ast::Query,
    _src: &str,
    _scope: &Scope,
    _cat: &mut dyn Catalog<S>,
    _from: Target,
) -> Result<(Target, ast::Query), Diagnostic> {
    Err(not_in_lite(q.span))
}

#[cfg(feature = "write")]
/// Split an EXISTS subquery into its correlation keys and the rest of its
/// WHERE: top-level AND conjuncts of the form `inner.k = outer.k` (either
/// order) become (outer column, inner column) pairs; other conjuncts stay;
/// anything else mentioning the outer table is an error.
#[cfg_attr(feature = "small", optimize(size))]
fn correlate(
    inner: &ast::Query,
    outer: &str,
    span: span::Span,
) -> Result<(Vec<(ast::Expr, ast::Expr)>, Option<ast::Expr>), Diagnostic> {
    use ast::{BinOp, Expr};
    let inner_alias = inner.from_alias.clone().unwrap_or_else(|| inner.from.clone());
    #[cfg_attr(feature = "small", optimize(size))]
    fn conjuncts(e: ast::Expr, out: &mut Vec<ast::Expr>) {
        match e {
            Expr::Binary { op: BinOp::And, lhs, rhs, .. } => {
                conjuncts(*lhs, out);
                conjuncts(*rhs, out);
            }
            other => out.push(other),
        }
    }
    let mut names = Vec::new();
    let is_outer = |e: &Expr| -> bool {
        let mut v = Vec::new();
        collect_names(e, &mut v);
        v.iter().any(|n| split_qualified(n).0 == Some(outer))
    };
    let mut pairs = Vec::new();
    let mut rest = Vec::new();
    let mut all = Vec::new();
    if let Some(f) = &inner.filter {
        conjuncts(f.clone(), &mut all);
    }
    for c in all {
        if let Expr::Binary { op: BinOp::Eq, lhs, rhs, .. } = &c {
            let side = |e: &Expr| -> Option<(bool, Expr)> {
                let Expr::Column(n, sp) = e else { return None };
                let (q, col) = split_qualified(n);
                match q {
                    Some(a) if a == outer => Some((true, Expr::Column(col.to_string(), *sp))),
                    Some(a) if a == inner_alias => Some((false, Expr::Column(col.to_string(), *sp))),
                    Some(_) => None,
                    None => Some((false, e.clone())),
                }
            };
            match (side(lhs), side(rhs)) {
                (Some((true, o)), Some((false, i))) | (Some((false, i)), Some((true, o))) => {
                    pairs.push((o, i));
                    continue;
                }
                _ => {}
            }
        }
        if is_outer(&c) {
            return Err(Diagnostic::new(
                format!("exists: the correlation with '{outer}' must be column equalities (inner.k = {outer}.k)"),
                c.span(),
            ));
        }
        rest.push(c);
    }
    // the residual is a plain single-table query: `inner.col` → `col`
    for c in rest.iter() {
        collect_names(c, &mut names);
    }
    let bare: Vec<(String, String)> = names
        .iter()
        .filter_map(|n| match split_qualified(n) {
            (Some(a), col) if a == inner_alias => Some((col.to_string(), col.to_string())),
            _ => None,
        })
        .collect();
    let plain: Vec<String> = names.iter().filter(|n| split_qualified(n).0.is_none()).cloned().collect();
    let scope = [(inner_alias.clone(), bare)];
    for c in rest.iter_mut() {
        rewrite_names(c, &scope, &plain)?;
    }
    let rest = rest.into_iter().reduce(|a, b| Expr::Binary {
        op: BinOp::And,
        lhs: Box::new(a),
        rhs: Box::new(b),
        span,
    });
    Ok((pairs, rest))
}

#[cfg(feature = "write")]
#[cfg_attr(feature = "small", optimize(size))]
fn expand_in_expr<S: ReadAt>(
    table: &mut Table<S>,
    e: &mut ast::Expr,
    src: &str,
    scope: &mut Vec<(String, String)>,
    cat: &mut dyn Catalog<S>,
    joins: &mut Vec<ast::Join>,
    n: &mut usize,
    negated: bool,
    outer: &str,
) -> Result<(), Diagnostic> {
    use ast::{BinOp, Expr, UnOp};
    // NOT (x IN (select …)) is the negated form; other NOTs recurse
    if let Expr::Unary { op: UnOp::Not, expr, .. } = e {
        if matches!(**expr, Expr::InSubquery { .. }) {
            let mut inner = std::mem::replace(&mut **expr, Expr::Null(span::Span::new(0, 0)));
            expand_in_expr(table, &mut inner, src, scope, cat, joins, n, !negated, outer)?;
            *e = inner;
            return Ok(());
        }
    }
    match e {
        Expr::InSubquery { cols, query, body, span, exists } => {
            let span = *span;
            let exists = *exists;
            *n += 1;
            let alias = format!("__in{}", *n);
            // EXISTS: the keys are the correlation; the inner query becomes
            // `select <inner keys> from … where <the rest>`
            let mut rewritten_inner;
            let query: &ast::Query = if exists {
                let (pairs, rest) = correlate(query, outer, span)?;
                if pairs.is_empty() {
                    // uncorrelated: the subquery is a constant
                    let (_, mut r) = exec_query(table, query, src, scope, cat).map_err(|d| other_reading(d, query, true))?;
                    r.ensure_rows();
                    let any = r.n_rows() > 0;
                    let truth = any != negated;
                    *e = Expr::Binary {
                        op: BinOp::Eq,
                        lhs: Box::new(Expr::Number(1.0, false, span)),
                        rhs: Box::new(Expr::Number(if truth { 1.0 } else { 0.0 }, false, span)),
                        span,
                    };
                    return Ok(());
                }
                // whether there is a row, which LIMIT may change, as may an
                // aggregate, which gives one from none
                let inner = &**query;
                if inner.having.is_some() || inner.limit == Some(0) || inner.offset.is_some_and(|o| o > 0)
                    || (inner.group_by.is_empty() && inner.select.iter().any(|s| calls_aggregate(&s.expr)))
                {
                    return Err(Diagnostic::new("a correlated EXISTS of an aggregate, or with HAVING or OFFSET, is not supported", span));
                }
                rewritten_inner = inner.clone();
                rewritten_inner.limit = None;
                rewritten_inner.offset = None;
                rewritten_inner.group_by.clear();
                rewritten_inner.order_by.clear();
                rewritten_inner.select = pairs.iter().map(|(_, i)| ast::SelectItem { expr: i.clone(), alias: None, exclude: Vec::new() }).collect();
                rewritten_inner.filter = rest;
                *cols = pairs.into_iter().map(|(o, _)| o).collect();
                &rewritten_inner
            } else {
                &**query
            };
            // 1. the inner query, materialized
            let inner_key = derive(table, query, *body, src, scope, cat)?;
            let names = schema_names(table, &Target::Derived(inner_key.clone()), cat);
            if names.len() != cols.len() {
                return Err(Diagnostic::new(
                    format!("IN compares {} column(s) but the subquery selects {}", cols.len(), names.len()),
                    span,
                ));
            }
            // one key: a value set, tested per row and cached as the outer
            // table's own conjunct mask — no joined copy of the table
            if cols.len() == 1 {
                if let Some(set) = key_set_of(table, &inner_key, span)? {
                    let func = if exists { "exists_set" } else { "in_set" };
                    let pred = Expr::call(func, vec![cols[0].clone(), Expr::Set(std::rc::Rc::new(set), span)], span);
                    *e = if negated { Expr::Unary { op: UnOp::Not, expr: Box::new(pred), span } } else { pred };
                    return Ok(());
                }
            }
            for c in cols.iter() {
                if !matches!(c, Expr::Column(..)) {
                    return Err(Diagnostic::new("IN (select …) compares plain columns", c.span()));
                }
            }
            // 2. its distinct key set, materialized over it
            let quoted: Vec<String> = names.iter().map(|c| format!("\"{}\"", c.replace('"', "\"\""))).collect();
            let distinct_sql = format!(
                "select {} from __in_src group by {}",
                quoted.join(", "),
                quoted.join(", ")
            );
            scope.push(("__in_src".to_string(), inner_key.clone()));
            let distinct_q = parse_query(&distinct_sql)?;
            let distinct_key = derive(table, &distinct_q, span::Span::new(0, distinct_sql.len()), &distinct_sql, scope, cat)?;
            // nothing to join against (and no key stats to join with): IN and
            // EXISTS are FALSE, NOT IN and NOT EXISTS TRUE, whatever the row
            if table.derived_table(&distinct_key).map_or(0, |t| t.catalog().total_rows) == 0 {
                scope.pop();
                *e = Expr::Binary {
                    op: BinOp::Eq,
                    lhs: Box::new(Expr::Number(1.0, false, span)),
                    rhs: Box::new(Expr::Number(if negated { 1.0 } else { 0.0 }, false, span)),
                    span,
                };
                return Ok(());
            }
            // 3. does the key set hold a NULL? (decides NOT IN)
            let null_sql = format!(
                "select count(*) from __in_src where {}",
                quoted.iter().map(|c| format!("{c} is null")).collect::<Vec<_>>().join(" or ")
            );
            let null_q = parse_query(&null_sql)?;
            let (_, mut r) = exec_query(table, &null_q, &null_sql, scope, cat)?;
            r.ensure_rows();
            let inner_has_null = matches!(r.rows.first().and_then(|row| row.first()), Some(exec::Val::Int(c)) if *c > 0);
            scope.pop();
            // 4. the synthetic join and the predicate
            let derived_name = format!("{alias}_d");
            scope.push((derived_name.clone(), distinct_key));
            let on: Vec<(Expr, Expr)> = cols
                .iter()
                .zip(&names)
                .map(|(c, rn)| (c.clone(), Expr::Column(format!("{alias}.{rn}"), span)))
                .collect();
            joins.push(ast::Join {
                kind: ast::JoinKind::Left,
                source: ast::JoinSource::Table(derived_name),
                alias: Some(alias.clone()),
                on,
                span,
            });
            let key_ref = Expr::Column(format!("{alias}.{}", names[0]), span);
            let is_null = |x: Expr| Expr::call("isnull", vec![x], span);
            let not = |x: Expr| Expr::Unary { op: UnOp::Not, expr: Box::new(x), span };
            let and = |a: Expr, b: Expr| Expr::Binary { op: BinOp::And, lhs: Box::new(a), rhs: Box::new(b), span };
            *e = if !negated {
                // matched → TRUE; unmatched or a NULL outer key → not TRUE
                not(is_null(key_ref))
            } else if exists {
                // NOT EXISTS has no NULL trap: no match is simply TRUE
                is_null(key_ref)
            } else if inner_has_null {
                // NOT IN against a set with NULL is never TRUE
                Expr::Binary { op: BinOp::Eq, lhs: Box::new(Expr::Number(1.0, false, span)), rhs: Box::new(Expr::Number(0.0, false, span)), span }
            } else {
                // unmatched, and every outer key non-NULL
                let mut pred = is_null(key_ref);
                for c in cols.iter() {
                    pred = and(pred, not(is_null(c.clone())));
                }
                pred
            };
            Ok(())
        }
        Expr::Call { args, .. } => {
            for a in args.iter_mut() {
                expand_in_expr(table, a, src, scope, cat, joins, n, negated, outer)?;
            }
            Ok(())
        }
        Expr::Unary { expr, .. } => expand_in_expr(table, expr, src, scope, cat, joins, n, negated, outer),
        Expr::Binary { lhs, rhs, .. } => {
            expand_in_expr(table, lhs, src, scope, cat, joins, n, negated, outer)?;
            expand_in_expr(table, rhs, src, scope, cat, joins, n, negated, outer)
        }
        _ => Ok(()),
    }
}

#[cfg(feature = "write")]
/// The members of a derived table's only column, as a value set; None for a
/// column kind a set does not hold (bool), which keeps the join path.
#[cfg_attr(feature = "small", optimize(size))]
fn key_set_of<S: ReadAt>(table: &mut Table<S>, key: &str, span: span::Span) -> Result<Option<keyset::KeySet>, Diagnostic> {
    use crate::format::ColumnType;
    let err = |e: crate::format::FormatError| Diagnostic::new(format!("execution error: {e}"), span);
    let mut too_big = false;
    let t = table.derived_table(key).expect("a derived table was just materialized or found");
    let def = t.catalog().schema.columns[0].clone();
    let ty = match def.ty {
        ColumnType::Utf8 => binder::Ty::Text,
        ColumnType::Float64 => binder::Ty::Float,
        ColumnType::Date => binder::Ty::Date,
        ColumnType::Timestamp => binder::Ty::Timestamp,
        ColumnType::Int8 | ColumnType::Int16 | ColumnType::Int32 | ColumnType::Int64 => binder::Ty::Int,
        ColumnType::Bool => return Ok(None),
    };
    let (mut nums, mut texts, mut has_null) = (Vec::new(), Vec::new(), false);
    let dict = if def.is_dict() { Some(t.dictionary(0).map_err(err)?) } else { None };
    let mut used = vec![false; dict.as_ref().map_or(0, |d| d.len())];
    for g in 0..t.group_count() {
        let rows = t.group_rows(g);
        let valid = t.validity(g, 0).map_err(err)?;
        let ok = |i: usize| valid.as_ref().map_or(true, |v| v[i / 8] >> (i % 8) & 1 != 0);
        has_null |= valid.is_some();
        if dict.is_some() {
            for (i, c) in t.codes(g, 0, rows).map_err(err)?.into_iter().enumerate() {
                match used.get_mut(c as usize) {
                    Some(u) if ok(i) => *u = true,
                    _ => has_null = true,
                }
            }
        } else if def.ty == ColumnType::Utf8 {
            let (offs, bytes) = t.texts_raw(g, 0, rows).map_err(err)?;
            for i in (0..rows).filter(|&i| ok(i)) {
                texts.push(bytes[offs[i] as usize..offs[i + 1] as usize].to_vec());
            }
        } else if def.ty == ColumnType::Float64 {
            nums.extend(t.f64s(g, 0, rows).map_err(err)?.into_iter().enumerate().filter(|&(i, _)| ok(i)).map(|(_, x)| x));
        } else {
            nums.extend(t.i64s(g, 0, rows).map_err(err)?.into_iter().enumerate().filter(|&(i, _)| ok(i)).map(|(_, x)| {
                too_big |= x.unsigned_abs() >= 1 << 53;
                x as f64
            }));
        }
    }
    // (a set holds numbers as doubles)
    if too_big {
        return Err(Diagnostic::new("IN (select …) of whole numbers past 2^53 is not supported", span));
    }
    if let Some(d) = dict {
        texts.extend(d.into_iter().zip(used).filter(|(_, u)| *u).map(|(s, _)| s.into_bytes()));
    }
    Ok(Some(keyset::KeySet::new(ty, nums, texts, has_null)))
}

/// A single-table query may qualify names with its own FROM alias (or
/// name); with no join to resolve them, drop the qualifier. None when no
/// name needed it.
#[cfg_attr(feature = "small", optimize(size))]
fn strip_own_alias(q: &ast::Query) -> Option<ast::Query> {
    let own = q.from_alias.clone().unwrap_or_else(|| q.from.clone());
    #[cfg_attr(feature = "small", optimize(size))]
    fn qualified(e: &ast::Expr, own: &str) -> bool {
        let mut names = Vec::new();
        collect_names(e, &mut names);
        names.iter().any(|n| split_qualified(n).0 == Some(own))
    }
    let exprs = || q.select.iter().map(|s| &s.expr).chain(q.filter.iter()).chain(q.group_by.iter()).chain(q.having.iter()).chain(q.order_by.iter().map(|o| &o.expr));
    if !exprs().any(|e| qualified(e, &own)) {
        return None;
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn strip(e: &mut ast::Expr, own: &str) {
        match e {
            ast::Expr::Column(n, _) => {
                if let (Some(a), col) = split_qualified(n) {
                    if a == own {
                        *n = col.to_string();
                    }
                }
            }
            ast::Expr::Call { args, .. } | ast::Expr::Row(args, _) => args.iter_mut().for_each(|a| strip(a, own)),
            ast::Expr::Unary { expr, .. } => strip(expr, own),
            ast::Expr::Binary { lhs, rhs, .. } => {
                strip(lhs, own);
                strip(rhs, own);
            }
            _ => {}
        }
    }
    // `a.x` where HAVING and ORDER BY would take a bare `x` for an alias
    // (`select -x as x from a order by a.x`) stays as it is, and is refused
    let other = |e: &ast::Expr| {
        let mut names = Vec::new();
        collect_names(e, &mut names);
        names.iter().any(|n| {
            let col = split_qualified(n).1;
            n.contains('.') && q.select.iter().any(|s| {
                s.alias.as_ref().is_some_and(|a| a.eq_ignore_ascii_case(col))
                    && !matches!(&s.expr, ast::Expr::Column(c, _) if split_qualified(c).1.eq_ignore_ascii_case(col))
            })
        })
    };
    let mut rq = q.clone();
    for s in &mut rq.select {
        strip(&mut s.expr, &own);
    }
    rq.filter.iter_mut().chain(rq.group_by.iter_mut()).for_each(|e| strip(e, &own));
    rq.having.iter_mut().chain(rq.order_by.iter_mut().map(|o| &mut o.expr)).filter(|e| !other(e)).for_each(|e| strip(e, &own));
    Some(rq)
}

/// `select … from (select <columns> from t where …) [alias] …` as one query
/// over t: the subquery's WHERE joins the outer one, so nothing is
/// materialized and each condition stays a mask of t (what facet and count
/// queries over a filtered table need). Only for a subquery that
/// is a plain filter: its own columns or `*`, no grouping, joins, CTEs,
/// LIMIT or OFFSET. Its ORDER BY carries over when the outer query is a
/// plain select of its own. `hidden(t, c)`: whether `c` may be a column of
/// `t`. None when it does not apply.
#[cfg_attr(feature = "small", optimize(size))]
fn flatten_from(q: &ast::Query, hidden: &mut dyn FnMut(&str, &str) -> bool) -> Option<ast::Query> {
    use ast::Expr;
    let sub = q.from_subquery.as_deref()?;
    let nested = flatten_from(sub, hidden);
    let sub = nested.as_ref().unwrap_or(sub);
    let stripped = strip_own_alias(sub);
    let sub = stripped.as_ref().unwrap_or(sub);
    if !sub.with.is_empty() || !sub.joins.is_empty() || sub.from_subquery.is_some() || !sub.group_by.is_empty()
        || sub.having.is_some() || sub.limit.is_some() || sub.offset.is_some() || !q.joins.is_empty()
        || sub.select.iter().chain(&q.select).any(|s| !s.exclude.is_empty())
    {
        return None;
    }
    // the subquery's columns: `*`, or names as they are (no renames, no expressions)
    let mut names: Vec<String> = Vec::new();
    let mut star = false;
    for item in &sub.select {
        match &item.expr {
            Expr::Star(_) => star = true,
            Expr::Column(n, _) if !n.contains('.') && item.alias.as_ref().is_none_or(|a| a == n) => names.push(n.clone()),
            _ => return None,
        }
    }
    let mut inner_names = Vec::new();
    sub.filter.iter().chain(sub.order_by.iter().map(|o| &o.expr)).for_each(|e| collect_names(e, &mut inner_names));
    if inner_names.iter().any(|n| n.contains('.')) {
        return None;
    }
    // everything the outer query names must be one of those columns (or
    // its own select alias), as the alias qualifies it or bare
    let outer_alias = (!q.from.is_empty()).then(|| q.from.clone());
    let own: Vec<&str> = q.select.iter().filter_map(|s| s.alias.as_deref()).collect();
    let mut outer_names = Vec::new();
    for e in q.select.iter().map(|s| &s.expr).chain(q.filter.iter()).chain(q.group_by.iter()).chain(q.having.iter()).chain(q.order_by.iter().map(|o| &o.expr)) {
        collect_names(e, &mut outer_names);
    }
    for n in &outer_names {
        let col = match split_qualified(n) {
            (Some(a), c) if Some(a) == outer_alias.as_deref() => c,
            (Some(_), _) => return None,
            (None, c) => c,
        };
        if !star && !names.iter().any(|x| x == col) && !own.contains(&col) {
            return None;
        }
        // an alias, unless t has a column of the name, which would win
        if !star && !names.iter().any(|x| x.eq_ignore_ascii_case(col)) && hidden(&sub.from, col) {
            return None;
        }
    }
    let mut out = q.clone();
    // the outer `*` is the subquery's columns
    if !star || sub.select.len() > 1 {
        out.select = q
            .select
            .iter()
            .flat_map(|s| match s.expr {
                Expr::Star(_) => sub.select.clone(),
                _ => vec![s.clone()],
            })
            .collect();
    }
    out.from = sub.from.clone();
    out.from_span = sub.from_span;
    out.from_alias = outer_alias;
    out.from_subquery = None;
    out.filter = match (sub.filter.clone(), q.filter.clone()) {
        (Some(a), Some(b)) => Some(Expr::Binary { op: ast::BinOp::And, lhs: Box::new(a), rhs: Box::new(b), span: q.span }),
        (a, b) => a.or(b),
    };
    let aggregates = q.select.iter().any(|s| calls_aggregate(&s.expr));
    if q.order_by.is_empty() && q.group_by.is_empty() && !aggregates {
        out.order_by = sub.order_by.clone();
    } else if aggregates && !sub.order_by.is_empty() {
        // any_value() and string_agg() read the rows in that order
        return None;
    }
    Some(out)
}

#[cfg_attr(feature = "small", optimize(size))]
fn calls_aggregate(e: &ast::Expr) -> bool {
    use ast::Expr;
    match e {
        Expr::Call { name, args, .. } => {
            binder::FUNCS.iter().any(|f| f.name == name && f.kind == binder::FuncKind::Aggregate) || args.iter().any(calls_aggregate)
        }
        Expr::Unary { expr, .. } => calls_aggregate(expr),
        Expr::Binary { lhs, rhs, .. } => calls_aggregate(lhs) || calls_aggregate(rhs),
        _ => false,
    }
}

/// `flatten_from`'s question, for the names in scope: only the query's own
/// table is looked into, another may have the column.
#[cfg_attr(feature = "small", optimize(size))]
fn hidden_in<'a, S: ReadAt>(table: &'a Table<S>, scope: &'a Scope, cat: &'a mut dyn Catalog<S>) -> impl FnMut(&str, &str) -> bool + 'a {
    move |from, col| {
        resolve_name(from, scope, cat) != Some(Target::Base)
            || table.catalog().schema.columns.iter().any(|c| c.name.eq_ignore_ascii_case(col))
    }
}

#[cfg_attr(feature = "small", optimize(size))]
fn split_qualified(name: &str) -> (Option<&str>, &str) {
    match name.split_once('.') {
        Some((a, c)) => (Some(a), c),
        None => (None, name),
    }
}

#[cfg(feature = "write")]
/// A column reference's name and span, or an error for anything else.
#[cfg_attr(feature = "small", optimize(size))]
fn column_name(e: &ast::Expr) -> Result<(String, span::Span), Diagnostic> {
    match e {
        ast::Expr::Column(n, sp) => Ok((n.clone(), *sp)),
        other => Err(Diagnostic::new("join keys must be plain column names", other.span())),
    }
}

#[cfg(feature = "write")]
/// Resolve a plain or qualified name against the running joined table.
#[cfg_attr(feature = "small", optimize(size))]
fn lookup(aliases: &[(String, Vec<(String, String)>)], cur_names: &[String], name: &str) -> Option<String> {
    let (alias, col) = split_qualified(name);
    match alias {
        Some(al) => aliases
            .iter()
            .find(|(a, _)| a == al)
            .and_then(|(_, cols)| cols.iter().find(|(o, _)| o == col).map(|(_, j)| j.clone())),
        None => {
            if cur_names.iter().any(|c| c == col) {
                Some(col.to_string())
            } else {
                // a right column renamed for a clash is still reachable bare if unique
                let mut hits = aliases.iter().flat_map(|(_, cols)| cols.iter().filter(|(o, _)| o == col));
                let first = hits.next().map(|(_, j)| j.clone());
                if hits.next().is_some() { None } else { first }
            }
        }
    }
}

#[cfg_attr(feature = "small", optimize(size))]
fn collect_names(e: &ast::Expr, out: &mut Vec<String>) {
    match e {
        ast::Expr::Column(n, _) => out.push(n.clone()),
        ast::Expr::Row(items, _) | ast::Expr::InSubquery { cols: items, .. } => {
            items.iter().for_each(|a| collect_names(a, out))
        }
        ast::Expr::Call { args, .. } => args.iter().for_each(|a| collect_names(a, out)),
        ast::Expr::Unary { expr, .. } => collect_names(expr, out),
        ast::Expr::Binary { lhs, rhs, .. } => {
            collect_names(lhs, out);
            collect_names(rhs, out);
        }
        _ => {}
    }
}

#[cfg(feature = "write")]
#[cfg_attr(feature = "small", optimize(size))]
fn rewrite_names(
    e: &mut ast::Expr,
    aliases: &[(String, Vec<(String, String)>)],
    cur_names: &[String],
) -> Result<(), Diagnostic> {
    match e {
        ast::Expr::Column(n, sp) => {
            let (alias, _) = split_qualified(n);
            match lookup(aliases, cur_names, n) {
                Some(j) => *n = j,
                None if alias.is_some() => {
                    return Err(Diagnostic::new(format!("unknown column '{n}'"), *sp)
                        .with_hint("qualified names use the FROM/JOIN aliases"))
                }
                None => {} // let the binder report it against the joined table
            }
            Ok(())
        }
        ast::Expr::Call { args, .. } => args.iter_mut().try_for_each(|a| rewrite_names(a, aliases, cur_names)),
        ast::Expr::Row(items, _) | ast::Expr::InSubquery { cols: items, .. } => {
            items.iter_mut().try_for_each(|a| rewrite_names(a, aliases, cur_names))
        }
        ast::Expr::Unary { expr, .. } => rewrite_names(expr, aliases, cur_names),
        ast::Expr::Binary { lhs, rhs, .. } => {
            rewrite_names(lhs, aliases, cur_names)?;
            rewrite_names(rhs, aliases, cur_names)
        }
        _ => Ok(()),
    }
}

#[cfg(feature = "write")]
/// Materialize `q` (a CTE body or FROM subquery) into the derived cache
/// unless an identical one is already there; returns its cache key. The key
/// is the body's token stream plus the key of the table it reads from, so
/// the same body over a different CTE is a different table.
#[cfg_attr(feature = "small", optimize(size))]
fn derive<S: ReadAt>(
    table: &mut Table<S>,
    q: &ast::Query,
    body: span::Span,
    src: &str,
    scope: &Scope,
    cat: &mut dyn Catalog<S>,
) -> Result<String, Diagnostic> {
    let parent = match &q.from_subquery {
        Some(_) => String::new(), // its own key covers the nested body text
        // an unknown name errors when the body itself resolves
        None => target_key(&resolve_name(&q.from, scope, cat).unwrap_or(Target::Base), cat),
    };
    // canonical form = the token stream re-spelled from its spans: whitespace
    // vanishes, keywords and bare identifiers lowercase, string literals and
    // quoted identifiers keep their case. (Not `{:?}`: Debug for the token
    // enum is kilobytes of wasm.)
    let body_text = &src[body.start..body.end];
    let text: String = match lexer::lex(body_text) {
        Ok(toks) => toks
            .iter()
            .map(|t| {
                let s = &body_text[t.span.start..t.span.end];
                match t.tok {
                    lexer::Tok::Str(_) | lexer::Tok::QuotedIdent(_) => s.to_string(),
                    _ => s.to_lowercase(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
        Err(_) => body_text.to_string(),
    };
    // the search generation: a derived table holding search() results is
    // not reused once a word index changes what search() answers
    let key = format!("{}\u{2}{parent}\u{1}{text}", crate::search_generation());
    if table.derived_get(&key).is_some() {
        return Ok(key);
    }
    let (bound, result) = exec_query(table, q, src, scope, cat).map_err(|d| other_reading(d, q, true))?;
    let image = crate::materialize::compile_result(&bound, result, 65_536)?;
    table
        .derived_insert(&key, image)
        .map_err(|e| Diagnostic::new(format!("derived table: {e}"), body))?;
    Ok(key)
}

pub use span::Diagnostic;

/// A failure noted mid-scan (`udf::raise`). DuckDB may still answer: it
/// carries a sum past 64 bits, reads more spellings of a number, and does not
/// look at a value the query has no use for.
#[cold]
fn raised(e: String, span: span::Span) -> Diagnostic {
    // a function of the page's own, which DuckDB does not have
    let pages = e.starts_with(crate::udf::FAILED) && !e.contains('\u{1}');
    let d = Diagnostic::new(e.replace('\u{1}', ""), span);
    if pages { d.users() } else { d }
}

/// A name that is no column of `q`'s table may be more than that to DuckDB:
/// the row of a table as a struct (`select t from t`), or in a subquery a
/// column of the query around it.
#[cold]
#[cfg_attr(feature = "small", optimize(size))]
fn other_reading(mut d: Diagnostic, q: &ast::Query, nested: bool) -> Diagnostic {
    if let Some(n) = d.message.strip_prefix("unknown column '").and_then(|n| n.strip_suffix('\'')) {
        d.unsupported |= nested
            || n == q.from
            || q.from_alias.as_deref() == Some(n)
            || q.joins.iter().any(|j| j.alias.as_deref() == Some(n) || matches!(&j.source, ast::JoinSource::Table(t) if t == n));
    }
    d
}
