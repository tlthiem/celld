// Apache-2.0 license. Added by the firecell fork of celld.

//! Whether one SQL text only reads.
//!
//! A call that one node forwards to the owner of a database can fail after
//! the request left the node: the owner died, or the connection did. celld
//! cannot know whether the owner ran the call, so it does not send a call
//! again. A statement that only reads is the exception: running it twice
//! changes nothing, so the caller may wait for the next owner and ask again.
//!
//! The classifier answers "provably a read" or "anything else". It never
//! runs SQL and has no schema, so it reads the text the way SQLite's
//! tokenizer does and accepts three shapes:
//!
//! - one `SELECT`, with or without a `WITH` clause in front,
//! - one `EXPLAIN` of anything, because `EXPLAIN` runs nothing,
//! - one `PRAGMA` from a list of pragmas that only report.
//!
//! Everything it does not recognize is a write: a second statement, text
//! that ends inside a string or a comment, a `WITH` that leads to anything
//! but `SELECT`, a pragma with a value. A read taken for a write costs one
//! resend that did not happen. A write taken for a read would run twice.

/// One token of SQL text. Literals, quoted names, parameters, numbers and
/// operators carry no decision, so they share one kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token<'a> {
    /// A bare word: a keyword or an unquoted name.
    Word(&'a str),
    Open,
    Close,
    Comma,
    Semicolon,
    Dot,
    Equals,
    Other,
}

/// Split `sql` into tokens. `None` when the text ends inside a string, a
/// quoted name or a block comment: SQLite reports an error there, and text
/// this classifier cannot read to its end is not provably a read.
fn tokens(sql: &str) -> Option<Vec<Token<'_>>> {
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    let word_start = |byte: u8| byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80;
    let word_part =
        |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80;
    while at < bytes.len() {
        let byte = bytes[at];
        match byte {
            b' ' | b'\t' | b'\n' | b'\r' | 0x0c => at += 1,
            b'-' if bytes.get(at + 1) == Some(&b'-') => {
                while at < bytes.len() && bytes[at] != b'\n' {
                    at += 1;
                }
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                let end = sql[at + 2..].find("*/")?;
                at += 2 + end + 2;
            }
            b'\'' | b'"' | b'`' => {
                // The quote doubles to escape itself.
                at += 1;
                loop {
                    let found = bytes[at..].iter().position(|other| *other == byte)?;
                    at += found + 1;
                    if bytes.get(at) == Some(&byte) {
                        at += 1;
                    } else {
                        break;
                    }
                }
                out.push(Token::Other);
            }
            b'[' => {
                let found = bytes[at..].iter().position(|other| *other == b']')?;
                at += found + 1;
                out.push(Token::Other);
            }
            b'?' | b':' | b'@' | b'$' => {
                // A bound parameter: `?`, `?12`, `:name`, `@name`, `$name`.
                // Its name is not a keyword.
                at += 1;
                while at < bytes.len() && word_part(bytes[at]) {
                    at += 1;
                }
                out.push(Token::Other);
            }
            b'(' => {
                out.push(Token::Open);
                at += 1;
            }
            b')' => {
                out.push(Token::Close);
                at += 1;
            }
            b',' => {
                out.push(Token::Comma);
                at += 1;
            }
            b';' => {
                out.push(Token::Semicolon);
                at += 1;
            }
            b'.' if !bytes.get(at + 1).is_some_and(u8::is_ascii_digit) => {
                out.push(Token::Dot);
                at += 1;
            }
            b'=' => {
                out.push(Token::Equals);
                at += 1;
            }
            _ if byte.is_ascii_digit() || byte == b'.' => {
                // A number, with its exponent and hex forms: 1, 1.5e-3, 0x1F.
                at += 1;
                while at < bytes.len() && (word_part(bytes[at]) || bytes[at] == b'.') {
                    let exponent = matches!(bytes[at], b'e' | b'E')
                        && matches!(bytes.get(at + 1), Some(b'+' | b'-'));
                    at += if exponent { 2 } else { 1 };
                }
                out.push(Token::Other);
            }
            _ if word_start(byte) => {
                let start = at;
                while at < bytes.len() && word_part(bytes[at]) {
                    at += 1;
                }
                // A word ends on an ASCII byte or at the end of the text, and
                // it starts after one, so both ends are character boundaries.
                out.push(Token::Word(&sql[start..at]));
            }
            _ => {
                out.push(Token::Other);
                at += 1;
            }
        }
    }
    Some(out)
}

fn is(token: Option<&Token<'_>>, keyword: &str) -> bool {
    matches!(token, Some(Token::Word(word)) if word.eq_ignore_ascii_case(keyword))
}

/// Keywords that start a statement which changes the database, its schema,
/// its connection or its transaction. None of them can appear as a bare
/// word in a `SELECT` except `REPLACE`, which is also a function; see
/// `free_of_changes`.
const CHANGING: [&str; 16] = [
    "INSERT",
    "UPDATE",
    "DELETE",
    "REPLACE",
    "CREATE",
    "DROP",
    "ALTER",
    "ATTACH",
    "DETACH",
    "VACUUM",
    "REINDEX",
    "ANALYZE",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
];

/// Pragmas that report and change nothing, in the form without a value.
const READ_PRAGMAS: [&str; 15] = [
    "application_id",
    "collation_list",
    "compile_options",
    "data_version",
    "database_list",
    "encoding",
    "freelist_count",
    "function_list",
    "module_list",
    "page_count",
    "page_size",
    "pragma_list",
    "schema_version",
    "table_list",
    "user_version",
];

/// Pragmas that report on the schema object named in their argument. The
/// parenthesis holds a name, not a value to set.
const READ_PRAGMAS_WITH_ARGUMENT: [&str; 10] = [
    "foreign_key_check",
    "foreign_key_list",
    "index_info",
    "index_list",
    "index_xinfo",
    "integrity_check",
    "quick_check",
    "table_info",
    "table_list",
    "table_xinfo",
];

/// Whether no keyword of a changing statement appears as a bare word: not
/// in a string, a quoted name, a parameter or a comment. `replace(` is the
/// string function.
fn free_of_changes(statement: &[Token<'_>]) -> bool {
    statement.iter().enumerate().all(|(index, token)| {
        let Token::Word(word) = token else {
            return true;
        };
        if word.eq_ignore_ascii_case("REPLACE") && statement.get(index + 1) == Some(&Token::Open)
        {
            return true;
        }
        !CHANGING
            .iter()
            .any(|keyword| word.eq_ignore_ascii_case(keyword))
            && !word.eq_ignore_ascii_case("PRAGMA")
    })
}

/// Skip a `WITH` clause and return what follows its last common table
/// expression. `None` when the clause does not have the shape
/// `WITH [RECURSIVE] name [(columns)] AS [[NOT] MATERIALIZED] (...) [, ...]`.
fn after_with<'a, 'b>(statement: &'b [Token<'a>]) -> Option<&'b [Token<'a>]> {
    let mut rest = &statement[1..];
    if is(rest.first(), "RECURSIVE") {
        rest = &rest[1..];
    }
    loop {
        // The table name: a word or a quoted name.
        match rest.first()? {
            Token::Word(_) | Token::Other => rest = &rest[1..],
            _ => return None,
        }
        if rest.first() == Some(&Token::Open) {
            rest = &rest[group(rest)?..];
        }
        if !is(rest.first(), "AS") {
            return None;
        }
        rest = &rest[1..];
        if is(rest.first(), "NOT") {
            rest = &rest[1..];
        }
        if is(rest.first(), "MATERIALIZED") {
            rest = &rest[1..];
        }
        if rest.first() != Some(&Token::Open) {
            return None;
        }
        rest = &rest[group(rest)?..];
        if rest.first() == Some(&Token::Comma) {
            rest = &rest[1..];
            continue;
        }
        return Some(rest);
    }
}

/// The length of the parenthesized group that `tokens` starts with.
fn group(tokens: &[Token<'_>]) -> Option<usize> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Open => depth += 1,
            Token::Close => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether `statement` is a pragma that only reports.
fn read_pragma(statement: &[Token<'_>]) -> bool {
    let mut rest = &statement[1..];
    // An optional schema in front: `PRAGMA main.table_info(t)`.
    if rest.get(1) == Some(&Token::Dot) {
        if !matches!(rest.first(), Some(Token::Word(_) | Token::Other)) {
            return false;
        }
        rest = &rest[2..];
    }
    let Some(Token::Word(name)) = rest.first() else {
        return false;
    };
    let listed = |list: &[&str]| list.iter().any(|known| name.eq_ignore_ascii_case(known));
    match &rest[1..] {
        [] => listed(&READ_PRAGMAS) || listed(&READ_PRAGMAS_WITH_ARGUMENT),
        // One argument and nothing after it. A value form of a settable
        // pragma, `page_size(4096)`, is not in this list.
        [Token::Open, Token::Word(_) | Token::Other, Token::Close] => {
            listed(&READ_PRAGMAS_WITH_ARGUMENT)
        }
        _ => false,
    }
}

/// Whether `sql` is one statement that provably only reads. See the module
/// documentation for what counts, and for why a doubt is a write.
pub fn read_only(sql: &str) -> bool {
    let Some(mut tokens) = tokens(sql) else {
        return false;
    };
    // One statement: at most one semicolon, and it is the last token.
    if tokens.last() == Some(&Token::Semicolon) {
        tokens.pop();
    }
    if tokens.is_empty() || tokens.contains(&Token::Semicolon) {
        return false;
    }
    let statement = tokens.as_slice();
    if is(statement.first(), "SELECT") {
        free_of_changes(statement)
    } else if is(statement.first(), "WITH") {
        // The clause can hold anything a SELECT can, so the keyword check
        // covers the whole text, not only the statement behind the clause.
        after_with(statement).is_some_and(|main| is(main.first(), "SELECT"))
            && free_of_changes(statement)
    } else if is(statement.first(), "EXPLAIN") {
        // EXPLAIN compiles the statement behind it and runs nothing.
        statement.len() > 1
    } else if is(statement.first(), "PRAGMA") {
        read_pragma(statement)
    } else {
        false
    }
}

/// Whether every statement of a prepared batch only reads. An empty batch
/// runs nothing and is not worth a resend, so it is not a read.
pub fn all_read_only<'a>(statements: impl IntoIterator<Item = &'a str>) -> bool {
    let mut any = false;
    for sql in statements {
        if !read_only(sql) {
            return false;
        }
        any = true;
    }
    any
}
