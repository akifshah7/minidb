//! The syntax tree the parser produces.
//!
//! Names here are still just text: nothing has been checked against the
//! tables yet. That happens when the engine binds a statement.

use crate::value::Value;

/// A table, column or function name, with where it was written in the SQL.
#[derive(Debug, Clone)]
pub struct Name {
    pub text: String,
    pub offset: usize,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    CreateTable(CreateTable),
    DropTable(DropTable),
    CreateIndex(CreateIndex),
    DropIndex(DropIndex),
    Insert(Insert),
    Select(Box<Select>),
    Update(Update),
    Delete(Delete),
    /// `EXPLAIN QUERY PLAN ...`: show how the statement would be run.
    Explain(Box<Stmt>),
    Begin(TransactionMode),
    Commit,
    Rollback,
}

#[derive(Debug, Clone)]
pub struct CreateTable {
    pub name: Name,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDef>,
    pub constraints: Vec<TableConstraint>,
    /// The statement as `.schema` shows it.
    pub sql: String,
}

#[derive(Debug, Clone)]
pub struct ColumnDef {
    pub name: Name,
    /// The declared type as written, e.g. `VARCHAR(20)`. `None` if omitted.
    pub type_name: Option<String>,
    pub primary_key: Option<ColumnPrimaryKey>,
    pub not_null: bool,
    pub unique: bool,
    pub default: Option<Expr>,
}

#[derive(Debug, Clone, Copy)]
pub struct ColumnPrimaryKey {
    pub descending: bool,
    pub autoincrement: bool,
}

#[derive(Debug, Clone)]
pub enum TableConstraint {
    PrimaryKey(Vec<Name>),
    Unique(Vec<Name>),
}

#[derive(Debug, Clone)]
pub struct DropTable {
    pub name: Name,
    pub if_exists: bool,
}

/// How `BEGIN` was written.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TransactionMode {
    /// Plain `BEGIN`: nothing is locked until the transaction first writes.
    Deferred,
    /// `BEGIN IMMEDIATE` or `EXCLUSIVE`: take the write lock straight away.
    Immediate,
}

#[derive(Debug, Clone)]
pub struct CreateIndex {
    pub name: Name,
    pub table: Name,
    pub unique: bool,
    pub if_not_exists: bool,
    pub columns: Vec<Name>,
    /// The statement as `.schema` shows it.
    pub sql: String,
}

#[derive(Debug, Clone)]
pub struct DropIndex {
    pub name: Name,
    pub if_exists: bool,
}

#[derive(Debug, Clone)]
pub struct Insert {
    pub table: Name,
    pub columns: Option<Vec<Name>>,
    pub source: InsertSource,
}

#[derive(Debug, Clone)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    DefaultValues,
}

#[derive(Debug, Clone)]
pub struct Select {
    /// `SELECT DISTINCT`: leave out rows equal to one already produced.
    pub distinct: bool,
    pub columns: Vec<ResultColumn>,
    /// The tables read, in the order written. Empty when there is no FROM.
    pub from: Vec<TableRef>,
    pub filter: Option<Expr>,
    pub group_by: Vec<Expr>,
    /// Where each GROUP BY term is in the SQL, for error messages.
    pub group_by_offsets: Vec<usize>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderTerm>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

#[derive(Debug, Clone)]
pub struct TableRef {
    pub name: Name,
    pub alias: Option<String>,
    /// How this table is joined to the ones before it.
    pub join: Join,
}

#[derive(Debug, Clone, Default)]
pub struct Join {
    pub kind: JoinKind,
    /// `NATURAL`: join on every column name the two sides share.
    pub natural: bool,
    pub on: Option<Expr>,
    /// `USING (a, b)`: join on these columns, which both sides have.
    pub using: Vec<Name>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JoinKind {
    /// The first table, a comma, `JOIN` or `INNER JOIN`.
    #[default]
    Inner,
    /// `CROSS JOIN`: as `Inner`, but also a request to read the tables in
    /// the order written.
    Cross,
    /// `LEFT JOIN`: rows on the left with no match are kept, with NULLs
    /// for this table's columns.
    Left,
}

#[derive(Debug, Clone)]
pub enum ResultColumn {
    /// `*`, and where it was written.
    Star(usize),
    /// `table.*`
    TableStar(Name),
    Expr {
        expr: Expr,
        alias: Option<String>,
        /// The expression as written; the column header when there is no alias.
        text: String,
    },
}

#[derive(Debug, Clone)]
pub struct OrderTerm {
    pub expr: Expr,
    /// Where the term's last word is in the SQL, for error messages.
    pub offset: usize,
    pub descending: bool,
    /// `NULLS FIRST` / `NULLS LAST`, if given.
    pub nulls_first: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct Update {
    pub table: Name,
    pub assignments: Vec<(Name, Expr)>,
    pub filter: Option<Expr>,
}

#[derive(Debug, Clone)]
pub struct Delete {
    pub table: Name,
    pub filter: Option<Expr>,
}

#[derive(Debug, Clone)]
pub enum Expr {
    Literal(Value),
    /// The keyword `TRUE` or `FALSE`. Worth 1 or 0, but kept apart from the
    /// plain numbers because `x IS TRUE` tests truth, not equality with 1.
    Boolean(bool),
    Column {
        table: Option<String>,
        name: String,
        offset: usize,
        /// Written as `"name"`. If no such column exists SQLite treats it as
        /// the string `'name'`, and so does minidb.
        double_quoted: bool,
    },
    Unary(UnaryOp, Box<Expr>),
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        escape: Option<Box<Expr>>,
        negated: bool,
    },
    Function {
        name: Name,
        args: Vec<Expr>,
        /// Called as `name(*)`.
        star: bool,
        /// Called as `name(DISTINCT x)`.
        distinct: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Pos,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Concat,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Is,
    IsNot,
    And,
    Or,
}
