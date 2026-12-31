//! Recursive-descent query parser + Pratt expression parser.
//!
//! Every accepted SQL idiom desugars into `Expr::Call` (see ast.rs), so
//! `x BETWEEN 1 AND 5` and `between(x, 1, 5)` produce identical trees.
//! Error messages are contextual: at every decision point the parser knows
//! what it is in the middle of, and says so.

use super::ast::*;
use super::lexer::{lex, SpannedTok, Tok};
use super::span::{Diagnostic, Span};

#[cfg_attr(feature = "small", optimize(size))]
pub fn parse_query(src: &str) -> Result<Query, Diagnostic> {
    let toks = lex(src)?;
    let mut p = Parser { toks, pos: 0 };
    let q = p.query()?;
    p.expect_eof()?;
    Ok(q)
}

/// Parse a bare expression (used by tests and later by materialize options).
#[cfg_attr(feature = "small", optimize(size))]
pub fn parse_expr(src: &str) -> Result<Expr, Diagnostic> {
    let toks = lex(src)?;
    let mut p = Parser { toks, pos: 0 };
    let e = p.expr(0)?;
    p.expect_eof()?;
    Ok(e)
}

struct Parser {
    toks: Vec<SpannedTok>,
    pos: usize,
}

// Binding powers (higher binds tighter). OR < AND < NOT < cmp < || < +- < */% < unary.
const BP_OR: u8 = 10;
const BP_AND: u8 = 20;
const BP_NOT: u8 = 30;
const BP_CMP: u8 = 40;
const BP_CONCAT: u8 = 50;
const BP_ADD: u8 = 60;
const BP_MUL: u8 = 70;
const BP_UNARY: u8 = 80;
const BP_CAST: u8 = 90;

/// Words that start a clause this parser does not have. As a bare alias one of
/// them would change what the query means (`from t anti join d`), so there
/// they are refused instead.
const NOT_ALIASES: &[&str] = &[
    "full", "right", "cross", "natural", "semi", "anti", "asof", "positional", "union", "except", "intersect",
    "qualify", "window", "tablesample", "sample", "pivot", "unpivot", "fetch", "lateral",
];

impl Parser {
    #[cfg_attr(feature = "small", optimize(size))]
    fn peek(&self) -> &Tok {
        &self.toks[self.pos].tok
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn peek_span(&self) -> Span {
        self.toks[self.pos].span
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn next(&mut self) -> SpannedTok {
        let t = self.toks[self.pos].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn eat(&mut self, t: &Tok) -> bool {
        if self.peek() == t {
            self.next();
            true
        } else {
            false
        }
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn expect(&mut self, t: Tok, ctx: &str) -> Result<Span, Diagnostic> {
        if self.peek() == &t {
            Ok(self.next().span)
        } else {
            Err(Diagnostic::new(
                format!("expected {} {}, found {}", describe(&t), ctx, describe(self.peek())),
                self.peek_span(),
            ))
        }
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn expect_eof(&mut self) -> Result<(), Diagnostic> {
        if self.peek() == &Tok::Eof {
            Ok(())
        } else {
            Err(Diagnostic::new(
                format!("unexpected {} after the end of the query", describe(self.peek())),
                self.peek_span(),
            ))
        }
    }

    // ---------------- query skeleton ----------------

    #[cfg_attr(feature = "small", optimize(size))]
    fn query(&mut self) -> Result<Query, Diagnostic> {
        let start = self.peek_span().start;
        // WITH name AS (query) [, …] — each body is a full query, recursively
        let mut with = Vec::new();
        if self.eat(&Tok::With) {
            loop {
                let (name, name_span) = self.ident("as the name after 'with'")?;
                self.expect(Tok::As, "after the name in 'with name as (…)'")?;
                let open = self.expect(Tok::LParen, "to open the with-query")?;
                let query = Box::new(self.query()?);
                let close = self.expect(Tok::RParen, "to close the with-query")?;
                let body_span = Span::new(open.start, close.end);
                with.push(Cte { name, name_span, query, body_span });
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }
        // DuckDB's FROM-first form: `from t [select …] [where …]`
        let from_first = if self.peek() == &Tok::From { Some(self.from_clause()?) } else { None };
        let mut distinct = false;
        let mut distinct_span = self.peek_span();
        let mut select = Vec::new();
        if from_first.is_some() && self.peek() != &Tok::Select {
            select.push(SelectItem { expr: Expr::Star(distinct_span), alias: None, exclude: Vec::new() });
        } else {
            self.expect(Tok::Select, "to start the query")?;
            distinct = self.peek() == &Tok::Distinct;
            distinct_span = self.peek_span();
            if distinct {
                self.next();
            }
            select.push(self.select_item()?);
            while self.eat(&Tok::Comma) && !self.list_ends() {
                select.push(self.select_item()?);
            }
        }
        // `select 1`: no FROM, one row
        let no_from = from_first.is_none() && matches!(self.peek(), Tok::Eof | Tok::Where | Tok::Order | Tok::Limit | Tok::RParen);
        if no_from {
            if let Some(item) = select.iter().find(|i| matches!(i.expr, Expr::Star(_))) {
                return Err(Diagnostic::new("'*' needs a table: add from …", item.expr.span()));
            }
        }
        let (from, from_span, from_alias, from_subquery, joins) = if let Some(f) = from_first {
            f
        } else if no_from {
            (String::new(), self.peek_span(), None, None, Vec::new())
        } else {
            self.from_clause()?
        };

        let filter = if self.eat(&Tok::Where) { Some(self.expr(0)?) } else { None };

        let mut group_by = Vec::new();
        if self.eat(&Tok::Group) {
            self.expect(Tok::By, "after 'group'")?;
            let by_all = matches!(self.peek(), Tok::Ident(w) if w == "all");
            if by_all {
                // GROUP BY ALL: every select item without an aggregate (or
                // that is one constant, which makes no groups), by
                // position (which reads an alias as its item)
                self.next();
                let star = select.iter().any(|s| matches!(s.expr, Expr::Star(_)));
                let aggregated = select.iter().any(|s| has_aggregate(&s.expr));
                for (i, s) in select.iter().enumerate().filter(|(_, s)| !has_aggregate(&s.expr) && !(aggregated && is_constant(&s.expr))) {
                    let sp = s.expr.span();
                    group_by.push(if star { s.expr.clone() } else { Expr::Number((i + 1) as f64, false, sp) });
                }
            } else {
                group_by.push(self.expr(0)?);
            }
            let from_all = group_by.len();
            while self.eat(&Tok::Comma) && !self.list_ends() {
                group_by.push(self.expr(0)?);
            }
            // (GROUP BY ALL of a star is the star)
            let written = if by_all { from_all } else { 0 };
            if let Some(Expr::Star(sp)) = group_by[written..].iter().find(|g| matches!(g, Expr::Star(_))) {
                return Err(Diagnostic::new("group by '*' is not supported: group by all", *sp));
            }
        }
        let having = if self.eat(&Tok::Having) { Some(self.expr(0)?) } else { None };
        // SELECT DISTINCT: one row per distinct select list, which is GROUP
        // BY the select list; with aggregates and no GROUP BY there is one
        // row already
        if distinct {
            let aggregated = select.iter().any(|i| has_aggregate(&i.expr));
            if !group_by.is_empty() {
                return Err(Diagnostic::new("DISTINCT together with GROUP BY is not supported", distinct_span)
                    .with_hint("group by the columns you select instead"));
            }
            if !aggregated {
                group_by = select.iter().map(|i| i.expr.clone()).collect();
            }
        }

        let tail = self.toks[self.pos].span.start;
        let mut order_by = Vec::new();
        if self.eat(&Tok::Order) {
            self.expect(Tok::By, "after 'order'")?;
            let all = matches!(self.peek(), Tok::Ident(w) if w == "all");
            loop {
                let expr = if all {
                    Expr::Number(1.0, false, self.next().span)
                } else {
                    self.expr(0)?
                };
                let dir = if self.eat(&Tok::Desc) {
                    SortDir::Desc
                } else {
                    self.eat(&Tok::Asc);
                    SortDir::Asc
                };
                let mut nulls_first = false;
                if matches!(self.peek(), Tok::Ident(w) if w == "nulls") {
                    self.next();
                    let (w, sp) = self.ident("after 'nulls'")?;
                    nulls_first = match w.as_str() {
                        "first" => true,
                        "last" => false,
                        _ => return Err(Diagnostic::new("expected 'first' or 'last' after 'nulls'", sp)),
                    };
                }
                if all {
                    // ORDER BY ALL: every select item, left to right
                    if let Some(s) = select.iter().find(|s| matches!(s.expr, Expr::Star(_))) {
                        return Err(Diagnostic::new("order by all with '*' is not supported", s.expr.span()));
                    }
                    for i in 1..=select.len() {
                        order_by.push(OrderItem { expr: Expr::Number(i as f64, false, expr.span()), dir, nulls_first });
                    }
                    break;
                }
                order_by.push(OrderItem { expr, dir, nulls_first });
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }

        let mut limit = None;
        let mut offset = None;
        if self.eat(&Tok::Limit) {
            limit = Some(self.integer("after 'limit'")?);
        }
        if self.eat(&Tok::Offset) {
            offset = Some(self.integer("after 'offset'")?);
        }

        let end = self.toks[self.pos.saturating_sub(1)].span.end;
        Ok(Query {
            with,
            select,
            from,
            from_span,
            from_alias,
            from_subquery,
            joins,
            span: Span::new(start, end),
            filter,
            group_by,
            having,
            order_by,
            limit,
            offset,
            tail,
            no_from,
        })
    }

    /// `FROM name | (subquery) [AS] alias`, then its joins.
    #[cfg_attr(feature = "small", optimize(size))]
    #[allow(clippy::type_complexity)]
    fn from_clause(&mut self) -> Result<(String, Span, Option<String>, Option<Box<Query>>, Vec<Join>), Diagnostic> {
        self.expect(Tok::From, "after the select list")
            .map_err(|d| d.with_hint("multiple select expressions are separated by ','"))?;
        // FROM name, or FROM (subquery) [AS] alias
        let (from, from_span, from_subquery) = if let Tok::LParen = self.peek() {
            let open = self.next().span;
            let sub = Box::new(self.query()?);
            let close = self.expect(Tok::RParen, "to close the subquery")?;
            let alias = if self.eat(&Tok::As) {
                Some(self.ident("after 'as'")?.0)
            } else {
                self.bare_alias()?
            };
            (alias.unwrap_or_default(), Span::new(open.start, close.end), Some(sub))
        } else {
            let (f, s) = self.table_name()?;
            (f, s, None)
        };
        let from_alias = self.table_alias()?;
        let mut joins = Vec::new();
        loop {
            let start = self.peek_span().start;
            let kind = match self.peek() {
                Tok::Join => JoinKind::Inner,
                Tok::Inner => {
                    self.next();
                    JoinKind::Inner
                }
                Tok::Left => {
                    self.next();
                    self.eat(&Tok::Outer);
                    JoinKind::Left
                }
                _ => break,
            };
            self.expect(Tok::Join, "after the join kind")?;
            let source = if let Tok::LParen = self.peek() {
                let open = self.next().span;
                let sub = Box::new(self.query()?);
                let close = self.expect(Tok::RParen, "to close the joined subquery")?;
                JoinSource::Subquery(sub, Span::new(open.start, close.end))
            } else {
                JoinSource::Table(self.ident("as the joined table name")?.0)
            };
            let alias = self.table_alias()?;
            let on = if self.eat(&Tok::Using) {
                self.expect(Tok::LParen, "after 'using'")?;
                let mut cols = Vec::new();
                loop {
                    let (name, sp) = self.ident("as a column name in using (…)")?;
                    cols.push((Expr::Column(name.clone(), sp), Expr::Column(name, sp)));
                    if !self.eat(&Tok::Comma) {
                        break;
                    }
                }
                self.expect(Tok::RParen, "to close using (…)")?;
                cols
            } else {
                self.expect(Tok::On, "after the joined table (on a.k = b.k, or using (k))")?;
                let cond = self.expr(0)?;
                let mut pairs = Vec::new();
                flatten_equalities(cond, &mut pairs)?;
                pairs
            };
            let end = self.toks[self.pos.saturating_sub(1)].span.end;
            joins.push(Join { kind, source, alias, on, span: Span::new(start, end) });
        }
        Ok((from, from_span, from_alias, from_subquery, joins))
    }

    /// A trailing comma ended the list: what follows starts another clause.
    #[cfg_attr(feature = "small", optimize(size))]
    fn list_ends(&self) -> bool {
        matches!(
            self.peek(),
            Tok::Eof | Tok::From | Tok::Where | Tok::Group | Tok::Having | Tok::Order | Tok::Limit | Tok::Offset | Tok::RParen
        )
    }

    /// A name written without AS right after an expression or a table.
    #[cfg_attr(feature = "small", optimize(size))]
    fn bare_alias(&mut self) -> Result<Option<String>, Diagnostic> {
        match self.peek() {
            Tok::Ident(w) if NOT_ALIASES.contains(&w.as_str()) => {
                Err(Diagnostic::new(format!("'{w}' is not supported here"), self.peek_span())
                    .with_hint("for a column or table of that name write as \"…\""))
            }
            Tok::Ident(_) | Tok::QuotedIdent(_) => Ok(Some(self.ident("as an alias")?.0)),
            _ => Ok(None),
        }
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn select_item(&mut self) -> Result<SelectItem, Diagnostic> {
        let star_first = self.peek() == &Tok::Star;
        let expr = self.expr(0)?;
        let mut exclude = Vec::new();
        if star_first && matches!(self.peek(), Tok::Ident(w) if w == "exclude") {
            // `* exclude (a, b)` / `* exclude a`
            self.next();
            if self.eat(&Tok::LParen) {
                loop {
                    exclude.push(self.ident("as a column to exclude")?);
                    if !self.eat(&Tok::Comma) || self.peek() == &Tok::RParen {
                        break;
                    }
                }
                self.expect(Tok::RParen, "to close exclude (…)")?;
            } else {
                exclude.push(self.ident("as the column to exclude")?);
            }
        } else if star_first && matches!(self.peek(), Tok::Ident(w) if w == "replace" || w == "rename") {
            return Err(Diagnostic::new("'* replace' and '* rename' are not supported", self.peek_span()));
        }
        let alias = if self.eat(&Tok::As) {
            Some(self.ident("after 'as'")?.0)
        } else {
            // bare alias: `select sum(x) total from t`
            self.bare_alias()?
        };
        Ok(SelectItem { expr, alias, exclude })
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn table_name(&mut self) -> Result<(String, Span), Diagnostic> {
        self.ident("as the table name after 'from'")
    }

    /// `[AS] alias` after a table or subquery; a bare identifier counts.
    #[cfg_attr(feature = "small", optimize(size))]
    fn table_alias(&mut self) -> Result<Option<String>, Diagnostic> {
        if self.eat(&Tok::As) {
            return Ok(Some(self.ident("after 'as'")?.0));
        }
        self.bare_alias()
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn ident(&mut self, ctx: &str) -> Result<(String, Span), Diagnostic> {
        match self.peek().clone() {
            Tok::Ident(name) => {
                let s = self.next().span;
                Ok((name, s))
            }
            Tok::QuotedIdent(name) => {
                let s = self.next().span;
                Ok((name, s))
            }
            other => Err(Diagnostic::new(
                format!("expected a name {ctx}, found {}", describe(&other)),
                self.peek_span(),
            )),
        }
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn integer(&mut self, ctx: &str) -> Result<u64, Diagnostic> {
        match *self.peek() {
            Tok::Number(n, false) if n >= 0.0 && n.fract() == 0.0 => {
                self.next();
                Ok((n as u64).min(i32::MAX as u64)) // more than there can be rows
            }
            _ => Err(Diagnostic::new(
                format!("expected a whole number {ctx}, found {}", describe(self.peek())),
                self.peek_span(),
            )),
        }
    }

    // ---------------- expressions (Pratt) ----------------

    #[cfg_attr(feature = "small", optimize(size))]
    fn expr(&mut self, min_bp: u8) -> Result<Expr, Diagnostic> {
        let mut lhs = self.prefix()?;
        loop {
            let (bp, negated) = match self.peek() {
                Tok::Or if BP_OR >= min_bp => (BP_OR, false),
                Tok::And if BP_AND >= min_bp => (BP_AND, false),
                Tok::Eq | Tok::Ne | Tok::Lt | Tok::Le | Tok::Gt | Tok::Ge if BP_CMP >= min_bp => {
                    (BP_CMP, false)
                }
                Tok::Concat if BP_CONCAT >= min_bp => (BP_CONCAT, false),
                Tok::Plus | Tok::Minus if BP_ADD >= min_bp => (BP_ADD, false),
                Tok::Star | Tok::Slash | Tok::SlashSlash | Tok::Percent if BP_MUL >= min_bp => (BP_MUL, false),
                // idiom sugar operates at comparison precedence
                Tok::ColonColon if BP_CAST >= min_bp => (BP_CAST, false),
                Tok::In | Tok::Is | Tok::Between | Tok::Like | Tok::Ilike if BP_CMP >= min_bp => (BP_CMP, false),
                // GLOB is a word only here, so it stays a usable name
                Tok::Ident(w) if w == "glob" && BP_CMP >= min_bp => (BP_CMP, false),
                Tok::Not if BP_CMP >= min_bp => {
                    // `x NOT IN …`, `x NOT LIKE …`, `x NOT BETWEEN …`, `x NOT GLOB …`
                    match &self.toks.get(self.pos + 1).map(|t| t.tok.clone()) {
                        Some(Tok::In | Tok::Like | Tok::Ilike | Tok::Between) => (BP_CMP, true),
                        Some(Tok::Ident(w)) if w == "glob" => (BP_CMP, true),
                        _ => break,
                    }
                }
                _ => break,
            };
            if negated {
                self.next(); // consume NOT; the sugar handler sees IN/LIKE/BETWEEN next
            }
            lhs = self.infix(lhs, bp, negated)?;
        }
        Ok(lhs)
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn infix(&mut self, lhs: Expr, bp: u8, negated: bool) -> Result<Expr, Diagnostic> {
        let op_tok = self.next();
        let wrap_not = |e: Expr| {
            let span = e.span();
            if negated { Expr::Unary { op: UnOp::Not, expr: Box::new(e), span } } else { e }
        };
        match op_tok.tok {
            Tok::Or => self.binary(BinOp::Or, lhs, bp),
            Tok::And => self.binary(BinOp::And, lhs, bp),
            Tok::Eq => self.binary(BinOp::Eq, lhs, bp),
            Tok::Ne => self.binary(BinOp::Ne, lhs, bp),
            Tok::Lt => self.binary(BinOp::Lt, lhs, bp),
            Tok::Le => self.binary(BinOp::Le, lhs, bp),
            Tok::Gt => self.binary(BinOp::Gt, lhs, bp),
            Tok::Ge => self.binary(BinOp::Ge, lhs, bp),
            Tok::Concat => {
                let rhs = self.expr(BP_CONCAT + 1)?;
                let span = lhs.span().to(rhs.span());
                Ok(Expr::call("||", vec![lhs, rhs], span))
            }
            Tok::Plus => self.binary(BinOp::Add, lhs, bp),
            Tok::Minus => self.binary(BinOp::Sub, lhs, bp),
            Tok::Star => self.binary(BinOp::Mul, lhs, bp),
            Tok::Slash => self.binary(BinOp::Div, lhs, bp),
            Tok::SlashSlash => self.binary(BinOp::IntDiv, lhs, bp),
            Tok::ColonColon => self.cast_to(lhs, "cast"),
            Tok::Percent => self.binary(BinOp::Mod, lhs, bp),

            // ---- sugar: all desugars to Call, spans cover the whole idiom ----
            Tok::In => {
                let open = self
                    .expect(Tok::LParen, "after 'in'")
                    .map_err(|d| d.with_hint("in expects a parenthesized list: x in ('a', 'b'), or a subquery"))?;
                // x IN (select …) / (a, b) IN (select …): a semi-join
                if let Tok::Select | Tok::With = self.peek() {
                    let query = Box::new(self.query()?);
                    let close = self.expect(Tok::RParen, "to close the subquery")?;
                    let cols = match lhs {
                        Expr::Row(items, _) => items,
                        e => vec![e],
                    };
                    let span = cols[0].span().to(close);
                    let body = Span::new(open.start, close.end);
                    return Ok(wrap_not(Expr::InSubquery { cols, query, body, span, exists: false }));
                }
                let mut args = vec![lhs];
                loop {
                    args.push(self.expr(0)?);
                    if !self.eat(&Tok::Comma) || self.peek() == &Tok::RParen {
                        break;
                    }
                }
                let close = self.expect(Tok::RParen, "to close the 'in' list")?;
                let span = args[0].span().to(close);
                // (a, b) IN ((1, 'x'), (2, 'y')) → (a = 1 and b = 'x') or (…): the
                // three-valued logic of AND/OR is exactly the row-value rule
                if let Expr::Row(cols, _) = &args[0] {
                    let mut alts: Vec<Expr> = Vec::new();
                    for item in &args[1..] {
                        let Expr::Row(vals, vsp) = item else {
                            return Err(Diagnostic::new(
                                "every element of a row-value IN list must be a row of the same width",
                                item.span(),
                            ));
                        };
                        if vals.len() != cols.len() {
                            return Err(Diagnostic::new(
                                format!("row has {} values, the left side has {}", vals.len(), cols.len()),
                                *vsp,
                            ));
                        }
                        let mut conj: Option<Expr> = None;
                        for (c, v) in cols.iter().zip(vals) {
                            let eq = Expr::Binary { op: BinOp::Eq, lhs: Box::new(c.clone()), rhs: Box::new(v.clone()), span };
                            conj = Some(match conj {
                                None => eq,
                                Some(a) => Expr::Binary { op: BinOp::And, lhs: Box::new(a), rhs: Box::new(eq), span },
                            });
                        }
                        alts.push(conj.expect("a row has at least one value"));
                    }
                    let mut out = alts.remove(0);
                    for a in alts {
                        out = Expr::Binary { op: BinOp::Or, lhs: Box::new(out), rhs: Box::new(a), span };
                    }
                    return Ok(wrap_not(out));
                }
                Ok(wrap_not(Expr::call("in", args, span)))
            }
            like @ (Tok::Like | Tok::Ilike) => {
                let name = if like == Tok::Like { "like" } else { "ilike" };
                let pat = self.expr(BP_CMP + 1)?;
                // `x like p escape e`: the binder folds e into the pattern
                if matches!(self.peek(), Tok::Ident(w) if w == "escape") {
                    self.next();
                    let esc = self.expr(BP_CMP + 1)?;
                    let span = lhs.span().to(esc.span());
                    return Ok(wrap_not(Expr::call(name, vec![lhs, pat, esc], span)));
                }
                let span = lhs.span().to(pat.span());
                Ok(wrap_not(Expr::call(name, vec![lhs, pat], span)))
            }
            Tok::Ident(w) if w == "glob" => {
                let pat = self.expr(BP_CMP + 1)?;
                let span = lhs.span().to(pat.span());
                Ok(wrap_not(Expr::call("glob", vec![lhs, pat], span)))
            }
            Tok::Between => {
                // the middle operand parses above AND so `between a and b` terminates
                let lo = self.expr(BP_AND + 1)?;
                self.expect(Tok::And, "between the bounds of 'between'")
                    .map_err(|d| d.with_hint("between is written: x between low and high"))?;
                let hi = self.expr(BP_AND + 1)?;
                let span = lhs.span().to(hi.span());
                Ok(wrap_not(Expr::call("between", vec![lhs, lo, hi], span)))
            }
            Tok::Is => {
                let neg = self.eat(&Tok::Not);
                let not = |e: Expr, span: Span| Expr::Unary { op: UnOp::Not, expr: Box::new(e), span };
                // IS [NOT] DISTINCT FROM: `<>` / `=` with NULL a value like others
                if self.eat(&Tok::Distinct) {
                    self.expect(Tok::From, "after 'is distinct'")?;
                    let rhs = self.expr(BP_CMP + 1)?;
                    let span = lhs.span().to(rhs.span());
                    let null = |e: &Expr| Expr::call("isnull", vec![e.clone()], span);
                    let bin = |op, a: Expr, b: Expr| Expr::Binary { op, lhs: Box::new(a), rhs: Box::new(b), span };
                    let e = Expr::call(
                        "case",
                        vec![
                            bin(BinOp::Or, null(&lhs), null(&rhs)),
                            not(bin(BinOp::And, null(&lhs), null(&rhs)), span),
                            bin(BinOp::Ne, lhs, rhs),
                        ],
                        span,
                    );
                    return Ok(if neg { not(e, span) } else { e });
                }
                // IS [NOT] TRUE / FALSE: never NULL
                if let Tok::True | Tok::False = self.peek() {
                    let t = self.next();
                    let span = lhs.span().to(t.span);
                    let x = if t.tok == Tok::True { lhs } else { not(lhs, span) };
                    let e = Expr::call("coalesce", vec![x, Expr::Bool(false, t.span)], span);
                    return Ok(if neg { not(e, span) } else { e });
                }
                let null_span = self.expect(Tok::Null, "after 'is'").map_err(|d| {
                    d.with_hint("write is [not] null, is [not] true, is [not] false or is [not] distinct from")
                })?;
                let span = lhs.span().to(null_span);
                let e = Expr::call("isnull", vec![lhs], span);
                Ok(if neg { not(e, span) } else { e })
            }
            other => unreachable!("infix dispatched on unexpected token {other:?}"),
        }
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn binary(&mut self, op: BinOp, lhs: Expr, bp: u8) -> Result<Expr, Diagnostic> {
        let rhs = self.expr(bp + 1)?;
        let span = lhs.span().to(rhs.span());
        Ok(Expr::Binary { op, lhs: Box::new(lhs), rhs: Box::new(rhs), span })
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn prefix(&mut self) -> Result<Expr, Diagnostic> {
        let t = self.next();
        match t.tok {
            Tok::Number(n, f) => Ok(Expr::Number(n, f, t.span)),
            Tok::Double(n) => Ok(Expr::double(n, t.span)),
            Tok::Str(s) => Ok(Expr::Str(s, t.span)),
            Tok::Null => Ok(Expr::Null(t.span)),
            Tok::True => Ok(Expr::Bool(true, t.span)),
            Tok::False => Ok(Expr::Bool(false, t.span)),
            Tok::Star => Ok(Expr::Star(t.span)),
            Tok::Minus => {
                let e = self.expr(BP_UNARY)?;
                let span = t.span.to(e.span());
                Ok(Expr::Unary { op: UnOp::Neg, expr: Box::new(e), span })
            }
            Tok::Not => {
                let e = self.expr(BP_NOT)?;
                let span = t.span.to(e.span());
                Ok(Expr::Unary { op: UnOp::Not, expr: Box::new(e), span })
            }
            Tok::LParen => {
                let e = self.expr(0)?;
                if self.eat(&Tok::Comma) {
                    // a row value: (a, b, …)
                    let mut items = vec![e];
                    loop {
                        items.push(self.expr(0)?);
                        if !self.eat(&Tok::Comma) {
                            break;
                        }
                    }
                    let close = self.expect(Tok::RParen, "to close the row value")?;
                    return Ok(Expr::Row(items, Span::new(t.span.start, close.end)));
                }
                self.expect(Tok::RParen, "to close this parenthesis")?;
                Ok(e)
            }
            // keyword-named function spellings stay valid: between(x,1,5), in(x,'a'), like(x,p), case(c,v,e)
            Tok::Between if self.peek() == &Tok::LParen => self.call("between".into(), t.span),
            Tok::In if self.peek() == &Tok::LParen => self.call("in".into(), t.span),
            Tok::Like if self.peek() == &Tok::LParen => self.call("like".into(), t.span),
            Tok::Ilike if self.peek() == &Tok::LParen => self.call("ilike".into(), t.span),
            Tok::Case if self.peek() == &Tok::LParen => self.call("case".into(), t.span),
            Tok::Case => self.case_expr(t.span),
            Tok::Cast => self.cast_expr(t.span, "cast"),
            // EXISTS (select … where inner.k = outer.k …): keys from the correlation
            Tok::Exists => {
                let open = self.expect(Tok::LParen, "after 'exists'")?;
                let query = Box::new(self.query()?);
                let close = self.expect(Tok::RParen, "to close the exists subquery")?;
                Ok(Expr::InSubquery {
                    cols: Vec::new(),
                    query,
                    body: Span::new(open.start, close.end),
                    span: Span::new(t.span.start, close.end),
                    exists: true,
                })
            }
            Tok::Left if self.peek() == &Tok::LParen => self.call("left".into(), t.span),
            Tok::Ident(name) => {
                // DATE '2020-01-31', TIMESTAMP '…'
                if matches!(name.as_str(), "date" | "timestamp") {
                    if let Tok::Str(_) = self.peek() {
                        let s = self.next();
                        let Tok::Str(text) = s.tok else { unreachable!() };
                        return Ok(Expr::call(&name, vec![Expr::Str(text, s.span)], t.span.to(s.span)));
                    }
                }
                if self.peek() == &Tok::LParen {
                    if name == "try_cast" {
                        return self.cast_expr(t.span, "try_cast");
                    }
                    if name == "extract" {
                        // extract(year from d) is date_part('year', d)
                        self.next();
                        let (part, sp) = self.ident("as the part to extract")?;
                        self.expect(Tok::From, "after the part in extract(part from date)")?;
                        let x = self.expr(0)?;
                        let end = self.expect(Tok::RParen, "to close extract(")?;
                        return Ok(Expr::call("date_part", vec![Expr::Str(part, sp), x], t.span.to(end)));
                    }
                    self.call(name, t.span)
                } else if self.eat(&Tok::Dot) {
                    // `alias.column`: kept as one dotted name; resolved
                    // against the FROM/JOIN aliases before binding
                    let (col, sp) = self.ident("after '.'")?;
                    Ok(Expr::Column(format!("{name}.{col}"), Span::new(t.span.start, sp.end)))
                } else {
                    Ok(Expr::Column(name, t.span))
                }
            }
            Tok::QuotedIdent(name) => Ok(Expr::Column(name, t.span)),
            Tok::Param(_) => Err(Diagnostic::new("this parameter has no value", t.span)
                .with_hint("pass parameters with the query: params: { name: value } or [first, second, …]")
                .users()),
            other => Err(Diagnostic::new(
                format!("expected an expression, found {}", describe(&other)),
                t.span,
            )),
        }
    }

    #[cfg_attr(feature = "small", optimize(size))]
    fn call(&mut self, name: String, name_span: Span) -> Result<Expr, Diagnostic> {
        self.expect(Tok::LParen, "to open the argument list")?;
        // COUNT(DISTINCT x) sugar -> count_distinct(x)
        let name = if self.eat(&Tok::Distinct) {
            if name != "count" {
                return Err(Diagnostic::new(
                    format!("distinct inside a call is only supported for count(), not {name}()"),
                    name_span,
                ));
            }
            "count_distinct".to_string()
        } else {
            name
        };
        let mut args = Vec::new();
        if self.peek() != &Tok::RParen {
            loop {
                args.push(self.expr(0)?);
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }
        let mut close = self.expect(Tok::RParen, &format!("to close the arguments of {name}("))?;
        // agg(x) FILTER (WHERE c) is agg(CASE WHEN c THEN x END)
        if matches!(self.peek(), Tok::Ident(w) if w == "filter")
            && self.toks.get(self.pos + 1).is_some_and(|t| t.tok == Tok::LParen)
        {
            let at = self.next().span;
            self.next();
            self.expect(Tok::Where, "to start the filter (where …)")?;
            let cond = self.expr(0)?;
            close = self.expect(Tok::RParen, "to close filter (where …)")?;
            if !is_aggregate_name(&name) || args.is_empty() {
                return Err(Diagnostic::new("filter (where …) goes after an aggregate function", at));
            }
            let x = match args.remove(0) {
                Expr::Star(sp) => Expr::Number(1.0, false, sp),
                x => x,
            };
            args.insert(0, Expr::call("case", vec![cond, x], name_span.to(close)));
        }
        if matches!(self.peek(), Tok::Ident(w) if w == "over")
            && self.toks.get(self.pos + 1).is_some_and(|t| t.tok == Tok::LParen)
        {
            return Err(Diagnostic::new("window functions are not supported", self.peek_span()));
        }
        Ok(Expr::call(&name, args, name_span.to(close)))
    }

    /// CASE WHEN c THEN v [WHEN c THEN v]* [ELSE e] END
    /// -> case(c1, v1, c2, v2, …, else?) — the binder gives case() its semantics.
    #[cfg_attr(feature = "small", optimize(size))]
    fn case_expr(&mut self, start: Span) -> Result<Expr, Diagnostic> {
        let mut args = Vec::new();
        // CASE x WHEN v THEN …: each condition is x = v
        let subject = if self.peek() == &Tok::When { None } else { Some(self.expr(0)?) };
        self.expect(Tok::When, "after 'case'")?;
        loop {
            let c = self.expr(0)?;
            args.push(match &subject {
                Some(x) => {
                    let span = c.span();
                    Expr::Binary { op: BinOp::Eq, lhs: Box::new(x.clone()), rhs: Box::new(c), span }
                }
                None => c,
            });
            self.expect(Tok::Then, "after the 'when' condition")?;
            args.push(self.expr(0)?);
            if !self.eat(&Tok::When) {
                break;
            }
        }
        if self.eat(&Tok::Else) {
            args.push(self.expr(0)?);
        }
        let end = self.expect(Tok::End, "to finish the 'case' expression")?;
        Ok(Expr::call("case", args, start.to(end)))
    }

    /// CAST(x AS type) / TRY_CAST(x AS type)
    #[cfg_attr(feature = "small", optimize(size))]
    fn cast_expr(&mut self, start: Span, name: &str) -> Result<Expr, Diagnostic> {
        self.expect(Tok::LParen, "after 'cast'")?;
        let inner = self.expr(0)?;
        self.expect(Tok::As, "before the target type in cast(… as …)")?;
        let mut e = self.cast_to(inner, name)?;
        let end = self.expect(Tok::RParen, "to close the cast")?;
        if let Expr::Call { span, .. } = &mut e {
            *span = start.to(end);
        }
        Ok(e)
    }

    /// The type after AS or `::` -> cast(x, 'type'), which the binder reads.
    #[cfg_attr(feature = "small", optimize(size))]
    fn cast_to(&mut self, inner: Expr, name: &str) -> Result<Expr, Diagnostic> {
        let (ty, sp) = self.ident("as the cast target type")?;
        let ty = match ty.as_str() {
            "int" | "integer" | "int4" | "signed" => "integer",
            "bigint" | "int8" | "long" | "int64" => "bigint",
            "smallint" | "int2" | "short" => "smallint",
            "tinyint" | "int1" => "tinyint",
            "double" | "float8" => {
                if matches!(self.peek(), Tok::Ident(w) if w == "precision") {
                    self.next();
                }
                "double"
            }
            "text" | "varchar" | "string" | "char" | "bpchar" => "varchar",
            "bool" | "boolean" => "boolean",
            "date" => "date",
            "timestamp" | "datetime" => "timestamp",
            other => {
                return Err(Diagnostic::new(format!("cannot cast to '{other}'"), sp).with_hint(match other {
                    "float" | "real" | "float4" => "float is a 32-bit type in DuckDB: use double",
                    "numeric" | "decimal" => "use double, or round(x, digits)",
                    _ => "supported: bigint, integer, smallint, tinyint, double, varchar, boolean, date, timestamp",
                }))
            }
        };
        if let Tok::LParen = self.peek() {
            return Err(Diagnostic::new(format!("{ty} takes no size here"), self.peek_span()));
        }
        if self.peek() == &Tok::With {
            return Err(Diagnostic::new("timestamps with a time zone are not supported", self.peek_span()));
        }
        let span = inner.span().to(sp);
        Ok(Expr::call(name, vec![inner, Expr::Str(ty.into(), sp)], span))
    }
}

#[cfg_attr(feature = "small", optimize(size))]
fn describe(t: &Tok) -> String {
    match t {
        Tok::Number(n, _) | Tok::Double(n) => format!("the number {n}"),
        Tok::Str(s) => format!("the string '{s}'"),
        Tok::Ident(s) => format!("'{s}'"),
        Tok::QuotedIdent(s) => format!("\"{s}\""),
        Tok::Param(s) => format!("the parameter '{s}'"),
        Tok::Eof => "the end of the query".into(),
        Tok::LParen => "'('".into(),
        Tok::RParen => "')'".into(),
        Tok::Comma => "','".into(),
        Tok::Dot => "'.'".into(),
        Tok::Star => "'*'".into(),
        Tok::Slash => "'/'".into(),
        Tok::SlashSlash => "'//'".into(),
        Tok::ColonColon => "'::'".into(),
        Tok::Percent => "'%'".into(),
        Tok::Plus => "'+'".into(),
        Tok::Minus => "'-'".into(),
        Tok::Eq => "'='".into(),
        Tok::Ne => "'!='".into(),
        Tok::Lt => "'<'".into(),
        Tok::Le => "'<='".into(),
        Tok::Gt => "'>'".into(),
        Tok::Ge => "'>='".into(),
        Tok::Concat => "'||'".into(),
        kw => {
            let name = super::lexer::KEYWORDS.iter().find(|(_, k)| k == kw).map_or("", |(n, _)| n);
            format!("the keyword '{name}'")
        }
    }
}


/// `a = b [and c = d …]` into key pairs; anything else is not a join condition.
#[cfg_attr(feature = "small", optimize(size))]
fn flatten_equalities(e: Expr, out: &mut Vec<(Expr, Expr)>) -> Result<(), Diagnostic> {
    match e {
        Expr::Binary { op: BinOp::And, lhs, rhs, .. } => {
            flatten_equalities(*lhs, out)?;
            flatten_equalities(*rhs, out)
        }
        Expr::Binary { op: BinOp::Eq, lhs, rhs, .. }
            if matches!(*lhs, Expr::Column(..)) && matches!(*rhs, Expr::Column(..)) =>
        {
            out.push((*lhs, *rhs));
            Ok(())
        }
        other => Err(Diagnostic::new(
            "a join condition is one or more column equalities: on a.key = b.key [and …]",
            other.span(),
        )
        .with_hint("filters on the joined table belong in WHERE")),
    }
}

#[cfg_attr(feature = "small", optimize(size))]
fn is_aggregate_name(name: &str) -> bool {
    super::binder::FUNCS.iter().any(|f| f.name == name && f.kind == super::binder::FuncKind::Aggregate)
}

/// An aggregate call anywhere in the expression (not inside a subquery).
#[cfg_attr(feature = "small", optimize(size))]
fn is_constant(e: &Expr) -> bool {
    match e {
        Expr::Call { args, .. } => args.iter().all(is_constant),
        Expr::Unary { expr, .. } => is_constant(expr),
        Expr::Binary { lhs, rhs, .. } => is_constant(lhs) && is_constant(rhs),
        Expr::Number(..) | Expr::Str(..) | Expr::Bool(..) | Expr::Null(..) => true,
        _ => false,
    }
}

#[cfg_attr(feature = "small", optimize(size))]
fn has_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Call { name, args, .. } => {
            is_aggregate_name(name) || args.iter().any(has_aggregate)
        }
        Expr::Unary { expr, .. } => has_aggregate(expr),
        Expr::Binary { lhs, rhs, .. } => has_aggregate(lhs) || has_aggregate(rhs),
        Expr::Row(items, _) => items.iter().any(has_aggregate),
        _ => false,
    }
}
