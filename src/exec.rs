//! Running a planned query.
//!
//! The tables are read as nested loops, one loop per table in the order
//! the plan gives. Each complete combination of rows that passes the
//! conditions is handed on: straight to the output, or into the groups of
//! a GROUP BY, whose results become the output once every row is in.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use crate::aggregate::Accumulator;
use crate::error::Result;
use crate::expr::{AggregateKind, BoundExpr, Row, Source};
use crate::plan::{Access, Level, Limit, Plan, Probe};
use crate::query::{Grouping, Query, SortTerm};
use crate::table::{Table, key_range};
use crate::value::{Affinity, Key, Value, compare};

type Rows<'a> = Box<dyn Iterator<Item = (i64, &'a [Value])> + 'a>;

/// A temporary index for one level of the join: the rows of its table by
/// the values of the columns being matched.
enum Automatic<'a> {
    /// The table has not been read at this level yet.
    Unused,
    /// It has been read once, in full. One lookup did not justify an
    /// index; a second one does.
    ReadOnce,
    Built(BTreeMap<Vec<Key>, Vec<(i64, &'a [Value])>>),
}

struct Runner<'q, 'a> {
    query: &'q Query<'a>,
    plan: &'q Plan,
    automatic: Vec<Automatic<'a>>,
}

/// Do all the conditions hold? NULL counts as no.
fn all_true(conditions: &[BoundExpr], row: Row) -> Result<bool> {
    for condition in conditions {
        if condition.eval(row)?.truth() != Some(true) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn converted(value: Value, affinity: Option<Affinity>) -> Value {
    match affinity {
        Some(a) => value.apply_comparison_affinity(a),
        None => value,
    }
}

/// The rowid that equals this value, if there is one.
fn exact_rowid(value: &Value) -> Option<i64> {
    match value {
        Value::Integer(i) => Some(*i),
        Value::Real(r) if compare(&Value::Integer(*r as i64), value) == Ordering::Equal => {
            Some(*r as i64)
        }
        _ => None,
    }
}

/// Where rowids greater than (or, if `inclusive`, equal to) `value` start.
/// `None` if no rowid can be: every rowid is an integer, and every integer
/// is less than any text or blob.
fn rowids_from(value: &Value, inclusive: bool) -> Option<Bound<i64>> {
    match value {
        Value::Integer(i) if inclusive => Some(Bound::Included(*i)),
        Value::Integer(i) => Some(Bound::Excluded(*i)),
        Value::Real(r) => match exact_rowid(value) {
            Some(i) => rowids_from(&Value::Integer(i), inclusive),
            None if *r >= i64::MAX as f64 => None,
            None if *r < i64::MIN as f64 => Some(Bound::Unbounded),
            // Not a whole number: the first rowid above it.
            None => Some(Bound::Included(r.ceil() as i64)),
        },
        _ => None,
    }
}

/// Where rowids less than (or equal to) `value` end. `None` if none can be.
fn rowids_to(value: &Value, inclusive: bool) -> Option<Bound<i64>> {
    match value {
        Value::Null => None,
        Value::Integer(i) if inclusive => Some(Bound::Included(*i)),
        Value::Integer(i) => Some(Bound::Excluded(*i)),
        Value::Real(r) => match exact_rowid(value) {
            Some(i) => rowids_to(&Value::Integer(i), inclusive),
            None if *r >= i64::MAX as f64 => Some(Bound::Unbounded),
            None if *r < i64::MIN as f64 => None,
            None => Some(Bound::Included(r.floor() as i64)),
        },
        // Every rowid is less than any text or blob.
        Value::Text(_) | Value::Blob(_) => Some(Bound::Unbounded),
    }
}

impl<'q, 'a> Runner<'q, 'a> {
    fn new(query: &'q Query<'a>, plan: &'q Plan) -> Runner<'q, 'a> {
        let automatic = plan.levels.iter().map(|_| Automatic::Unused).collect();
        Runner { query, plan, automatic }
    }

    /// The values a probe asks for, converted for the comparison, in
    /// order and without repeats. NULL is left out: nothing equals NULL.
    fn probe_values(probe: &Probe, row: Row) -> Result<Vec<Value>> {
        let mut values = Vec::new();
        for expr in &probe.values {
            let value = converted(expr.eval(row)?, probe.affinity);
            if !value.is_null() {
                values.push(value);
            }
        }
        values.sort_by(compare);
        values.dedup_by(|a, b| compare(a, b) == Ordering::Equal);
        Ok(values)
    }

    /// One end of a range, evaluated. `Err(())` inside means the range is
    /// empty because the end is NULL: no comparison with NULL is true.
    fn limit_value(
        limit: &Option<Limit>,
        row: Row,
    ) -> Result<std::result::Result<Option<(Value, bool)>, ()>> {
        let Some(limit) = limit else { return Ok(Ok(None)) };
        let value = converted(limit.value.eval(row)?, limit.affinity);
        Ok(if value.is_null() { Err(()) } else { Ok(Some((value, limit.inclusive))) })
    }

    /// The rows of the table at level `k` to try, given the rows of the
    /// tables outside it.
    fn rows(&mut self, k: usize, row: Row) -> Result<Rows<'a>> {
        let (plan, query) = (self.plan, self.query);
        let level = &plan.levels[k];
        let table: &'a Table = query.tables[level.table];
        let nothing = || -> Result<Rows<'a>> { Ok(Box::new(std::iter::empty())) };
        match &level.access {
            Access::Scan { reverse } => {
                Ok(table.rows_between((Bound::Unbounded, Bound::Unbounded), *reverse))
            }
            Access::Rowid { eq: Some(probe), .. } => {
                let rowids: Vec<i64> =
                    Self::probe_values(probe, row)?.iter().filter_map(exact_rowid).collect();
                Ok(Box::new(
                    rowids.into_iter().filter_map(move |r| table.row(r).map(|values| (r, values))),
                ))
            }
            Access::Rowid { eq: None, lower, upper, reverse } => {
                let (Ok(lower), Ok(upper)) =
                    (Self::limit_value(lower, row)?, Self::limit_value(upper, row)?)
                else {
                    return nothing();
                };
                let start = match &lower {
                    Some((value, inclusive)) => rowids_from(value, *inclusive),
                    None => Some(Bound::Unbounded),
                };
                let end = match &upper {
                    Some((value, inclusive)) => rowids_to(value, *inclusive),
                    None => Some(Bound::Unbounded),
                };
                match (start, end) {
                    (Some(start), Some(end)) => Ok(table.rows_between((start, end), *reverse)),
                    _ => nothing(),
                }
            }
            Access::Index { index, eq, lower, upper, reverse } => {
                let (Ok(lower), Ok(upper)) =
                    (Self::limit_value(lower, row)?, Self::limit_value(upper, row)?)
                else {
                    return nothing();
                };
                // Every combination of the values the leading columns may have.
                let mut prefixes: Vec<Vec<Value>> = vec![Vec::new()];
                for probe in eq {
                    let values = Self::probe_values(probe, row)?;
                    prefixes = prefixes
                        .iter()
                        .flat_map(|prefix| {
                            values.iter().map(move |v| {
                                let mut longer = prefix.clone();
                                longer.push(v.clone());
                                longer
                            })
                        })
                        .collect();
                }
                if *reverse {
                    prefixes.reverse();
                }
                let (index, reverse) = (*index, *reverse);
                Ok(Box::new(prefixes.into_iter().flat_map(move |prefix| {
                    let range = key_range(&prefix, lower.clone(), upper.clone());
                    table.index_rows(index, &range, reverse)
                })))
            }
            Access::Automatic { columns, eq } => {
                if matches!(self.automatic[k], Automatic::Unused) {
                    // Read the whole table this once; the conditions are
                    // checked on every row anyway.
                    self.automatic[k] = Automatic::ReadOnce;
                    return Ok(table.rows_between((Bound::Unbounded, Bound::Unbounded), false));
                }
                if matches!(self.automatic[k], Automatic::ReadOnce) {
                    let mut built: BTreeMap<Vec<Key>, Vec<(i64, &'a [Value])>> = BTreeMap::new();
                    'rows: for (rowid, values) in table.rows() {
                        let mut key = Vec::with_capacity(columns.len());
                        for (column, limit) in columns.iter().zip(eq) {
                            let value = converted(values[*column].clone(), limit.affinity);
                            if value.is_null() {
                                continue 'rows; // equals nothing
                            }
                            key.push(Key(value));
                        }
                        built.entry(key).or_default().push((rowid, values));
                    }
                    self.automatic[k] = Automatic::Built(built);
                }
                let Automatic::Built(built) = &self.automatic[k] else { unreachable!() };
                let mut key = Vec::with_capacity(eq.len());
                for limit in eq {
                    key.push(Key(converted(limit.value.eval(row)?, limit.affinity)));
                }
                Ok(Box::new(built.get(&key).cloned().unwrap_or_default().into_iter()))
            }
        }
    }

    /// Run the loops from level `k` inwards, with the rows of the levels
    /// outside it already in `current`. Calls `found` for each complete
    /// combination; returns false as soon as `found` wants no more.
    fn run(
        &mut self,
        k: usize,
        current: &mut Vec<Source<'a>>,
        found: &mut dyn FnMut(&[Source<'a>]) -> Result<bool>,
    ) -> Result<bool> {
        let plan = self.plan;
        let Some(level) = plan.levels.get(k) else {
            return found(current);
        };
        let Level { table, left, on, filters, .. } = level;
        let mut matched = false;
        for (rowid, values) in self.rows(k, Row::of(current))? {
            current[*table] = Source { rowid, values: Some(values) };
            if !all_true(on, Row::of(current))? {
                continue;
            }
            matched = true;
            if all_true(filters, Row::of(current))? && !self.run(k + 1, current, found)? {
                return Ok(false);
            }
        }
        if *left && !matched {
            // LEFT JOIN with no match: go on once, with NULLs for this table.
            current[*table] = Source::ABSENT;
            if all_true(filters, Row::of(current))? && !self.run(k + 1, current, found)? {
                return Ok(false);
            }
        }
        current[*table] = Source::ABSENT;
        Ok(true)
    }
}

/// Call `found` with every combination of rows the query's FROM and WHERE
/// produce, until it returns false.
fn each_row<'a>(
    query: &Query<'a>,
    plan: &Plan,
    found: &mut dyn FnMut(&[Source<'a>]) -> Result<bool>,
) -> Result<()> {
    if !all_true(&plan.constant_filters, Row::EMPTY)? {
        return Ok(());
    }
    let mut current = vec![Source::ABSENT; query.tables.len()];
    Runner::new(query, plan).run(0, &mut current, found)?;
    Ok(())
}

/// The rowids of the rows an UPDATE or DELETE applies to.
pub fn matching_rowids(query: &Query, plan: &Plan) -> Result<Vec<i64>> {
    let mut rowids = Vec::new();
    each_row(query, plan, &mut |current| {
        rowids.push(current[0].rowid);
        Ok(true)
    })?;
    Ok(rowids)
}

pub fn select(query: &Query, plan: &Plan) -> Result<Vec<Vec<Value>>> {
    let mut output = Output::new(query, plan.presorted);
    let produce = |output: &mut Output, row: Row| -> Result<bool> {
        let values = query.outputs.iter().map(|e| e.eval(row)).collect::<Result<_>>()?;
        let keys = if output.sorting {
            query.order.iter().map(|t| t.key.eval(row)).collect::<Result<_>>()?
        } else {
            Vec::new()
        };
        Ok(output.add(values, keys))
    };

    let Some(grouping) = &query.grouping else {
        each_row(query, plan, &mut |current| produce(&mut output, Row::of(current)))?;
        return Ok(output.finish());
    };

    // Gather the rows into groups. Groups are kept in the order of their
    // keys, which is the order they will come out in.
    fn new_group<'a>(grouping: &Grouping, shown: &[Source<'a>]) -> Group<'a> {
        Group {
            accumulators: grouping.aggregates.iter().map(|_| Accumulator::default()).collect(),
            shown: shown.to_vec(),
        }
    }
    // With min() or max(), the other columns come from the row that holds
    // the minimum or maximum (the last such function, if there are several).
    let decides_shown = grouping
        .aggregates
        .iter()
        .rposition(|a| matches!(a.kind, AggregateKind::Min | AggregateKind::Max));
    let mut groups: BTreeMap<Vec<Key>, Group> = BTreeMap::new();
    if grouping.keys.is_empty() {
        // Without GROUP BY there is exactly one group, even over no rows.
        groups.insert(Vec::new(), new_group(grouping, &vec![Source::ABSENT; query.tables.len()]));
    }
    let mut any_rows = false;
    each_row(query, plan, &mut |current| {
        let row = Row::of(current);
        let key = grouping.keys.iter().map(|e| e.eval(row).map(Key)).collect::<Result<_>>()?;
        let group = groups.entry(key).or_insert_with(|| new_group(grouping, current));
        if grouping.keys.is_empty() && !any_rows {
            group.shown = current.to_vec();
        }
        any_rows = true;
        for (i, (aggregate, accumulator)) in
            grouping.aggregates.iter().zip(&mut group.accumulators).enumerate()
        {
            if accumulator.feed(aggregate, row)? && decides_shown == Some(i) {
                group.shown = current.to_vec();
            }
        }
        Ok(true)
    })?;

    for group in groups.into_values() {
        let aggregates: Vec<Value> = group
            .accumulators
            .into_iter()
            .zip(&grouping.aggregates)
            .map(|(accumulator, aggregate)| accumulator.finish(aggregate))
            .collect::<Result<_>>()?;
        let row = Row { sources: &group.shown, aggregates: &aggregates };
        if let Some(having) = &grouping.having
            && having.eval(row)?.truth() != Some(true)
        {
            continue;
        }
        if !produce(&mut output, row)? {
            break;
        }
    }
    Ok(output.finish())
}

/// The rows of one group, as far as they have been read.
struct Group<'a> {
    accumulators: Vec<Accumulator>,
    /// The row that columns outside the aggregates are taken from.
    shown: Vec<Source<'a>>,
}

/// Collects result rows, and applies DISTINCT, ORDER BY, LIMIT and OFFSET.
struct Output<'q> {
    order: &'q [SortTerm],
    /// Whether rows need sorting (false if they arrive in order).
    sorting: bool,
    /// For DISTINCT: the rows already produced.
    seen: Option<BTreeSet<Vec<Key>>>,
    /// How many rows are wanted in the end, counting those OFFSET skips.
    wanted: Option<usize>,
    offset: usize,
    /// Each row with its sort keys.
    rows: Vec<(Vec<Value>, Vec<Value>)>,
}

impl<'q> Output<'q> {
    fn new(query: &'q Query, presorted: bool) -> Output<'q> {
        Output {
            order: &query.order,
            sorting: !query.order.is_empty() && !presorted,
            seen: query.distinct.then(BTreeSet::new),
            wanted: query.limit.map(|limit| limit.saturating_add(query.offset)),
            offset: query.offset,
            rows: Vec::new(),
        }
    }

    /// Take one row. Returns false once no further rows are needed.
    fn add(&mut self, values: Vec<Value>, keys: Vec<Value>) -> bool {
        if let Some(seen) = &mut self.seen
            && !seen.insert(values.iter().cloned().map(Key).collect())
        {
            return true;
        }
        let Some(wanted) = self.wanted else {
            self.rows.push((keys, values));
            return true;
        };
        if !self.sorting {
            if self.rows.len() < wanted {
                self.rows.push((keys, values));
            }
            return self.rows.len() < wanted;
        }
        // Sorting with a LIMIT: only the first `wanted` rows in sort order
        // matter, so every so often throw the rest away rather than keep
        // every row of a big table.
        self.rows.push((keys, values));
        if self.rows.len() >= wanted.saturating_mul(2).max(1024) {
            self.sort();
            self.rows.truncate(wanted);
        }
        true
    }

    fn sort(&mut self) {
        let order = self.order;
        // A stable sort: rows that tie keep the order they arrived in.
        self.rows.sort_by(|(a, _), (b, _)| compare_keys(a, b, order));
    }

    fn finish(mut self) -> Vec<Vec<Value>> {
        if self.sorting {
            self.sort();
        }
        self.rows
            .into_iter()
            .map(|(_, values)| values)
            .skip(self.offset)
            .take(self.wanted.map_or(usize::MAX, |wanted| wanted - self.offset.min(wanted)))
            .collect()
    }
}

fn compare_keys(a: &[Value], b: &[Value], terms: &[SortTerm]) -> Ordering {
    for ((x, y), term) in a.iter().zip(b).zip(terms) {
        let ord = match (x.is_null(), y.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) if term.nulls_first => Ordering::Less,
            (true, false) => Ordering::Greater,
            (false, true) if term.nulls_first => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) if term.descending => compare(y, x),
            (false, false) => compare(x, y),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rowid_ranges_from_values_that_are_not_integers() {
        use Bound::*;
        use Value::*;
        // rowid > 2.5 starts at 3; rowid >= 2.5 too.
        assert_eq!(rowids_from(&Real(2.5), false), Some(Included(3)));
        assert_eq!(rowids_from(&Real(2.5), true), Some(Included(3)));
        assert_eq!(rowids_from(&Real(-2.5), false), Some(Included(-2)));
        assert_eq!(rowids_from(&Real(2.0), false), Some(Excluded(2)));
        assert_eq!(rowids_from(&Real(2.0), true), Some(Included(2)));
        assert_eq!(rowids_to(&Real(2.5), false), Some(Included(2)));
        assert_eq!(rowids_to(&Real(-2.5), true), Some(Included(-3)));
        assert_eq!(rowids_to(&Real(2.0), false), Some(Excluded(2)));
        // Beyond every integer.
        assert_eq!(rowids_from(&Real(1e19), false), None);
        assert_eq!(rowids_from(&Real(-1e19), false), Some(Unbounded));
        assert_eq!(rowids_to(&Real(1e19), false), Some(Unbounded));
        assert_eq!(rowids_to(&Real(-1e19), false), None);
        assert_eq!(rowids_from(&Real(f64::INFINITY), true), None);
        assert_eq!(rowids_to(&Real(f64::NEG_INFINITY), true), None);
        // Integers are less than all text.
        assert_eq!(rowids_from(&Text("a".into()), false), None);
        assert_eq!(rowids_to(&Text("a".into()), false), Some(Unbounded));
        // The largest integer has no exact REAL; the REAL nearest to it is 2^63.
        assert_eq!(exact_rowid(&Real(9223372036854775807.0)), None);
        assert_eq!(exact_rowid(&Real(-9223372036854775808.0)), Some(i64::MIN));
        assert_eq!(exact_rowid(&Real(3.0)), Some(3));
        assert_eq!(exact_rowid(&Real(3.5)), None);
    }
}
