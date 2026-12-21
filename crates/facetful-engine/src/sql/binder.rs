//! The binder: resolves a parsed Query against a table schema, checks names,
//! arity and types, classifies aggregate vs scalar context, and validates
//! GROUP BY shape. This is where the diagnostics users actually feel live —
//! every error carries the offending span and, where possible, a suggestion.

use super::ast::{BinOp, Expr, Query, SortDir, UnOp};
use super::span::{suggest, Diagnostic, Span};
use crate::format::{ColumnType, Schema};

/// Value types as the engine computes them (storage widths erased).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ty {
    Int,
    Float,
    Text,
    Bool,
    /// days since 1970-01-01; represented as Int everywhere in execution
    Date,
    /// ms since the epoch, UTC; represented as Int in execution
    Timestamp,
    /// the type of a bare NULL literal — coerces to anything
    Null,
}

impl Ty {
    #[cfg_attr(feature = "small", optimize(size))]
    fn of_column(c: ColumnType) -> Ty {
        match c {
            ColumnType::Bool => Ty::Bool,
            ColumnType::Int8
            | ColumnType::Int16
            | ColumnType::Int32
            | ColumnType::Int64 => Ty::Int,
            ColumnType::Date => Ty::Date,
            ColumnType::Timestamp => Ty::Timestamp,
            ColumnType::Float64 => Ty::Float,
            ColumnType::Utf8 => Ty::Text,
        }
    }
    #[cfg_attr(feature = "small", optimize(size))]
    pub fn name(self) -> &'static str {
        match self {
            Ty::Int => "int",
            Ty::Float => "float",
            Ty::Text => "text",
            Ty::Bool => "bool",
            Ty::Date => "date",
            Ty::Timestamp => "timestamp",
            Ty::Null => "null",
        }
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn numeric(self) -> bool {
        // Date/Timestamp are ints with meaning: they compare, group, and
        // aggregate as their underlying days/ms
        matches!(self, Ty::Int | Ty::Float | Ty::Date | Ty::Timestamp | Ty::Null)
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn temporal(self) -> bool {
        matches!(self, Ty::Date | Ty::Timestamp | Ty::Null)
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn coerces_to(self, other: Ty) -> bool {
        self == other
            || self == Ty::Null
            || (self == Ty::Int && other == Ty::Float)
            || (matches!(self, Ty::Date | Ty::Timestamp) && matches!(other, Ty::Int | Ty::Float))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Bound {
    Number(f64, /*is_float*/ bool),
    Str(String),
    Null,
    Column { index: usize, ty: Ty },
    Call { func: &'static FuncDef, args: Vec<Bound>, ty: Ty },
    Unary { op: UnOp, expr: Box<Bound>, ty: Ty },
    Binary { op: BinOp, lhs: Box<Bound>, rhs: Box<Bound>, ty: Ty },
    /// a value set: only ever the second argument of `in_set` / `exists_set`
    Set(std::rc::Rc<super::keyset::KeySet>),
}

impl Bound {
    #[cfg_attr(feature = "small", optimize(size))]
    pub fn ty(&self) -> Ty {
        match self {
            Bound::Number(_, is_float) => {
                if *is_float { Ty::Float } else { Ty::Int }
            }
            Bound::Str(_) => Ty::Text,
            Bound::Null => Ty::Null,
            Bound::Set(s) => s.ty(),
            Bound::Column { ty, .. }
            | Bound::Call { ty, .. }
            | Bound::Unary { ty, .. }
            | Bound::Binary { ty, .. } => *ty,
        }
    }

    /// Append the expression's mask-cache key: a prefix code, so two
    /// expressions share a key only when they are the same expression.
    /// Written by hand — `{:?}` would say the same and bring the derived
    /// `Debug` of every type here into the wasm.
    #[cfg_attr(feature = "small", optimize(size))]
    pub fn write_key(&self, out: &mut String) {
        use crate::{key_num, key_str};
        let ty = |out: &mut String, t: Ty| out.push(char::from(b'a' + t as u8));
        match self {
            Bound::Number(n, is_float) => {
                out.push(if *is_float { 'F' } else { 'N' });
                key_num(out, n.to_bits());
            }
            Bound::Str(s) => {
                out.push('S');
                key_str(out, s);
            }
            Bound::Null => out.push('Z'),
            Bound::Column { index, ty: t } => {
                out.push('C');
                key_num(out, *index as u64);
                ty(out, *t);
            }
            Bound::Call { func, args, ty: t } => {
                out.push('K');
                key_str(out, func.name);
                // two functions of one name are a builtin and a user's, or a
                // user's defined twice: the id tells them apart
                if let Sig::Udf { id, .. } = func.sig {
                    out.push('#');
                    key_num(out, id as u64);
                }
                key_num(out, args.len() as u64);
                for a in args {
                    a.write_key(out);
                }
                ty(out, *t);
            }
            Bound::Unary { op, expr, ty: t } => {
                out.push('U');
                key_num(out, *op as u64);
                expr.write_key(out);
                ty(out, *t);
            }
            Bound::Binary { op, lhs, rhs, ty: t } => {
                out.push('B');
                key_num(out, *op as u64);
                lhs.write_key(out);
                rhs.write_key(out);
                ty(out, *t);
            }
            Bound::Set(s) => s.write_key(out),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundSelect {
    pub expr: Bound,
    pub name: String,
    /// true when the expression contains an aggregate call
    pub aggregated: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundQuery {
    pub select: Vec<BoundSelect>,
    pub filter: Option<Bound>,
    pub group_by: Vec<Bound>,
    pub order_by: Vec<(Bound, SortDir)>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    /// whether the query aggregates at all (explicit GROUP BY or bare aggregates)
    pub is_aggregate: bool,
}

// ---------------- function registry ----------------

#[derive(Debug, PartialEq)]
pub struct FuncDef {
    pub name: &'static str,
    pub kind: FuncKind,
    /// (min_args, max_args) — max None = variadic
    pub arity: (usize, Option<usize>),
    pub sig: Sig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuncKind {
    Scalar,
    Aggregate,
}

/// Just enough signature machinery for the v1 registry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sig {
    /// args any-type, fixed return
    Any(Ty),
    /// all args numeric, returns Float
    NumericToFloat,
    /// all args numeric, returns the widest arg type
    NumericSame,
    /// all args numeric, returns Int
    NumericToInt,
    /// first arg text (rest per arity), returns Text
    TextToText,
    /// first arg text, returns Int
    TextToInt,
    /// comparison-style: args must share a comparable type, returns Bool
    ComparableToBool,
    /// temporal functions: per-name arg rules live in check_sig
    Temporal(Ty),
    /// all args same type as first, returns that type
    SameAsFirst,
    /// a user-defined function (crate::udf): declared parameter types (the
    /// last repeats when variadic; `Ty::Null` = any) and return type;
    /// `strict` = NULL in, NULL out
    Udf { id: u32, params: &'static [Ty], ret: Ty, strict: bool },
}

pub static FUNCS: &[FuncDef] = &[
    // aggregates
    FuncDef { name: "count", kind: FuncKind::Aggregate, arity: (1, Some(1)), sig: Sig::Any(Ty::Int) },
    FuncDef { name: "count_distinct", kind: FuncKind::Aggregate, arity: (1, Some(1)), sig: Sig::Any(Ty::Int) },
    FuncDef { name: "sum", kind: FuncKind::Aggregate, arity: (1, Some(1)), sig: Sig::NumericSame },
    FuncDef { name: "avg", kind: FuncKind::Aggregate, arity: (1, Some(1)), sig: Sig::NumericToFloat },
    FuncDef { name: "min", kind: FuncKind::Aggregate, arity: (1, Some(1)), sig: Sig::SameAsFirst },
    FuncDef { name: "max", kind: FuncKind::Aggregate, arity: (1, Some(1)), sig: Sig::SameAsFirst },
    FuncDef { name: "median", kind: FuncKind::Aggregate, arity: (1, Some(1)), sig: Sig::NumericToFloat },
    FuncDef { name: "stddev", kind: FuncKind::Aggregate, arity: (1, Some(1)), sig: Sig::NumericToFloat },
    FuncDef { name: "group_concat", kind: FuncKind::Aggregate, arity: (1, Some(2)), sig: Sig::Any(Ty::Text) },
    // scalars
    FuncDef { name: "abs", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::NumericSame },
    FuncDef { name: "round", kind: FuncKind::Scalar, arity: (1, Some(2)), sig: Sig::NumericSame },
    FuncDef { name: "floor", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::NumericSame },
    FuncDef { name: "ceil", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::NumericSame },
    FuncDef { name: "lower", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::TextToText },
    FuncDef { name: "upper", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::TextToText },
    FuncDef { name: "length", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::TextToInt },
    FuncDef { name: "substr", kind: FuncKind::Scalar, arity: (2, Some(3)), sig: Sig::TextToText },
    FuncDef { name: "concat", kind: FuncKind::Scalar, arity: (2, None), sig: Sig::TextToText },
    FuncDef { name: "coalesce", kind: FuncKind::Scalar, arity: (2, None), sig: Sig::SameAsFirst },
    FuncDef { name: "trim", kind: FuncKind::Scalar, arity: (1, Some(2)), sig: Sig::TextToText },
    FuncDef { name: "ltrim", kind: FuncKind::Scalar, arity: (1, Some(2)), sig: Sig::TextToText },
    FuncDef { name: "rtrim", kind: FuncKind::Scalar, arity: (1, Some(2)), sig: Sig::TextToText },
    FuncDef { name: "replace", kind: FuncKind::Scalar, arity: (3, Some(3)), sig: Sig::TextToText },
    FuncDef { name: "instr", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::TextToInt },
    FuncDef { name: "nullif", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::SameAsFirst },
    FuncDef { name: "ifnull", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::SameAsFirst },
    FuncDef { name: "sign", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::NumericToInt },
    FuncDef { name: "sqrt", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::NumericToFloat },
    FuncDef { name: "exp", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::NumericToFloat },
    FuncDef { name: "ln", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::NumericToFloat },
    FuncDef { name: "pow", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::NumericToFloat },
    FuncDef { name: "power", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::NumericToFloat },
    // temporal (Date = days since epoch, Timestamp = ms since epoch, UTC)
    FuncDef { name: "year", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Temporal(Ty::Int) },
    FuncDef { name: "month", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Temporal(Ty::Int) },
    FuncDef { name: "day", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Temporal(Ty::Int) },
    FuncDef { name: "hour", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Temporal(Ty::Int) },
    FuncDef { name: "minute", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Temporal(Ty::Int) },
    FuncDef { name: "second", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Temporal(Ty::Int) },
    FuncDef { name: "date", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Temporal(Ty::Date) },
    FuncDef { name: "timestamp", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Temporal(Ty::Timestamp) },
    FuncDef { name: "strftime", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::Temporal(Ty::Text) },
    // desugar targets
    FuncDef { name: "between", kind: FuncKind::Scalar, arity: (3, Some(3)), sig: Sig::ComparableToBool },
    FuncDef { name: "in", kind: FuncKind::Scalar, arity: (2, None), sig: Sig::ComparableToBool },
    // x IN <set> with SQL's NULL rules, and the never-NULL EXISTS form
    // (keyset.rs); the set argument cannot be written in SQL
    FuncDef { name: "in_set", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::ComparableToBool },
    FuncDef { name: "exists_set", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::ComparableToBool },
    FuncDef { name: "like", kind: FuncKind::Scalar, arity: (2, Some(3)), sig: Sig::ComparableToBool },
    // glob(x, pattern): case-sensitive, `*` `?` `[a-z]` `[^…]` (eval.rs)
    FuncDef { name: "glob", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::ComparableToBool },
    // the row's position in its table, from 1: what `rowid` binds to
    FuncDef { name: "rowid", kind: FuncKind::Scalar, arity: (0, Some(0)), sig: Sig::Any(Ty::Int) },
    // folded at bind time (see `sqlite_call`); never reach the executor
    FuncDef { name: "char", kind: FuncKind::Scalar, arity: (1, None), sig: Sig::Any(Ty::Text) },
    FuncDef { name: "typeof", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Any(Ty::Text) },
    FuncDef { name: "numeric", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Any(Ty::Float) },
    FuncDef { name: "isnull", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Any(Ty::Bool) },
    // search('q', col, …): every word of q in one of the columns (exec/search.rs)
    #[cfg(feature = "search")]
    FuncDef { name: "search", kind: FuncKind::Scalar, arity: (2, None), sig: Sig::Any(Ty::Bool) },
    // search_rank('q', col[, weight], …): a sort key, lower first (exec/search.rs)
    #[cfg(feature = "search")]
    FuncDef { name: "search_rank", kind: FuncKind::Scalar, arity: (2, None), sig: Sig::Any(Ty::Int) },
    FuncDef { name: "if", kind: FuncKind::Scalar, arity: (3, Some(3)), sig: Sig::SameAsFirst },
    FuncDef { name: "case", kind: FuncKind::Scalar, arity: (2, None), sig: Sig::SameAsFirst },
    FuncDef { name: "int", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Any(Ty::Int) },
    FuncDef { name: "float", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Any(Ty::Float) },
    FuncDef { name: "text", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Any(Ty::Text) },
];

/// Literal `IN` lists longer than this bind as a set (`in_set`). Shorter
/// ones keep the per-row compare, which is cheaper than a lookup at a few items.
const IN_LIST_AS_SET: usize = 16;

/// The set of an all-literal `IN` list: every item a number, or every item
/// text (NULLs allowed in either); None for anything else.
#[cfg_attr(feature = "small", optimize(size))]
fn literal_set(items: &[Bound]) -> Option<super::keyset::KeySet> {
    let (mut nums, mut texts, mut has_null, mut float) = (Vec::new(), Vec::new(), false, false);
    for b in items {
        match b {
            Bound::Number(n, f) => {
                nums.push(*n);
                float |= *f;
            }
            Bound::Str(s) => texts.push(s.as_bytes().to_vec()),
            Bound::Null => has_null = true,
            _ => return None,
        }
    }
    let ty = match (nums.is_empty(), texts.is_empty()) {
        (false, true) if float => Ty::Float,
        (false, true) => Ty::Int,
        (true, false) => Ty::Text,
        _ => return None,
    };
    Some(super::keyset::KeySet::new(ty, nums, texts, has_null))
}

#[cfg_attr(feature = "small", optimize(size))]
fn lookup_func(name: &str) -> Option<&'static FuncDef> {
    FUNCS.iter().find(|f| f.name == name).or_else(|| crate::udf::lookup(name))
}

/// No column and no per-row function in it: the same value on every row.
#[cfg_attr(feature = "small", optimize(size))]
fn is_constant(b: &Bound) -> bool {
    match b {
        Bound::Number(..) | Bound::Str(_) | Bound::Null => true,
        Bound::Column { .. } | Bound::Set(_) => false,
        Bound::Call { func, args, .. } => func.name != "rowid" && args.iter().all(is_constant),
        Bound::Unary { expr, .. } => is_constant(expr),
        Bound::Binary { lhs, rhs, .. } => is_constant(lhs) && is_constant(rhs),
    }
}

// ---------------- binder ----------------

pub struct Binder<'a> {
    schema: &'a Schema,
    /// binding a query without FROM: no column is in scope
    no_from: std::cell::Cell<bool>,
    #[cfg(feature = "facet-base")]
    facets_only: bool,
}

impl<'a> Binder<'a> {
    #[cfg_attr(feature = "small", optimize(size))]
    pub fn new(schema: &'a Schema) -> Self {
        Self {
            schema,
            no_from: std::cell::Cell::new(false),
            #[cfg(feature = "facet-base")]
            facets_only: false,
        }
    }

    /// The probe discards diagnostics. Reject calls that would need a
    /// rewrite before entering the general binder, then retry the entire
    /// request with the regular binder once the module is available.
    #[cfg(feature = "facet-base")]
    pub(super) fn for_facets(schema: &'a Schema) -> Self {
        Self { facets_only: true, ..Self::new(schema) }
    }

    #[cfg_attr(feature = "small", optimize(size))]
    pub fn bind_query(&self, q: &Query) -> Result<BoundQuery, Diagnostic> {
        let canon;
        let q = match self.canonical_names(q) {
            Some(c) => {
                canon = c;
                &canon
            }
            None => q,
        };
        self.no_from.set(q.no_from);
        let filter = match &q.filter {
            Some(e) => {
                // SQLite reads a select alias in WHERE as its expression (a
                // column of the same name wins)
                let e = &self.where_aliases(e, &q.select);
                // bind permissively so the WHERE-specific message below wins
                let b = self.bind(e, true)?;
                if contains_aggregate(&b) {
                    return Err(Diagnostic::new(
                        "aggregate functions are not allowed in WHERE",
                        e.span(),
                    )
                    .with_hint("filter on aggregates by wrapping the query later (HAVING is not supported yet)"));
                }
                if !matches!(b.ty(), Ty::Bool | Ty::Null) {
                    return Err(Diagnostic::new(
                        format!("WHERE needs a boolean condition, this is {}", b.ty().name()),
                        e.span(),
                    ));
                }
                Some(b)
            }
            None => None,
        };
        // no FROM: the one row is the table's first (SQLite's single empty row)
        let filter = if q.no_from {
            let first = Bound::Binary {
                op: BinOp::Eq,
                lhs: Box::new(Bound::Call { func: lookup_func("rowid").expect("registered"), args: Vec::new(), ty: Ty::Int }),
                rhs: Box::new(Bound::Number(1.0, false)),
                ty: Ty::Bool,
            };
            Some(match filter {
                Some(f) => Bound::Binary { op: BinOp::And, lhs: Box::new(f), rhs: Box::new(first), ty: Ty::Bool },
                None => first,
            })
        } else {
            filter
        };

        let mut select = Vec::new();
        let mut select_spans = Vec::new(); // parallel to `select` (star expands 1 -> N)
        for (i, item) in q.select.iter().enumerate() {
            // `*` expands to every table column, in schema order
            if let Expr::Star(sp) = &item.expr {
                for c in &self.schema.columns {
                    let e = Expr::Column(c.name.clone(), *sp);
                    let b = self.bind(&e, true)?;
                    select.push(BoundSelect { expr: b, name: c.name.clone(), aggregated: false });
                    select_spans.push(*sp);
                }
                continue;
            }
            let b = self.bind(&item.expr, true)?;
            let aggregated = contains_aggregate(&b);
            let name = item.alias.clone().unwrap_or_else(|| default_name(&item.expr, i));
            select.push(BoundSelect { expr: b, name, aggregated });
            select_spans.push(item.expr.span());
        }

        // GROUP BY may reference select aliases or positions (1-based), like
        // ORDER BY. A name that is also a table column binds as the column
        // (input-column-first, as in Postgres); anything else binds as an
        // expression. Bound after the select list so aliases are known.
        let mut group_by = Vec::new();
        for e in &q.group_by {
            // `select distinct *`: every column
            if let Expr::Star(sp) = e {
                for c in &self.schema.columns {
                    group_by.push(self.bind(&Expr::Column(c.name.clone(), *sp), false)?);
                }
                continue;
            }
            let b = match e {
                Expr::Column(name, span)
                    if !self.schema.columns.iter().any(|c| &c.name == name)
                        && select.iter().any(|s| &s.name == name) =>
                {
                    let item = select.iter().find(|s| &s.name == name).unwrap();
                    if item.aggregated {
                        return Err(Diagnostic::new(
                            format!("cannot GROUP BY '{name}': it is an aggregate"),
                            *span,
                        ));
                    }
                    item.expr.clone()
                }
                Expr::Number(n, false, span) if n.fract() == 0.0 => {
                    let idx = *n as usize;
                    if idx == 0 || idx > select.len() {
                        return Err(Diagnostic::new(
                            format!("GROUP BY position {idx} is out of range (1..={})", select.len()),
                            *span,
                        ));
                    }
                    if select[idx - 1].aggregated {
                        return Err(Diagnostic::new(
                            format!("cannot GROUP BY position {idx}: it is an aggregate"),
                            *span,
                        ));
                    }
                    select[idx - 1].expr.clone()
                }
                e => self.bind(e, false)?,
            };
            group_by.push(b);
        }

        let is_aggregate = !q.group_by.is_empty() || select.iter().any(|s| s.aggregated);
        if is_aggregate {
            for (bound, span) in select.iter().zip(&select_spans) {
                // bound comparison — Bound carries no spans, so `country` in the
                // select list equals `country` in GROUP BY
                // a constant (`select 'x', count(*)`) is the same in every group
                if !bound.aggregated && !group_by.iter().any(|g| g == &bound.expr) && !is_constant(&bound.expr) {
                    return Err(Diagnostic::new(
                        format!(
                            "'{}' must appear in GROUP BY or be inside an aggregate function",
                            &bound.name
                        ),
                        *span,
                    ));
                }
            }
        }

        let mut order_by = Vec::new();
        for o in &q.order_by {
            // ORDER BY may reference select aliases or positions (1-based), like SQL
            let b = match &o.expr {
                Expr::Column(name, _) if select.iter().any(|s| &s.name == name) => {
                    select.iter().find(|s| &s.name == name).unwrap().expr.clone()
                }
                Expr::Number(n, false, span) if n.fract() == 0.0 => {
                    let idx = *n as usize;
                    if idx == 0 || idx > select.len() {
                        return Err(Diagnostic::new(
                            format!("ORDER BY position {idx} is out of range (1..={})", select.len()),
                            *span,
                        ));
                    }
                    select[idx - 1].expr.clone()
                }
                e => self.bind(e, true)?,
            };
            // whether it is NULL, sorted first in the same direction: false
            // then true ascending, true then false descending
            if o.nulls_flipped {
                order_by.push((call("int", vec![call("isnull", vec![b.clone()], Ty::Bool)], Ty::Int), o.dir));
            }
            order_by.push((b, o.dir));
        }

        Ok(BoundQuery {
            select,
            filter,
            group_by,
            order_by,
            limit: q.limit,
            offset: q.offset,
            is_aggregate,
        })
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn bind(&self, e: &Expr, allow_aggregate: bool) -> Result<Bound, Diagnostic> {
        match e {
            Expr::Number(n, f, _) => Ok(Bound::Number(*n, *f)),
            Expr::Str(s, _) => Ok(Bound::Str(s.clone())),
            Expr::Null(_) => Ok(Bound::Null),
            Expr::Set(s, _) => Ok(Bound::Set(s.clone())),
            Expr::Star(span) => Err(Diagnostic::new(
                "'*' can only be used in the select list or as count(*)",
                *span,
            )),
            Expr::Column(name, span) => self.bind_column(name, *span),
            Expr::Row(_, span) => Err(Diagnostic::new(
                "a row value (a, b) is only valid on the left of IN",
                *span,
            )),
            Expr::InSubquery { span, .. } => Err(Diagnostic::new(
                "IN (select …) is supported in WHERE, comparing plain columns",
                *span,
            )
            .with_hint("write the subquery as a CTE or JOIN to use it elsewhere")),
            Expr::Unary { op, expr, span } => {
                let b = self.bind(expr, allow_aggregate)?;
                // `-5` is a literal: it folds, types and compares as one
                if let (UnOp::Neg, Bound::Number(n, f)) = (op, &b) {
                    return Ok(Bound::Number(-n, *f));
                }
                let ty = match op {
                    UnOp::Neg => {
                        if !b.ty().numeric() {
                            return Err(Diagnostic::new(
                                format!("'-' needs a number, this is {}", b.ty().name()),
                                *span,
                            ));
                        }
                        b.ty()
                    }
                    UnOp::Not => {
                        if !matches!(b.ty(), Ty::Bool | Ty::Null) {
                            return Err(Diagnostic::new(
                                format!("'not' needs a boolean, this is {}", b.ty().name()),
                                *span,
                            ));
                        }
                        Ty::Bool
                    }
                };
                Ok(Bound::Unary { op: *op, expr: Box::new(b), ty })
            }
            Expr::Binary { op, lhs, rhs, span } => {
                let l = self.bind(lhs, allow_aggregate)?;
                let r = self.bind(rhs, allow_aggregate)?;
                if matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge)
                    && !comparable(l.ty(), r.ty())
                {
                    #[cfg(feature = "facet-base")]
                    if self.facets_only {
                        return Err(Diagnostic::new("comparison needs coercion", *span));
                    }
                    if let Some(b) = loosen_cmp(*op, &l, &r) {
                        return Ok(b);
                    }
                }
                let ty = self.binary_type(*op, &l, &r, *span)?;
                Ok(Bound::Binary { op: *op, lhs: Box::new(l), rhs: Box::new(r), ty })
            }
            Expr::Call { name, args, span } => self.bind_call(name, args, *span, allow_aggregate),
        }
    }

    /// `e` with each name that is no column but a select alias replaced by
    /// the aliased expression (SQLite's resolution of aliases in WHERE).
    #[cfg_attr(feature = "small", optimize(size))]
    fn where_aliases(&self, e: &Expr, select: &[crate::sql::ast::SelectItem]) -> Expr {
        let map = |x: &Expr| self.where_aliases(x, select);
        match e {
            Expr::Column(name, _)
                if !self.schema.columns.iter().any(|c| &c.name == name) && !matches!(name.as_str(), "rowid" | "_rowid_" | "oid") =>
            {
                match select.iter().find(|i| i.alias.as_ref() == Some(name)) {
                    // an alias of itself (`select x as x`) is the column, unknown
                    Some(i) if !matches!(&i.expr, Expr::Column(n, _) if *n == *name) => i.expr.clone(),
                    _ => e.clone(),
                }
            }
            Expr::Call { name, args, span } => Expr::Call { name: name.clone(), args: args.iter().map(map).collect(), span: *span },
            Expr::Unary { op, expr, span } => Expr::Unary { op: *op, expr: Box::new(map(expr)), span: *span },
            Expr::Binary { op, lhs, rhs, span } => {
                Expr::Binary { op: *op, lhs: Box::new(map(lhs)), rhs: Box::new(map(rhs)), span: *span }
            }
            Expr::Row(items, span) => Expr::Row(items.iter().map(map).collect(), *span),
            _ => e.clone(),
        }
    }

    /// SQLite matches column names whatever their case (`select type` reads
    /// a column `Type`, and so does `"TYPE"`). A name that is no column as
    /// written, and no select alias, takes the spelling of the one column it
    /// matches ignoring ASCII case; two such columns leave it as written. The
    /// output name follows: `select type` is a column named `Type`. Returns
    /// None when nothing changes.
    #[cfg_attr(feature = "small", optimize(size))]
    fn canonical_names(&self, q: &Query) -> Option<Query> {
        let cols = &self.schema.columns;
        let fix = |name: &str| -> Option<String> {
            if cols.iter().any(|c| c.name == name) || q.select.iter().any(|s| s.alias.as_deref() == Some(name)) {
                return None;
            }
            let mut hits = cols.iter().filter(|c| c.name.eq_ignore_ascii_case(name));
            match (hits.next(), hits.next()) {
                (Some(c), None) => Some(c.name.clone()),
                _ => None,
            }
        };
        #[cfg_attr(feature = "small", optimize(size))]
        fn walk(e: &mut Expr, fix: &dyn Fn(&str) -> Option<String>, changed: &mut bool) {
            match e {
                Expr::Column(name, _) => {
                    if let Some(n) = fix(name) {
                        *name = n;
                        *changed = true;
                    }
                }
                Expr::Call { args, .. } => args.iter_mut().for_each(|a| walk(a, fix, changed)),
                Expr::Unary { expr, .. } => walk(expr, fix, changed),
                Expr::Binary { lhs, rhs, .. } => {
                    walk(lhs, fix, changed);
                    walk(rhs, fix, changed);
                }
                Expr::Row(items, _) => items.iter_mut().for_each(|a| walk(a, fix, changed)),
                // the subquery's own names are its own table's
                Expr::InSubquery { cols, .. } => cols.iter_mut().for_each(|a| walk(a, fix, changed)),
                _ => {}
            }
        }
        let mut out = q.clone();
        let mut changed = false;
        for s in &mut out.select {
            walk(&mut s.expr, &fix, &mut changed);
        }
        if let Some(f) = &mut out.filter {
            walk(f, &fix, &mut changed);
        }
        for g in &mut out.group_by {
            walk(g, &fix, &mut changed);
        }
        for o in &mut out.order_by {
            walk(&mut o.expr, &fix, &mut changed);
        }
        changed.then_some(out)
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn bind_column(&self, name: &str, span: Span) -> Result<Bound, Diagnostic> {
        if self.no_from.get() {
            return Err(Diagnostic::new(format!("no such column '{name}': this query has no FROM"), span));
        }
        match self.schema.columns.iter().position(|c| c.name == name && !self.no_from.get()) {
            Some(index) => {
                Ok(Bound::Column { index, ty: Ty::of_column(self.schema.columns[index].ty) })
            }
            // SQLite's row id, when no column has the name
            None if matches!(name, "rowid" | "_rowid_" | "oid") => {
                Ok(Bound::Call { func: lookup_func("rowid").expect("registered"), args: Vec::new(), ty: Ty::Int })
            }
            None => {
                let mut d = Diagnostic::new(format!("unknown column '{name}'"), span);
                if let Some(s) = suggest(name, self.schema.columns.iter().map(|c| c.name.as_str()))
                {
                    d = d.with_hint(format!("did you mean '{s}'?"));
                }
                Err(d)
            }
        }
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn bind_call(
        &self,
        name: &str,
        args: &[Expr],
        span: Span,
        allow_aggregate: bool,
    ) -> Result<Bound, Diagnostic> {
        let Some(func) = lookup_func(name) else {
            #[cfg(not(feature = "search"))]
            if matches!(name, "search" | "search_rank") {
                return Err(Diagnostic::new(
                    format!("{name}() is not in this build ({}): use the full build", crate::BUILD),
                    span,
                ));
            }
            let mut d = Diagnostic::new(format!("unknown function '{name}'"), span);
            if let Some(s) = suggest(name, FUNCS.iter().map(|f| f.name).chain(crate::udf::names())) {
                d = d.with_hint(format!("did you mean '{s}()'?"));
            }
            return Err(d);
        };

        if func.kind == FuncKind::Aggregate && !allow_aggregate {
            return Err(Diagnostic::new(
                format!("aggregate function '{name}()' is not allowed here"),
                span,
            ));
        }

        // count(*) special case: the only place Star binds
        let mut bound_args = Vec::with_capacity(args.len());
        for a in args {
            if let (Expr::Star(_), "count") = (a, name) {
                bound_args.push(Bound::Number(1.0, false)); // count(*) == count(1)
                continue;
            }
            // scalar calls pass the context through (round(sum(x)) is legal in a
            // select list); aggregate calls bind permissively so the tailored
            // nested-aggregate error below fires instead of a generic one
            let arg_allow = if func.kind == FuncKind::Aggregate { true } else { allow_aggregate };
            let b = self.bind(a, arg_allow)?;
            if func.kind == FuncKind::Aggregate && contains_aggregate(&b) {
                return Err(Diagnostic::new(
                    format!("aggregate functions cannot be nested inside '{name}()'"),
                    a.span(),
                ));
            }
            bound_args.push(b);
        }

        let (min, max) = func.arity;
        if bound_args.len() < min || max.map_or(false, |m| bound_args.len() > m) {
            let want = match max {
                Some(m) if m == min => format!("{min}"),
                Some(m) => format!("{min} to {m}"),
                None => format!("at least {min}"),
            };
            return Err(Diagnostic::new(
                format!("{name}() takes {want} argument(s), got {}", bound_args.len()),
                span,
            ));
        }

        #[cfg(feature = "facet-base")]
        if self.facets_only {
            // Only accept signatures that need no SQLite affinity conversion,
            // constant folding, value set, or user-defined function execution.
            let ty = match (func.name, bound_args.as_slice()) {
                ("count" | "count_distinct", [_]) => Ty::Int,
                ("min" | "max", [b]) => b.ty(),
                ("sum", [b]) if b.ty().numeric() => if b.ty() == Ty::Float { Ty::Float } else { Ty::Int },
                ("in", [Bound::Column { ty: Ty::Text, .. }, choices @ ..])
                    if bound_args.len() <= IN_LIST_AS_SET && choices.iter().all(|b| matches!(b, Bound::Str(_))) => Ty::Bool,
                ("between", [Bound::Column { ty: Ty::Int | Ty::Date | Ty::Timestamp, .. }, Bound::Number(..), Bound::Number(..)]) => Ty::Bool,
                #[cfg(feature = "search")]
                ("search", [Bound::Str(_), cols @ ..])
                    if cols.iter().all(|b| matches!(b, Bound::Column { ty: Ty::Text, .. })) => Ty::Bool,
                _ => return Err(Diagnostic::new("call needs general binding", span)),
            };
            return Ok(Bound::Call { func, args: bound_args, ty });
        }
        self.finish_call(func, bound_args, args, span)
    }

    #[cfg_attr(feature = "facet-base", inline(never))]
    #[cfg_attr(feature = "small", optimize(size))]
    fn finish_call(
        &self,
        func: &'static FuncDef,
        bound_args: Vec<Bound>,
        args: &[Expr],
        span: Span,
    ) -> Result<Bound, Diagnostic> {
        let name = func.name;
        if matches!(func.name, "in_set" | "exists_set") != matches!(bound_args.get(1), Some(Bound::Set(_))) {
            return Err(Diagnostic::new(format!("unknown function '{name}'"), span));
        }
        let mut bound_args = match sqlite_call(func, bound_args, args, span)? {
            Ok(args) => args,
            Err(done) => return Ok(done),
        };
        let ty = self.check_sig(func, &bound_args, args, span)?;
        // a long literal list is a set: one lookup per row, not a scan of the list
        if func.name == "in" && bound_args.len() > IN_LIST_AS_SET {
            if let Some(set) = literal_set(&bound_args[1..]) {
                let func = lookup_func("in_set").expect("registered");
                let needle = bound_args.swap_remove(0);
                return Ok(Bound::Call { func, args: vec![needle, Bound::Set(std::rc::Rc::new(set))], ty });
            }
        }
        // search_rank('q', col[, weight], …): a literal query, then text
        // columns, each optionally followed by a whole-number weight from 0
        // to 999 (a word found in no column counts 1000, so it must rank
        // below a word found in any)
        if func.name == "search_rank" {
            if !matches!(bound_args[0], Bound::Str(_)) {
                return Err(Diagnostic::new("search_rank() query must be a text literal", args[0].span()));
            }
            let mut after_column = false;
            for (i, b) in bound_args.iter().enumerate().skip(1) {
                match b {
                    Bound::Column { ty: Ty::Text, .. } => after_column = true,
                    Bound::Number(n, _) if after_column && (0.0..1000.0).contains(n) && n.fract() == 0.0 => after_column = false,
                    _ => {
                        return Err(Diagnostic::new(
                            "search_rank() takes text columns, each optionally followed by a whole-number weight from 0 to 999",
                            args[i].span(),
                        ))
                    }
                }
            }
        }
        // search('q', col, …): the query is a literal (the executor splits it
        // once per statement) and every searched column is text
        if func.name == "search" {
            if !matches!(bound_args[0], Bound::Str(_)) {
                return Err(Diagnostic::new("search() query must be a text literal", args[0].span()));
            }
            for (i, b) in bound_args.iter().enumerate().skip(1) {
                if !matches!(b, Bound::Column { ty: Ty::Text, .. }) {
                    return Err(Diagnostic::new("search() searches text columns", args[i].span()));
                }
            }
        }
        // the executor evaluates the separator once, at plan time
        if func.name == "group_concat"
            && bound_args.len() == 2
            && !matches!(bound_args[1], Bound::Str(_))
        {
            return Err(Diagnostic::new(
                "group_concat() separator must be a text literal",
                args[1].span(),
            ));
        }
        Ok(Bound::Call { func, args: bound_args, ty })
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn check_sig(
        &self,
        func: &FuncDef,
        bound: &[Bound],
        exprs: &[Expr],
        span: Span,
    ) -> Result<Ty, Diagnostic> {
        let arg_span = |i: usize| exprs.get(i).map(|e| e.span()).unwrap_or(span);
        match func.sig {
            Sig::Any(ret) => Ok(ret),
            Sig::Udf { params, ret, .. } => {
                for (i, b) in bound.iter().enumerate() {
                    let want = params[i.min(params.len() - 1)];
                    // Ty::Null in a signature means "any type"
                    if want != Ty::Null && !b.ty().coerces_to(want) {
                        return Err(Diagnostic::new(
                            format!("{}() argument {} needs {}, this is {}", func.name, i + 1, want.name(), b.ty().name()),
                            arg_span(i),
                        ));
                    }
                }
                Ok(ret)
            }
            Sig::NumericToFloat | Sig::NumericSame | Sig::NumericToInt => {
                let mut widest = Ty::Int;
                for (i, b) in bound.iter().enumerate() {
                    if !b.ty().numeric() {
                        return Err(Diagnostic::new(
                            format!("{}() needs a number, argument {} is {}", func.name, i + 1, b.ty().name()),
                            arg_span(i),
                        ));
                    }
                    if b.ty() == Ty::Float {
                        widest = Ty::Float;
                    }
                }
                Ok(match func.sig {
                    Sig::NumericToFloat => Ty::Float,
                    Sig::NumericToInt => Ty::Int,
                    _ => widest,
                })
            }
            Sig::TextToText | Sig::TextToInt => {
                if !bound[0].ty().coerces_to(Ty::Text) {
                    return Err(Diagnostic::new(
                        format!("{}() needs text, this is {}", func.name, bound[0].ty().name()),
                        arg_span(0),
                    ));
                }
                Ok(if func.sig == Sig::TextToText { Ty::Text } else { Ty::Int })
            }
            Sig::ComparableToBool => {
                let base = bound[0].ty();
                for (i, b) in bound.iter().enumerate().skip(1) {
                    if !(b.ty().coerces_to(base) || base.coerces_to(b.ty())) {
                        return Err(Diagnostic::new(
                            match func.name {
                                // a value set: what the user wrote was IN / EXISTS
                                "in_set" | "exists_set" => format!(
                                    "in() compares {} values with a subquery's {} values",
                                    base.name(), b.ty().name()
                                ),
                                name => format!(
                                    "{}() compares {} values, argument {} is {}",
                                    name, base.name(), i + 1, b.ty().name()
                                ),
                            },
                            arg_span(i),
                        ));
                    }
                }
                Ok(Ty::Bool)
            }
            Sig::Temporal(ret) => {
                match func.name {
                    // extraction: the argument must carry temporal meaning
                    "year" | "month" | "day" => {
                        if !bound[0].ty().temporal() {
                            return Err(Diagnostic::new(
                                format!(
                                    "{}() needs a date or timestamp, this is {}",
                                    func.name, bound[0].ty().name()
                                ),
                                arg_span(0),
                            )
                            .with_hint("wrap plain values: date('2020-01-15'), date(days), timestamp(ms)"));
                        }
                    }
                    "hour" | "minute" | "second" => {
                        if !matches!(bound[0].ty(), Ty::Timestamp | Ty::Null) {
                            return Err(Diagnostic::new(
                                format!(
                                    "{}() needs a timestamp, this is {}",
                                    func.name, bound[0].ty().name()
                                ),
                                arg_span(0),
                            ));
                        }
                    }
                    // constructors accept text (ISO), their own type, or raw ints
                    "date" | "timestamp" => {
                        let t = bound[0].ty();
                        if !(t.temporal() || t == Ty::Text || t == Ty::Int) {
                            return Err(Diagnostic::new(
                                format!("{}() cannot convert {}", func.name, t.name()),
                                arg_span(0),
                            ));
                        }
                    }
                    "strftime" => {
                        if !bound[0].ty().coerces_to(Ty::Text) {
                            return Err(Diagnostic::new(
                                format!(
                                    "strftime() needs a format string first, this is {}",
                                    bound[0].ty().name()
                                ),
                                arg_span(0),
                            ));
                        }
                        if !bound[1].ty().temporal() {
                            return Err(Diagnostic::new(
                                format!(
                                    "strftime() needs a date or timestamp, this is {}",
                                    bound[1].ty().name()
                                ),
                                arg_span(1),
                            ));
                        }
                    }
                    _ => {}
                }
                Ok(ret)
            }
            Sig::SameAsFirst => {
                // if/case: value type comes from the first value position
                let ret = match func.name {
                    "if" => bound[1].ty(),
                    "case" => bound[1].ty(),
                    _ => bound[0].ty(),
                };
                Ok(ret)
            }
        }
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn binary_type(&self, op: BinOp, l: &Bound, r: &Bound, span: Span) -> Result<Ty, Diagnostic> {
        use BinOp::*;
        match op {
            Add | Sub | Mul | Div | Mod => {
                if !l.ty().numeric() || !r.ty().numeric() {
                    return Err(Diagnostic::new(
                        format!(
                            "arithmetic needs numbers, got {} and {}",
                            l.ty().name(), r.ty().name()
                        ),
                        span,
                    )
                    .with_hint("to join text use '||' or concat()"));
                }
                // SQLite semantics: int/int stays Int (truncating division)
                Ok(if l.ty() == Ty::Float || r.ty() == Ty::Float { Ty::Float } else { Ty::Int })
            }
            Eq | Ne | Lt | Le | Gt | Ge => {
                if !(l.ty().coerces_to(r.ty()) || r.ty().coerces_to(l.ty())) {
                    return Err(Diagnostic::new(
                        format!("cannot compare {} with {}", l.ty().name(), r.ty().name()),
                        span,
                    ));
                }
                Ok(Ty::Bool)
            }
            And | Or => {
                for side in [l, r] {
                    if !matches!(side.ty(), Ty::Bool | Ty::Null) {
                        return Err(Diagnostic::new(
                            format!(
                                "'{}' needs boolean operands, got {}",
                                if op == And { "and" } else { "or" },
                                side.ty().name()
                            ),
                            span,
                        ));
                    }
                }
                Ok(Ty::Bool)
            }
        }
    }
}

#[cfg_attr(feature = "small", optimize(size))]
pub fn contains_aggregate(b: &Bound) -> bool {
    match b {
        Bound::Call { func, args, .. } => {
            func.kind == FuncKind::Aggregate || args.iter().any(contains_aggregate)
        }
        Bound::Unary { expr, .. } => contains_aggregate(expr),
        Bound::Binary { lhs, rhs, .. } => contains_aggregate(lhs) || contains_aggregate(rhs),
        _ => false,
    }
}

#[cfg_attr(feature = "small", optimize(size))]
fn default_name(e: &Expr, i: usize) -> String {
    match e {
        Expr::Column(name, _) => name.clone(),
        Expr::Call { name, .. } => name.clone(),
        _ => format!("column{}", i + 1),
    }
}

// ---------------- SQLite compatibility, at bind time ----------------
//
// What SQLite does with dynamic typing, done once per statement: a literal
// compared with a typed expression takes that type (its affinity), casts and
// char() of literals fold, typeof() is known from the type. The executor only
// sees typed comparisons against literals, the shapes its fast paths and the
// mask cache know.

/// LIKE … ESCAPE: an escaped `%` or `_` stands in the pattern as one of these
/// private-use characters, which match only the literal character.
pub const LIKE_LIT_PCT: char = '\u{E025}';
pub const LIKE_LIT_US: char = '\u{E05F}';

#[cfg_attr(feature = "small", optimize(size))]
fn is_literal(b: &Bound) -> bool {
    matches!(b, Bound::Number(..) | Bound::Str(_) | Bound::Null)
}

#[cfg_attr(feature = "small", optimize(size))]
fn comparable(a: Ty, b: Ty) -> bool {
    a.coerces_to(b) || b.coerces_to(a)
}

#[cfg_attr(feature = "small", optimize(size))]
fn call(name: &str, args: Vec<Bound>, ty: Ty) -> Bound {
    Bound::Call { func: lookup_func(name).expect("registered"), args, ty }
}

/// Text that spells a number, as that number (SQLite's numeric affinity).
#[cfg_attr(feature = "small", optimize(size))]
fn sql_number(s: &str) -> Option<Bound> {
    let t = s.trim();
    if !t.bytes().any(|c| c.is_ascii_digit()) || !t.bytes().all(|c| c.is_ascii_digit() || b"+-.eE".contains(&c)) {
        return None;
    }
    if let Ok(i) = t.parse::<i64>() {
        return Some(Bound::Number(i as f64, false));
    }
    t.parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| Bound::Number(f, true))
}

/// A number as SQLite writes it as text: `2`, `2.5`, `2.0`.
#[cfg_attr(feature = "small", optimize(size))]
fn number_text(n: f64, is_float: bool) -> String {
    if is_float && n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{n:.1}")
    } else {
        format!("{n}")
    }
}

/// An expression as text, the way SQLite would match or compare it.
#[cfg_attr(feature = "small", optimize(size))]
fn as_text(e: Bound) -> Bound {
    match e {
        Bound::Number(n, f) => Bound::Str(number_text(n, f)),
        e => match e.ty() {
            Ty::Date => call("strftime", vec![Bound::Str("%Y-%m-%d".into()), e], Ty::Text),
            Ty::Timestamp => call("strftime", vec![Bound::Str("%Y-%m-%d %H:%M:%S".into()), e], Ty::Text),
            Ty::Bool => call("text", vec![call("int", vec![e], Ty::Int)], Ty::Text),
            _ => call("text", vec![e], Ty::Text),
        },
    }
}

/// What a literal becomes compared with an expression of type `want`; Err
/// for text no number equals (text sorts after every number).
#[cfg_attr(feature = "small", optimize(size))]
fn loosen(want: Ty, lit: &Bound) -> Result<Bound, ()> {
    match (want, lit) {
        (Ty::Int | Ty::Float, Bound::Str(s)) => sql_number(s).ok_or(()),
        (Ty::Date, Bound::Str(s)) => facetful_format::time::parse_date(s.trim()).map(|d| Bound::Number(d as f64, false)).ok_or(()),
        (Ty::Timestamp, Bound::Str(s)) => parse_when(s).map(|ms| Bound::Number(ms as f64, false)).ok_or(()),
        (Ty::Text, Bound::Number(n, f)) => Ok(Bound::Str(number_text(*n, *f))),
        _ => Ok(lit.clone()),
    }
}

/// `e` against a literal it can never equal: TRUE (`truth`) or FALSE, and
/// NULL where `e` is NULL (`e = e` / `e <> e`).
#[cfg_attr(feature = "small", optimize(size))]
fn constant_unless_null(e: Bound, truth: bool) -> Bound {
    let op = if truth { BinOp::Eq } else { BinOp::Ne };
    Bound::Binary { op, lhs: Box::new(e.clone()), rhs: Box::new(e), ty: Ty::Bool }
}

/// A bool compared with a number compares as the number it is (0 or 1).
#[cfg_attr(feature = "small", optimize(size))]
fn numeric_bool(e: Bound) -> Bound {
    if e.ty() == Ty::Bool { call("int", vec![e], Ty::Int) } else { e }
}

/// For incompatible types, try converting a literal to the type of the
/// other operand. Return None when no conversion applies.
#[cfg_attr(feature = "small", optimize(size))]
#[cfg_attr(feature = "facet-base", inline(never))]
fn loosen_cmp(op: BinOp, l: &Bound, r: &Bound) -> Option<Bound> {
    let (e, lit, op) = if is_literal(r) && !is_literal(l) {
        (l, r, op)
    } else if is_literal(l) && !is_literal(r) {
        let m = match op {
            BinOp::Lt => BinOp::Gt,
            BinOp::Le => BinOp::Ge,
            BinOp::Gt => BinOp::Lt,
            BinOp::Ge => BinOp::Le,
            o => o,
        };
        (r, l, m)
    } else {
        return None;
    };
    let e = numeric_bool(e.clone());
    match loosen(e.ty(), lit) {
        Ok(lit) if comparable(e.ty(), lit.ty()) => {
            Some(Bound::Binary { op, lhs: Box::new(e), rhs: Box::new(lit), ty: Ty::Bool })
        }
        Ok(_) => None,
        Err(()) => Some(constant_unless_null(e, matches!(op, BinOp::Ne | BinOp::Lt | BinOp::Le))),
    }
}

/// SQLite's date-time text: `YYYY-MM-DD`, optionally `[ T]HH:MM[:SS[.f…]]`
/// and `Z` or `±HH:MM`, as ms since the epoch (UTC).
#[cfg_attr(feature = "small", optimize(size))]
pub(crate) fn parse_when(s: &str) -> Option<i64> {
    let s = s.trim();
    if !s.is_ascii() {
        return None;
    }
    let s = s.strip_suffix(['Z', 'z']).unwrap_or(s);
    let (s, off) = match s.len().checked_sub(6).filter(|&i| i > 10) {
        Some(i) if matches!(s.as_bytes()[i], b'+' | b'-') && s.as_bytes()[i + 3] == b':' => {
            let (h, m): (i64, i64) = (s[i + 1..i + 3].parse().ok()?, s[i + 4..].parse().ok()?);
            let sign = if s.as_bytes()[i] == b'-' { -1 } else { 1 };
            (&s[..i], sign * (h * 60 + m) * 60_000)
        }
        _ => (s, 0),
    };
    let (s, frac) = if s.len() > 19 && s.as_bytes()[19] == b'.' {
        let f = &s[20..];
        if f.is_empty() || !f.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        (&s[..19], format!("{:0<3}", &f[..f.len().min(3)]).parse::<i64>().ok()?)
    } else {
        (s, 0)
    };
    Some(facetful_format::time::parse_timestamp(s)? + frac - off)
}

/// `'now'` or date-time text, as ms since the epoch.
#[cfg_attr(feature = "small", optimize(size))]
fn when(s: &str) -> Option<i64> {
    if s.trim().eq_ignore_ascii_case("now") {
        Some(crate::now_ms())
    } else {
        parse_when(s)
    }
}

/// The SQLite-shaped calls, rewritten before their signature is checked:
/// Ok(args) to carry on with, or Err(the whole call's replacement).
#[cfg_attr(feature = "small", optimize(size))]
fn sqlite_call(
    func: &'static FuncDef,
    mut args: Vec<Bound>,
    exprs: &[Expr],
    span: Span,
) -> Result<Result<Vec<Bound>, Bound>, Diagnostic> {
    let arg_err = |i: usize, what: &str| Diagnostic::new(format!("{}() {what}", func.name), exprs.get(i).map_or(span, |e| e.span()));
    match func.name {
        // x IN (literals of other types): each converted; one no value of
        // x's type can equal drops out
        "in" if !is_literal(&args[0]) => {
            let needle = numeric_bool(args[0].clone());
            let want = needle.ty();
            let mut kept = vec![needle];
            for a in &args[1..] {
                if comparable(want, a.ty()) || !is_literal(a) {
                    kept.push(a.clone());
                } else if let Ok(l) = loosen(want, a) {
                    kept.push(l);
                }
            }
            if kept.len() == 1 {
                return Ok(Err(constant_unless_null(kept.swap_remove(0), false)));
            }
            Ok(Ok(kept))
        }
        "between" if !is_literal(&args[0]) => {
            let x = core::mem::replace(&mut args[0], Bound::Null);
            args[0] = numeric_bool(x);
            let want = args[0].ty();
            for i in 1..3 {
                if comparable(want, args[i].ty()) || !is_literal(&args[i]) {
                    continue;
                }
                match loosen(want, &args[i]) {
                    Ok(l) => args[i] = l,
                    // text is above every number: x >= it never holds, x <= it always does
                    Err(()) if i == 1 => return Ok(Err(constant_unless_null(args.swap_remove(0), false))),
                    Err(()) if comparable(want, args[1].ty()) => {
                        let lo = args.swap_remove(1);
                        let x = args.swap_remove(0);
                        return Ok(Err(Bound::Binary { op: BinOp::Ge, lhs: Box::new(x), rhs: Box::new(lo), ty: Ty::Bool }));
                    }
                    Err(()) => {}
                }
            }
            Ok(Ok(args))
        }
        // a number (or date) matches as its text; ESCAPE folds into the pattern
        "like" | "glob" => {
            if !matches!(args[0].ty(), Ty::Text | Ty::Null) {
                args[0] = as_text(args[0].clone());
            }
            if let Bound::Number(n, f) = args[1] {
                args[1] = Bound::Str(number_text(n, f));
            }
            if args.len() == 3 {
                let (Bound::Str(p), Bound::Str(esc)) = (&args[1], &args[2]) else {
                    return Err(arg_err(2, "escape needs a literal pattern and a literal escape character"));
                };
                let mut ec = esc.chars();
                let (Some(e), None) = (ec.next(), ec.next()) else {
                    return Err(arg_err(2, "escape must be one character"));
                };
                let mut out = String::with_capacity(p.len());
                let mut it = p.chars();
                while let Some(c) = it.next() {
                    out.push(if c != e {
                        c
                    } else {
                        match it.next() {
                            Some('%') => LIKE_LIT_PCT,
                            Some('_') => LIKE_LIT_US,
                            Some(x) => x,
                            None => c,
                        }
                    });
                }
                args.truncate(1);
                args.push(Bound::Str(out));
            }
            Ok(Ok(args))
        }
        // casts of literals fold, the way SQLite casts
        "int" | "float" | "text" | "numeric" if is_literal(&args[0]) => {
            let num = |n: f64| match func.name {
                "int" => Bound::Number(n.trunc(), false),
                "float" => Bound::Number(n, true),
                _ => Bound::Number(n, n.fract() != 0.0),
            };
            Ok(Err(match (&args[0], func.name) {
                (Bound::Null, _) => Bound::Null,
                (Bound::Str(s), "text") => Bound::Str(s.clone()),
                (Bound::Number(n, f), "text") => Bound::Str(number_text(*n, *f)),
                (Bound::Str(s), _) => match sql_number(s) {
                    Some(Bound::Number(n, _)) => num(n),
                    _ => Bound::Null,
                },
                (Bound::Number(n, _), _) => num(*n),
                _ => unreachable!("a literal"),
            }))
        }
        // a date or timestamp as text is how SQLite stores it: ISO
        "text" if matches!(args[0].ty(), Ty::Date | Ty::Timestamp) => {
            let fmt = if args[0].ty() == Ty::Date { "%Y-%m-%d" } else { "%Y-%m-%d %H:%M:%S" };
            let x = args.swap_remove(0);
            Ok(Err(call("strftime", vec![Bound::Str(fmt.into()), x], Ty::Text)))
        }
        // cast(x as numeric): a number stays as it is, anything else is a float
        "numeric" => Ok(Err(match args[0].ty() {
            Ty::Int | Ty::Float | Ty::Date | Ty::Timestamp => args.swap_remove(0),
            _ => call("float", args, Ty::Float),
        })),
        "char" => {
            let mut out = String::new();
            for (i, a) in args.iter().enumerate() {
                match a {
                    Bound::Number(n, false) if *n >= 0.0 && char::from_u32(*n as u32).is_some() => {
                        out.push(char::from_u32(*n as u32).expect("checked"))
                    }
                    _ => return Err(arg_err(i, "takes literal code points")),
                }
            }
            Ok(Err(Bound::Str(out)))
        }
        "typeof" => {
            let name = match args[0].ty() {
                Ty::Int | Ty::Bool => "integer",
                Ty::Float => "real",
                Ty::Text | Ty::Date | Ty::Timestamp => "text",
                Ty::Null => return Ok(Err(Bound::Str("null".into()))),
            };
            let x = args.swap_remove(0);
            let isnull = call("isnull", vec![x], Ty::Bool);
            Ok(Err(call("case", vec![isnull, Bound::Str("null".into()), Bound::Str(name.into())], Ty::Text)))
        }
        // date('now'), date('2020-01-02 10:00'): read once, here
        "date" | "timestamp" => {
            // date() of a date, timestamp() of a timestamp: the value itself
            // (a date facet groups by date(column)), so the column
            // stays a plain column for grouping and filtering
            let same = if func.name == "date" { Ty::Date } else { Ty::Timestamp };
            if args[0].ty() == same {
                return Ok(Err(args.swap_remove(0)));
            }
            if let Bound::Str(s) = &args[0] {
                let Some(ms) = when(s) else { return Ok(Err(Bound::Null)) };
                let v = if func.name == "date" { ms.div_euclid(facetful_format::time::MS_PER_DAY) } else { ms };
                args[0] = Bound::Number(v as f64, false);
            }
            Ok(Ok(args))
        }
        // strftime(fmt, text): the text read as a timestamp
        "strftime" => {
            match &args[1] {
                Bound::Str(s) => match when(s) {
                    Some(ms) => args[1] = call("timestamp", vec![Bound::Number(ms as f64, false)], Ty::Timestamp),
                    None => return Ok(Err(Bound::Null)),
                },
                b if b.ty() == Ty::Text => {
                    let x = args.remove(1);
                    args.push(call("timestamp", vec![x], Ty::Timestamp));
                }
                _ => {}
            }
            Ok(Ok(args))
        }
        _ => Ok(Ok(args)),
    }
}
