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
    Bool(bool),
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
            Bound::Bool(_) => Ty::Bool,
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
            Bound::Bool(b) => out.push(if *b { 'T' } else { 'f' }),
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
    /// which groups come out: a condition over aggregates and group keys
    pub having: Option<Bound>,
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
    // DuckDB's: the first in row order that is not NULL
    FuncDef { name: "any_value", kind: FuncKind::Aggregate, arity: (1, Some(1)), sig: Sig::SameAsFirst },
    FuncDef { name: "median", kind: FuncKind::Aggregate, arity: (1, Some(1)), sig: Sig::NumericToFloat },
    FuncDef { name: "stddev", kind: FuncKind::Aggregate, arity: (1, Some(1)), sig: Sig::NumericToFloat },
    FuncDef { name: "string_agg", kind: FuncKind::Aggregate, arity: (1, Some(2)), sig: Sig::Any(Ty::Text) },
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
    // concat() skips NULLs; `||` is NULL when either side is
    FuncDef { name: "concat", kind: FuncKind::Scalar, arity: (1, None), sig: Sig::TextToText },
    FuncDef { name: "||", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::TextToText },
    FuncDef { name: "greatest", kind: FuncKind::Scalar, arity: (1, None), sig: Sig::SameAsFirst },
    FuncDef { name: "least", kind: FuncKind::Scalar, arity: (1, None), sig: Sig::SameAsFirst },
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
    FuncDef { name: "quarter", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Temporal(Ty::Int) },
    // 0 = Sunday
    FuncDef { name: "dayofweek", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Temporal(Ty::Int) },
    FuncDef { name: "weekday", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Temporal(Ty::Int) },
    FuncDef { name: "date_trunc", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::Temporal(Ty::Timestamp) },
    // date_part('year', d) becomes year(d) as it binds
    FuncDef { name: "date_part", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::Temporal(Ty::Int) },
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
    FuncDef { name: "ilike", kind: FuncKind::Scalar, arity: (2, Some(3)), sig: Sig::ComparableToBool },
    // glob(x, pattern): case-sensitive, `*` `?` `[a-z]` `[!…]` (eval.rs)
    FuncDef { name: "glob", kind: FuncKind::Scalar, arity: (2, Some(2)), sig: Sig::ComparableToBool },
    // $checked(value, source, what[, low, high]): `value`, and an error when it is
    // NULL (or out of range) where `source` is not. `$` keeps it out of SQL
    FuncDef { name: "$checked", kind: FuncKind::Scalar, arity: (3, Some(5)), sig: Sig::Any(Ty::Null) },
    // the row's position in its table, from 0: what `rowid` binds to
    FuncDef { name: "rowid", kind: FuncKind::Scalar, arity: (0, Some(0)), sig: Sig::Any(Ty::Int) },
    // folded at bind time (see `rewrite_call`); never reach the executor
    FuncDef { name: "chr", kind: FuncKind::Scalar, arity: (1, None), sig: Sig::Any(Ty::Text) },
    FuncDef { name: "typeof", kind: FuncKind::Scalar, arity: (1, Some(1)), sig: Sig::Any(Ty::Text) },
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
                // a select alias in WHERE reads as its expression (a column of
                // the same name wins)
                let e = &self.where_aliases(e, &q.select);
                // bind permissively so the WHERE-specific message below wins
                let b = self.bind(e, true)?;
                if contains_aggregate(&b) {
                    return Err(Diagnostic::new(
                        "aggregate functions are not allowed in WHERE",
                        e.span(),
                    )
                    .with_hint("a condition on groups goes in HAVING, after GROUP BY")
                    .users());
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
        // no FROM: the one row is the table's first (one empty row)
        let filter = if q.no_from {
            let first = Bound::Binary {
                op: BinOp::Eq,
                lhs: Box::new(Bound::Call { func: lookup_func("rowid").expect("registered"), args: Vec::new(), ty: Ty::Int }),
                rhs: Box::new(Bound::Number(0.0, false)),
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
        let mut starred = Vec::new(); // what `*` stands for
        for (i, item) in q.select.iter().enumerate() {
            // `*` expands to every table column, in schema order
            if let Expr::Star(sp) = &item.expr {
                for (name, sp) in &item.exclude {
                    if !self.schema.columns.iter().any(|c| c.name.eq_ignore_ascii_case(name)) {
                        return Err(self.unknown_column(name, *sp));
                    }
                }
                for c in &self.schema.columns {
                    if item.exclude.iter().any(|(n, _)| n.eq_ignore_ascii_case(&c.name)) {
                        continue;
                    }
                    let e = Expr::Column(c.name.clone(), *sp);
                    let b = self.bind(&e, true)?;
                    starred.push(b.clone());
                    select.push(BoundSelect { expr: b, name: c.name.clone(), aggregated: false });
                    select_spans.push(*sp);
                }
                continue;
            }
            // an item may use the aliases before it (`x + 1 as y, y * 2`)
            let e = self.where_aliases(&item.expr, &q.select[..i]);
            let b = self.bind(&e, true)?;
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
            // `select distinct *`: every column it selects
            if let Expr::Star(_) = e {
                group_by.append(&mut starred);
                continue;
            }
            let b = match e {
                Expr::Column(name, span)
                    if !self.schema.columns.iter().any(|c| c.name.eq_ignore_ascii_case(name))
                        && select.iter().any(|s| s.name.eq_ignore_ascii_case(name)) =>
                {
                    let item = select.iter().find(|s| s.name.eq_ignore_ascii_case(name)).unwrap();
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

        // HAVING may name a select alias; one that is also a column reads as
        // the column only where the groups have it
        let having = match &q.having {
            Some(h) => {
                let grouped = |n: &str| {
                    let i = self.schema.columns.iter().position(|c| c.name.eq_ignore_ascii_case(n));
                    group_by.iter().any(|g| matches!(g, Bound::Column { index, .. } if Some(*index) == i))
                };
                // (an alias may read the aliases before it)
                let item = |i: usize| self.where_aliases(&q.select[i].expr, &q.select[..i]);
                let b = self.bind(&having_aliases(h, &q.select, &grouped, &item), true)?;
                if !matches!(b.ty(), Ty::Bool | Ty::Null) {
                    return Err(Diagnostic::new(format!("HAVING needs a boolean condition, this is {}", b.ty().name()), h.span()));
                }
                Some((b, h.span()))
            }
            None => None,
        };
        let is_aggregate = !q.group_by.is_empty() || having.is_some() || select.iter().any(|s| s.aggregated);
        let ungrouped = |name: &str, span: Span| {
            Diagnostic::new(format!("'{name}' must appear in GROUP BY or be inside an aggregate function"), span).users()
        };
        if let Some((b, span)) = &having {
            if !of_groups(b, &group_by) {
                return Err(ungrouped("a column in HAVING", *span));
            }
        }
        if is_aggregate {
            for (bound, span) in select.iter().zip(&select_spans) {
                // bound comparison — Bound carries no spans, so `country` in the
                // select list equals `country` in GROUP BY
                // a constant (`select 'x', count(*)`) is the same in every group
                if !of_groups(&bound.expr, &group_by) {
                    return Err(ungrouped(&bound.name, *span));
                }
            }
        }

        let mut order_by = Vec::new();
        for o in &q.order_by {
            // ORDER BY may reference select aliases or positions (1-based), like SQL
            let b = match &o.expr {
                Expr::Column(name, sp) if select.iter().any(|s| s.name.eq_ignore_ascii_case(name)) => {
                    // an alias before a column of its name (`n * 2 as n, n`)
                    let of = |b: &Bound| matches!(b, Bound::Column { index, .. } if self.schema.columns[*index].name.eq_ignore_ascii_case(name));
                    let named = || select.iter().filter(|s| s.name.eq_ignore_ascii_case(name)).map(|s| &s.expr);
                    let mut aliased = named().filter(|e| !of(e));
                    let first = aliased.next();
                    if aliased.any(|e| Some(e) != first) {
                        return Err(Diagnostic::new(format!("two select items are called '{name}'"), *sp));
                    }
                    first.or(named().next()).expect("named").clone()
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
                // inside an expression a column comes before an alias of its name
                e => self.bind(&self.where_aliases(e, &q.select), true)?,
            };
            if is_aggregate && !of_groups(&b, &group_by) {
                // which DuckDB allows after DISTINCT
                let mut d = ungrouped("an ORDER BY column", o.expr.span());
                d.unsupported = true;
                return Err(d);
            }
            // whether it is NULL, true first
            if o.nulls_first {
                order_by.push((call("int", vec![call("isnull", vec![b.clone()], Ty::Bool)], Ty::Int), SortDir::Desc));
            }
            order_by.push((b, o.dir));
        }

        Ok(BoundQuery {
            select,
            filter,
            group_by,
            having: having.map(|h| h.0),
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
            Expr::Bool(b, _) => Ok(Bound::Bool(*b)),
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
            // `-5` is a literal: it folds, types and compares as one
            Expr::Unary { op: UnOp::Neg, expr, .. } if matches!(**expr, Expr::Number(..)) => match **expr {
                Expr::Number(n, f, _) => Ok(Bound::Number(-n, f)),
                _ => unreachable!(),
            },
            Expr::Binary { op, lhs, rhs, span } if op.is_cmp() || matches!(op, BinOp::And | BinOp::Or) => {
                let mut l = self.bind(lhs, allow_aggregate)?;
                let mut r = self.bind(rhs, allow_aggregate)?;
                // a date beside a timestamp is its midnight
                if op.is_cmp() {
                    (l, r) = (plain_number(l), plain_number(r));
                    match (l.ty(), r.ty()) {
                        (Ty::Date, Ty::Timestamp) => l = call("timestamp", vec![l], Ty::Timestamp),
                        (Ty::Timestamp, Ty::Date) => r = call("timestamp", vec![r], Ty::Timestamp),
                        _ => {}
                    }
                }
                if op.is_cmp() && !comparable(l.ty(), r.ty())
                {
                    #[cfg(feature = "facet-base")]
                    if self.facets_only {
                        return Err(Diagnostic::new("comparison needs coercion", *span));
                    }
                    if let Some(b) = loosen_cmp(*op, &l, &r).map_err(|e| Diagnostic::new(e, *span))? {
                        return Ok(b);
                    }
                }
                // `flag = true` is flag, `flag = false` is NOT flag
                if let (BinOp::Eq | BinOp::Ne, Ty::Bool, Ty::Bool) = (op, l.ty(), r.ty()) {
                    let (e, lit) = match (&l, &r) {
                        (e, Bound::Bool(b)) | (Bound::Bool(b), e) => (Some(e.clone()), *b),
                        _ => (None, true),
                    };
                    if let Some(e) = e {
                        return Ok(if lit == (*op == BinOp::Eq) { e } else { Bound::Unary { op: UnOp::Not, expr: Box::new(e), ty: Ty::Bool } });
                    }
                }
                let ty = self.binary_type(*op, &l, &r, *span)?;
                Ok(Bound::Binary { op: *op, lhs: Box::new(l), rhs: Box::new(r), ty })
            }
            #[cfg(feature = "facet-base")]
            Expr::Unary { .. } | Expr::Binary { .. } if self.facets_only => Err(Diagnostic::new("needs general binding", e.span())),
            Expr::Unary { .. } | Expr::Binary { .. } => self.bind_general(e, allow_aggregate),
            Expr::Call { name, args, .. } if matches!(name.as_str(), "cast" | "try_cast") && args.len() == 2 => {
                #[cfg(feature = "facet-base")]
                if self.facets_only {
                    return Err(Diagnostic::new("cast needs general binding", e.span()));
                }
                self.bind_general(e, allow_aggregate)
            }
            Expr::Call { name, args, span } => match other_spelling(name, args, *span) {
                Some(e) => self.bind(&e, allow_aggregate),
                None => self.bind_call(name, args, *span, allow_aggregate),
            },
        }
    }

    /// Arithmetic, NOT and casts: what no facet needs, so not in Base.
    #[cfg_attr(feature = "facet-base", inline(never))]
    #[cfg_attr(feature = "small", optimize(size))]
    fn bind_general(&self, e: &Expr, allow_aggregate: bool) -> Result<Bound, Diagnostic> {
        match e {
            Expr::Unary { op, expr, span } => {
                let b = self.bind(expr, allow_aggregate)?;
                // `-5` is a literal: it folds, types and compares as one
                if let (UnOp::Neg, Bound::Number(n, f)) = (op, &b) {
                    return Ok(Bound::Number(-n, *f));
                }
                if let (UnOp::Neg, Some(Bound::Number(n, _))) = (op, double_literal(&b)) {
                    return Ok(double(-n));
                }
                let ty = match op {
                    UnOp::Neg => {
                        if !b.ty().numeric() || matches!(b.ty(), Ty::Date | Ty::Timestamp) {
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
                let small = if *op == UnOp::Neg { widest(&[&b]) } else { f64::INFINITY };
                Ok(in_type(Bound::Unary { op: *op, expr: Box::new(b), ty }, small))
            }
            Expr::Binary { op, lhs, rhs, span } => {
                let l = self.bind(lhs, allow_aggregate)?;
                let r = self.bind(rhs, allow_aggregate)?;
                let ty = self.binary_type(*op, &l, &r, *span)?;
                // `//` divides whole numbers; with a float on either side it is
                // `/`, but still NULL over zero
                // (and so is a decimal, `2.5 % n`; a double's `%` is NaN)
                let r = match (op, ty) {
                    (BinOp::IntDiv, Ty::Float) => call("nullif", vec![r, Bound::Number(0.0, true)], Ty::Float),
                    (BinOp::Mod, Ty::Float) => match (is_decimal(&l), is_decimal(&r)) {
                        (Some(true), Some(true)) => call("nullif", vec![r, Bound::Number(0.0, true)], Ty::Float),
                        (Some(false), _) | (_, Some(false)) => r,
                        _ => return Err(Diagnostic::new("% of a decimal is not supported here", *span)),
                    },
                    _ => r,
                };
                let small = if ty == Ty::Int && !l.ty().temporal() { widest(&[&l, &r]) } else { f64::INFINITY };
                if small.is_finite() {
                    if let Some(sum) = literal_sum(*op, &l, &r) {
                        return if sum.abs() <= INT32 {
                            Ok(Bound::Number(sum, false))
                        } else {
                            Err(Diagnostic::new("whole-number arithmetic went past 32 bits", *span))
                        };
                    }
                }
                let op = if *op == BinOp::IntDiv { BinOp::Div } else { *op };
                Ok(in_type(Bound::Binary { op, lhs: Box::new(l), rhs: Box::new(r), ty }, small))
            }
            Expr::Call { name, args, span } if matches!(name.as_str(), "cast" | "try_cast") && args.len() == 2 => {
                let x = self.bind(&args[0], allow_aggregate)?;
                let Expr::Str(ty, _) = &args[1] else { return Err(Diagnostic::new("cast needs a type", *span)) };
                bind_cast(x, ty, name == "cast").map_err(|(e, users)| {
                    let d = Diagnostic::new(e, args[0].span());
                    if users { d.users() } else { d }
                })
            }
            _ => unreachable!("bind() sends nothing else here"),
        }
    }

    /// `e` with each name that is no column but a select alias replaced by
    /// the aliased expression (as WHERE and later select items read aliases).
    #[cfg_attr(feature = "small", optimize(size))]
    fn where_aliases(&self, e: &Expr, select: &[crate::sql::ast::SelectItem]) -> Expr {
        let map = |x: &Expr| self.where_aliases(x, select);
        match e {
            Expr::Column(name, _)
                if !self.schema.columns.iter().any(|c| c.name.eq_ignore_ascii_case(name)) && name != "rowid" =>
            {
                // of two alike, the last
                match select.iter().rposition(|i| i.alias.as_ref().is_some_and(|a| a.eq_ignore_ascii_case(name))) {
                    // which may read the aliases before it in turn
                    Some(i) => self.where_aliases(&select[i].expr, &select[..i]),
                    None => e.clone(),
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

    /// Column names match whatever their case (`select type` reads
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
        if let Some(h) = &mut out.having {
            walk(h, &fix, &mut changed);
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
        let cols = &self.schema.columns;
        let at = cols.iter().position(|c| c.name == name).or_else(|| {
            // an alias spelled alike kept canonical_names off it
            let mut hits = (0..cols.len()).filter(|&i| cols[i].name.eq_ignore_ascii_case(name));
            hits.next().filter(|_| hits.next().is_none())
        });
        match at {
            Some(index) => {
                Ok(Bound::Column { index, ty: Ty::of_column(self.schema.columns[index].ty) })
            }
            // the row id, when no column has the name
            None if name == "rowid" => {
                Ok(Bound::Call { func: lookup_func("rowid").expect("registered"), args: Vec::new(), ty: Ty::Int })
            }
            None => Err(self.unknown_column(name, span)),
        }
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn unknown_column(&self, name: &str, span: Span) -> Diagnostic {
        let d = Diagnostic::new(format!("unknown column '{name}'"), span);
        if matches!(name, "current_date" | "current_timestamp" | "current_time" | "localtime" | "localtimestamp") {
            return d;
        }
        // (a qualified name left as it was: DuckDB knows what it means)
        if name.contains('.') {
            return d;
        }
        let d = d.users();
        match suggest(name, self.schema.columns.iter().map(|c| c.name.as_str())) {
            Some(s) => d.with_hint(format!("did you mean '{s}'?")),
            None => d,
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
        let mut bound_args = match rewrite_call(func, bound_args, args, span)? {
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
        if matches!(func.name, "group_concat" | "string_agg")
            && bound_args.len() == 2
            && !matches!(bound_args[1], Bound::Str(_))
        {
            return Err(Diagnostic::new(
                "the separator must be a text literal",
                args[1].span(),
            ));
        }
        // every branch as the common type, so none is cut to the first one's
        if ty == Ty::Float && matches!(func.name, "coalesce" | "ifnull" | "greatest" | "least" | "case" | "if") {
            for (i, b) in bound_args.iter_mut().enumerate() {
                if b.ty() == Ty::Int && is_value_arg(func.name, i, args.len()) {
                    *b = match core::mem::replace(b, Bound::Null) {
                        Bound::Number(n, _) => Bound::Number(n, true),
                        b => call("float", vec![b], Ty::Float),
                    };
                }
            }
        }
        let what = match func.name {
            "sqrt" | "ln" => format!("{name}() has no value for"),
            "date" | "timestamp" if bound_args[0].ty() == Ty::Text => format!("cannot read as a {name}:"),
            "abs" if ty == Ty::Int => {
                let small = widest(&[&bound_args[0]]);
                return Ok(in_type(Bound::Call { func, args: bound_args, ty }, small));
            }
            _ => return Ok(Bound::Call { func, args: bound_args, ty }),
        };
        let source = bound_args[0].clone();
        Ok(checked(Bound::Call { func, args: bound_args, ty }, source, &what, None))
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
                if func.name == "median" && bound[0].ty() == Ty::Float && is_decimal(&bound[0]) != Some(false) {
                    return Err(Diagnostic::new("the median of a decimal is rounded to its scale, which is not supported here", arg_span(0)));
                }
                let mut widest = Ty::Int;
                for (i, b) in bound.iter().enumerate() {
                    if !b.ty().numeric() || matches!(b.ty(), Ty::Date | Ty::Timestamp) {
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
                if func.name == "substr" {
                    for (i, b) in bound.iter().enumerate().skip(1) {
                        if !matches!(b.ty(), Ty::Int | Ty::Null) {
                            return Err(Diagnostic::new("substr() counts in whole numbers", arg_span(i)));
                        }
                    }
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
                    "year" | "month" | "day" | "quarter" | "dayofweek" | "weekday" | "hour" | "minute" | "second" => {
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
                    "date_trunc" => {
                        const UNITS: &[&str] = &["year", "quarter", "month", "week", "day", "hour", "minute", "second"];
                        if !matches!(&bound[0], Bound::Str(u) if UNITS.contains(&u.as_str())) {
                            return Err(Diagnostic::new("date_trunc() needs a unit first", arg_span(0))
                                .with_hint("'year', 'quarter', 'month', 'week', 'day', 'hour', 'minute' or 'second'"));
                        }
                        if !bound[1].ty().temporal() {
                            return Err(Diagnostic::new(
                                format!("date_trunc() needs a date or timestamp, this is {}", bound[1].ty().name()),
                                arg_span(1),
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
                        if let Bound::Str(f) = &bound[0] {
                            let mut it = f.chars();
                            while let Some(c) = it.next() {
                                if c == '%' && !matches!(it.next(), Some('Y' | 'm' | 'd' | 'H' | 'M' | 'S' | 'y' | 'j' | 'b' | 'B' | '%')) {
                                    return Err(Diagnostic::new("strftime() formats with %Y %m %d %H %M %S %y %j %b %B", arg_span(0)));
                                }
                            }
                        } else if !matches!(bound[0].ty(), Ty::Null) {
                            return Err(Diagnostic::new("strftime() needs its format as a literal", arg_span(0)));
                        }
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
                if !matches!(func.name, "coalesce" | "ifnull" | "greatest" | "least" | "case" | "if" | "nullif") {
                    return Ok(bound[0].ty());
                }
                // the type every value fits: int widens to float, nothing else mixes
                let mut ret = Ty::Null;
                for (i, b) in bound.iter().enumerate() {
                    let t = b.ty();
                    if !is_value_arg(func.name, i, bound.len()) {
                        if !matches!(t, Ty::Bool | Ty::Null) {
                            return Err(Diagnostic::new(format!("a condition must be boolean, this is {}", t.name()), arg_span(i)));
                        }
                        continue;
                    }
                    ret = match (ret, t) {
                        (Ty::Null, t) => t,
                        (r, Ty::Null) => r,
                        (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int) => Ty::Float,
                        (r, t) if r == t => r,
                        (r, t) => {
                            return Err(Diagnostic::new(format!("{}() mixes {} and {}", func.name, r.name(), t.name()), arg_span(i)))
                        }
                    };
                }
                Ok(if func.name == "nullif" { bound[0].ty() } else { ret })
            }
        }
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn binary_type(&self, op: BinOp, l: &Bound, r: &Bound, span: Span) -> Result<Ty, Diagnostic> {
        use BinOp::*;
        match op {
            Add | Sub | Mul | Div | IntDiv | Mod => {
                // days added to a date, or between two
                match (op, l.ty(), r.ty()) {
                    (Add, Ty::Date, Ty::Int) | (Add, Ty::Int, Ty::Date) | (Sub, Ty::Date, Ty::Int) => return Ok(Ty::Date),
                    (Sub, Ty::Date, Ty::Date) => return Ok(Ty::Int),
                    (_, a, b) if [a, b].iter().any(|t| matches!(t, Ty::Date | Ty::Timestamp)) => {
                        return Err(Diagnostic::new(format!("no such arithmetic on {} and {}", a.name(), b.name()), span)
                            .with_hint("date + days, date - days and date - date work"));
                    }
                    _ => {}
                }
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
                // `/` is always a float; `//` and the rest stay whole on whole numbers
                Ok(if op == Div || l.ty() == Ty::Float || r.ty() == Ty::Float { Ty::Float } else { Ty::Int })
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

/// An expression over groups: made of GROUP BY expressions, aggregates and
/// constants.
#[cfg_attr(feature = "small", optimize(size))]
fn of_groups(b: &Bound, group_by: &[Bound]) -> bool {
    if group_by.contains(b) {
        return true;
    }
    match b {
        Bound::Column { .. } => false,
        Bound::Call { func, .. } if func.kind == FuncKind::Aggregate => true,
        Bound::Call { func, args, .. } => func.name != "rowid" && args.iter().all(|a| of_groups(a, group_by)),
        Bound::Unary { expr, .. } => of_groups(expr, group_by),
        Bound::Binary { lhs, rhs, .. } => of_groups(lhs, group_by) && of_groups(rhs, group_by),
        _ => true,
    }
}

/// HAVING with each select alias outside an aggregate call replaced by its
/// expression, except a name the groups have as a column.
#[cfg_attr(feature = "small", optimize(size))]
fn having_aliases(e: &Expr, select: &[crate::sql::ast::SelectItem], grouped: &dyn Fn(&str) -> bool, item: &dyn Fn(usize) -> Expr) -> Expr {
    let map = |x: &Expr| having_aliases(x, select, grouped, item);
    match e {
        Expr::Column(name, _) if !grouped(name) => select
            .iter()
            .rposition(|i| i.alias.as_ref().is_some_and(|a| a.eq_ignore_ascii_case(name)))
            .map_or_else(|| e.clone(), item),
        Expr::Call { name, .. } if FUNCS.iter().any(|f| f.name == name && f.kind == FuncKind::Aggregate) => e.clone(),
        Expr::Call { name, args, span } => Expr::Call { name: name.clone(), args: args.iter().map(map).collect(), span: *span },
        Expr::Unary { op, expr, span } => Expr::Unary { op: *op, expr: Box::new(map(expr)), span: *span },
        Expr::Binary { op, lhs, rhs, span } => {
            Expr::Binary { op: *op, lhs: Box::new(map(lhs)), rhs: Box::new(map(rhs)), span: *span }
        }
        _ => e.clone(),
    }
}

/// Whether argument `i` of `n` is a value the call may return, rather than a
/// condition of CASE / if().
fn is_value_arg(name: &str, i: usize, n: usize) -> bool {
    match name {
        "if" => i > 0,
        "case" => i % 2 == 1 || (i + 1 == n && n % 2 == 1),
        _ => true,
    }
}

// ---------------- DuckDB's typing, at bind time ----------------
//
// A literal compared with a typed expression takes that type where DuckDB's
// cast would, casts of literals fold, typeof() is known from the type. The
// executor only sees typed comparisons against literals, the shapes its fast
// paths and the mask cache know. The rule throughout: DuckDB's answer, or an
// error. Where the two would differ the statement is refused.

/// `value`, with an error at run time where it is NULL (or outside `range`)
/// and `source` is not.
#[cfg_attr(feature = "small", optimize(size))]
fn checked(value: Bound, source: Bound, what: &str, range: Option<(f64, f64)>) -> Bound {
    let ty = value.ty();
    let mut args = vec![value, source, Bound::Str(what.to_string())];
    if let Some((lo, hi)) = range {
        args.extend([Bound::Number(lo, false), Bound::Number(hi, false)]);
    }
    call("$checked", args, ty)
}

/// CAST(x AS ty), or TRY_CAST when not `strict`. An error says whether the
/// statement is wrong (true) or only beyond this engine.
#[cfg_attr(feature = "small", optimize(size))]
fn bind_cast(x: Bound, ty: &str, strict: bool) -> Result<Bound, (String, bool)> {
    let from = x.ty();
    let no = || Err((format!("cannot cast {} to {ty} here", from.name()), false));
    let range = match ty {
        "integer" => Some((-2147483648.0, 2147483647.0)),
        "smallint" => Some((-32768.0, 32767.0)),
        "tinyint" => Some((-128.0, 127.0)),
        _ => None,
    };
    let (func, to) = match ty {
        "bigint" | "integer" | "smallint" | "tinyint" => ("int", Ty::Int),
        "double" => ("float", Ty::Float),
        "varchar" => return if decimal_text(&x) { Err((DECIMAL_TEXT.into(), false)) } else if from == Ty::Null { Ok(call("text", vec![x], Ty::Text)) } else { Ok(as_text(x)) },
        "boolean" => {
            return match from {
                Ty::Bool => Ok(x),
                Ty::Null => Ok(Bound::Unary { op: UnOp::Not, expr: Box::new(Bound::Null), ty: Ty::Bool }),
                Ty::Int => Ok(Bound::Binary { op: BinOp::Ne, lhs: Box::new(x), rhs: Box::new(Bound::Number(0.0, false)), ty: Ty::Bool }),
                _ => no(),
            }
        }
        "date" => ("date", Ty::Date),
        _ => ("timestamp", Ty::Timestamp),
    };
    let what = format!("cannot cast to {ty}:");
    // NULL, with the type it was given
    let null = || {
        let v = call(func, vec![Bound::Null], to);
        if range.is_some() { checked(v, Bound::Null, &what, range) } else { v }
    };
    if from == Ty::Null {
        return Ok(null());
    }
    if matches!(to, Ty::Date | Ty::Timestamp) {
        if from == to {
            return Ok(x);
        }
        if !matches!(from, Ty::Date | Ty::Timestamp | Ty::Text) {
            return no();
        }
    } else if matches!(from, Ty::Date | Ty::Timestamp) {
        return no();
    }
    // a literal: now
    let folded = match (&x, to) {
        (Bound::Number(n, _), Ty::Int) => Some(Some(n.round())),
        // left to the executor: a double rounds half to even, a decimal
        // literal half away from zero, and folding would lose which it is
        (Bound::Number(n, _), Ty::Float) => Some(Some(*n)),
        (Bound::Str(s), Ty::Int) => Some(match sql_number(s) {
            Some(Bound::Number(n, _)) => Some(n.round()),
            _ => None,
        }),
        (Bound::Str(s), Ty::Float) => Some(match sql_number(s) {
            Some(Bound::Number(n, _)) => Some(n),
            _ => None,
        }),
        (Bound::Str(s), Ty::Date) => Some(parse_when(s).map(|ms| ms.div_euclid(facetful_format::time::MS_PER_DAY) as f64)),
        (Bound::Str(s), Ty::Timestamp) => Some(parse_when(s).map(|ms| ms as f64)),
        _ => None,
    };
    if let (Some(None), Bound::Str(s)) = (&folded, &x) {
        // text this does not read and DuckDB may, or finer than it holds
        if strict || odd_number(s) || odd_when(s) || (!matches!(to, Ty::Int | Ty::Float) && s.trim_start().starts_with(|c: char| c.is_ascii_digit())) {
            return Err((format!("{what} '{s}'"), false));
        }
    }
    if to == Ty::Timestamp && matches!(&x, Bound::Str(s) if finer_than_ms(s)) {
        return Err(("timestamps are held to the millisecond here".into(), false));
    }
    // held as a double: from 2^53 it may be a rounded one
    if to == Ty::Int && folded.flatten().is_some_and(|n| n.abs() >= TWO53) && !matches!(x, Bound::Number(n, false) if n.abs() == TWO53) {
        return Err(("whole numbers past 2^53 are not supported as literals here".into(), false));
    }
    if let Some(v) = folded {
        return match v.filter(|n| range.is_none_or(|(lo, hi)| (lo..=hi).contains(n))) {
            Some(n) if to == Ty::Float => Ok(double(n)),
            // the call says which type it is, where a bare number is a literal
            Some(n) if to == Ty::Int => Ok(match range {
                Some(_) => checked(Bound::Number(n, false), Bound::Null, &what, range),
                None => call(func, vec![Bound::Number(n, false)], to),
            }),
            Some(n) => Ok(call(func, vec![Bound::Number(n, false)], to)),
            None if strict => Err((
                format!("{what} {}", match &x {
                    Bound::Str(s) => format!("'{s}'"),
                    Bound::Number(n, f) => number_text(*n, *f),
                    _ => String::new(),
                }),
                false,
            )),
            None => Ok(null()),
        };
    }
    // a decimal rounds half away from zero, where a double goes to even
    let x = match if from == Ty::Float && to == Ty::Int { is_decimal(&x) } else { Some(false) } {
        Some(true) => call("round", vec![x], Ty::Float),
        Some(false) => x,
        None => return Err(("a decimal cast to a whole number is not supported here".into(), false)),
    };
    let plain = (from == to || (from == Ty::Int && to == Ty::Float) || (from == Ty::Bool)) && range.is_none();
    let v = if from == to { x.clone() } else { call(func, vec![x.clone()], to) };
    if plain || !matches!(from, Ty::Text | Ty::Int | Ty::Float) {
        if let Some((_, hi)) = range.filter(|(_, hi)| *hi < INT32) {
            return Ok(in_type(v, hi)); // a boolean as a TINYINT
        }
        return Ok(v);
    }
    if !strict {
        // out of range is NULL too
        return Ok(match range {
            Some((lo, hi)) => {
                let within = call("between", vec![v.clone(), Bound::Number(lo, false), Bound::Number(hi, false)], Ty::Bool);
                checked(call("case", vec![within, v], to), Bound::Null, &what, range)
            }
            None => v,
        });
    }
    Ok(checked(v, x, &what, range))
}

/// LIKE … ESCAPE: an escaped `%` or `_` stands in the pattern as one of these
/// private-use characters, which match only the literal character.
pub const LIKE_LIT_PCT: char = '\u{E025}';
pub const LIKE_LIT_US: char = '\u{E05F}';

#[cfg_attr(feature = "small", optimize(size))]
fn is_literal(b: &Bound) -> bool {
    matches!(b, Bound::Number(..) | Bound::Str(_) | Bound::Bool(_) | Bound::Null)
}

#[cfg_attr(feature = "small", optimize(size))]
fn comparable(a: Ty, b: Ty) -> bool {
    a.coerces_to(b) || b.coerces_to(a)
}

#[cfg_attr(feature = "small", optimize(size))]
fn call(name: &str, args: Vec<Bound>, ty: Ty) -> Bound {
    Bound::Call { func: lookup_func(name).expect("registered"), args, ty }
}

const TWO53: f64 = 9_007_199_254_740_992.0;
/// The most an INTEGER holds.
const INT32: f64 = i32::MAX as f64;

/// A double, where a bare `Number` with a fraction is a DECIMAL literal.
#[cfg_attr(feature = "small", optimize(size))]
fn double(n: f64) -> Bound {
    call("float", vec![Bound::Number(n, true)], Ty::Float)
}

#[cfg_attr(feature = "small", optimize(size))]
fn double_literal(b: &Bound) -> Option<&Bound> {
    match b {
        Bound::Call { func, args, .. } if func.name == "float" => args.first().filter(|a| matches!(a, Bound::Number(_, true))),
        _ => None,
    }
}

/// A cast of a number as the number, for where only its value counts: in a
/// comparison, whose fast paths know literals.
#[cfg_attr(feature = "small", optimize(size))]
fn plain_number(b: Bound) -> Bound {
    match &b {
        Bound::Call { func, args, ty: Ty::Int | Ty::Float } if matches!(func.name, "float" | "int" | "$checked") => match args.first() {
            Some(Bound::Number(n, f)) => Bound::Number(*n, *f),
            _ => b,
        },
        _ => b,
    }
}

/// The largest number of the type DuckDB gives whole numbers worked out
/// together, infinity for a BIGINT: arithmetic on narrower ones fails where
/// this engine's 64 bits carry on. A literal takes the type of what it is
/// beside when it fits. In doubt, the narrower.
#[cfg_attr(feature = "facet-base", inline(never))]
#[cfg_attr(feature = "small", optimize(size))]
fn widest(of: &[&Bound]) -> f64 {
    let (mut typed, mut literal) = (0f64, 0f64);
    for b in of {
        match b {
            Bound::Number(n, _) => literal = literal.max(if *n < 0.0 { -n - 1.0 } else { *n }),
            Bound::Null => {}
            Bound::Unary { expr, .. } => typed = typed.max(widest(&[expr])),
            Bound::Binary { lhs, rhs, .. } => typed = typed.max(widest(&[lhs, rhs])),
            Bound::Call { func, args, .. } => {
                typed = typed.max(match (func.name, args.as_slice()) {
                    ("$checked", [.., Bound::Number(hi, _)]) => *hi,
                    ("$checked" | "abs" | "round" | "min" | "max" | "any_value" | "nullif", [x, ..]) => widest(&[x]),
                    ("sign", _) => i8::MAX as f64,
                    ("int", [x]) if x.ty() == Ty::Bool => INT32,
                    ("case" | "if" | "coalesce" | "ifnull" | "greatest" | "least", _) => {
                        let n = args.len();
                        widest(&args.iter().enumerate().filter(|(i, _)| is_value_arg(func.name, *i, n)).map(|(_, a)| a).collect::<Vec<_>>())
                    }
                    _ => f64::INFINITY,
                })
            }
            _ => return f64::INFINITY,
        }
    }
    if typed > 0.0 && literal <= typed {
        typed
    } else if typed.max(literal) <= INT32 {
        INT32
    } else {
        f64::INFINITY
    }
}

/// `b`, with an error where it is past the type whose largest number is `hi`.
#[cfg_attr(feature = "small", optimize(size))]
fn in_type(b: Bound, hi: f64) -> Bound {
    if hi.is_finite() { checked(b, Bound::Null, "whole-number arithmetic went past its type:", Some((-hi - 1.0, hi))) } else { b }
}

/// `1 + 2` of two literals.
#[cfg_attr(feature = "small", optimize(size))]
fn literal_sum(op: BinOp, l: &Bound, r: &Bound) -> Option<f64> {
    let (Bound::Number(a, _), Bound::Number(b, _)) = (l, r) else { return None };
    match op {
        BinOp::Add => Some(a + b),
        BinOp::Sub => Some(a - b),
        BinOp::Mul => Some(a * b),
        _ => None,
    }
}

/// Whole numbers and decimal literals only: a DECIMAL in DuckDB, held as a
/// float here. `None` when it may be one: a whole number beside a decimal in
/// `greatest(n, 2.5)` looks here like one cast to double.
#[cfg_attr(feature = "small", optimize(size))]
fn is_decimal(b: &Bound) -> Option<bool> {
    let all = |args: &mut dyn Iterator<Item = &Bound>, mixed: bool| {
        let mut sure = Some(true);
        for a in args {
            let cast = matches!(a, Bound::Call { func, args, .. } if func.name == "float" && args[0].ty() == Ty::Int);
            match if mixed && cast { None } else { is_decimal(a) } {
                Some(true) => {}
                Some(false) => return Some(false),
                None => sure = None,
            }
        }
        sure
    };
    match b {
        b if b.ty() == Ty::Int => Some(true),
        Bound::Number(..) => Some(true),
        Bound::Unary { expr, .. } => is_decimal(expr),
        Bound::Binary { op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Mod, lhs, rhs, .. } => all(&mut [&**lhs, &**rhs].into_iter(), false),
        Bound::Call { func, args, .. }
            if matches!(func.name, "coalesce" | "ifnull" | "nullif" | "greatest" | "least" | "abs" | "case" | "if" | "round" | "floor" | "ceil") =>
        {
            all(&mut args.iter().filter(|a| !matches!(a.ty(), Ty::Bool | Ty::Null)), true)
        }
        _ => Some(false),
    }
}

/// Whether a number is a BIGINT or DOUBLE in DuckDB, as every column is here.
#[cfg_attr(feature = "small", optimize(size))]
fn full_width(b: &Bound) -> bool {
    match b {
        Bound::Column { .. } => true,
        Bound::Call { func, args, .. } if matches!(func.name, "int" | "float") => matches!(args[0], Bound::Number(..) | Bound::Null),
        Bound::Binary { op: BinOp::Div, ty: Ty::Float, .. } => true,
        Bound::Binary { lhs, rhs, .. } => lhs.ty().temporal() || ((full_width(lhs) || full_width(rhs)) && is_decimal(b) != None),
        Bound::Unary { expr, .. } => full_width(expr),
        _ => false,
    }
}

/// Functions that are another expression under a shorter name.
#[cfg_attr(feature = "small", optimize(size))]
fn other_spelling(name: &str, args: &[Expr], span: Span) -> Option<Expr> {
    let num = |n: f64| Expr::Number(n, false, span);
    let bin = |op, l: Expr, r: Expr| Expr::Binary { op, lhs: Box::new(l), rhs: Box::new(r), span };
    Some(match (name, args) {
        ("pi", []) => Expr::double(core::f64::consts::PI, span),
        ("mod", [a, b]) => bin(BinOp::Mod, a.clone(), b.clone()),
        ("contains", [a, b]) => bin(BinOp::Gt, Expr::call("instr", vec![a.clone(), b.clone()], span), num(0.0)),
        ("starts_with", [a, b]) => {
            let len = Expr::call("length", vec![b.clone()], span);
            bin(BinOp::Eq, Expr::call("substr", vec![a.clone(), num(1.0), len], span), b.clone())
        }
        ("left", [s, Expr::Number(n, false, _)]) => Expr::call("substr", vec![s.clone(), num(1.0), num(*n)], span),
        ("right", [s, Expr::Number(n, false, _)]) if *n > 0.0 => Expr::call("substr", vec![s.clone(), num(-*n)], span),
        _ => return None,
    })
}

/// Text that spells a number, as that number.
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

/// A number as DuckDB writes it as text: `2`, `2.5`, `2.0`, `1e+16`.
#[cfg_attr(feature = "small", optimize(size))]
pub(crate) fn number_text(n: f64, is_float: bool) -> String {
    if !is_float {
        return format!("{n}");
    }
    if !n.is_finite() {
        return if n.is_nan() { "nan" } else if n > 0.0 { "inf" } else { "-inf" }.into();
    }
    // the shortest digits that read back, plain between 1e-4 and 1e16
    let (digits, exp) = {
        let s = format!("{n:e}");
        let (d, e) = s.split_once('e').expect("an exponent form");
        (d.to_string(), e.parse::<i32>().expect("an exponent"))
    };
    if n != 0.0 && !(-4..16).contains(&exp) {
        return format!("{digits}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    let s = format!("{n}");
    if s.contains('.') { s } else { s + ".0" }
}

/// An expression as text: CAST(e AS VARCHAR).
#[cfg_attr(feature = "small", optimize(size))]
fn as_text(e: Bound) -> Bound {
    match e {
        Bound::Number(n, f) => Bound::Str(number_text(n, f)),
        Bound::Bool(b) => Bound::Str(if b { "true" } else { "false" }.into()),
        e => match e.ty() {
            Ty::Text | Ty::Null => e,
            Ty::Date => call("strftime", vec![Bound::Str("%Y-%m-%d".into()), e], Ty::Text),
            Ty::Timestamp => call("strftime", vec![Bound::Str("%Y-%m-%d %H:%M:%S%\u{1}".into()), e], Ty::Text),
            _ => call("text", vec![e], Ty::Text),
        },
    }
}

const DECIMAL_TEXT: &str = "a decimal as text is not supported here: it is held as a double, which has lost how it was written";

/// Whether this is a DECIMAL to DuckDB, whose text shows its scale (`1.50`).
#[cfg_attr(feature = "small", optimize(size))]
fn decimal_text(b: &Bound) -> bool {
    b.ty() == Ty::Float && is_decimal(b) != Some(false)
}

/// Text that is no number here and is one to DuckDB: `0x1F`, `0b11`, `1_000`.
#[cfg_attr(feature = "small", optimize(size))]
pub(crate) fn odd_number(s: &str) -> bool {
    let b = s.trim().trim_start_matches(['-', '+']).as_bytes();
    b.first().is_some_and(|c| c.is_ascii_digit())
        && (matches!(b, [b'0', b'x' | b'X' | b'b' | b'B', ..])
            || b.windows(3).any(|w| w[0].is_ascii_digit() && w[1] == b'_' && w[2].is_ascii_digit()))
}

/// Text that is no date here and is one to DuckDB: `infinity`, `epoch`, a
/// year BC or past 9999, or a date with more after it than is read here.
#[cfg_attr(feature = "small", optimize(size))]
pub(crate) fn odd_when(s: &str) -> bool {
    let s = s.trim().to_ascii_lowercase();
    let t = s.trim_start_matches(['-', '+']);
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    matches!(t, "infinity" | "inf" | "epoch")
        || (digits > 0 && matches!(t.as_bytes().get(digits), Some(b'-' | b'/' | b' ' | b'\\')) && (digits > 4 || t[..digits].bytes().all(|c| c == b'0') || s.starts_with('-') || s.contains("(bc)")))
        || {
            let whole = whole_date(t);
            whole.as_deref().unwrap_or(t).get(..10).is_some_and(|day| parse_when(day).is_some())
        }
}

/// More than milliseconds: `… 12:00:00.123456`.
#[cfg_attr(feature = "small", optimize(size))]
fn finer_than_ms(s: &str) -> bool {
    s.rsplit_once('.').is_some_and(|(_, f)| f.bytes().take_while(u8::is_ascii_digit).skip(3).any(|c| c != b'0'))
}

/// What a literal becomes compared with an expression of type `want`: what
/// DuckDB's cast of it gives, or why not.
#[cfg_attr(feature = "small", optimize(size))]
fn loosen(want: Ty, lit: &Bound) -> Result<Bound, String> {
    match (want, lit) {
        (Ty::Int, Bound::Str(s)) => match sql_number(s) {
            Some(Bound::Number(n, _)) if n.fract() == 0.0 && n.abs() < TWO53 => Ok(Bound::Number(n, false)),
            _ => Err(format!("cannot compare a whole number with the text '{s}'")),
        },
        (Ty::Float, Bound::Str(s)) => sql_number(s).ok_or_else(|| format!("cannot compare a number with the text '{s}'")),
        (Ty::Date, Bound::Str(s)) => parse_when(s)
            .filter(|ms| ms % facetful_format::time::MS_PER_DAY == 0)
            .map(|ms| Bound::Number((ms / facetful_format::time::MS_PER_DAY) as f64, false))
            .ok_or_else(|| format!("'{s}' is not a date (YYYY-MM-DD)")),
        (Ty::Timestamp, Bound::Str(s)) if finer_than_ms(s) => Err("timestamps are held to the millisecond here".into()),
        (Ty::Timestamp, Bound::Str(s)) => parse_when(s)
            .map(|ms| Bound::Number(ms as f64, false))
            .ok_or_else(|| format!("'{s}' is not a timestamp")),
        (Ty::Text, Bound::Number(n, f)) => {
            let n = number_text(*n, *f);
            Err(format!("cannot compare text with the number {n}: write it as '{n}'"))
        }
        _ => Ok(lit.clone()),
    }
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
fn loosen_cmp(op: BinOp, l: &Bound, r: &Bound) -> Result<Option<Bound>, String> {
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
        return Ok(None);
    };
    let e = numeric_bool(e.clone());
    let lit = loosen(e.ty(), lit)?;
    Ok(comparable(e.ty(), lit.ty()).then(|| Bound::Binary { op, lhs: Box::new(e), rhs: Box::new(lit), ty: Ty::Bool }))
}

/// `2020/1/5 …` as `2020-01-05 …`: DuckDB also takes `/`, `\` and a space
/// between the parts, and one digit. None when it is not so, or already is.
#[cfg_attr(feature = "small", optimize(size))]
fn whole_date(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let y = digits(0);
    let sep = *b.get(y)?;
    if !(1..=4).contains(&y) || !matches!(sep, b'-' | b'/' | b'\\' | b' ') {
        return None;
    }
    let m = digits(y + 1);
    let d_at = y + 1 + m + 1;
    if !(1..=2).contains(&m) || b.get(d_at - 1) != Some(&sep) {
        return None;
    }
    let d = digits(d_at);
    if !(1..=2).contains(&d) || (y, m, d, sep) == (4, 2, 2, b'-') {
        return None;
    }
    Some(format!("{:0>4}-{:0>2}-{:0>2}{}", &s[..y], &s[y + 1..d_at - 1], &s[d_at..d_at + d], &s[d_at + d..]))
}

/// Date-time text: `YYYY-MM-DD`, optionally `[ T]HH:MM[:SS[.f…]]`
/// and `Z`, as ms since the epoch (UTC). Not `±HH:MM`, which DuckDB
/// passes over or refuses by how it is written.
#[cfg_attr(feature = "small", optimize(size))]
pub(crate) fn parse_when(s: &str) -> Option<i64> {
    let s = s.trim();
    if !s.is_ascii() {
        return None;
    }
    let s = s.strip_suffix(['Z', 'z']).unwrap_or(s);
    let whole = whole_date(s);
    let s = whole.as_deref().unwrap_or(s);
    if s.starts_with("0000") {
        return None; // 1 BC
    }
    let (s, frac) = if s.len() > 19 && s.as_bytes()[19] == b'.' {
        let f = &s[20..];
        if f.is_empty() || !f.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        (&s[..19], format!("{:0<3}", &f[..f.len().min(3)]).parse::<i64>().ok()?)
    } else {
        (s, 0)
    };
    Some(facetful_format::time::parse_timestamp(s)? + frac)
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

/// Calls rewritten before their signature is checked:
/// Ok(args) to carry on with, or Err(the whole call's replacement).
#[cfg_attr(feature = "small", optimize(size))]
fn rewrite_call(
    func: &'static FuncDef,
    mut args: Vec<Bound>,
    exprs: &[Expr],
    span: Span,
) -> Result<Result<Vec<Bound>, Bound>, Diagnostic> {
    let arg_err = |i: usize, what: &str| Diagnostic::new(format!("{}() {what}", func.name), exprs.get(i).map_or(span, |e| e.span()));
    if matches!(func.name, "text" | "concat" | "||" | "group_concat" | "string_agg") {
        if let Some(i) = args.iter().position(decimal_text) {
            return Err(Diagnostic::new(DECIMAL_TEXT, exprs.get(i).map_or(span, |e| e.span())));
        }
    }
    if matches!(func.name, "in" | "between") {
        args = args.into_iter().map(plain_number).collect();
    }
    match func.name {
        // x IN (literals of other types): each converted
        "in" | "between" if !is_literal(&args[0]) => {
            if args[1..].iter().any(|a| !comparable(args[0].ty(), a.ty())) {
                args[0] = numeric_bool(args[0].clone());
            }
            let want = args[0].ty();
            for (i, a) in args.iter_mut().enumerate().skip(1) {
                if is_literal(a) && !comparable(want, a.ty()) {
                    *a = loosen(want, a).map_err(|e| Diagnostic::new(e, exprs.get(i).map_or(span, |e| e.span())))?;
                }
            }
            Ok(Ok(args))
        }
        // ESCAPE folds into the pattern
        "like" | "ilike" | "glob" => {
            if !matches!(args[0].ty(), Ty::Text | Ty::Null) {
                return Err(arg_err(0, "matches text").with_hint("cast it: x::text like …"));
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
        // text(x) of anything
        "text" if args[0].ty() != Ty::Text && !matches!(args[0].ty(), Ty::Int | Ty::Float) => Ok(Err(as_text(args.swap_remove(0)))),
        "group_concat" | "string_agg" => {
            let x = core::mem::replace(&mut args[0], Bound::Null);
            args[0] = as_text(x);
            Ok(Ok(args))
        }
        "min" | "max" if args[0].ty() == Ty::Bool => Err(arg_err(0, "of a boolean is not supported")),
        "concat" | "||" => Ok(Ok(args.into_iter().map(as_text).collect())),
        "date_part" => {
            let Bound::Str(part) = &args[0] else { return Err(arg_err(0, "needs the part as a literal")) };
            let name = match part.as_str() {
                "dow" | "dayofweek" | "weekday" => "dayofweek",
                "year" => "year",
                "quarter" => "quarter",
                "month" => "month",
                "day" => "day",
                "hour" => "hour",
                "minute" => "minute",
                "second" => "second",
                _ => return Err(arg_err(0, "knows year, quarter, month, day, dow, hour, minute and second")),
            };
            if !args[1].ty().temporal() {
                return Err(arg_err(1, "needs a date or timestamp"));
            }
            Ok(Err(call(name, vec![args.swap_remove(1)], Ty::Int)))
        }
        "chr" => {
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
        "floor" | "ceil" if args[0].ty() == Ty::Int => Ok(Err(call("float", args, Ty::Float))),
        "typeof" => {
            let name = match (&args[0], args[0].ty()) {
                (Bound::Number(n, _), Ty::Int) if n.abs() <= i32::MAX as f64 => "INTEGER",
                (Bound::Number(..), Ty::Int) | (Bound::Column { .. }, _) if args[0].ty() == Ty::Int => "BIGINT",
                // a cast, by its range
                (Bound::Call { func, args: a, .. }, Ty::Int)
                    if func.name == "$checked" && a.len() == 5
                        && matches!(&a[0], Bound::Number(..) | Bound::Column { .. } | Bound::Call { .. }) =>
                {
                    match a[4] {
                        Bound::Number(127.0, _) => "TINYINT",
                        Bound::Number(32767.0, _) => "SMALLINT",
                        _ => "INTEGER",
                    }
                }
                // SUM is a HUGEINT, `1::tinyint + 1` a TINYINT
                (b, Ty::Int | Ty::Float) if !full_width(b) => {
                    return Err(arg_err(0, "of a number with no column in it is not known here"))
                }
                (_, Ty::Int) => "BIGINT",
                (_, Ty::Float) => "DOUBLE",
                (_, Ty::Text) => "VARCHAR",
                (_, Ty::Bool) => "BOOLEAN",
                (_, Ty::Date) => "DATE",
                (_, Ty::Timestamp) => "TIMESTAMP",
                (_, Ty::Null) => "\"NULL\"",
            };
            Ok(Err(Bound::Str(name.into())))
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
                if func.name == "timestamp" && finer_than_ms(s) {
                    return Err(arg_err(0, "is held to the millisecond here"));
                }
                let Some(ms) = when(s) else {
                    return Err(Diagnostic::new(format!("'{s}' is not a {}", func.name), exprs.get(0).map_or(span, |e| e.span())));
                };
                let v = if func.name == "date" { ms.div_euclid(facetful_format::time::MS_PER_DAY) } else { ms };
                args[0] = Bound::Number(v as f64, false);
            }
            Ok(Ok(args))
        }
        // strftime(fmt, text): the text read as a timestamp
        "strftime" => {
            // either order, as in DuckDB
            if args[0].ty().temporal() && args[1].ty() == Ty::Text {
                args.swap(0, 1);
            }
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
