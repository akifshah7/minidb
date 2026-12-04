//! Deciding how to run a query: in what order to read the tables, and how
//! to find the wanted rows of each one without reading the rest.
//!
//! The executor reads the tables as nested loops: for every row of the
//! first table it finds the rows of the second that go with it, and so on.
//! So for each table the planner looks for a quick way in, given what is
//! already known when its turn comes:
//!
//! * `rowid = ?`: go straight to the row;
//! * an index whose first columns are fixed by `=` (or `IN`), perhaps
//!   with a range on the next column: read just that part of the index;
//! * a range of rowids: read just that part of the table;
//! * a column fixed by `=` and no index for it: build a temporary one,
//!   if the lookup turns out to be needed more than once;
//! * otherwise read the whole table, or an index instead when it holds
//!   every column the query looks at and is narrower than the table.
//!
//! Where SQLite would have several equally good choices, the one it takes
//! is taken here too (the narrowest index, then the newest), so that rows
//! come out in the same order.
//!
//! `EXPLAIN QUERY PLAN` prints the plan chosen, in SQLite's words.

use crate::expr::{BoundExpr, CmpOp};
use crate::query::{Query, RowChange};
use crate::table::Table;
use crate::value::Affinity;

pub struct Plan {
    /// Conditions that involve no table at all, such as `WHERE 1 = 0`.
    /// They are checked once, before anything is read.
    pub constant_filters: Vec<BoundExpr>,
    /// One per table, outermost loop first.
    pub levels: Vec<Level>,
    /// True if rows come out already in the order ORDER BY asks for.
    pub presorted: bool,
    /// True if the rows of each group come out next to each other, so
    /// that grouping needs no sorting. (Only `describe` cares.)
    pub grouped: bool,
    /// The same for DISTINCT: equal rows come out next to each other, or
    /// there cannot be any.
    pub distinct_free: bool,
    /// True if ORDER BY asks for no more than the order groups come in.
    pub ordered_by_groups: bool,
}

pub struct Level {
    /// Which of the query's tables this loop reads.
    pub table: usize,
    pub access: Access,
    /// LEFT JOIN: if no row of this table matches, carry on once with
    /// NULLs in its place.
    pub left: bool,
    /// For a LEFT JOIN, what makes a row of this table a match.
    pub on: Vec<BoundExpr>,
    /// Conditions that can be checked once this table's row is in place.
    pub filters: Vec<BoundExpr>,
}

/// The values a column must equal: one, or any of several for `IN`. The
/// affinity is the conversion the comparison applies to them first.
#[derive(Clone)]
pub struct Probe {
    pub values: Vec<BoundExpr>,
    pub affinity: Option<Affinity>,
}

/// One end of a range.
#[derive(Clone)]
pub struct Limit {
    pub value: BoundExpr,
    pub affinity: Option<Affinity>,
    /// Whether the end itself is part of the range (`>=` rather than `>`).
    pub inclusive: bool,
}

pub enum Access {
    /// Every row, in rowid order.
    Scan { reverse: bool },
    /// The rows with given rowids, or a range of rowids.
    Rowid { eq: Option<Probe>, lower: Option<Limit>, upper: Option<Limit>, reverse: bool },
    /// The rows an index leads to: those whose first indexed columns equal
    /// `eq`, with the next column between `lower` and `upper`. With none
    /// of these it is the whole table, read in the index's order.
    Index { index: usize, eq: Vec<Probe>, lower: Option<Limit>, upper: Option<Limit>, reverse: bool },
    /// The rows where these columns equal these values, found through a
    /// temporary index that lasts for this query only.
    Automatic { columns: Vec<usize>, eq: Vec<Limit> },
}

/// A condition of the form `column <op> value` on the table being planned,
/// where the value is known by the time the table is read.
struct Term<'q> {
    /// `None` for the rowid.
    column: Option<usize>,
    op: TermOp,
    values: Vec<&'q BoundExpr>,
    affinity: Option<Affinity>,
}

#[derive(Clone, Copy, PartialEq)]
enum TermOp {
    Eq,
    In,
    Lower { inclusive: bool },
    Upper { inclusive: bool },
}

impl Term<'_> {
    fn probe(&self) -> Probe {
        Probe { values: self.values.iter().map(|v| (*v).clone()).collect(), affinity: self.affinity }
    }

    fn limit(&self) -> Limit {
        let inclusive =
            matches!(self.op, TermOp::Lower { inclusive: true } | TermOp::Upper { inclusive: true });
        Limit { value: self.values[0].clone(), affinity: self.affinity, inclusive }
    }
}

/// The terms the conditions give for table `t`, when the tables in `known`
/// (a set of bits) have already been read.
fn terms<'q>(
    table: &Table,
    t: usize,
    conditions: impl Iterator<Item = &'q BoundExpr>,
    known: u64,
) -> Vec<Term<'q>> {
    // Is this expression a column of the table (not something computed from one)?
    let column_of = |e: &BoundExpr| -> Option<Option<usize>> {
        match e {
            BoundExpr::Column { source, column } if *source == t => {
                Some((table.rowid_alias != Some(*column)).then_some(*column))
            }
            BoundExpr::Rowid(source) if *source == t => Some(None),
            _ => None,
        }
    };
    let is_known = |e: &BoundExpr| e.tables_used() & !known == 0;

    let mut found = Vec::new();
    for condition in conditions {
        match condition {
            BoundExpr::Compare { op, left, right, affinity } => {
                // `column op value`, or the same thing written the other way round.
                let (column, value, flipped) = match (column_of(left), column_of(right)) {
                    (Some(column), _) if is_known(right) => (column, right, false),
                    (_, Some(column)) if is_known(left) => (column, left, true),
                    _ => continue,
                };
                let op = match (op, flipped) {
                    (CmpOp::Eq, _) => TermOp::Eq,
                    (CmpOp::Gt, false) | (CmpOp::Lt, true) => TermOp::Lower { inclusive: false },
                    (CmpOp::Ge, false) | (CmpOp::Le, true) => TermOp::Lower { inclusive: true },
                    (CmpOp::Lt, false) | (CmpOp::Gt, true) => TermOp::Upper { inclusive: false },
                    (CmpOp::Le, false) | (CmpOp::Ge, true) => TermOp::Upper { inclusive: true },
                    _ => continue,
                };
                found.push(Term { column, op, values: vec![value.as_ref()], affinity: *affinity });
            }
            BoundExpr::InList { expr, list, negated: false, affinity } if !list.is_empty() => {
                if let Some(column) = column_of(expr)
                    && list.iter().all(is_known)
                {
                    found.push(Term {
                        column,
                        op: TermOp::In,
                        values: list.iter().collect(),
                        affinity: *affinity,
                    });
                }
            }
            // `column = x OR column = y` is `column IN (x, y)`.
            BoundExpr::Or(..) => {
                let mut leaves = Vec::new();
                let mut stack = vec![condition];
                while let Some(e) = stack.pop() {
                    match e {
                        BoundExpr::Or(left, right) => stack.extend([right.as_ref(), left.as_ref()]),
                        leaf => leaves.push(leaf),
                    }
                }
                let mut term: Option<Term> = None;
                let all_same = leaves.iter().all(|leaf| {
                    let BoundExpr::Compare { op: CmpOp::Eq, left, right, affinity } = leaf else {
                        return false;
                    };
                    let (column, value) = match (column_of(left), column_of(right)) {
                        (Some(column), _) if is_known(right) => (column, right),
                        (_, Some(column)) if is_known(left) => (column, left),
                        _ => return false,
                    };
                    match &mut term {
                        None => {
                            let values = vec![value.as_ref()];
                            term = Some(Term { column, op: TermOp::In, values, affinity: *affinity });
                            true
                        }
                        Some(term) if term.column == column && term.affinity == *affinity => {
                            term.values.push(value.as_ref());
                            true
                        }
                        Some(_) => false,
                    }
                });
                if all_same && let Some(term) = term {
                    found.push(term);
                }
            }
            _ => {}
        }
    }
    found
}

/// Can an index on a column of affinity `column` answer a comparison that
/// converts its operands with `comparison`?
///
/// An index holds the values as stored. A comparison that would first
/// convert the stored value (say, compare a text column as a number)
/// cannot be answered by looking the value up as it stands.
fn index_can_answer(comparison: Option<Affinity>, column: Affinity) -> bool {
    match comparison {
        None => true,
        Some(Affinity::Text) => column == Affinity::Text,
        Some(_) => column.is_numeric(),
    }
}

/// A way to read one table, with a guess at what it costs.
struct Choice {
    access: Access,
    /// About how many rows it yields each time the table is read.
    rows: f64,
    /// About how much work each read is, in rows looked at.
    cost: f64,
    /// Work done once, however often the table is read.
    setup: f64,
}

/// How many rows every table is taken to have when plans are compared.
/// Like SQLite without statistics, the planner does not look at how big
/// the tables really are: the same query is always run the same way.
const ASSUMED_ROWS: f64 = 1_000_000.0;

/// With up to this many tables every order of reading them is tried; with
/// more, the next table is picked one step at a time.
const MAX_TABLES_FOR_FULL_SEARCH: usize = 6;

/// SQLite's whole-number logarithm, `10 * log2(x)` roughly: sizes are
/// compared after this rounding, so that the same ones count as equal.
fn log_estimate(mut x: u32) -> u32 {
    const STEPS: [u32; 8] = [0, 2, 3, 5, 6, 7, 8, 9];
    let mut y = 40;
    if x < 8 {
        if x < 2 {
            return 0;
        }
        while x < 8 {
            y -= 10;
            x <<= 1;
        }
    } else {
        while x > 255 {
            y += 40;
            x >>= 4;
        }
        while x > 15 {
            y += 10;
            x >>= 1;
        }
    }
    STEPS[(x & 7) as usize] + y - 10
}

/// How an index compares with its table.
#[derive(Clone, Copy)]
struct IndexShape {
    /// It holds every column the query looks at.
    covering: bool,
    /// Its size (as a `log_estimate`) and the table's.
    width: u32,
    table_width: u32,
}

fn index_shape(table: &Table, index: usize, used: Option<&[bool]>) -> IndexShape {
    let columns = &table.indexes[index].columns;
    IndexShape {
        covering: used.is_some_and(|used| {
            used.iter().enumerate().all(|(column, used)| !used || columns.contains(&column))
        }),
        width: log_estimate(table.index_width(index) * 4),
        table_width: log_estimate(table.row_width() * 4),
    }
}

/// Is this reading the whole table, one way or another?
fn is_full_scan(access: &Access) -> bool {
    match access {
        Access::Scan { .. } => true,
        Access::Index { eq, lower, upper, .. } => eq.is_empty() && lower.is_none() && upper.is_none(),
        _ => false,
    }
}

/// The best way to read `table` given the terms available. `used` says
/// which of its columns the query looks at (see `Query::columns_used`).
/// `reads_only` is false for UPDATE and DELETE.
fn choose(table: &Table, terms: &[Term], first: bool, used: Option<&[bool]>, reads_only: bool) -> Choice {
    let n = ASSUMED_ROWS;
    let seek = n.log2();
    let mut best = Choice { access: Access::Scan { reverse: false }, rows: n, cost: n, setup: 0.0 };
    // Of equally good choices the first one considered is kept.
    let mut consider = |choice: Choice| {
        if choice.cost + choice.setup < best.cost + best.setup {
            best = choice;
        }
    };
    let term = |column: Option<usize>, wanted: fn(TermOp) -> bool| {
        terms.iter().find(|t| t.column == column && wanted(t.op))
    };
    let is_lower = |op| matches!(op, TermOp::Lower { .. });
    let is_upper = |op| matches!(op, TermOp::Upper { .. });
    let range_rows = |rows: f64, lower: bool, upper: bool| match (lower, upper) {
        (true, true) => rows / 16.0,
        (false, false) => rows,
        _ => rows / 4.0,
    };

    // The rowid: straight to the row, or a range of rows.
    let by_rowid = term(None, |op| op == TermOp::Eq).or_else(|| term(None, |op| op == TermOp::In));
    if let Some(eq) = by_rowid {
        let lookups = eq.values.len() as f64;
        consider(Choice {
            access: Access::Rowid { eq: Some(eq.probe()), lower: None, upper: None, reverse: false },
            rows: lookups.min(n),
            cost: lookups * seek,
            setup: 0.0,
        });
    }
    let (lower, upper) = (term(None, is_lower), term(None, is_upper));
    if lower.is_some() || upper.is_some() {
        let rows = range_rows(n, lower.is_some(), upper.is_some());
        consider(Choice {
            access: Access::Rowid {
                eq: None,
                lower: lower.map(Term::limit),
                upper: upper.map(Term::limit),
                reverse: false,
            },
            rows,
            cost: seek + rows,
            setup: 0.0,
        });
    }

    // Each index, newest first: as many leading columns fixed as possible,
    // then a range.
    for (i, index) in table.indexes.iter().enumerate().rev() {
        let shape = index_shape(table, i, used);
        let usable = |t: &&Term, column: usize| {
            t.column == Some(column) && index_can_answer(t.affinity, table.columns[column].affinity)
        };
        let mut eq = Vec::new();
        let mut lookups = 1.0;
        for &column in &index.columns {
            let fixed = terms
                .iter()
                .find(|t| usable(t, column) && t.op == TermOp::Eq)
                .or_else(|| terms.iter().find(|t| usable(t, column) && t.op == TermOp::In));
            let Some(fixed) = fixed else { break };
            lookups *= fixed.values.len() as f64;
            eq.push(fixed.probe());
        }
        let (mut lower, mut upper) = (None, None);
        if let Some(&next) = index.columns.get(eq.len()) {
            lower = terms.iter().find(|t| usable(t, next) && is_lower(t.op));
            upper = terms.iter().find(|t| usable(t, next) && is_upper(t.op));
        }
        if eq.is_empty() && lower.is_none() && upper.is_none() {
            // Nothing to look up. But if the index has all the query
            // needs and is narrower than the table, reading it is less
            // work than reading the table: between about a third and all
            // of it, the way SQLite reckons. (Not for UPDATE and DELETE,
            // which want the rows themselves.)
            if reads_only && shape.covering && shape.width < shape.table_width {
                let steps = 1 + 15 * shape.width / shape.table_width;
                consider(Choice {
                    access: Access::Index { index: i, eq, lower: None, upper: None, reverse: false },
                    rows: n,
                    cost: n * 2f64.powf((steps as f64 - 16.0) / 10.0),
                    setup: 0.0,
                });
            }
            continue;
        }
        // Without statistics, guess like SQLite: a value fixed in an index
        // narrows things to about ten rows, a second one to fewer still.
        let per_lookup = match eq.len() {
            0 => n,
            _ if index.unique && eq.len() == index.columns.len() => 1.0,
            1 => 10.0,
            2 => 5.0,
            _ => 3.0,
        };
        let rows = (lookups * range_rows(per_lookup, lower.is_some(), upper.is_some())).min(n);
        consider(Choice {
            access: Access::Index {
                index: i,
                eq,
                lower: lower.map(Term::limit),
                upper: upper.map(Term::limit),
                reverse: false,
            },
            rows,
            // Reckoned the way SQLite does. Stepping through an index
            // costs less than stepping through the table, the more so the
            // narrower it is; but if each entry leads to a row that must
            // then be fetched, that is a table step on top.
            cost: lookups * seek + rows * {
                let steps = 1 + 15 * shape.width / shape.table_width;
                let fetch = if shape.covering { 0.0 } else { 1.0 };
                2f64.powf((steps as f64 - 16.0) / 10.0) + fetch
            },
            setup: 0.0,
        });
    }

    // No index, but a column fixed by `=`: worth a temporary index if the
    // table is read again and again, which only happens inside a join.
    if !first && is_full_scan(&best.access) {
        let mut columns = Vec::new();
        let mut eq = Vec::new();
        for t in terms.iter().filter(|t| t.op == TermOp::Eq) {
            if let Some(column) = t.column
                && !columns.contains(&column)
            {
                columns.push(column);
                eq.push(t.limit());
            }
        }
        if !columns.is_empty() {
            let rows = 10f64.min(n);
            best = Choice {
                access: Access::Automatic { columns, eq },
                rows,
                cost: seek + rows,
                // Building it means sorting the whole table.
                setup: n * seek,
            };
        }
    }
    best
}

/// What reading table `t` next would look like, when the tables in
/// `known` have been read and the conditions in `pending` are still to be
/// checked.
fn next_step(
    query: &Query,
    used: &[Option<Vec<bool>>],
    t: usize,
    known: u64,
    pending: &[&BoundExpr],
    first: bool,
) -> Choice {
    let table = query.tables[t];
    // A LEFT JOIN table is found through its own ON conditions. A WHERE
    // condition on it applies afterwards, once the NULLs for "no match"
    // are in place, so it cannot guide the search.
    let found = if query.left[t] {
        terms(table, t, query.on[t].iter(), known)
    } else {
        terms(table, t, pending.iter().copied(), known)
    };
    let mut choice = choose(table, &found, first, used[t].as_deref(), query.change.is_none());
    // Each further condition that can be checked here lets fewer rows through.
    let known = known | 1 << t;
    let checked = pending.iter().filter(|f| f.tables_used() & !known == 0).count();
    choice.rows = (choice.rows * 0.5f64.powi(checked.min(4) as i32)).max(1.0);
    choice
}

/// Find the cheapest order to read the tables in, trying the orders that
/// start with `order`. Among equally cheap orders the one closest to the
/// order written wins.
fn search(
    query: &Query,
    used: &[Option<Vec<bool>>],
    pending: &[&BoundExpr],
    order: &mut Vec<usize>,
    (rows, cost): (f64, f64),
    best: &mut (f64, Vec<usize>),
) {
    let tables = query.tables.len();
    if order.len() == tables {
        if cost < best.0 {
            *best = (cost, order.clone());
        }
        return;
    }
    let known = order.iter().fold(0u64, |known, t| known | 1 << t);
    let mut steps: Vec<(usize, Choice)> = (0..tables)
        .filter(|t| !order.contains(t))
        .map(|t| (t, next_step(query, used, t, known, pending, order.is_empty())))
        .collect();
    if tables > MAX_TABLES_FOR_FULL_SEARCH {
        // Too many orders to try them all: take the cheapest next step.
        let cheapest = |(_, c): &(usize, Choice)| rows * c.cost + c.setup;
        let least = steps.iter().map(cheapest).fold(f64::INFINITY, f64::min);
        let keep = steps.iter().position(|step| cheapest(step) == least).unwrap();
        steps = vec![steps.swap_remove(keep)];
    }
    for (t, choice) in steps {
        let cost = cost + rows * choice.cost + choice.setup;
        if cost < best.0 {
            let pending: Vec<&BoundExpr> = pending
                .iter()
                .copied()
                .filter(|f| f.tables_used() & !(known | 1 << t) != 0)
                .collect();
            order.push(t);
            search(query, used, &pending, order, (rows * choice.rows, cost), best);
            order.pop();
        }
    }
}

pub fn plan(query: &Query) -> Plan {
    let tables = query.tables.len();
    let (constant_filters, mut pending): (Vec<&BoundExpr>, Vec<&BoundExpr>) =
        query.filters.iter().partition(|f| f.tables_used() == 0);

    let used: Vec<Option<Vec<bool>>> = (0..tables).map(|t| query.columns_used(t)).collect();
    let mut order: Vec<usize> = (0..tables).collect();
    if !query.keep_order && tables > 1 {
        let mut best = (f64::INFINITY, order.clone());
        search(query, &used, &pending, &mut Vec::new(), (1.0, 0.0), &mut best);
        order = best.1;
    }

    let mut levels: Vec<Level> = Vec::new();
    let mut known: u64 = 0;
    for t in order {
        let choice = next_step(query, &used, t, known, &pending, levels.is_empty());
        known |= 1 << t;
        // Every condition that can now be decided is checked at this level.
        let (ready, later): (Vec<&BoundExpr>, Vec<&BoundExpr>) =
            pending.into_iter().partition(|f| f.tables_used() & !known == 0);
        pending = later;
        levels.push(Level {
            table: t,
            access: choice.access,
            left: query.left[t],
            on: query.on[t].clone(),
            filters: ready.into_iter().cloned().collect(),
        });
    }

    let mut plan = Plan {
        constant_filters: constant_filters.into_iter().cloned().collect(),
        levels,
        presorted: false,
        grouped: false,
        distinct_free: false,
        ordered_by_groups: false,
    };
    arrange_order(query, &mut plan, &used);
    plan
}

/// A plain column of one of the tables: which table, and which column
/// (`None` for the rowid).
fn plain_column(query: &Query, e: &BoundExpr) -> Option<(usize, Option<usize>)> {
    match e {
        BoundExpr::Column { source, column } => {
            Some((*source, (query.tables[*source].rowid_alias != Some(*column)).then_some(*column)))
        }
        BoundExpr::Rowid(source) => Some((*source, None)),
        _ => None,
    }
}

/// The order a table's rows come in when read this way: by these columns
/// in turn, ending with the rowid (`None`), which is unique. `None` if in
/// no particular order.
fn order_of(table: &Table, access: &Access) -> Option<Vec<Option<usize>>> {
    match access {
        Access::Scan { .. } | Access::Rowid { eq: None, .. } => Some(vec![None]),
        Access::Index { index, eq, .. } if eq.iter().all(|probe| probe.values.len() == 1) => {
            let rest = &table.indexes[*index].columns[eq.len()..];
            Some(rest.iter().map(|&c| Some(c)).chain([None]).collect())
        }
        _ => None,
    }
}

/// Are rows that come in `order` sorted by the `wanted` columns?
fn sorted_by(order: &[Option<usize>], wanted: &[Option<usize>]) -> bool {
    let mut columns = order.iter();
    for want in wanted {
        if columns.next() != Some(want) {
            return false;
        }
        if want.is_none() {
            // Nothing after the rowid makes a difference.
            return true;
        }
    }
    true
}

/// Do rows that come in `order` have those that agree on all the `wanted`
/// columns next to each other?
fn kept_together(order: &[Option<usize>], wanted: &[Option<usize>]) -> bool {
    let mut left = wanted.to_vec();
    for column in order {
        if left.is_empty() {
            return true;
        }
        if !wanted.contains(column) {
            return false;
        }
        if column.is_none() {
            // The rowid is wanted: no two rows agree at all.
            return true;
        }
        left.retain(|w| w != column);
    }
    left.is_empty()
}

/// See whether the rows can be made to come out in the order ORDER BY,
/// GROUP BY or DISTINCT would otherwise have to sort them into, by
/// reading the first table forwards or backwards, by rowid or through an
/// index. Adjusts the plan and notes in it what no longer needs sorting.
fn arrange_order(query: &Query, plan: &mut Plan, used: &[Option<Vec<bool>>]) {
    let Some(first) = plan.levels.first_mut() else {
        // A query without tables gives one row: nothing to sort.
        plan.presorted = true;
        return;
    };
    let t = first.table;
    let table = query.tables[t];
    let used = used[t].as_deref();
    // The expression as a column of the first table, if it is one.
    let own = |e: &BoundExpr| plain_column(query, e).filter(|(source, _)| *source == t).map(|(_, c)| c);

    // Make the first table's rows come in an order that `fits`: as they
    // do already, or, when the whole table is read anyway, by reading it
    // by rowid or through an index. Of several indexes, best is one that
    // holds all the query needs, then the narrowest, then the newest.
    let full_scan = is_full_scan(&first.access);
    let read_in_order = |first: &mut Level, fits: &dyn Fn(&[Option<usize>]) -> bool, reverse: bool| {
        if order_of(table, &first.access).is_some_and(|order| fits(&order)) {
            match &mut first.access {
                Access::Scan { reverse: r }
                | Access::Rowid { reverse: r, .. }
                | Access::Index { reverse: r, .. } => *r = reverse,
                Access::Automatic { .. } => {}
            }
            return true;
        }
        if !full_scan {
            return false;
        }
        if fits(&[None]) {
            first.access = Access::Scan { reverse };
            return true;
        }
        let candidates = (0..table.indexes.len()).rev().filter(|&i| {
            let order: Vec<_> = table.indexes[i].columns.iter().map(|&c| Some(c)).chain([None]).collect();
            fits(&order)
        });
        let best = candidates.min_by_key(|&i| {
            let shape = index_shape(table, i, used);
            (!shape.covering, shape.width)
        });
        let Some(index) = best else { return false };
        first.access = Access::Index { index, eq: Vec::new(), lower: None, upper: None, reverse };
        true
    };

    // Only an ORDER BY whose terms all go the same way, with NULLs where
    // that direction puts them, can be had by reading in order.
    let descending = query.order.first().is_some_and(|term| term.descending);
    let one_way =
        query.order.iter().all(|term| term.descending == descending && term.nulls_first != descending);

    if let Some(grouping) = &query.grouping {
        // Groups come out in the order of their keys. An ORDER BY that
        // asks for just that costs nothing more.
        let is_key = |e: &BoundExpr| grouping.keys.iter().any(|key| format!("{key:?}") == format!("{e:?}"));
        plan.ordered_by_groups = grouping.keys.is_empty()
            || (!query.order.is_empty() && one_way && query.order.iter().all(|term| is_key(&term.key)));
        let keys: Option<Vec<_>> = grouping.keys.iter().map(own).collect();
        if let Some(keys) = keys.filter(|keys| !keys.is_empty()) {
            let reverse = plan.ordered_by_groups && descending;
            plan.grouped = read_in_order(first, &|order| kept_together(order, &keys), reverse);
        }
        return;
    }

    if !query.order.is_empty() && one_way {
        let wanted: Option<Vec<_>> = query.order.iter().map(|term| own(&term.key)).collect();
        if let Some(wanted) = wanted {
            plan.presorted = read_in_order(first, &|order| sorted_by(order, &wanted), descending);
        }
    }
    if query.distinct {
        let outputs: Option<Vec<_>> = query.outputs.iter().map(own).collect();
        let Some(outputs) = outputs else { return };
        plan.distinct_free = if query.tables.len() == 1 && outputs.contains(&None) {
            // Every row has its own rowid: no two can be the same.
            true
        } else if query.order.is_empty() {
            read_in_order(first, &|order| kept_together(order, &outputs), false)
        } else {
            plan.presorted
                && order_of(table, &first.access).is_some_and(|order| kept_together(&order, &outputs))
        };
    }
}

impl Plan {
    /// The plan as `EXPLAIN QUERY PLAN` lists it.
    pub fn describe(&self, query: &Query) -> Vec<String> {
        let mut steps = Vec::new();
        if self.levels.is_empty() {
            steps.push("SCAN CONSTANT ROW".to_string());
        }
        for level in &self.levels {
            let table = query.tables[level.table];
            let name = &query.names[level.table];
            let used = query.columns_used(level.table);
            let column = |c: usize| table.columns[c].name.as_str();
            let range = |name: &str, lower: &Option<Limit>, upper: &Option<Limit>| {
                let mut parts = Vec::new();
                if lower.is_some() {
                    parts.push(format!("{name}>?"));
                }
                if upper.is_some() {
                    parts.push(format!("{name}<?"));
                }
                parts
            };
            let mut step = match &level.access {
                Access::Scan { .. } => format!("SCAN {name}"),
                Access::Rowid { eq: Some(_), .. } => {
                    format!("SEARCH {name} USING INTEGER PRIMARY KEY (rowid=?)")
                }
                Access::Rowid { lower, upper, .. } => format!(
                    "SEARCH {name} USING INTEGER PRIMARY KEY ({})",
                    range("rowid", lower, upper).join(" AND ")
                ),
                Access::Index { index, eq, lower, upper, .. } => {
                    let mut covering = index_shape(table, *index, used.as_deref()).covering;
                    let index = &table.indexes[*index];
                    // An UPDATE or DELETE goes on to the row itself, unless
                    // it first gathers the rows and changes them afterwards
                    // (which it does not bother to for a single row).
                    let one_row = index.unique
                        && eq.len() == index.columns.len()
                        && eq.iter().all(|probe| probe.values.len() == 1);
                    covering &= match query.change {
                        None => true,
                        Some(RowChange::InPlace) => false,
                        Some(RowChange::Moved) => !one_row,
                    };
                    let using = if covering { "USING COVERING INDEX" } else { "USING INDEX" };
                    let mut parts: Vec<String> =
                        index.columns.iter().take(eq.len()).map(|&c| format!("{}=?", column(c))).collect();
                    if let Some(&next) = index.columns.get(eq.len()) {
                        parts.extend(range(column(next), lower, upper));
                    }
                    if parts.is_empty() {
                        format!("SCAN {name} {using} {}", index.name)
                    } else {
                        format!("SEARCH {name} {using} {} ({})", index.name, parts.join(" AND "))
                    }
                }
                Access::Automatic { columns, .. } => {
                    let parts: Vec<String> = columns.iter().map(|&c| format!("{}=?", column(c))).collect();
                    format!("SEARCH {name} USING AUTOMATIC INDEX ({})", parts.join(" AND "))
                }
            };
            if level.left {
                step.push_str(" LEFT-JOIN");
            }
            steps.push(step);
        }
        if query.grouping.as_ref().is_some_and(|g| !g.keys.is_empty()) && !self.grouped {
            steps.push("USE TEMP B-TREE FOR GROUP BY".to_string());
        }
        if query.distinct && !self.distinct_free {
            steps.push("USE TEMP B-TREE FOR DISTINCT".to_string());
        }
        if !query.order.is_empty() && !self.presorted && !self.ordered_by_groups {
            steps.push("USE TEMP B-TREE FOR ORDER BY".to_string());
        }
        steps
    }
}
