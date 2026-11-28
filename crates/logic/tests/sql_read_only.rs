// Apache-2.0 license. Added by the firecell fork of celld.

//! The classifier that decides whether a forwarded D1 call may be sent
//! again. A read taken for a write is a missed resend. A write taken for a
//! read runs twice, so every doubtful text here must come out as a write.

use celld_logic::sql::{all_read_only, read_only};

fn reads(sql: &str) {
    assert!(read_only(sql), "should be a read: {sql}");
}

fn writes(sql: &str) {
    assert!(!read_only(sql), "must not be a read: {sql}");
}

#[test]
fn a_plain_select_is_a_read() {
    reads("SELECT 1");
    reads("select id, title from boards where id = ?");
    reads("  \n\tSELECT * FROM t ORDER BY a DESC LIMIT 20 OFFSET ?2");
    reads("SELECT count(*) AS n FROM el;");
    reads("SELECT * FROM t;  \n ");
    reads("SeLeCt x'00ff', 1.5e-3, 0x1F, .5 FROM t");
    reads("SELECT value AS id FROM json_each(?) WHERE value NOT IN (SELECT id FROM boards)");
    reads("SELECT a FROM t UNION ALL SELECT b FROM u EXCEPT SELECT c FROM v");
    reads("SELECT * FROM pragma_table_info('boards')");
}

#[test]
fn every_other_statement_is_a_write() {
    for sql in [
        "INSERT INTO t VALUES (1)",
        "insert or replace into boards (id, title, t) values (?, ?, ?)",
        "UPDATE t SET a = 1",
        "DELETE FROM t",
        "REPLACE INTO t VALUES (1)",
        "CREATE TABLE IF NOT EXISTS t (id TEXT PRIMARY KEY)",
        "CREATE INDEX i ON t (a)",
        "DROP TABLE t",
        "ALTER TABLE t ADD COLUMN b",
        "VACUUM",
        "REINDEX",
        "ANALYZE",
        "BEGIN",
        "BEGIN IMMEDIATE",
        "COMMIT",
        "ROLLBACK",
        "SAVEPOINT s",
        "RELEASE s",
        "ATTACH DATABASE 'x' AS y",
        "DETACH y",
        "VALUES (1), (2)",
        "INSERT INTO t SELECT * FROM u",
        "INSERT INTO t VALUES (1) RETURNING id",
    ] {
        writes(sql);
    }
}

#[test]
fn nothing_and_nonsense_are_not_reads() {
    writes("");
    writes("   ");
    writes(";");
    writes("-- only a comment");
    writes("/* only a comment */");
    writes("SELEC 1");
    writes("selectx 1");
    writes("(SELECT 1)");
    writes("42");
}

#[test]
fn a_second_statement_makes_the_text_a_write() {
    writes("SELECT 1; DELETE FROM t");
    writes("SELECT 1; SELECT 2");
    writes("SELECT 1;;");
    writes("; SELECT 1");
    writes("SELECT 1; -- done\n DROP TABLE t");
    writes("SELECT 1 /* ; */ ; INSERT INTO t VALUES (1)");
    // A trailing comment after the one statement changes nothing.
    reads("SELECT 1; -- done");
    reads("SELECT 1; /* done */");
    reads("SELECT 1 -- done");
}

#[test]
fn keywords_inside_strings_names_and_comments_do_not_count() {
    reads("SELECT * FROM t WHERE action = 'delete'");
    reads("SELECT 'INSERT INTO t VALUES (1); DROP TABLE t' AS sql");
    reads("SELECT 'it''s; DELETE FROM t' FROM t");
    reads("SELECT \"update\", `delete`, [insert] FROM \"drop\"");
    reads("SELECT \"a\"\"; DELETE FROM t\" FROM t");
    reads("SELECT 1 -- DELETE FROM t");
    reads("SELECT /* INSERT INTO t; */ 1");
    reads("-- DELETE FROM t\nSELECT 1");
    reads("/* DROP TABLE t; */ SELECT 1");
    reads("SELECT * FROM t WHERE a = :delete AND b = @update AND c = $insert AND d = ?1");
}

#[test]
fn a_comment_or_string_must_not_hide_a_write() {
    // The comment ends, and the write behind it is real.
    writes("/* SELECT 1 */ DELETE FROM t");
    writes("-- SELECT 1\nDELETE FROM t");
    writes("SELECT 1 /* a */; /* b */ DELETE FROM t");
    // A doubled quote does not end the string, so this is one string and
    // then a real statement.
    writes("SELECT 'a'''; DELETE FROM t");
    writes("SELECT 'a'; DELETE FROM t --'");
    // `--` inside a string is not a comment: the semicolon and the write
    // after the string are real.
    writes("SELECT '--'; DELETE FROM t");
    writes("SELECT '/*'; DELETE FROM t; SELECT '*/'");
    // A block comment does not nest.
    writes("/* /* */ DELETE FROM t /* */");
}

#[test]
fn text_that_ends_inside_a_literal_is_not_a_read() {
    writes("SELECT 'unterminated");
    writes("SELECT \"unterminated");
    writes("SELECT `unterminated");
    writes("SELECT [unterminated");
    writes("SELECT 1 /* unterminated");
    writes("SELECT 'a''");
}

#[test]
fn a_with_clause_is_a_read_only_in_front_of_a_select() {
    reads("WITH x AS (SELECT 1) SELECT * FROM x");
    reads("with recursive c(n) as (select 1 union all select n + 1 from c where n < 5) select n from c");
    reads("WITH a AS (SELECT 1), b(x, y) AS NOT MATERIALIZED (SELECT 2, 3), \"c\" AS MATERIALIZED (SELECT 4) SELECT * FROM a, b, \"c\"");
    reads("WITH x AS (SELECT 'insert; delete' AS word) SELECT word FROM x;");
    reads("WITH x AS (SELECT replace(a, 'b', 'c') AS d FROM t) SELECT replace(d, 'x', 'y') FROM x");

    writes("WITH x AS (SELECT 1) DELETE FROM t WHERE id IN (SELECT * FROM x)");
    writes("WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x");
    writes("WITH x AS (SELECT 1) UPDATE t SET a = (SELECT * FROM x)");
    writes("WITH x AS (SELECT 1) REPLACE INTO t SELECT * FROM x");
    writes("with recursive c(n) as (select 1) insert into t select n from c");
    writes("WITH x AS (SELECT 1) SELECT * FROM x; DELETE FROM t");
    // A clause this classifier cannot follow is a doubt.
    writes("WITH x AS SELECT 1 SELECT * FROM x");
    writes("WITH x AS (SELECT 1");
    writes("WITH x AS (SELECT 1) VALUES (1)");
    writes("WITH");
    writes("WITH x");
    writes("WITH x AS (SELECT 1),");
}

#[test]
fn the_replace_function_is_a_read_and_the_replace_statement_is_not() {
    reads("SELECT replace(title, 'a', 'b') FROM boards");
    reads("SELECT REPLACE (title, 'a', 'b') FROM boards");
    writes("REPLACE INTO boards VALUES (1)");
    // A bare `replace` that is no call is a doubt.
    writes("SELECT replace FROM t");
}

#[test]
fn a_changing_keyword_as_a_bare_word_in_a_select_is_a_doubt() {
    // No valid SELECT has these, so nothing is lost by refusing them.
    writes("SELECT delete FROM t");
    writes("SELECT * FROM t WHERE x IN (DELETE FROM u RETURNING id)");
    writes("SELECT 1 UNION INSERT INTO t VALUES (1)");
    writes("SELECT 1 PRAGMA user_version = 2");
    // A longer word is a different word.
    reads("SELECT created, updated_at, deleted, dropped, inserted FROM t");
    reads("SELECT update_count, begin_at, commit_id FROM t");
}

#[test]
fn explain_runs_nothing() {
    reads("EXPLAIN SELECT 1");
    reads("EXPLAIN QUERY PLAN SELECT * FROM t WHERE a = ?");
    reads("explain delete from t");
    writes("EXPLAIN");
    writes("EXPLAIN SELECT 1; DELETE FROM t");
}

#[test]
fn a_pragma_is_a_read_only_when_it_is_listed_and_sets_nothing() {
    for sql in [
        "PRAGMA table_info(boards)",
        // Without its argument the pragma reports nothing and changes nothing.
        "PRAGMA table_info",
        "PRAGMA table_info('boards')",
        "PRAGMA table_info(\"boards\");",
        "pragma table_xinfo(t)",
        "PRAGMA table_list",
        "PRAGMA table_list(boards)",
        "PRAGMA index_list(t)",
        "PRAGMA index_info(i)",
        "PRAGMA index_xinfo(i)",
        "PRAGMA foreign_key_list(t)",
        "PRAGMA foreign_key_check",
        "PRAGMA foreign_key_check(t)",
        "PRAGMA integrity_check",
        "PRAGMA quick_check(10)",
        "PRAGMA database_list",
        "PRAGMA collation_list",
        "PRAGMA function_list",
        "PRAGMA module_list",
        "PRAGMA pragma_list",
        "PRAGMA compile_options",
        "PRAGMA page_count",
        "PRAGMA page_size",
        "PRAGMA freelist_count",
        "PRAGMA schema_version",
        "PRAGMA user_version",
        "PRAGMA application_id",
        "PRAGMA encoding",
        "PRAGMA data_version",
        "PRAGMA main.table_info(t)",
        "PRAGMA \"main\".user_version",
    ] {
        reads(sql);
    }
    for sql in [
        "PRAGMA user_version = 5",
        "PRAGMA user_version=5",
        "PRAGMA user_version(5)",
        "PRAGMA main.user_version = 5",
        "PRAGMA page_size(4096)",
        "PRAGMA page_size = 4096",
        "PRAGMA application_id(1)",
        "PRAGMA encoding = 'UTF-16'",
        "PRAGMA schema_version = 3",
        "PRAGMA foreign_keys = ON",
        "PRAGMA foreign_keys",
        "PRAGMA journal_mode",
        "PRAGMA journal_mode = WAL",
        "PRAGMA journal_mode(wal)",
        "PRAGMA synchronous = OFF",
        "PRAGMA cache_size(100)",
        "PRAGMA optimize",
        "PRAGMA wal_checkpoint",
        "PRAGMA wal_checkpoint(TRUNCATE)",
        "PRAGMA incremental_vacuum",
        "PRAGMA incremental_vacuum(10)",
        "PRAGMA shrink_memory",
        "PRAGMA writable_schema = 1",
        "PRAGMA defer_foreign_keys = on",
        "PRAGMA unknown_pragma",
        "PRAGMA",
        "PRAGMA table_info(a, b)",
        "PRAGMA table_info(t) = 1",
        "PRAGMA table_info(t); DELETE FROM t",
        "PRAGMA main.",
        "PRAGMA .table_info(t)",
    ] {
        writes(sql);
    }
}

#[test]
fn non_ascii_text_is_read_by_characters() {
    reads("SELECT 'ünïcödé; DELETE' FROM t");
    reads("SELECT naïve FROM tablé");
    reads("SELECT '🫶🏼'");
    writes("SELECT '🫶🏼'; DELETE FROM t");
    // A no-break space is not SQL whitespace: the first word is not SELECT.
    writes("\u{a0}SELECT 1");
}

#[test]
fn a_batch_is_a_read_when_every_statement_is() {
    assert!(all_read_only(["SELECT 1", "PRAGMA table_info(t)"]));
    assert!(!all_read_only(["SELECT 1", "DELETE FROM t"]));
    assert!(!all_read_only(["INSERT INTO t VALUES (1)"]));
    assert!(!all_read_only(Vec::<&str>::new()));
}
