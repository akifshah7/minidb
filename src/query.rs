//! Working out what a SELECT means: which tables it reads, what each
//! name in it refers to, and what it must produce. The result, a
//! [`Query`], is what the planner (`plan.rs`) and the executor (`exec.rs`)
//! work from.

use std::cell::RefCell;

use crate::ast::*;
use crate::error::{Error, MISMATCH, Result};
use crate::expr::{Aggregate, Aggregates, BoundExpr, CmpOp, Row, Scope, ScopeSource, bind};
use crate::table::Table;
use crate::value::{Affinity, Value};

/// A join can read at most this many tables: one bit each in a `u64`.
const MAX_TABLES: usize = 64;

pub struct Query<'a> {
    /// The tables read, in the order written. The same table may appear
    /// more than once, under different names.
    pub tables: Vec<&'a Table>,
    /// What each table is called in this query: its alias, or its name.
    pub names: Vec<String>,
    /// For each table, whether it was added with LEFT JOIN.
    pub left: Vec<bool>,
    /// For each LEFT JOIN table, the conditions that decide whether one of
    /// its rows matches. (For other joins they are simply part of `filters`.)
    pub on: Vec<Vec<BoundExpr>>,
    /// True if the tables must be read in the order written.
    pub keep_order: bool,
    /// Conditions every result row must meet: the WHERE clause, split at
    /// each AND, plus the join conditions of ordinary joins.
    pub filters: Vec<BoundExpr>,
    pub outputs: Vec<BoundExpr>,
    pub headers: Vec<String>,
    /// For UPDATE and DELETE, what becomes of the rows found.
    pub change: Option<RowChange>,
    pub distinct: bool,
    /// Present when the query has GROUP BY or uses an aggregate function.
    pub grouping: Option<Grouping>,
    pub order: Vec<SortTerm>,
    pub limit: Option<usize>,
    pub offset: usize,
}

pub struct Grouping {
    /// Rows with equal values for all of these form one group. Empty when
    /// there is no GROUP BY: then all rows together are the one group.
    pub keys: Vec<BoundExpr>,
    pub aggregates: Vec<Aggregate>,
    pub having: Option<BoundExpr>,
}

pub struct SortTerm {
    pub key: BoundExpr,
    pub descending: bool,
    pub nulls_first: bool,
}

/// How a table appears to expressions under the name `name`.
pub fn scope_source<'a>(table: &'a Table, name: &'a str) -> ScopeSource<'a> {
    ScopeSource {
        name,
        columns: &table.columns,
        rowid_alias: table.rowid_alias,
        merged: vec![false; table.columns.len()],
    }
}

/// What an UPDATE or DELETE does to the rows it finds.
#[derive(Clone, Copy, PartialEq)]
pub enum RowChange {
    /// They are changed, or deleted, as they are found.
    InPlace,
    /// They get new rowids (`UPDATE t SET id = ...`), so all of them are
    /// found first and only then changed.
    Moved,
}

/// The query behind `UPDATE table ... WHERE filter` or `DELETE`: one
/// table, nothing to output. As in SQLite, only the WHERE clause counts
/// as what the search looks at: an index that holds its columns will do,
/// whatever else the statement goes on to read from each row.
pub fn single_table<'a>(table: &'a Table, filter: Option<&Expr>, change: RowChange) -> Result<Query<'a>> {
    let sources = [scope_source(table, &table.name)];
    let scope = Scope { sources: &sources, aliases: &[], aggregates: Aggregates::ForbidNested };
    let mut filters = Vec::new();
    if let Some(filter) = filter {
        split_and(bind(filter, &scope)?, &mut filters);
    }
    Ok(Query {
        tables: vec![table],
        names: vec![table.name.clone()],
        left: vec![false],
        on: vec![Vec::new()],
        keep_order: true,
        filters,
        outputs: Vec::new(),
        headers: Vec::new(),
        change: Some(change),
        distinct: false,
        grouping: None,
        order: Vec::new(),
        limit: None,
        offset: 0,
    })
}

pub fn bind_select<'a>(all_tables: &'a [Table], sel: &Select) -> Result<Query<'a>> {
    if sel.from.len() > MAX_TABLES {
        return Err(Error::parse(format!("at most {MAX_TABLES} tables in a join")));
    }

    // The tables, and the columns that USING and NATURAL join them on.
    let mut tables: Vec<&Table> = Vec::new();
    let mut sources: Vec<ScopeSource> = Vec::new();
    // (table, its column, the earlier table and column it must equal)
    let mut shared: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (k, from) in sel.from.iter().enumerate() {
        let table = all_tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(&from.name.text))
            .ok_or_else(|| Error::parse(format!("no such table: {}", from.name.text)))?;
        let mut source = scope_source(table, from.alias.as_deref().unwrap_or(&table.name));

        // Where an earlier table has a column of this name.
        let earlier = |name: &str| {
            sources.iter().enumerate().find_map(|(s, source): (usize, &ScopeSource)| {
                let c = source.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name))?;
                (!source.merged[c]).then_some((s, c))
            })
        };
        let mut names: Vec<&str> = from.join.using.iter().map(|n| n.text.as_str()).collect();
        if from.join.natural {
            names.extend(
                table.columns.iter().map(|c| c.name.as_str()).filter(|name| earlier(name).is_some()),
            );
        }
        for name in names {
            let (Some((s, c)), Some(here)) = (earlier(name), table.column_index(name)) else {
                return Err(Error::parse(format!(
                    "cannot join using column {name} - column not present in both tables"
                )));
            };
            source.merged[here] = true;
            shared.push((k, here, s, c));
        }
        tables.push(table);
        sources.push(source);
    }

    // The output columns: what to compute and what to call it.
    let collected = RefCell::new(Vec::new());
    let select_scope =
        Scope { sources: &sources, aliases: &[], aggregates: Aggregates::Collect(&collected) };
    let mut outputs: Vec<BoundExpr> = Vec::new();
    let mut headers: Vec<String> = Vec::new();
    // Aliases: the expression each stands for, and the output column it is.
    let mut aliases: Vec<(String, &Expr)> = Vec::new();
    let mut alias_outputs: Vec<(&str, usize)> = Vec::new();
    for column in &sel.columns {
        match column {
            ResultColumn::Star(_) | ResultColumn::TableStar(_) => {
                let only = match column {
                    ResultColumn::TableStar(name) => Some(name),
                    _ => None,
                };
                // `*` cannot tell two tables of the same name apart.
                if let ResultColumn::Star(offset) = column {
                    for (s, source) in sources.iter().enumerate() {
                        if sources[..s].iter().any(|e| e.name.eq_ignore_ascii_case(source.name))
                            && let Some(first) = source.columns.first()
                        {
                            return Err(Error::parse_at(
                                format!("ambiguous column name: main.{}.{}", source.name, first.name),
                                *offset,
                            ));
                        }
                    }
                }
                let before = outputs.len();
                for (s, source) in sources.iter().enumerate() {
                    if only.is_some_and(|name| !source.name.eq_ignore_ascii_case(&name.text)) {
                        continue;
                    }
                    for (c, column) in source.columns.iter().enumerate() {
                        // `*` shows a column joined by USING only once.
                        if only.is_none() && source.merged[c] {
                            continue;
                        }
                        outputs.push(BoundExpr::Column { source: s, column: c });
                        headers.push(column.name.clone());
                    }
                }
                if outputs.len() == before {
                    return Err(Error::parse(match only {
                        Some(name) => format!("no such table: {}", name.text),
                        None => "no tables specified".to_string(),
                    }));
                }
            }
            ResultColumn::Expr { expr, alias, text } => {
                let bound = bind(expr, &select_scope)?;
                let header = match (alias, expr, &bound) {
                    (Some(alias), _, _) => {
                        aliases.push((alias.clone(), expr));
                        alias_outputs.push((alias, outputs.len()));
                        alias.clone()
                    }
                    // A plain column reference is headed by the column's real name.
                    (None, Expr::Column { .. }, BoundExpr::Column { source, column }) => {
                        sources[*source].columns[*column].name.clone()
                    }
                    _ => text.clone(),
                };
                outputs.push(bound);
                headers.push(header);
            }
        }
    }

    // WHERE and the join conditions. An aggregate cannot be used in them:
    // they choose the rows the aggregates are worked out from.
    // (SQLite words the complaint differently when the query has totals.)
    let has_totals = !sel.group_by.is_empty() || !collected.borrow().is_empty();
    let forbid = if has_totals { Aggregates::Forbid } else { Aggregates::ForbidNested };
    let row_scope = Scope { sources: &sources, aliases: &aliases, aggregates: forbid };
    let mut filters = Vec::new();
    let mut on: Vec<Vec<BoundExpr>> = sources.iter().map(|_| Vec::new()).collect();
    let left: Vec<bool> = sel.from.iter().map(|f| f.join.kind == JoinKind::Left).collect();
    for (k, from) in sel.from.iter().enumerate() {
        let conditions = if left[k] { &mut on[k] } else { &mut filters };
        if let Some(condition) = &from.join.on {
            // SQLite does not point at the place of a mistake in ON.
            let bound = bind(condition, &Scope { aliases: &[], ..row_scope })
                .map_err(|e| Error { offset: None, ..e })?;
            if left[k] && bound.tables_used() >> (k + 1) != 0 {
                return Err(Error::parse("ON clause references tables to its right"));
            }
            split_and(bound, conditions);
        }
        for &(_, here, s, c) in shared.iter().filter(|(table, ..)| *table == k) {
            let left_side = BoundExpr::Column { source: s, column: c };
            let right_side = BoundExpr::Column { source: k, column: here };
            conditions.push(crate::expr::comparison(
                CmpOp::Eq,
                Box::new(left_side),
                Box::new(right_side),
                &row_scope,
            ));
        }
    }
    if let Some(filter) = &sel.filter {
        split_and(bind(filter, &row_scope)?, &mut filters);
    }

    // GROUP BY terms may name an output column by alias or by position.
    let group_scope = Scope { aggregates: Aggregates::ForbidInGroupBy, ..row_scope };
    let mut keys = Vec::new();
    for (n, term) in sel.group_by.iter().enumerate() {
        keys.push(match constant_integer(term) {
            Some(position) => {
                let output = output_at(position, &outputs, n, "GROUP", sel.group_by_offsets[n])?;
                if output.uses_aggregates() {
                    return Err(Error::parse(
                        "aggregate functions are not allowed in the GROUP BY clause",
                    ));
                }
                output.clone()
            }
            None => bind(term, &group_scope)?,
        });
    }

    let mut is_aggregate = !keys.is_empty() || !collected.borrow().is_empty();
    let aggregate_scope = Scope { aggregates: Aggregates::Collect(&collected), ..row_scope };
    let having = match &sel.having {
        None => None,
        Some(_) if !is_aggregate => {
            return Err(Error::parse("HAVING clause on a non-aggregate query"));
        }
        Some(having) => Some(bind(having, &aggregate_scope)?),
    };

    // ORDER BY terms may name an output column by alias or by position too.
    let order_scope =
        if is_aggregate { aggregate_scope } else { Scope { aggregates: Aggregates::Forbid, ..row_scope } };
    let mut order = Vec::new();
    for (n, term) in sel.order_by.iter().enumerate() {
        let alias = match &term.expr {
            Expr::Column { table: None, name, .. } => {
                alias_outputs.iter().find(|(alias, _)| alias.eq_ignore_ascii_case(name))
            }
            _ => None,
        };
        let key = match (alias, constant_integer(&term.expr)) {
            (Some((_, output)), _) => outputs[*output].clone(),
            (None, Some(position)) => output_at(position, &outputs, n, "ORDER", term.offset)?.clone(),
            (None, None) => bind(&term.expr, &order_scope)?,
        };
        // NULLs sort as the smallest value unless NULLS FIRST/LAST says otherwise.
        let nulls_first = term.nulls_first.unwrap_or(!term.descending);
        order.push(SortTerm { key, descending: term.descending, nulls_first });
    }
    is_aggregate |= !collected.borrow().is_empty();

    let limit = sel.limit.as_ref().map(limit_value).transpose()?;
    let offset = sel.offset.as_ref().map(limit_value).transpose()?.unwrap_or(0).max(0) as usize;
    // A negative LIMIT means no limit.
    let limit = limit.and_then(|n| usize::try_from(n).ok());

    let names = sources.iter().map(|s| s.name.to_string()).collect();
    drop(sources);
    let grouping =
        is_aggregate.then(|| Grouping { keys, aggregates: collected.into_inner(), having });
    Ok(Query {
        tables,
        names,
        // A LEFT JOIN decides which side keeps its unmatched rows, and
        // CROSS JOIN is how to ask for the order written.
        keep_order: sel.from.iter().any(|f| f.join.kind != JoinKind::Inner),
        left,
        on,
        filters,
        outputs,
        headers,
        change: None,
        distinct: sel.distinct,
        grouping,
        order,
        limit,
        offset,
    })
}

impl Query<'_> {
    /// Which columns of table `t` the query looks at, not counting the
    /// rowid.
    pub fn columns_used(&self, t: usize) -> Option<Vec<bool>> {
        let table = self.tables[t];
        let mut used = vec![false; table.columns.len()];
        let mut note = |e: &BoundExpr| {
            if let BoundExpr::Column { source, column } = e
                && *source == t
                && table.rowid_alias != Some(*column)
            {
                used[*column] = true;
            }
        };
        let grouping = self.grouping.iter();
        let aggregates = grouping.clone().flat_map(|g| &g.aggregates);
        self.filters
            .iter()
            .chain(self.on.iter().flatten())
            .chain(&self.outputs)
            .chain(self.order.iter().map(|term| &term.key))
            .chain(grouping.clone().flat_map(|g| &g.keys))
            .chain(grouping.flat_map(|g| &g.having))
            .chain(aggregates.clone().flat_map(|a| &a.arg))
            .chain(aggregates.flat_map(|a| &a.separator))
            .for_each(|e| e.walk(&mut note));
        Some(used)
    }
}

/// Split `a AND b AND c` into its parts: a row passes the whole exactly
/// when it passes each part.
fn split_and(expr: BoundExpr, parts: &mut Vec<BoundExpr>) {
    match expr {
        BoundExpr::And(left, right) => {
            split_and(*left, parts);
            split_and(*right, parts);
        }
        other => parts.push(other),
    }
}

/// The output column a GROUP BY or ORDER BY term like `2` refers to.
fn output_at<'e>(
    position: i64,
    outputs: &'e [BoundExpr],
    term: usize,
    clause: &str,
    offset: usize,
) -> Result<&'e BoundExpr> {
    if position < 1 || position > outputs.len() as i64 {
        let message = format!(
            "{} {clause} BY term out of range - should be between 1 and {}",
            ordinal(term + 1),
            outputs.len()
        );
        // SQLite points at the number only when it is too small.
        return Err(if position < 1 { Error::parse_at(message, offset) } else { Error::parse(message) });
    }
    Ok(&outputs[position as usize - 1])
}

/// The value of a GROUP BY or ORDER BY term that is a plain integer such
/// as `2` or `-1`, which selects an output column by position. Integers
/// too big for 32 bits are treated as ordinary expressions instead, as in
/// SQLite.
fn constant_integer(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Literal(Value::Integer(i)) if i32::try_from(*i).is_ok() => Some(*i),
        Expr::Unary(UnaryOp::Neg, inner) => constant_integer(inner).map(|i| -i),
        Expr::Unary(UnaryOp::Pos, inner) => constant_integer(inner),
        _ => None,
    }
}

/// Evaluate a LIMIT or OFFSET expression, which must come out as an integer.
fn limit_value(expr: &Expr) -> Result<i64> {
    let value = bind(expr, &Scope::empty())?.eval(Row::EMPTY)?;
    match value.apply_affinity(Affinity::Integer) {
        Value::Integer(n) => Ok(n),
        _ => Err(Error::runtime_code("datatype mismatch", MISMATCH)),
    }
}

/// 1 -> "1st", 2 -> "2nd", 11 -> "11th", ...
fn ordinal(n: usize) -> String {
    let suffix = match (n % 10, n / 10 % 10) {
        (_, 1) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}
