//! Expressions: binding them to the tables being read, then evaluating
//! them per row.
//!
//! Binding happens once per statement. It turns column names into
//! positions (which table of the query, which column of it) and reports
//! unknown names before any row is touched, which is why
//! `SELECT nope FROM t` fails even when `t` is empty.

use std::cell::RefCell;
use std::cmp::Ordering;

use crate::ast::{BinaryOp, Expr, Name, UnaryOp};
use crate::error::{Error, Result};
use crate::table::Column;
use crate::value::{Affinity, Value, compare};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// `IS`: like `=`, but NULL equals NULL.
    Is,
    IsNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Func {
    Abs,
    Coalesce,
    Ifnull,
    Length,
    Lower,
    /// `max(a, b, ...)` with two or more arguments: the largest of them.
    Max,
    Min,
    Typeof,
    Upper,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateKind {
    Count,
    Sum,
    Total,
    Avg,
    Min,
    Max,
    GroupConcat,
}

/// A call of an aggregate function such as `sum(price)`: something worked
/// out from all the rows of a group rather than from one row.
#[derive(Debug, Clone)]
pub struct Aggregate {
    pub kind: AggregateKind,
    /// What is fed to it for each row. `None` for `count(*)`.
    pub arg: Option<BoundExpr>,
    /// `sum(DISTINCT x)`: each different value counts once.
    pub distinct: bool,
    /// The second argument of `group_concat`.
    pub separator: Option<BoundExpr>,
}

/// An expression ready to evaluate against a row.
#[derive(Debug, Clone)]
pub enum BoundExpr {
    Literal(Value),
    /// A column of one of the tables being read.
    Column { source: usize, column: usize },
    /// The hidden integer key of the current row of one of the tables.
    Rowid(usize),
    /// The result of one of the query's aggregate functions for the
    /// current group.
    Aggregate(usize),
    /// Unary plus. Does nothing to the value, but is kept because `+col`
    /// does not carry the column's affinity into comparisons.
    Pos(Box<BoundExpr>),
    Neg(Box<BoundExpr>),
    Not(Box<BoundExpr>),
    Arith(ArithOp, Box<BoundExpr>, Box<BoundExpr>),
    Concat(Box<BoundExpr>, Box<BoundExpr>),
    And(Box<BoundExpr>, Box<BoundExpr>),
    Or(Box<BoundExpr>, Box<BoundExpr>),
    /// `x IS TRUE`, `x IS NOT FALSE`, ...: is the truth of `x` this value?
    /// Unlike a comparison the answer is never NULL.
    Truth {
        expr: Box<BoundExpr>,
        value: bool,
        negated: bool,
    },
    Compare {
        op: CmpOp,
        left: Box<BoundExpr>,
        right: Box<BoundExpr>,
        /// Conversion applied to both sides before comparing.
        affinity: Option<Affinity>,
    },
    InList {
        expr: Box<BoundExpr>,
        list: Vec<BoundExpr>,
        negated: bool,
        affinity: Option<Affinity>,
    },
    Like {
        expr: Box<BoundExpr>,
        pattern: Box<BoundExpr>,
        escape: Option<Box<BoundExpr>>,
        negated: bool,
    },
    Call(Func, Vec<BoundExpr>),
}

/// One of the tables an expression may refer to.
pub struct ScopeSource<'a> {
    /// What its columns may be prefixed with: the table's alias or name.
    pub name: &'a str,
    pub columns: &'a [Column],
    /// Position of the INTEGER PRIMARY KEY column, which `rowid` is then
    /// just another name for.
    pub rowid_alias: Option<usize>,
    /// True for a column joined to one of an earlier table by USING or
    /// NATURAL. Written without a table name, it means the earlier one.
    pub merged: Vec<bool>,
}

/// Where an aggregate function may not be used, and what to say if it is.
#[derive(Clone, Copy)]
pub enum Aggregates<'a> {
    /// Allowed here: each one found is added to this list.
    Collect(&'a RefCell<Vec<Aggregate>>),
    /// Not allowed, as in WHERE.
    Forbid,
    /// Not allowed inside another aggregate, or where there are no rows.
    ForbidNested,
    ForbidInGroupBy,
}

/// What names an expression may refer to.
#[derive(Clone, Copy)]
pub struct Scope<'a> {
    /// The tables being read, in the order written.
    pub sources: &'a [ScopeSource<'a>],
    /// Result-column aliases, tried when no column has the name.
    pub aliases: &'a [(String, &'a Expr)],
    pub aggregates: Aggregates<'a>,
}

impl Scope<'_> {
    /// A scope with no table: only constants can be used.
    pub fn empty() -> Scope<'static> {
        Scope { sources: &[], aliases: &[], aggregates: Aggregates::ForbidNested }
    }
}

/// The current row of one of the tables being read.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    pub rowid: i64,
    /// `None` when a LEFT JOIN found no matching row in this table: all of
    /// its columns then read as NULL.
    pub values: Option<&'a [Value]>,
}

impl Source<'_> {
    pub const ABSENT: Source<'static> = Source { rowid: 0, values: None };
}

/// What an expression is evaluated against: the current row of each table,
/// and the results of the aggregate functions once those are known.
#[derive(Clone, Copy)]
pub struct Row<'a> {
    pub sources: &'a [Source<'a>],
    pub aggregates: &'a [Value],
}

impl<'a> Row<'a> {
    pub const EMPTY: Row<'static> = Row { sources: &[], aggregates: &[] };

    pub fn of(sources: &'a [Source<'a>]) -> Row<'a> {
        Row { sources, aggregates: &[] }
    }
}

pub fn bind(expr: &Expr, scope: &Scope) -> Result<BoundExpr> {
    let bind_box = |e: &Expr| bind(e, scope).map(Box::new);
    Ok(match expr {
        Expr::Literal(v) => BoundExpr::Literal(v.clone()),
        Expr::Boolean(b) => BoundExpr::Literal(Value::from_bool(*b)),
        Expr::Binary(op @ (BinaryOp::Is | BinaryOp::IsNot), left, right)
            if matches!(**right, Expr::Boolean(_)) =>
        {
            let Expr::Boolean(value) = **right else { unreachable!() };
            BoundExpr::Truth { expr: bind_box(left)?, value, negated: *op == BinaryOp::IsNot }
        }
        Expr::Column { table, name, offset, double_quoted } => {
            bind_column(table.as_deref(), name, *offset, *double_quoted, scope)?
        }
        Expr::Unary(op, inner) => {
            let inner = bind_box(inner)?;
            match op {
                UnaryOp::Neg => BoundExpr::Neg(inner),
                UnaryOp::Pos => BoundExpr::Pos(inner),
                UnaryOp::Not => BoundExpr::Not(inner),
            }
        }
        Expr::Binary(op, left, right) => {
            let (left, right) = (bind_box(left)?, bind_box(right)?);
            let arith = |op, l, r| BoundExpr::Arith(op, l, r);
            match op {
                BinaryOp::Add => arith(ArithOp::Add, left, right),
                BinaryOp::Sub => arith(ArithOp::Sub, left, right),
                BinaryOp::Mul => arith(ArithOp::Mul, left, right),
                BinaryOp::Div => arith(ArithOp::Div, left, right),
                BinaryOp::Rem => arith(ArithOp::Rem, left, right),
                BinaryOp::Concat => BoundExpr::Concat(left, right),
                BinaryOp::And => BoundExpr::And(left, right),
                BinaryOp::Or => BoundExpr::Or(left, right),
                BinaryOp::Eq => comparison(CmpOp::Eq, left, right, scope),
                BinaryOp::Ne => comparison(CmpOp::Ne, left, right, scope),
                BinaryOp::Lt => comparison(CmpOp::Lt, left, right, scope),
                BinaryOp::Le => comparison(CmpOp::Le, left, right, scope),
                BinaryOp::Gt => comparison(CmpOp::Gt, left, right, scope),
                BinaryOp::Ge => comparison(CmpOp::Ge, left, right, scope),
                BinaryOp::Is => comparison(CmpOp::Is, left, right, scope),
                BinaryOp::IsNot => comparison(CmpOp::IsNot, left, right, scope),
            }
        }
        Expr::InList { expr, list, negated } => {
            let expr = bind_box(expr)?;
            let list = list.iter().map(|e| bind(e, scope)).collect::<Result<Vec<_>>>()?;
            // The values in the list are converted to match the left side.
            let affinity = expr.affinity(scope).filter(|a| *a != Affinity::Blob);
            BoundExpr::InList { expr, list, negated: *negated, affinity }
        }
        Expr::Between { expr, low, high, negated } => {
            // `x BETWEEN lo AND hi` is exactly `x >= lo AND x <= hi`.
            let expr = bind_box(expr)?;
            let lower = comparison(CmpOp::Ge, expr.clone(), bind_box(low)?, scope);
            let upper = comparison(CmpOp::Le, expr, bind_box(high)?, scope);
            let both = BoundExpr::And(Box::new(lower), Box::new(upper));
            if *negated { BoundExpr::Not(Box::new(both)) } else { both }
        }
        Expr::Like { expr, pattern, escape, negated } => BoundExpr::Like {
            expr: bind_box(expr)?,
            pattern: bind_box(pattern)?,
            escape: escape.as_deref().map(bind_box).transpose()?,
            negated: *negated,
        },
        Expr::Function { name, args, star, distinct } => {
            bind_function(name, args, *star, *distinct, scope)?
        }
    })
}

fn bind_column(
    table: Option<&str>,
    name: &str,
    offset: usize,
    double_quoted: bool,
    scope: &Scope,
) -> Result<BoundExpr> {
    let full = match table {
        Some(t) => format!("{t}.{name}"),
        None => name.to_string(),
    };
    let ambiguous = || Error::parse_at(format!("ambiguous column name: {full}"), offset);
    // The tables the name could belong to.
    let candidates = || {
        scope
            .sources
            .iter()
            .enumerate()
            .filter(|(_, source)| table.is_none_or(|t| source.name.eq_ignore_ascii_case(t)))
    };

    let mut found = None;
    for (s, source) in candidates() {
        let Some(c) = source.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)) else {
            continue;
        };
        if table.is_none() && source.merged[c] {
            continue;
        }
        if found.is_some() {
            return Err(ambiguous());
        }
        found = Some(BoundExpr::Column { source: s, column: c });
    }
    if let Some(column) = found {
        return Ok(column);
    }

    if ["rowid", "oid", "_rowid_"].iter().any(|r| r.eq_ignore_ascii_case(name)) {
        let mut tables = candidates();
        if let (Some((s, source)), None) = (tables.next(), tables.next()) {
            return Ok(match source.rowid_alias {
                Some(column) => BoundExpr::Column { source: s, column },
                None => BoundExpr::Rowid(s),
            });
        }
    }
    if table.is_none() {
        if let Some((_, aliased)) = scope.aliases.iter().find(|(a, _)| a.eq_ignore_ascii_case(name)) {
            // The aliased expression may not itself use aliases.
            return bind(aliased, &Scope { aliases: &[], ..*scope });
        }
        if double_quoted {
            return Ok(BoundExpr::Literal(Value::Text(name.to_string())));
        }
    }
    Err(Error::parse_at(format!("no such column: {full}"), offset))
}

pub fn comparison(op: CmpOp, left: Box<BoundExpr>, right: Box<BoundExpr>, scope: &Scope) -> BoundExpr {
    let affinity = comparison_affinity(left.affinity(scope), right.affinity(scope));
    BoundExpr::Compare { op, left, right, affinity }
}

/// SQLite's rule for which conversion a comparison applies to its operands,
/// given the affinity of each side (`None` for anything that is not a column).
fn comparison_affinity(left: Option<Affinity>, right: Option<Affinity>) -> Option<Affinity> {
    let affinity = match (left, right) {
        // Two columns: compare as numbers if either is numeric, else as stored.
        (Some(l), Some(r)) => {
            if l.is_numeric() || r.is_numeric() { Affinity::Numeric } else { Affinity::Blob }
        }
        // A column and a plain value: the value is converted to suit the column.
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => Affinity::Blob,
    };
    (affinity != Affinity::Blob).then_some(affinity)
}

fn bind_function(
    name: &Name,
    args: &[Expr],
    star: bool,
    distinct: bool,
    scope: &Scope,
) -> Result<BoundExpr> {
    let lower = name.text.to_ascii_lowercase();
    let wrong_arguments = || {
        Error::parse_at(
            format!("wrong number of arguments to function {}()", name.text),
            name.offset,
        )
    };
    let aggregate = match lower.as_str() {
        "count" => Some((AggregateKind::Count, star || args.len() <= 1)),
        "sum" => Some((AggregateKind::Sum, args.len() == 1)),
        "total" => Some((AggregateKind::Total, args.len() == 1)),
        "avg" => Some((AggregateKind::Avg, args.len() == 1)),
        // With two or more arguments these are ordinary functions.
        "min" if args.len() < 2 => Some((AggregateKind::Min, args.len() == 1)),
        "max" if args.len() < 2 => Some((AggregateKind::Max, args.len() == 1)),
        "group_concat" => Some((AggregateKind::GroupConcat, (1..=2).contains(&args.len()))),
        _ => None,
    };
    if let Some((kind, arity_ok)) = aggregate {
        if !arity_ok || (star && kind != AggregateKind::Count) {
            return Err(wrong_arguments());
        }
        if distinct && args.len() != 1 {
            return Err(Error::parse("DISTINCT aggregates must have exactly one argument"));
        }
        let list = match scope.aggregates {
            Aggregates::Collect(list) => list,
            Aggregates::Forbid => {
                return Err(Error::parse_at(
                    format!("misuse of aggregate: {}()", name.text),
                    name.offset,
                ));
            }
            Aggregates::ForbidNested => {
                return Err(Error::parse_at(
                    format!("misuse of aggregate function {}()", name.text),
                    name.offset,
                ));
            }
            Aggregates::ForbidInGroupBy => {
                return Err(Error::parse("aggregate functions are not allowed in the GROUP BY clause"));
            }
        };
        // What goes into an aggregate is worked out row by row, so it
        // cannot itself use an aggregate or an alias.
        let inner = Scope { aliases: &[], aggregates: Aggregates::ForbidNested, ..*scope };
        let mut bound = args.iter().map(|e| bind(e, &inner)).collect::<Result<Vec<_>>>()?;
        let separator = if bound.len() == 2 { bound.pop() } else { None };
        let mut list = list.borrow_mut();
        list.push(Aggregate { kind, arg: bound.pop(), distinct, separator });
        return Ok(BoundExpr::Aggregate(list.len() - 1));
    }

    let (func, arity_ok) = match lower.as_str() {
        "abs" => (Func::Abs, args.len() == 1),
        "coalesce" => (Func::Coalesce, args.len() >= 2),
        "ifnull" => (Func::Ifnull, args.len() == 2),
        "length" => (Func::Length, args.len() == 1),
        "lower" => (Func::Lower, args.len() == 1),
        "max" => (Func::Max, true),
        "min" => (Func::Min, true),
        "typeof" => (Func::Typeof, args.len() == 1),
        "upper" => (Func::Upper, args.len() == 1),
        _ => return Err(Error::parse_at(format!("no such function: {}", name.text), name.offset)),
    };
    if star || !arity_ok {
        return Err(wrong_arguments());
    }
    if distinct {
        return Err(Error::parse_at(
            format!("DISTINCT is only for aggregate functions, and {}() is not one", name.text),
            name.offset,
        ));
    }
    let args = args.iter().map(|e| bind(e, scope)).collect::<Result<Vec<_>>>()?;
    Ok(BoundExpr::Call(func, args))
}

impl BoundExpr {
    /// The affinity this expression brings to a comparison: a column's own
    /// affinity, nothing for any other kind of expression.
    pub fn affinity(&self, scope: &Scope) -> Option<Affinity> {
        match self {
            BoundExpr::Column { source, column } => {
                Some(scope.sources[*source].columns[*column].affinity)
            }
            BoundExpr::Rowid(_) => Some(Affinity::Integer),
            _ => None,
        }
    }

    /// Call `visit` on this expression and everything inside it.
    pub fn walk(&self, visit: &mut dyn FnMut(&BoundExpr)) {
        visit(self);
        match self {
            BoundExpr::Literal(_)
            | BoundExpr::Column { .. }
            | BoundExpr::Rowid(_)
            | BoundExpr::Aggregate(_) => {}
            BoundExpr::Pos(e) | BoundExpr::Neg(e) | BoundExpr::Not(e) => e.walk(visit),
            BoundExpr::Truth { expr, .. } => expr.walk(visit),
            BoundExpr::Arith(_, l, r)
            | BoundExpr::Concat(l, r)
            | BoundExpr::And(l, r)
            | BoundExpr::Or(l, r) => {
                l.walk(visit);
                r.walk(visit);
            }
            BoundExpr::Compare { left, right, .. } => {
                left.walk(visit);
                right.walk(visit);
            }
            BoundExpr::InList { expr, list, .. } => {
                expr.walk(visit);
                list.iter().for_each(|e| e.walk(visit));
            }
            BoundExpr::Like { expr, pattern, escape, .. } => {
                expr.walk(visit);
                pattern.walk(visit);
                if let Some(e) = escape {
                    e.walk(visit);
                }
            }
            BoundExpr::Call(_, args) => args.iter().for_each(|e| e.walk(visit)),
        }
    }

    /// Which tables the expression reads, as a set of bits: bit `n` is set
    /// if it uses a column of table `n`.
    pub fn tables_used(&self) -> u64 {
        let mut used = 0;
        self.walk(&mut |e| {
            if let BoundExpr::Column { source, .. } | BoundExpr::Rowid(source) = e {
                used |= 1 << source;
            }
        });
        used
    }

    pub fn uses_aggregates(&self) -> bool {
        let mut found = false;
        self.walk(&mut |e| found |= matches!(e, BoundExpr::Aggregate(_)));
        found
    }

    pub fn eval(&self, row: Row) -> Result<Value> {
        Ok(match self {
            BoundExpr::Literal(v) => v.clone(),
            BoundExpr::Column { source, column } => match row.sources[*source].values {
                Some(values) => values[*column].clone(),
                None => Value::Null,
            },
            BoundExpr::Rowid(source) => match row.sources[*source] {
                Source { values: None, .. } => Value::Null,
                Source { rowid, .. } => Value::Integer(rowid),
            },
            BoundExpr::Aggregate(i) => row.aggregates[*i].clone(),
            BoundExpr::Pos(inner) => inner.eval(row)?,
            BoundExpr::Neg(inner) => match inner.eval(row)?.to_numeric() {
                Value::Integer(i) => match i.checked_neg() {
                    Some(n) => Value::Integer(n),
                    None => Value::Real(-(i as f64)),
                },
                Value::Real(r) => Value::Real(-r),
                other => other,
            },
            BoundExpr::Not(inner) => match inner.eval(row)?.truth() {
                Some(b) => Value::from_bool(!b),
                None => Value::Null,
            },
            BoundExpr::Arith(op, left, right) => arithmetic(*op, left.eval(row)?, right.eval(row)?),
            BoundExpr::Concat(left, right) => {
                match (left.eval(row)?.to_text(), right.eval(row)?.to_text()) {
                    (Some(l), Some(r)) => Value::Text(l + &r),
                    _ => Value::Null,
                }
            }
            // AND and OR use three-valued logic: NULL means "unknown".
            BoundExpr::And(left, right) => match left.eval(row)?.truth() {
                Some(false) => Value::from_bool(false),
                l => match (l, right.eval(row)?.truth()) {
                    (_, Some(false)) => Value::from_bool(false),
                    (Some(true), Some(true)) => Value::from_bool(true),
                    _ => Value::Null,
                },
            },
            BoundExpr::Or(left, right) => match left.eval(row)?.truth() {
                Some(true) => Value::from_bool(true),
                l => match (l, right.eval(row)?.truth()) {
                    (_, Some(true)) => Value::from_bool(true),
                    (Some(false), Some(false)) => Value::from_bool(false),
                    _ => Value::Null,
                },
            },
            BoundExpr::Truth { expr, value, negated } => {
                Value::from_bool((expr.eval(row)?.truth() == Some(*value)) != *negated)
            }
            BoundExpr::Compare { op, left, right, affinity } => {
                compare_op(*op, left.eval(row)?, right.eval(row)?, *affinity)
            }
            BoundExpr::InList { expr, list, negated, affinity } => {
                let needle = expr.eval(row)?;
                if list.is_empty() {
                    return Ok(Value::from_bool(*negated));
                }
                if needle.is_null() {
                    return Ok(Value::Null);
                }
                let mut saw_null = false;
                let mut found = false;
                for item in list {
                    match compare_op(CmpOp::Eq, needle.clone(), item.eval(row)?, *affinity) {
                        Value::Null => saw_null = true,
                        Value::Integer(1) => {
                            found = true;
                            break;
                        }
                        _ => {}
                    }
                }
                if found {
                    Value::from_bool(!*negated)
                } else if saw_null {
                    Value::Null
                } else {
                    Value::from_bool(*negated)
                }
            }
            BoundExpr::Like { expr, pattern, escape, negated } => {
                let escape = match escape {
                    None => None,
                    Some(e) => {
                        let text = e.eval(row)?.to_text().unwrap_or_default();
                        let mut chars = text.chars();
                        match (chars.next(), chars.next()) {
                            (Some(c), None) => Some(c),
                            _ => {
                                return Err(Error::runtime(
                                    "ESCAPE expression must be a single character",
                                ));
                            }
                        }
                    }
                };
                match (expr.eval(row)?.to_text(), pattern.eval(row)?.to_text()) {
                    (Some(text), Some(pattern)) => {
                        Value::from_bool(like(&pattern, &text, escape) != *negated)
                    }
                    _ => Value::Null,
                }
            }
            BoundExpr::Call(func, args) => call(*func, args, row)?,
        })
    }
}

pub fn compare_op(op: CmpOp, left: Value, right: Value, affinity: Option<Affinity>) -> Value {
    let (left, right) = match affinity {
        Some(a) => (left.apply_comparison_affinity(a), right.apply_comparison_affinity(a)),
        None => (left, right),
    };
    let null_safe = matches!(op, CmpOp::Is | CmpOp::IsNot);
    if !null_safe && (left.is_null() || right.is_null()) {
        return Value::Null;
    }
    let ord = compare(&left, &right);
    Value::from_bool(match op {
        CmpOp::Eq | CmpOp::Is => ord == Ordering::Equal,
        CmpOp::Ne | CmpOp::IsNot => ord != Ordering::Equal,
        CmpOp::Lt => ord == Ordering::Less,
        CmpOp::Le => ord != Ordering::Greater,
        CmpOp::Gt => ord == Ordering::Greater,
        CmpOp::Ge => ord != Ordering::Less,
    })
}

fn real(f: f64) -> Value {
    if f.is_nan() { Value::Null } else { Value::Real(f) }
}

fn arithmetic(op: ArithOp, left: Value, right: Value) -> Value {
    let (l, r) = (left.to_numeric(), right.to_numeric());
    if l.is_null() || r.is_null() {
        return Value::Null;
    }
    let both_integers = matches!((&l, &r), (Value::Integer(_), Value::Integer(_)));

    // Remainder always works on whole numbers, but the result is a REAL if
    // either operand was. Division by zero gives NULL.
    if op == ArithOp::Rem {
        return match (left.to_integer(), right.to_integer()) {
            (_, 0) => Value::Null,
            (a, b) => {
                let rem = a.checked_rem(b).unwrap_or(0);
                if both_integers { Value::Integer(rem) } else { Value::Real(rem as f64) }
            }
        };
    }

    match (l, r) {
        // Integer arithmetic stays exact; on overflow it falls back to reals.
        (Value::Integer(a), Value::Integer(b)) => {
            let (fa, fb) = (a as f64, b as f64);
            match op {
                ArithOp::Add => a.checked_add(b).map_or(real(fa + fb), Value::Integer),
                ArithOp::Sub => a.checked_sub(b).map_or(real(fa - fb), Value::Integer),
                ArithOp::Mul => a.checked_mul(b).map_or(real(fa * fb), Value::Integer),
                ArithOp::Div if b == 0 => Value::Null,
                ArithOp::Div => a.checked_div(b).map_or(real(fa / fb), Value::Integer),
                ArithOp::Rem => unreachable!(),
            }
        }
        (l, r) => {
            let (a, b) = (l.as_f64(), r.as_f64());
            match op {
                ArithOp::Add => real(a + b),
                ArithOp::Sub => real(a - b),
                ArithOp::Mul => real(a * b),
                ArithOp::Div if b == 0.0 => Value::Null,
                ArithOp::Div => real(a / b),
                ArithOp::Rem => unreachable!(),
            }
        }
    }
}

fn call(func: Func, args: &[BoundExpr], row: Row) -> Result<Value> {
    Ok(match func {
        Func::Coalesce | Func::Ifnull => {
            for arg in args {
                let v = arg.eval(row)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Value::Null
        }
        Func::Abs => match args[0].eval(row)? {
            Value::Null => Value::Null,
            Value::Integer(i) => match i.checked_abs() {
                Some(n) => Value::Integer(n),
                None => return Err(Error::runtime("integer overflow")),
            },
            other => Value::Real(other.as_f64().abs()),
        },
        Func::Length => match args[0].eval(row)? {
            Value::Null => Value::Null,
            Value::Blob(b) => Value::Integer(b.len() as i64),
            // Characters, not bytes. Like SQLite, counting stops at a zero character.
            other => {
                let text = other.to_text().unwrap_or_default();
                Value::Integer(text.chars().take_while(|c| *c != '\0').count() as i64)
            }
        },
        Func::Lower => match args[0].eval(row)?.to_text() {
            Some(s) => Value::Text(s.to_ascii_lowercase()),
            None => Value::Null,
        },
        Func::Upper => match args[0].eval(row)?.to_text() {
            Some(s) => Value::Text(s.to_ascii_uppercase()),
            None => Value::Null,
        },
        Func::Max | Func::Min => {
            // NULL if any argument is NULL, unlike the aggregates.
            let mut best = args[0].eval(row)?;
            for arg in &args[1..] {
                if best.is_null() {
                    break;
                }
                let v = arg.eval(row)?;
                let better = match func {
                    Func::Max => compare(&v, &best) == Ordering::Greater,
                    _ => compare(&v, &best) == Ordering::Less,
                };
                if v.is_null() || better {
                    best = v;
                }
            }
            best
        }
        Func::Typeof => Value::Text(args[0].eval(row)?.type_name().to_string()),
    })
}

/// SQL `LIKE`: `%` matches any run of characters, `_` matches exactly one,
/// and letters match regardless of case (ASCII letters only, as in SQLite).
pub fn like(pattern: &str, text: &str, escape: Option<char>) -> bool {
    enum Part {
        Any,
        One,
        Exactly(char),
    }
    let mut parts = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        parts.push(if Some(c) == escape {
            Part::Exactly(chars.next().unwrap_or(c))
        } else if c == '%' {
            Part::Any
        } else if c == '_' {
            Part::One
        } else {
            Part::Exactly(c)
        });
    }
    let text: Vec<char> = text.chars().collect();

    // Walk both in step. On a mismatch, go back to the last `%` and let it
    // swallow one more character.
    let (mut p, mut t) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while t < text.len() {
        let matches_here = match parts.get(p) {
            Some(Part::One) => true,
            Some(Part::Exactly(c)) => c.eq_ignore_ascii_case(&text[t]),
            _ => false,
        };
        if matches_here {
            p += 1;
            t += 1;
        } else if matches!(parts.get(p), Some(Part::Any)) {
            backtrack = Some((p, t));
            p += 1;
        } else if let Some((bp, bt)) = backtrack {
            p = bp + 1;
            t = bt + 1;
            backtrack = Some((bp, bt + 1));
        } else {
            return false;
        }
    }
    parts[p..].iter().all(|part| matches!(part, Part::Any))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_patterns() {
        assert!(like("a%", "Apple", None));
        assert!(like("%pl_", "apple", None));
        assert!(like("%", "", None));
        assert!(like("a%b%c", "aXbYbZc", None));
        assert!(!like("a_c", "ac", None));
        assert!(!like("abc", "abcd", None));
        assert!(like("100\\%", "100%", Some('\\')));
        assert!(!like("100\\%", "1000", Some('\\')));
        assert!(like("_é", "xé", None));
        assert!(!like("é", "É", None));
    }

    #[test]
    fn arithmetic_rules() {
        use Value::*;
        assert_eq!(arithmetic(ArithOp::Div, Integer(-7), Integer(2)), Integer(-3));
        assert_eq!(arithmetic(ArithOp::Rem, Integer(-7), Integer(3)), Integer(-1));
        assert_eq!(arithmetic(ArithOp::Div, Integer(7), Integer(0)), Null);
        assert_eq!(arithmetic(ArithOp::Div, Integer(1), Real(0.0)), Null);
        assert_eq!(arithmetic(ArithOp::Rem, Real(5.5), Integer(2)), Real(1.0));
        assert_eq!(arithmetic(ArithOp::Add, Integer(i64::MAX), Integer(1)), Real(9223372036854775808.0));
        assert_eq!(arithmetic(ArithOp::Add, Text("12abc".into()), Integer(1)), Integer(13));
        assert_eq!(arithmetic(ArithOp::Add, Text("1e2".into()), Integer(0)), Real(100.0));
        assert_eq!(arithmetic(ArithOp::Mul, Null, Integer(1)), Null);
        assert_eq!(arithmetic(ArithOp::Rem, Integer(i64::MIN), Integer(-1)), Integer(0));
        // Text is cut at the first non-digit for %, so '1e1' counts as 1 here.
        assert_eq!(arithmetic(ArithOp::Rem, Text("1e1".into()), Integer(-7)), Real(1.0));
        assert_eq!(arithmetic(ArithOp::Rem, Text("12abc".into()), Integer(5)), Integer(2));
    }
}
