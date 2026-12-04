//! Aggregate functions: `count`, `sum`, `total`, `avg`, `min`, `max` and
//! `group_concat`.
//!
//! Each call in a query gets one [`Accumulator`] per group of rows. Every
//! row of the group is fed to it, and at the end it gives the result.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use crate::error::{Error, Result};
use crate::expr::{Aggregate, AggregateKind, Row};
use crate::value::{Affinity, Key, Value, compare};

#[derive(Default)]
pub struct Accumulator {
    /// How many values have been counted (NULLs are not).
    count: i64,
    /// The sum, for as long as every value is a whole number and the sum
    /// fits in one.
    integer_sum: i64,
    /// The sum from then on, as a REAL, with the part that rounding lost
    /// kept alongside it (see `add_real`).
    real_sum: f64,
    lost: f64,
    /// Set once the sum is being kept as a REAL.
    inexact: bool,
    /// Set when whole numbers alone overflowed: an error for `sum`.
    overflowed: bool,
    /// The smallest or largest value so far.
    best: Option<Value>,
    joined: Option<String>,
    /// For DISTINCT: the values already counted.
    seen: BTreeSet<Key>,
}

impl Accumulator {
    /// Take in one row. Returns true if this row became the new minimum or
    /// maximum, which decides the row other columns are shown from in a
    /// query like `SELECT name, max(score) FROM t`.
    pub fn feed(&mut self, aggregate: &Aggregate, row: Row) -> Result<bool> {
        let Some(arg) = &aggregate.arg else {
            self.count += 1; // count(*)
            return Ok(false);
        };
        let value = arg.eval(row)?;
        if value.is_null() {
            // Until min() or max() has seen a value, each row is as good
            // as any: the latest is the one shown (as in SQLite).
            let undecided = matches!(aggregate.kind, AggregateKind::Min | AggregateKind::Max);
            return Ok(undecided && self.best.is_none());
        }
        if aggregate.distinct && !self.seen.insert(Key(value.clone())) {
            return Ok(false);
        }
        self.count += 1;
        match aggregate.kind {
            AggregateKind::Count => {}
            AggregateKind::Sum | AggregateKind::Total | AggregateKind::Avg => {
                // Text that is a number counts as that number.
                match value.apply_comparison_affinity(Affinity::Numeric) {
                    Value::Integer(i) if !self.inexact => match self.integer_sum.checked_add(i) {
                        Some(sum) => self.integer_sum = sum,
                        None => {
                            self.overflowed = true;
                            self.switch_to_real();
                            self.add_integer(i);
                        }
                    },
                    Value::Integer(i) => self.add_integer(i),
                    other => {
                        if !self.inexact {
                            self.switch_to_real();
                        }
                        // With a fraction in it the sum is approximate
                        // anyway, so running past the largest whole number
                        // is no longer an error.
                        self.overflowed = false;
                        self.add_real(other.as_f64());
                    }
                }
            }
            AggregateKind::Min | AggregateKind::Max => {
                let wanted = match aggregate.kind {
                    AggregateKind::Min => Ordering::Less,
                    _ => Ordering::Greater,
                };
                if self.best.as_ref().is_none_or(|best| compare(&value, best) == wanted) {
                    self.best = Some(value);
                    return Ok(true);
                }
            }
            AggregateKind::GroupConcat => {
                let text = value.to_text().unwrap_or_default();
                match &mut self.joined {
                    None => self.joined = Some(text),
                    Some(joined) => {
                        match &aggregate.separator {
                            None => joined.push(','),
                            Some(separator) => {
                                joined.push_str(&separator.eval(row)?.to_text().unwrap_or_default());
                            }
                        }
                        joined.push_str(&text);
                    }
                }
            }
        }
        Ok(false)
    }

    /// Carry on from the whole-number sum as a REAL.
    fn switch_to_real(&mut self) {
        self.inexact = true;
        (self.real_sum, self.lost) = split(self.integer_sum);
    }

    /// Add to the REAL sum, keeping track of what rounding loses at each
    /// step so that it can be put back at the end (Kahan-Babuska-Neumaier
    /// summation, as SQLite does). Adding 0.1 ten thousand times this way
    /// gives exactly 1000.0.
    fn add_real(&mut self, r: f64) {
        let sum = self.real_sum + r;
        self.lost += if self.real_sum.abs() > r.abs() {
            (self.real_sum - sum) + r
        } else {
            (r - sum) + self.real_sum
        };
        self.real_sum = sum;
    }

    fn add_integer(&mut self, i: i64) {
        let (big, small) = split(i);
        self.add_real(big);
        if small != 0.0 {
            self.add_real(small);
        }
    }

    fn real_total(&self) -> f64 {
        if !self.inexact {
            self.integer_sum as f64
        } else if self.lost.is_nan() {
            self.real_sum
        } else {
            self.real_sum + self.lost
        }
    }

    pub fn finish(self, aggregate: &Aggregate) -> Result<Value> {
        Ok(match aggregate.kind {
            AggregateKind::Count => Value::Integer(self.count),
            AggregateKind::Sum if self.count == 0 => Value::Null,
            AggregateKind::Sum if self.overflowed => return Err(Error::runtime("integer overflow")),
            AggregateKind::Sum if self.inexact => Value::Real(self.real_total()),
            AggregateKind::Sum => Value::Integer(self.integer_sum),
            AggregateKind::Total => Value::Real(self.real_total()),
            AggregateKind::Avg if self.count == 0 => Value::Null,
            AggregateKind::Avg => Value::Real(self.real_total() / self.count as f64),
            AggregateKind::Min | AggregateKind::Max => self.best.unwrap_or(Value::Null),
            AggregateKind::GroupConcat => self.joined.map_or(Value::Null, Value::Text),
        })
    }
}

/// A whole number as a REAL. One too big for a REAL to hold exactly is
/// split in two parts that each can be, so nothing is lost.
fn split(i: i64) -> (f64, f64) {
    if i.unsigned_abs() >= 1 << 52 {
        let small = i % 16384;
        ((i - small) as f64, small as f64)
    } else {
        (i as f64, 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::BoundExpr;

    /// Feed the values to an aggregate as if each were a row.
    fn run(kind: AggregateKind, distinct: bool, values: &[Value]) -> Result<Value> {
        let mut accumulator = Accumulator::default();
        for value in values {
            let aggregate = Aggregate {
                kind,
                arg: Some(BoundExpr::Literal(value.clone())),
                distinct,
                separator: None,
            };
            accumulator.feed(&aggregate, Row::EMPTY)?;
        }
        let aggregate = Aggregate { kind, arg: None, distinct, separator: None };
        accumulator.finish(&aggregate)
    }

    #[test]
    fn sums() {
        use AggregateKind::*;
        use Value::*;
        let text = |s: &str| Text(s.to_string());
        assert_eq!(run(Sum, false, &[]).unwrap(), Null);
        assert_eq!(run(Total, false, &[]).unwrap(), Real(0.0));
        assert_eq!(run(Sum, false, &[Null, Null]).unwrap(), Null);
        assert_eq!(run(Sum, false, &[Integer(1), Null, Integer(2)]).unwrap(), Integer(3));
        assert_eq!(run(Sum, false, &[Integer(1), Real(0.5)]).unwrap(), Real(1.5));
        assert_eq!(run(Sum, false, &[text("12")]).unwrap(), Integer(12));
        assert_eq!(run(Sum, false, &[text("12"), text("abc"), text("3.5x")]).unwrap(), Real(15.5));
        assert_eq!(run(Avg, false, &[Integer(1), Integer(2)]).unwrap(), Real(1.5));
        assert_eq!(run(Sum, true, &[Integer(2), Integer(2), Real(2.0)]).unwrap(), Integer(2));
        assert_eq!(run(Count, true, &[Integer(2), Integer(2), Null, text("2")]).unwrap(), Integer(2));
        // Whole numbers that no longer fit are an error for sum, not for total.
        let big = [Integer(i64::MAX), Integer(1)];
        assert_eq!(run(Sum, false, &big).unwrap_err().message, "integer overflow");
        assert_eq!(run(Total, false, &big).unwrap(), Real(9223372036854775808.0));
        // Once a fraction is involved the sum is approximate and cannot overflow.
        assert!(run(Sum, false, &[Real(0.5), Integer(i64::MAX), Integer(1)]).is_ok());
        assert!(run(Sum, false, &[Integer(i64::MAX), Integer(1), Real(0.5)]).is_ok());
        // Rounding errors do not pile up.
        assert_eq!(run(Sum, false, &vec![Real(0.1); 10_000]).unwrap(), Real(1000.0));
        let mixed = [Real(1e100), Real(1.0), Real(-1e100)];
        assert_eq!(run(Sum, false, &mixed).unwrap(), Real(1.0));
    }

    #[test]
    fn smallest_largest_and_joined() {
        use AggregateKind::*;
        use Value::*;
        let text = |s: &str| Text(s.to_string());
        let values = [Integer(3), Null, text("b"), Real(-1.5), text("a")];
        assert_eq!(run(Min, false, &values).unwrap(), Real(-1.5));
        assert_eq!(run(Max, false, &values).unwrap(), text("b"));
        assert_eq!(run(Max, false, &[Null]).unwrap(), Null);
        assert_eq!(run(GroupConcat, false, &values).unwrap(), text("3,b,-1.5,a"));
        assert_eq!(run(GroupConcat, false, &[]).unwrap(), Null);
    }
}
