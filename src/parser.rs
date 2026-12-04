//! A hand-written recursive-descent parser: tokens in, syntax tree out.
//!
//! Statements are parsed one at a time so the shell can run each statement
//! before the next one is even looked at, the way sqlite3 does.

use crate::ast::*;
use crate::error::{Error, Result};
use crate::lexer::{Tok, Token, tokenize};
use crate::value::Value;

/// How deeply expressions may nest. Same limit as SQLite; it keeps the
/// recursive parser and evaluator from running out of stack.
const MAX_EXPR_DEPTH: usize = 1000;

/// Words that cannot be used as a name unless quoted.
const RESERVED: &[&str] = &[
    "ADD", "ALL", "ALTER", "AND", "AS", "AUTOINCREMENT", "BETWEEN", "CASE", "CHECK", "COLLATE",
    "COMMIT", "CONSTRAINT", "CREATE", "DEFAULT", "DEFERRABLE", "DELETE", "DISTINCT", "DROP",
    "ELSE", "ESCAPE", "EXCEPT", "EXISTS", "FOREIGN", "FROM", "GROUP", "HAVING", "IN", "INDEX",
    "INSERT", "INTERSECT", "INTO", "IS", "ISNULL", "JOIN", "LIMIT", "NOT", "NOTHING", "NOTNULL",
    "NULL", "ON", "OR", "ORDER", "PRIMARY", "REFERENCES", "RETURNING", "SELECT", "SET", "TABLE",
    "THEN", "TO", "TRANSACTION", "UNION", "UNIQUE", "UPDATE", "USING", "VALUES", "WHEN", "WHERE",
];

fn is_reserved(word: &str) -> bool {
    RESERVED.iter().any(|k| k.eq_ignore_ascii_case(word))
}

/// SQL that is valid in SQLite but that minidb does not do yet. Used to give
/// a clearer message than "syntax error" when the parser trips over it.
fn unsupported_feature(word: &str) -> Option<&'static str> {
    Some(match word.to_ascii_uppercase().as_str() {
        "RIGHT" | "FULL" => "RIGHT and FULL joins are",
        "UNION" | "INTERSECT" | "EXCEPT" => "UNION, INTERSECT and EXCEPT are",
        "CASE" => "CASE expressions are",
        "CAST" => "CAST is",
        "EXISTS" | "SELECT" => "subqueries are",
        "COLLATE" => "COLLATE is",
        "GLOB" | "REGEXP" | "MATCH" => "GLOB, REGEXP and MATCH are",
        "RETURNING" => "RETURNING is",
        "OVER" | "WINDOW" | "FILTER" => "window functions are",
        "CHECK" => "CHECK constraints are",
        "REFERENCES" | "FOREIGN" => "foreign keys are",
        _ => return None,
    })
}

/// Words that introduce a join. They are not reserved, but a table or
/// column cannot be given one of them as an alias without `AS`.
const JOIN_WORDS: &[&str] = &["CROSS", "FULL", "INNER", "LEFT", "NATURAL", "OUTER", "RIGHT"];

pub struct Parser<'a> {
    src: &'a str,
    toks: Vec<Token>,
    pos: usize,
    stmt_start: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    pub fn new(src: &'a str) -> Parser<'a> {
        Parser { src, toks: tokenize(src), pos: 0, stmt_start: 0, depth: 0 }
    }

    /// Where the statement most recently returned (or failed on) begins in
    /// the source text.
    pub fn statement_start(&self) -> usize {
        self.stmt_start
    }

    /// Where the statement most recently returned ends: just after its
    /// semicolon, or its last word if it has none.
    pub fn statement_end(&self) -> usize {
        if self.pos == 0 { 0 } else { self.toks[self.pos - 1].end }
    }

    /// Parse the next statement. `Ok(None)` means the input is used up.
    pub fn next_statement(&mut self) -> Result<Option<Stmt>> {
        while self.peek() == &Tok::Semi {
            self.pos += 1;
        }
        let mut start = if self.pos == 0 { 0 } else { self.toks[self.pos - 1].end };
        let bytes = self.src.as_bytes();
        while start < bytes.len() && bytes[start].is_ascii_whitespace() {
            start += 1;
        }
        self.stmt_start = start;
        self.depth = 0;

        if self.peek() == &Tok::Eof {
            return Ok(None);
        }
        let stmt = self.statement()?;
        match self.peek() {
            Tok::Semi => self.pos += 1,
            Tok::Eof => {}
            _ => return Err(self.unexpected()),
        }
        Ok(Some(stmt))
    }

    // ----- token helpers -------------------------------------------------

    fn cur(&self) -> &Token {
        &self.toks[self.pos]
    }

    fn peek(&self) -> &Tok {
        &self.toks[self.pos].tok
    }

    fn peek_at(&self, n: usize) -> &Tok {
        let i = (self.pos + n).min(self.toks.len() - 1);
        &self.toks[i].tok
    }

    fn advance(&mut self) {
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
    }

    /// End offset of the token just consumed.
    fn prev_end(&self) -> usize {
        self.toks[self.pos - 1].end
    }

    fn is_kw(tok: &Tok, kw: &str) -> bool {
        matches!(tok, Tok::Ident(w) if w.eq_ignore_ascii_case(kw))
    }

    fn at_kw(&self, kw: &str) -> bool {
        Self::is_kw(self.peek(), kw)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        let hit = self.at_kw(kw);
        if hit {
            self.advance();
        }
        hit
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) { Ok(()) } else { Err(self.unexpected()) }
    }

    fn eat(&mut self, tok: Tok) -> bool {
        let hit = self.peek() == &tok;
        if hit {
            self.advance();
        }
        hit
    }

    fn expect(&mut self, tok: Tok) -> Result<()> {
        if self.eat(tok) { Ok(()) } else { Err(self.unexpected()) }
    }

    /// The error for "the current token cannot appear here".
    fn unexpected(&self) -> Error {
        let t = self.cur();
        match &t.tok {
            Tok::Eof => Error::parse("incomplete input"),
            Tok::Illegal(message) => Error::parse_at(message.clone(), t.start),
            Tok::Ident(word) if unsupported_feature(word).is_some() => {
                self.unsupported(unsupported_feature(word).unwrap())
            }
            _ => Error::parse_at(
                format!("near \"{}\": syntax error", &self.src[t.start..t.end]),
                t.start,
            ),
        }
    }

    /// `what` reads like "joins are" or "GROUP BY is".
    fn unsupported(&self, what: &str) -> Error {
        Error::parse_at(format!("{what} not supported yet"), self.cur().start)
    }

    fn name(&mut self) -> Result<Name> {
        let t = self.cur();
        let text = match &t.tok {
            Tok::Ident(w) if !is_reserved(w) => w.clone(),
            Tok::Quoted(w, _) => w.clone(),
            _ => return Err(self.unexpected()),
        };
        let offset = t.start;
        self.advance();
        Ok(Name { text, offset })
    }

    // ----- statements ----------------------------------------------------

    /// The optional `TRANSACTION`, and the name SQLite allows after it
    /// (and ignores), in `BEGIN`, `COMMIT` and `ROLLBACK`.
    fn transaction_word(&mut self) -> Result<()> {
        if self.eat_kw("TRANSACTION") && !self.at_kw("TO") && matches!(self.peek(), Tok::Ident(_) | Tok::Quoted(..)) {
            self.name()?;
        }
        Ok(())
    }

    fn statement(&mut self) -> Result<Stmt> {
        let Tok::Ident(word) = self.peek() else {
            return Err(self.unexpected());
        };
        let word = word.to_ascii_uppercase();
        match word.as_str() {
            "SELECT" => Ok(Stmt::Select(Box::new(self.select()?))),
            "INSERT" => Ok(Stmt::Insert(self.insert()?)),
            "UPDATE" => Ok(Stmt::Update(self.update()?)),
            "DELETE" => Ok(Stmt::Delete(self.delete()?)),
            "CREATE" => self.create(),
            "DROP" => self.drop(),
            "EXPLAIN" => {
                self.advance();
                if self.eat_kw("QUERY") {
                    self.expect_kw("PLAN")?;
                }
                if self.at_kw("EXPLAIN") {
                    return Err(self.unexpected());
                }
                Ok(Stmt::Explain(Box::new(self.statement()?)))
            }
            "BEGIN" => {
                self.advance();
                let mode = if self.eat_kw("IMMEDIATE") || self.eat_kw("EXCLUSIVE") {
                    TransactionMode::Immediate
                } else {
                    self.eat_kw("DEFERRED");
                    TransactionMode::Deferred
                };
                self.transaction_word()?;
                Ok(Stmt::Begin(mode))
            }
            "COMMIT" | "END" => {
                self.advance();
                self.transaction_word()?;
                Ok(Stmt::Commit)
            }
            "ROLLBACK" => {
                self.advance();
                self.transaction_word()?;
                if self.at_kw("TO") {
                    return Err(self.unsupported("savepoints are"));
                }
                Ok(Stmt::Rollback)
            }
            "SAVEPOINT" | "RELEASE" => Err(self.unsupported("savepoints are")),
            "ALTER" | "ANALYZE" | "ATTACH" | "DETACH" | "PRAGMA" | "REINDEX"
            | "REPLACE" | "VACUUM" | "VALUES" | "WITH" => {
                Err(self.unsupported(&format!("{word} is")))
            }
            _ => Err(self.unexpected()),
        }
    }

    fn create(&mut self) -> Result<Stmt> {
        self.expect_kw("CREATE")?;
        if self.at_kw("TEMP") || self.at_kw("TEMPORARY") {
            return Err(self.unsupported("temporary tables are"));
        }
        if self.at_kw("TABLE") {
            return Ok(Stmt::CreateTable(self.create_table()?));
        }
        if self.at_kw("INDEX") || (self.at_kw("UNIQUE") && Self::is_kw(self.peek_at(1), "INDEX")) {
            return Ok(Stmt::CreateIndex(self.create_index()?));
        }
        if let Tok::Ident(word) = self.peek() {
            let word = word.to_ascii_uppercase();
            if matches!(word.as_str(), "VIEW" | "TRIGGER" | "VIRTUAL") {
                return Err(self.unsupported(&format!("CREATE {word} is")));
            }
        }
        Err(self.unexpected())
    }

    fn if_not_exists(&mut self) -> Result<bool> {
        if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            return Ok(true);
        }
        Ok(false)
    }

    /// `[UNIQUE] INDEX name ON table (column, ...)`, after `CREATE`.
    fn create_index(&mut self) -> Result<CreateIndex> {
        let unique = self.eat_kw("UNIQUE");
        self.expect_kw("INDEX")?;
        let if_not_exists = self.if_not_exists()?;
        let name = self.name()?;
        self.expect_kw("ON")?;
        let table = self.name()?;
        self.expect(Tok::LParen)?;
        let mut columns = Vec::new();
        loop {
            // Only plain column names can be indexed.
            let plain = matches!(self.peek_at(1), Tok::Comma | Tok::RParen)
                || Self::is_kw(self.peek_at(1), "ASC")
                || Self::is_kw(self.peek_at(1), "DESC");
            if !plain {
                if Self::is_kw(self.peek_at(1), "COLLATE") {
                    self.advance();
                    return Err(self.unsupported("COLLATE is"));
                }
                return Err(self.unsupported("indexes on expressions are"));
            }
            columns.push(self.name()?);
            // The index can be read in either direction, so the direction
            // asked for makes no difference.
            self.sort_direction();
            if !self.eat(Tok::Comma) {
                break;
            }
        }
        self.expect(Tok::RParen)?;
        if self.at_kw("WHERE") {
            return Err(self.unsupported("indexes with a WHERE clause are"));
        }
        let kind = if unique { "CREATE UNIQUE INDEX" } else { "CREATE INDEX" };
        let sql = format!("{kind} {}", &self.src[name.offset..self.prev_end()]);
        Ok(CreateIndex { name, table, unique, if_not_exists, columns, sql })
    }

    /// `TABLE name (...)`, after `CREATE`.
    fn create_table(&mut self) -> Result<CreateTable> {
        self.expect_kw("TABLE")?;
        let if_not_exists = self.if_not_exists()?;
        let name = self.name()?;
        if self.at_kw("AS") {
            return Err(self.unsupported("CREATE TABLE ... AS SELECT is"));
        }
        self.expect(Tok::LParen)?;

        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        loop {
            let starts_constraint = ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"]
                .iter()
                .any(|kw| self.at_kw(kw));
            if starts_constraint && !columns.is_empty() {
                constraints.push(self.table_constraint()?);
            } else if constraints.is_empty() {
                columns.push(self.column_def()?);
            } else {
                // Column definitions may not follow table constraints.
                return Err(self.unexpected());
            }
            if !self.eat(Tok::Comma) {
                break;
            }
        }
        self.expect(Tok::RParen)?;
        if self.at_kw("WITHOUT") || self.at_kw("STRICT") {
            return Err(self.unsupported("WITHOUT ROWID and STRICT tables are"));
        }
        let sql = format!("CREATE TABLE {}", &self.src[name.offset..self.prev_end()]);
        Ok(CreateTable { name, if_not_exists, columns, constraints, sql })
    }

    fn column_def(&mut self) -> Result<ColumnDef> {
        let name = self.name()?;

        // The declared type: any run of words, then an optional `(n)` or `(n, m)`.
        let type_start = self.cur().start;
        let mut has_type = false;
        while matches!(self.peek(), Tok::Ident(w) if !is_reserved(w)) {
            self.advance();
            has_type = true;
        }
        if has_type && self.eat(Tok::LParen) {
            loop {
                if !self.eat(Tok::Plus) {
                    self.eat(Tok::Minus);
                }
                if !matches!(self.peek(), Tok::Number(_)) {
                    return Err(self.unexpected());
                }
                self.advance();
                if !self.eat(Tok::Comma) {
                    break;
                }
            }
            self.expect(Tok::RParen)?;
        }
        let type_name = has_type.then(|| self.src[type_start..self.prev_end()].to_string());

        let mut def =
            ColumnDef { name, type_name, primary_key: None, not_null: false, unique: false, default: None };
        loop {
            if self.eat_kw("CONSTRAINT") {
                self.name()?;
            }
            if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                let descending = self.sort_direction();
                let autoincrement = self.eat_kw("AUTOINCREMENT");
                def.primary_key = Some(ColumnPrimaryKey { descending, autoincrement });
            } else if self.at_kw("NOT") && Self::is_kw(self.peek_at(1), "NULL") {
                self.advance();
                self.advance();
                def.not_null = true;
            } else if self.eat_kw("NULL") {
                // Explicitly nullable: the default.
            } else if self.eat_kw("UNIQUE") {
                def.unique = true;
            } else if self.eat_kw("DEFAULT") {
                def.default = Some(if self.peek() == &Tok::LParen {
                    self.advance();
                    let e = self.expr()?;
                    self.expect(Tok::RParen)?;
                    e
                } else {
                    self.unary()?
                });
            } else if self.at_kw("GENERATED") || self.at_kw("AS") {
                return Err(self.unsupported("generated columns are"));
            } else if self.at_kw("CHECK") || self.at_kw("REFERENCES") || self.at_kw("COLLATE") {
                return Err(self.unexpected());
            } else {
                break;
            }
        }
        Ok(def)
    }

    fn table_constraint(&mut self) -> Result<TableConstraint> {
        if self.eat_kw("CONSTRAINT") {
            self.name()?;
        }
        let primary = if self.eat_kw("PRIMARY") {
            self.expect_kw("KEY")?;
            true
        } else if self.eat_kw("UNIQUE") {
            false
        } else {
            return Err(self.unexpected());
        };
        self.expect(Tok::LParen)?;
        let mut columns = Vec::new();
        loop {
            columns.push(self.name()?);
            self.sort_direction();
            if !self.eat(Tok::Comma) {
                break;
            }
        }
        self.expect(Tok::RParen)?;
        Ok(if primary { TableConstraint::PrimaryKey(columns) } else { TableConstraint::Unique(columns) })
    }

    /// Optional `ASC` / `DESC`. True for descending.
    fn sort_direction(&mut self) -> bool {
        if self.eat_kw("DESC") {
            true
        } else {
            self.eat_kw("ASC");
            false
        }
    }

    fn drop(&mut self) -> Result<Stmt> {
        self.expect_kw("DROP")?;
        let index = self.at_kw("INDEX");
        if !index && !self.at_kw("TABLE") {
            if let Tok::Ident(word) = self.peek() {
                let word = word.to_ascii_uppercase();
                if matches!(word.as_str(), "VIEW" | "TRIGGER") {
                    return Err(self.unsupported(&format!("DROP {word} is")));
                }
            }
            return Err(self.unexpected());
        }
        self.advance();
        let mut if_exists = false;
        if self.eat_kw("IF") {
            self.expect_kw("EXISTS")?;
            if_exists = true;
        }
        let name = self.name()?;
        Ok(if index {
            Stmt::DropIndex(DropIndex { name, if_exists })
        } else {
            Stmt::DropTable(DropTable { name, if_exists })
        })
    }

    fn insert(&mut self) -> Result<Insert> {
        self.expect_kw("INSERT")?;
        if self.at_kw("OR") {
            return Err(self.unsupported("INSERT OR ... is"));
        }
        self.expect_kw("INTO")?;
        let table = self.name()?;
        let mut columns = None;
        if self.eat(Tok::LParen) {
            let mut names = Vec::new();
            loop {
                names.push(self.name()?);
                if !self.eat(Tok::Comma) {
                    break;
                }
            }
            self.expect(Tok::RParen)?;
            columns = Some(names);
        }
        let source = if self.eat_kw("DEFAULT") {
            self.expect_kw("VALUES")?;
            InsertSource::DefaultValues
        } else if self.at_kw("SELECT") || self.at_kw("WITH") {
            return Err(self.unsupported("INSERT ... SELECT is"));
        } else {
            self.expect_kw("VALUES")?;
            let mut rows = Vec::new();
            loop {
                self.expect(Tok::LParen)?;
                rows.push(self.expr_list()?);
                self.expect(Tok::RParen)?;
                if !self.eat(Tok::Comma) {
                    break;
                }
            }
            InsertSource::Values(rows)
        };
        if self.at_kw("ON") {
            return Err(self.unsupported("ON CONFLICT is"));
        }
        Ok(Insert { table, columns, source })
    }

    fn update(&mut self) -> Result<Update> {
        self.expect_kw("UPDATE")?;
        if self.at_kw("OR") {
            return Err(self.unsupported("UPDATE OR ... is"));
        }
        let table = self.name()?;
        self.expect_kw("SET")?;
        let mut assignments = Vec::new();
        loop {
            let column = self.name()?;
            self.expect(Tok::Eq)?;
            assignments.push((column, self.expr()?));
            if !self.eat(Tok::Comma) {
                break;
            }
        }
        if self.at_kw("FROM") {
            return Err(self.unsupported("UPDATE ... FROM is"));
        }
        let filter = if self.eat_kw("WHERE") { Some(self.expr()?) } else { None };
        Ok(Update { table, assignments, filter })
    }

    fn delete(&mut self) -> Result<Delete> {
        self.expect_kw("DELETE")?;
        self.expect_kw("FROM")?;
        let table = self.name()?;
        let filter = if self.eat_kw("WHERE") { Some(self.expr()?) } else { None };
        Ok(Delete { table, filter })
    }

    fn select(&mut self) -> Result<Select> {
        self.expect_kw("SELECT")?;
        let distinct = self.eat_kw("DISTINCT");
        if !distinct {
            self.eat_kw("ALL");
        }

        let mut columns = Vec::new();
        loop {
            columns.push(self.result_column()?);
            if !self.eat(Tok::Comma) {
                break;
            }
        }

        let mut from = Vec::new();
        if self.eat_kw("FROM") {
            from.push(self.table_ref(Join::default())?);
            while let Some(join) = self.join_operator()? {
                let mut table = self.table_ref(join)?;
                if self.eat_kw("ON") {
                    table.join.on = Some(self.expr()?);
                } else if self.eat_kw("USING") {
                    self.expect(Tok::LParen)?;
                    loop {
                        table.join.using.push(self.name()?);
                        if !self.eat(Tok::Comma) {
                            break;
                        }
                    }
                    self.expect(Tok::RParen)?;
                }
                from.push(table);
            }
        }

        let filter = if self.eat_kw("WHERE") { Some(self.expr()?) } else { None };

        let mut group_by = Vec::new();
        let mut group_by_offsets = Vec::new();
        if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            loop {
                group_by.push(self.expr()?);
                // Where a term like `0` or `-1` has its number.
                group_by_offsets.push(self.toks[self.pos - 1].start);
                if !self.eat(Tok::Comma) {
                    break;
                }
            }
        }
        let having = if self.eat_kw("HAVING") { Some(self.expr()?) } else { None };

        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let expr = self.expr()?;
                // Where a term like `0` or `-1` has its number.
                let offset = self.toks[self.pos - 1].start;
                let descending = self.sort_direction();
                let mut nulls_first = None;
                if self.eat_kw("NULLS") {
                    if self.eat_kw("FIRST") {
                        nulls_first = Some(true);
                    } else {
                        self.expect_kw("LAST")?;
                        nulls_first = Some(false);
                    }
                }
                order_by.push(OrderTerm { expr, offset, descending, nulls_first });
                if !self.eat(Tok::Comma) {
                    break;
                }
            }
        }

        let (mut limit, mut offset) = (None, None);
        if self.eat_kw("LIMIT") {
            let first = self.expr()?;
            if self.eat_kw("OFFSET") {
                limit = Some(first);
                offset = Some(self.expr()?);
            } else if self.eat(Tok::Comma) {
                // `LIMIT skip, count`
                offset = Some(first);
                limit = Some(self.expr()?);
            } else {
                limit = Some(first);
            }
        }
        Ok(Select {
            distinct,
            columns,
            from,
            filter,
            group_by,
            group_by_offsets,
            having,
            order_by,
            limit,
            offset,
        })
    }

    /// One table in a FROM clause, with its alias if it has one.
    fn table_ref(&mut self, join: Join) -> Result<TableRef> {
        if self.peek() == &Tok::LParen {
            return Err(self.unsupported("subqueries are"));
        }
        let name = self.name()?;
        let alias = if self.eat_kw("AS") { Some(self.name()?.text) } else { self.implicit_alias() };
        if self.at_kw("INDEXED") || (self.at_kw("NOT") && Self::is_kw(self.peek_at(1), "INDEXED")) {
            return Err(self.unsupported("INDEXED BY is"));
        }
        Ok(TableRef { name, alias, join })
    }

    /// What joins the next table to the ones before it: a comma, or
    /// `[NATURAL] [INNER | CROSS | LEFT [OUTER]] JOIN`. `None` if the FROM
    /// clause ends here.
    fn join_operator(&mut self) -> Result<Option<Join>> {
        if self.eat(Tok::Comma) {
            return Ok(Some(Join::default()));
        }
        let natural = self.eat_kw("NATURAL");
        let kind = if self.eat_kw("LEFT") {
            self.eat_kw("OUTER");
            JoinKind::Left
        } else if self.eat_kw("CROSS") {
            JoinKind::Cross
        } else if self.at_kw("RIGHT") || self.at_kw("FULL") {
            return Err(self.unexpected());
        } else {
            let inner = self.eat_kw("INNER");
            if !natural && !inner && !self.at_kw("JOIN") {
                return Ok(None);
            }
            JoinKind::Inner
        };
        self.expect_kw("JOIN")?;
        Ok(Some(Join { kind, natural, on: None, using: Vec::new() }))
    }

    fn result_column(&mut self) -> Result<ResultColumn> {
        let start = self.cur().start;
        if self.eat(Tok::Star) {
            return Ok(ResultColumn::Star(start));
        }
        let names_table = matches!(self.peek(), Tok::Quoted(..))
            || matches!(self.peek(), Tok::Ident(w) if !is_reserved(w));
        if names_table && self.peek_at(1) == &Tok::Dot && self.peek_at(2) == &Tok::Star {
            let table = self.name()?;
            self.advance();
            self.advance();
            return Ok(ResultColumn::TableStar(table));
        }
        let start = self.cur().start;
        let expr = self.expr()?;
        let text = self.src[start..self.prev_end()].to_string();
        let alias = if self.eat_kw("AS") {
            if let Tok::Str(s) = self.peek() {
                let s = s.clone();
                self.advance();
                Some(s)
            } else {
                Some(self.name()?.text)
            }
        } else {
            self.implicit_alias()
        };
        Ok(ResultColumn::Expr { expr, alias, text })
    }

    /// An alias written without `AS`: `SELECT a b`, `FROM t x`.
    fn implicit_alias(&mut self) -> Option<String> {
        match self.peek() {
            Tok::Ident(w)
                if !is_reserved(w)
                    && unsupported_feature(w).is_none()
                    && !JOIN_WORDS.iter().any(|j| j.eq_ignore_ascii_case(w)) => {}
            Tok::Quoted(..) => {}
            Tok::Str(s) => {
                let alias = s.clone();
                self.advance();
                return Some(alias);
            }
            _ => return None,
        }
        self.name().ok().map(|n| n.text)
    }

    // ----- expressions ---------------------------------------------------
    //
    // One function per precedence level, loosest binding first:
    //   OR, AND, NOT, equality (= <> IS IN LIKE BETWEEN), comparison (< >),
    //   + -, * / %, ||, unary + -.

    fn expr_list(&mut self) -> Result<Vec<Expr>> {
        let mut list = Vec::new();
        loop {
            list.push(self.expr()?);
            if !self.eat(Tok::Comma) {
                return Ok(list);
            }
        }
    }

    fn deeper(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > MAX_EXPR_DEPTH {
            return Err(Error::parse(format!(
                "Expression tree is too large (maximum depth {MAX_EXPR_DEPTH})"
            )));
        }
        Ok(())
    }

    pub fn expr(&mut self) -> Result<Expr> {
        self.deeper()?;
        let e = self.or_expr();
        self.depth -= 1;
        e
    }

    /// Parse `operand (op operand)*` for one level of left-associative
    /// binary operators.
    fn binary_level(
        &mut self,
        operand: fn(&mut Self) -> Result<Expr>,
        op_for: fn(&Tok) -> Option<BinaryOp>,
    ) -> Result<Expr> {
        let mut left = operand(self)?;
        let mut chain = 0;
        let result = loop {
            let Some(op) = op_for(self.peek()) else { break Ok(left) };
            self.advance();
            // A long chain builds a deep tree, so each link counts as a level.
            chain += 1;
            if let Err(e) = self.deeper() {
                break Err(e);
            }
            match operand(self) {
                Ok(right) => left = Expr::Binary(op, Box::new(left), Box::new(right)),
                Err(e) => break Err(e),
            }
        };
        self.depth -= chain;
        result
    }

    fn or_expr(&mut self) -> Result<Expr> {
        self.binary_level(Self::and_expr, |t| Self::is_kw(t, "OR").then_some(BinaryOp::Or))
    }

    fn and_expr(&mut self) -> Result<Expr> {
        self.binary_level(Self::not_expr, |t| Self::is_kw(t, "AND").then_some(BinaryOp::And))
    }

    fn not_expr(&mut self) -> Result<Expr> {
        if self.at_kw("NOT") {
            self.advance();
            self.deeper()?;
            let inner = self.not_expr();
            self.depth -= 1;
            return Ok(Expr::Unary(UnaryOp::Not, Box::new(inner?)));
        }
        self.equality()
    }

    fn equality(&mut self) -> Result<Expr> {
        let mut left = self.comparison()?;
        let mut chain = 0;
        let result = loop {
            match self.equality_step(left) {
                Ok((next, true)) => {
                    left = next;
                    chain += 1;
                    if let Err(e) = self.deeper() {
                        break Err(e);
                    }
                }
                Ok((done, false)) => break Ok(done),
                Err(e) => break Err(e),
            }
        };
        self.depth -= chain;
        result
    }

    /// Try to extend `left` with one equality-level operator. The flag in
    /// the result is false when the next token is not such an operator, in
    /// which case `left` comes back unchanged.
    fn equality_step(&mut self, left: Expr) -> Result<(Expr, bool)> {
        let mut negated = false;
        let op = match self.peek() {
            Tok::Eq => "=".to_string(),
            Tok::Ne => "<>".to_string(),
            Tok::Ident(w) if w.eq_ignore_ascii_case("NOT") => match self.peek_at(1) {
                Tok::Ident(next) => {
                    negated = true;
                    next.to_ascii_uppercase()
                }
                _ => return Ok((left, false)),
            },
            Tok::Ident(w) => w.to_ascii_uppercase(),
            _ => return Ok((left, false)),
        };
        let left = Box::new(left);
        let null = Box::new(Expr::Literal(Value::Null));
        let extended = match (op.as_str(), negated) {
            ("=", _) => {
                self.advance();
                Expr::Binary(BinaryOp::Eq, left, Box::new(self.comparison()?))
            }
            ("<>", _) => {
                self.advance();
                Expr::Binary(BinaryOp::Ne, left, Box::new(self.comparison()?))
            }
            ("IS", false) => {
                self.advance();
                let op = if self.eat_kw("NOT") { BinaryOp::IsNot } else { BinaryOp::Is };
                if self.at_kw("DISTINCT") {
                    return Err(self.unsupported("IS DISTINCT FROM is"));
                }
                Expr::Binary(op, left, Box::new(self.comparison()?))
            }
            ("ISNULL", false) => {
                self.advance();
                Expr::Binary(BinaryOp::Is, left, null)
            }
            ("NOTNULL", false) => {
                self.advance();
                Expr::Binary(BinaryOp::IsNot, left, null)
            }
            // `x NOT NULL` is another spelling of `x IS NOT NULL`.
            ("NULL", true) => {
                self.advance();
                self.advance();
                Expr::Binary(BinaryOp::IsNot, left, null)
            }
            ("IN", _) => {
                self.advance_past_not(negated);
                self.expect(Tok::LParen)?;
                if self.at_kw("SELECT") {
                    return Err(self.unsupported("subqueries are"));
                }
                let list = if self.peek() == &Tok::RParen { Vec::new() } else { self.expr_list()? };
                self.expect(Tok::RParen)?;
                Expr::InList { expr: left, list, negated }
            }
            ("LIKE", _) => {
                self.advance_past_not(negated);
                let pattern = Box::new(self.comparison()?);
                let escape =
                    if self.eat_kw("ESCAPE") { Some(Box::new(self.comparison()?)) } else { None };
                Expr::Like { expr: left, pattern, escape, negated }
            }
            ("BETWEEN", _) => {
                self.advance_past_not(negated);
                let low = Box::new(self.comparison()?);
                self.expect_kw("AND")?;
                let high = Box::new(self.comparison()?);
                Expr::Between { expr: left, low, high, negated }
            }
            ("GLOB" | "REGEXP" | "MATCH", _) => {
                if negated {
                    self.advance();
                }
                return Err(self.unexpected());
            }
            _ => return Ok((*left, false)),
        };
        Ok((extended, true))
    }

    /// Step over `IN` / `LIKE` / `BETWEEN`, and the `NOT` before it if any.
    fn advance_past_not(&mut self, negated: bool) {
        if negated {
            self.advance();
        }
        self.advance();
    }

    fn comparison(&mut self) -> Result<Expr> {
        self.binary_level(Self::additive, |t| match t {
            Tok::Lt => Some(BinaryOp::Lt),
            Tok::Le => Some(BinaryOp::Le),
            Tok::Gt => Some(BinaryOp::Gt),
            Tok::Ge => Some(BinaryOp::Ge),
            _ => None,
        })
    }

    fn additive(&mut self) -> Result<Expr> {
        self.binary_level(Self::multiplicative, |t| match t {
            Tok::Plus => Some(BinaryOp::Add),
            Tok::Minus => Some(BinaryOp::Sub),
            _ => None,
        })
    }

    fn multiplicative(&mut self) -> Result<Expr> {
        self.binary_level(Self::concat, |t| match t {
            Tok::Star => Some(BinaryOp::Mul),
            Tok::Slash => Some(BinaryOp::Div),
            Tok::Percent => Some(BinaryOp::Rem),
            _ => None,
        })
    }

    fn concat(&mut self) -> Result<Expr> {
        self.binary_level(Self::unary, |t| (t == &Tok::Concat).then_some(BinaryOp::Concat))
    }

    fn unary(&mut self) -> Result<Expr> {
        let op = match self.peek() {
            Tok::Minus => UnaryOp::Neg,
            Tok::Plus => UnaryOp::Pos,
            // `a = NOT b`: NOT may also start an operand.
            Tok::Ident(w) if w.eq_ignore_ascii_case("NOT") => return self.not_expr(),
            _ => return self.primary(),
        };
        self.advance();
        // The most negative integer cannot be written as minus a positive
        // integer, so it gets read as one literal.
        if op == UnaryOp::Neg && self.peek() == &Tok::Number("9223372036854775808".into()) {
            self.advance();
            return Ok(Expr::Literal(Value::Integer(i64::MIN)));
        }
        self.deeper()?;
        let inner = self.unary();
        self.depth -= 1;
        Ok(Expr::Unary(op, Box::new(inner?)))
    }

    fn primary(&mut self) -> Result<Expr> {
        let t = self.cur().clone();
        match t.tok {
            Tok::Number(text) => {
                self.advance();
                number_literal(&text).map(Expr::Literal).ok_or_else(|| {
                    Error::parse_at(format!("hex literal too big: {text}"), t.start)
                })
            }
            Tok::Str(s) => {
                self.advance();
                Ok(Expr::Literal(Value::Text(s)))
            }
            Tok::Blob(b) => {
                self.advance();
                Ok(Expr::Literal(Value::Blob(b)))
            }
            Tok::LParen => {
                self.advance();
                if self.at_kw("SELECT") {
                    return Err(self.unsupported("subqueries are"));
                }
                let e = self.expr()?;
                if self.peek() == &Tok::Comma {
                    return Err(self.unsupported("row values like (a, b) are"));
                }
                self.expect(Tok::RParen)?;
                Ok(e)
            }
            Tok::Ident(word) => {
                if word.eq_ignore_ascii_case("NULL") {
                    self.advance();
                    return Ok(Expr::Literal(Value::Null));
                }
                if is_reserved(&word) || matches!(word.to_ascii_uppercase().as_str(), "CAST") {
                    return Err(self.unexpected());
                }
                if self.peek_at(1) == &Tok::LParen {
                    return self.function_call();
                }
                if self.peek_at(1) != &Tok::Dot
                    && (word.eq_ignore_ascii_case("TRUE") || word.eq_ignore_ascii_case("FALSE")) {
                        self.advance();
                        return Ok(Expr::Boolean(word.eq_ignore_ascii_case("TRUE")));
                    }
                self.column_ref()
            }
            Tok::Quoted(..) => self.column_ref(),
            _ => Err(self.unexpected()),
        }
    }

    fn column_ref(&mut self) -> Result<Expr> {
        let double_quoted = matches!(self.peek(), Tok::Quoted(_, true));
        let first = self.name()?;
        if self.eat(Tok::Dot) {
            let column = self.name()?;
            return Ok(Expr::Column {
                table: Some(first.text),
                name: column.text,
                offset: first.offset,
                double_quoted: false,
            });
        }
        Ok(Expr::Column { table: None, name: first.text, offset: first.offset, double_quoted })
    }

    fn function_call(&mut self) -> Result<Expr> {
        let name = self.name()?;
        self.expect(Tok::LParen)?;
        let mut args = Vec::new();
        let mut star = false;
        let mut distinct = false;
        if self.eat(Tok::Star) {
            star = true;
        } else if self.peek() != &Tok::RParen {
            distinct = self.eat_kw("DISTINCT");
            args = self.expr_list()?;
        }
        self.expect(Tok::RParen)?;
        if self.at_kw("OVER") || self.at_kw("FILTER") {
            return Err(self.unexpected());
        }
        Ok(Expr::Function { name, args, star, distinct })
    }
}

/// The value of a numeric literal. `None` only for an oversized hex literal.
fn number_literal(text: &str) -> Option<Value> {
    if text.len() > 2 && (text.starts_with("0x") || text.starts_with("0X")) {
        // Hex literals are the two's-complement bits of a 64-bit integer.
        return u64::from_str_radix(&text[2..], 16).ok().map(|bits| Value::Integer(bits as i64));
    }
    if let Ok(i) = text.parse::<i64>() {
        return Some(Value::Integer(i));
    }
    // Has a fraction or exponent, or is too big for an integer.
    Some(Value::Real(text.parse::<f64>().unwrap_or(f64::INFINITY)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_one(sql: &str) -> Result<Stmt> {
        Parser::new(sql).next_statement().map(|s| s.expect("a statement"))
    }

    fn where_clause(sql: &str) -> String {
        match parse_one(&format!("SELECT 1 WHERE {sql}")).unwrap() {
            Stmt::Select(s) => show(&s.filter.unwrap()),
            _ => unreachable!(),
        }
    }

    /// Render an expression fully parenthesised, to check precedence.
    fn show(e: &Expr) -> String {
        match e {
            Expr::Literal(Value::Null) => "NULL".into(),
            Expr::Literal(v) => v.to_text().unwrap(),
            Expr::Boolean(b) => b.to_string(),
            Expr::Column { name, .. } => name.clone(),
            Expr::Unary(op, x) => format!("({op:?} {})", show(x)),
            Expr::Binary(op, l, r) => format!("({} {op:?} {})", show(l), show(r)),
            Expr::InList { expr, list, negated } => {
                let items: Vec<String> = list.iter().map(show).collect();
                format!("({} {}In [{}])", show(expr), if *negated { "Not" } else { "" }, items.join(", "))
            }
            Expr::Between { expr, low, high, negated } => format!(
                "({} {}Between {} {})",
                show(expr),
                if *negated { "Not" } else { "" },
                show(low),
                show(high)
            ),
            Expr::Like { expr, pattern, negated, .. } => {
                format!("({} {}Like {})", show(expr), if *negated { "Not" } else { "" }, show(pattern))
            }
            Expr::Function { name, args, .. } => {
                let items: Vec<String> = args.iter().map(show).collect();
                format!("{}({})", name.text, items.join(", "))
            }
        }
    }

    #[test]
    fn precedence() {
        assert_eq!(where_clause("1 + 2 * 3"), "(1 Add (2 Mul 3))");
        assert_eq!(where_clause("a = 1 OR b = 2 AND c = 3"), "((a Eq 1) Or ((b Eq 2) And (c Eq 3)))");
        assert_eq!(where_clause("NOT a = b"), "(Not (a Eq b))");
        assert_eq!(where_clause("1 = NOT 0"), "(1 Eq (Not 0))");
        assert_eq!(where_clause("a < b = c"), "((a Lt b) Eq c)");
        assert_eq!(where_clause("-a || b"), "((Neg a) Concat b)");
        assert_eq!(where_clause("a - b - c"), "((a Sub b) Sub c)");
        assert_eq!(where_clause("a IS NOT NULL AND b NOT NULL"), "((a IsNot NULL) And (b IsNot NULL))");
        assert_eq!(where_clause("a NOT IN (1, 2)"), "(a NotIn [1, 2])");
        assert_eq!(where_clause("a BETWEEN 1 AND 2 AND b"), "((a Between 1 2) And b)");
        assert_eq!(where_clause("a NOT LIKE 'x%' OR b"), "((a NotLike x%) Or b)");
        assert_eq!(where_clause("-9223372036854775808"), "-9223372036854775808");
        assert_eq!(where_clause("abs(-1) + 1"), "(abs((Neg 1)) Add 1)");
        assert_eq!(where_clause("a IS NOT TRUE"), "(a IsNot true)");
    }

    #[test]
    fn statements_in_sequence() {
        let mut p = Parser::new("create table t(a); ; insert into t values (1);\nselect * from t");
        assert!(matches!(p.next_statement(), Ok(Some(Stmt::CreateTable(_)))));
        assert!(matches!(p.next_statement(), Ok(Some(Stmt::Insert(_)))));
        assert_eq!(p.statement_start(), 21);
        assert!(matches!(p.next_statement(), Ok(Some(Stmt::Select(_)))));
        assert!(matches!(p.next_statement(), Ok(None)));
    }

    #[test]
    fn errors() {
        let msg = |sql: &str| parse_one(sql).unwrap_err().message;
        assert_eq!(msg("selec 1"), "near \"selec\": syntax error");
        assert_eq!(msg("select 1 +"), "incomplete input");
        assert_eq!(msg("select 1 +;"), "near \";\": syntax error");
        assert_eq!(msg("select * from a right join b"), "RIGHT and FULL joins are not supported yet");
        assert_eq!(msg("select * from a join b using a"), "near \"a\": syntax error");
        assert_eq!(msg("select a from t group a"), "near \"a\": syntax error");
        assert_eq!(msg("create index i on t(a + 1)"), "indexes on expressions are not supported yet");
        assert_eq!(msg("savepoint x"), "savepoints are not supported yet");
        assert_eq!(msg("rollback to x"), "savepoints are not supported yet");
        assert_eq!(msg("begin immediate exclusive"), "near \"exclusive\": syntax error");
        assert_eq!(msg("commit now"), "near \"now\": syntax error");
        assert!(matches!(parse_one("begin"), Ok(Stmt::Begin(TransactionMode::Deferred))));
        assert!(matches!(parse_one("BEGIN EXCLUSIVE TRANSACTION"), Ok(Stmt::Begin(TransactionMode::Immediate))));
        assert!(matches!(parse_one("end transaction t1"), Ok(Stmt::Commit)));
        assert!(matches!(parse_one("rollback transaction"), Ok(Stmt::Rollback)));
        assert_eq!(msg("select 'abc"), "unrecognized token: \"'abc\"");
        assert_eq!(msg("select from t"), "near \"from\": syntax error");
    }

    #[test]
    fn create_table_details() {
        let sql = "create table if not exists T (id INTEGER PRIMARY KEY AUTOINCREMENT, \
                   name varchar(20) NOT NULL DEFAULT 'x', n DECIMAL(10, 2) UNIQUE, unique (name, n))";
        let Stmt::CreateTable(ct) = parse_one(sql).unwrap() else { panic!() };
        assert!(ct.if_not_exists);
        assert!(ct.sql.starts_with("CREATE TABLE T (id INTEGER"));
        assert_eq!(ct.columns.len(), 3);
        assert!(ct.columns[0].primary_key.unwrap().autoincrement);
        assert_eq!(ct.columns[1].type_name.as_deref(), Some("varchar(20)"));
        assert!(ct.columns[1].not_null && ct.columns[1].default.is_some());
        assert_eq!(ct.columns[2].type_name.as_deref(), Some("DECIMAL(10, 2)"));
        assert!(matches!(&ct.constraints[0], TableConstraint::Unique(c) if c.len() == 2));
    }

    #[test]
    fn deep_nesting_is_rejected_not_crashed() {
        // Test threads get a small stack; the shell runs on a large one.
        let work = || {
            let deep = format!("select {}1{}", "(".repeat(5000), ")".repeat(5000));
            assert!(parse_one(&deep).unwrap_err().message.contains("too large"));
            let long = format!("select 1{}", " + 1".repeat(5000));
            assert!(parse_one(&long).unwrap_err().message.contains("too large"));
            let ok = format!("select {}1{}", "(".repeat(900), ")".repeat(900));
            assert!(parse_one(&ok).is_ok());
        };
        std::thread::Builder::new().stack_size(crate::STACK_SIZE).spawn(work).unwrap().join().unwrap();
    }
}
