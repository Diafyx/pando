//! A subset of SQLite's sqllogictest suite, run through the branch VFS under
//! both commit methods.
//!
//! The scripts in `tests/slt` are copied unchanged from sqllogictest
//! (<https://www.sqlite.org/sqllogictest>, through the git mirror
//! <https://github.com/gregrahn/sqllogictest>): `test/select1.test`,
//! `test/select2.test` and every file in `test/evidence` (saved here as
//! `evidence_<name>.test`). sqllogictest is by D. Richard Hipp, who lets
//! anyone use it under the GPL, BSD, MIT or CC0 terms, with no attribution
//! required; pando takes the MIT terms. `tests/slt/README.md` has the
//! license text.
//!
//! The runner follows the validation mode of the C program
//! (`src/sqllogictest.c` and `src/slt_sqlite.c` in that repository), with
//! the engine name `sqlite`.

mod common;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use md5::{Digest, Md5};
use pando::vfs::CommitMethod;
use rusqlite::Connection;
use rusqlite::types::ValueRef;

/// What one script run did.
#[derive(Debug, Default, PartialEq, Eq)]
struct Counts {
    statements: usize,
    queries: usize,
    skipped: usize,
}

#[test]
fn sqllogictest_subset_at_unlock() {
    run_all(CommitMethod::AtUnlock);
}

#[test]
fn sqllogictest_subset_batch_atomic() {
    run_all(CommitMethod::BatchAtomic);
}

fn run_all(method: CommitMethod) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/slt");
    let mut names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "test"))
        .collect();
    names.sort();
    assert_eq!(names.len(), 14, "the scripts in {}", dir.display());
    let mut total = Counts::default();
    for path in &names {
        let vfs = common::vfs(method);
        let conn = vfs.open("main").unwrap();
        let script = fs::read_to_string(path).unwrap();
        let file = path.file_name().unwrap().to_string_lossy();
        let counts = run_script(&conn, &script)
            .unwrap_or_else(|errors| panic!("{file} ({method:?}):\n{}", errors.join("\n")));
        // The result is a sound database, also through a new connection and
        // in a fork.
        vfs.fork("main", "copy").unwrap();
        for conn in [conn, vfs.open("main").unwrap(), vfs.open("copy").unwrap()] {
            let check: String = conn
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(check, "ok", "{file}");
        }
        total.statements += counts.statements;
        total.queries += counts.queries;
        total.skipped += counts.skipped;
    }
    println!("{method:?}: {total:?}");
    // The numbers for the vendored scripts. A change means a script changed
    // or the runner reads it differently.
    assert_eq!(
        total,
        Counts {
            statements: STATEMENTS,
            queries: QUERIES,
            skipped: SKIPPED,
        }
    );
}

const STATEMENTS: usize = 233;
const QUERIES: usize = 2318;
const SKIPPED: usize = 15;

/// Runs one script. Returns the error messages if anything did not match.
fn run_script(conn: &Connection, script: &str) -> Result<Counts, Vec<String>> {
    let lines: Vec<&str> = script.lines().collect();
    let mut counts = Counts::default();
    let mut errors = Vec::new();
    // DEFAULT_HASH_THRESHOLD in sqllogictest.c.
    let mut threshold = 8;
    let mut labels: HashMap<String, String> = HashMap::new();
    let mut i = 0;
    loop {
        while i < lines.len() && is_blank_or_comment(lines[i]) {
            i += 1;
        }
        if i >= lines.len() {
            break;
        }
        let start = i + 1;
        let mut skip = false;
        let mut header: Vec<&str> = lines[i].split_whitespace().collect();
        while matches!(header[0], "skipif" | "onlyif") {
            let engine_is_sqlite = header
                .get(1)
                .is_some_and(|e| e.eq_ignore_ascii_case("sqlite"));
            if (header[0] == "skipif") == engine_is_sqlite {
                skip = true;
            }
            i += 1;
            header = lines[i].split_whitespace().collect();
        }
        i += 1;
        let mut body = Vec::new();
        while i < lines.len() && !lines[i].trim().is_empty() {
            if !lines[i].starts_with('#') {
                body.push(lines[i]);
            }
            i += 1;
        }
        if skip {
            counts.skipped += 1;
            continue;
        }
        let at = format!("line {start}");
        match header[0] {
            "statement" => {
                counts.statements += 1;
                let ok = conn.execute_batch(&body.join("\n")).is_ok();
                // As the C runner's --integrity-check option: the database
                // stays sound after every statement.
                if ok {
                    let check: String = conn
                        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                        .unwrap();
                    if check != "ok" {
                        errors.push(format!("{at}: integrity_check: {check}"));
                    }
                }
                let expect_ok = header.get(1) == Some(&"ok");
                if ok != expect_ok {
                    errors.push(format!("{at}: statement {} expected", header[1]));
                }
            }
            "query" => {
                counts.queries += 1;
                if let Err(e) = check_query(conn, &header, &body, threshold, &mut labels) {
                    errors.push(format!("{at}: {e}"));
                }
            }
            "hash-threshold" => threshold = header[1].parse().unwrap(),
            "halt" => break,
            other => errors.push(format!("{at}: unknown record {other:?}")),
        }
    }
    if errors.is_empty() {
        Ok(counts)
    } else {
        Err(errors)
    }
}

fn is_blank_or_comment(line: &str) -> bool {
    line.trim().is_empty() || line.starts_with('#')
}

fn check_query(
    conn: &Connection,
    header: &[&str],
    body: &[&str],
    threshold: usize,
    labels: &mut HashMap<String, String>,
) -> Result<(), String> {
    let types = header.get(1).copied().unwrap_or_default();
    let sort = header.get(2).copied().unwrap_or("nosort");
    let label = header.get(3).copied();
    let split = body.iter().position(|l| *l == "----").unwrap_or(body.len());
    let sql = body[..split].join("\n");
    let expected = body.get(split + 1..).unwrap_or_default();

    let mut values = run_query(conn, &sql, types)?;
    let columns = types.len();
    match sort {
        "nosort" => {}
        "rowsort" => {
            let mut rows: Vec<Vec<String>> =
                values.chunks(columns).map(<[String]>::to_vec).collect();
            rows.sort();
            values = rows.concat();
        }
        "valuesort" => values.sort(),
        other => return Err(format!("unknown sort mode {other:?}")),
    }

    let hashed = threshold > 0 && values.len() > threshold;
    let digest = if label.is_some() || hashed {
        let mut md5 = Md5::new();
        for v in &values {
            md5.update(v.as_bytes());
            md5.update(b"\n");
        }
        md5.finalize().iter().fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
    } else {
        String::new()
    };
    if let Some(label) = label {
        let first = labels
            .entry(label.to_owned())
            .or_insert_with(|| digest.clone());
        if *first != digest {
            return Err(format!("label {label} differs from its first result"));
        }
    }
    if hashed {
        let line = format!("{} values hashing to {digest}", values.len());
        if expected.first() != Some(&line.as_str()) {
            return Err(format!("expected {:?}, got {line:?}", expected.first()));
        }
    } else if expected != values {
        return Err(format!("expected {expected:?}, got {values:?}"));
    }
    Ok(())
}

/// Runs the query and renders every value as the C runner does.
fn run_query(conn: &Connection, sql: &str, types: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("query failed: {e}"))?;
    if stmt.column_count() != types.len() {
        return Err(format!(
            "wrong number of columns: expected {}, got {}",
            types.len(),
            stmt.column_count()
        ));
    }
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let mut values = Vec::new();
    // Like the C runner, an error while stepping ends the result quietly:
    // a script expects no rows from a query that fails at run time.
    while let Ok(Some(row)) = rows.next() {
        for (i, kind) in types.chars().enumerate() {
            let value = row.get_ref(i).map_err(|e| e.to_string())?;
            values.push(render(value, kind));
        }
    }
    Ok(values)
}

/// As `slt_sqlite.c`: NULL as `NULL`, `T` as text with `(empty)` for an
/// empty string and `@` for unprintable bytes, `I` as `sqlite3_column_int`
/// with `%d`, `R` as `sqlite3_column_double` with `%.3f`.
fn render(value: ValueRef<'_>, kind: char) -> String {
    if value == ValueRef::Null {
        return "NULL".to_owned();
    }
    match kind {
        'T' => {
            let text = match value {
                ValueRef::Text(t) | ValueRef::Blob(t) => t
                    .iter()
                    .map(|&b| {
                        if (b' '..=b'~').contains(&b) {
                            char::from(b)
                        } else {
                            '@'
                        }
                    })
                    .collect(),
                ValueRef::Integer(i) => i.to_string(),
                ValueRef::Real(r) => real_text(r),
                ValueRef::Null => unreachable!(),
            };
            if text.is_empty() {
                "(empty)".to_owned()
            } else {
                text
            }
        }
        'I' => column_int(value).to_string(),
        'R' => {
            let r = column_double(value);
            // SQLite's printf writes no sign for negative zero.
            let r = if r == 0.0 { 0.0 } else { r };
            fixed3(r)
        }
        other => panic!("unknown type character {other:?}"),
    }
}

/// `sqlite3_column_int`: the 64-bit value, cut to its low 32 bits.
#[expect(
    clippy::cast_possible_truncation,
    reason = "sqlite3_column_int keeps the low 32 bits, as this cast does"
)]
fn column_int(value: ValueRef<'_>) -> i32 {
    let wide = match value {
        ValueRef::Integer(i) => i,
        // Saturates like SQLite's double to integer conversion.
        ValueRef::Real(r) => r as i64,
        ValueRef::Text(t) | ValueRef::Blob(t) => int_prefix(t),
        ValueRef::Null => 0,
    };
    wide as i32
}

/// `sqlite3_column_double`.
#[expect(
    clippy::cast_precision_loss,
    reason = "SQLite converts integers to doubles the same way"
)]
fn column_double(value: ValueRef<'_>) -> f64 {
    match value {
        ValueRef::Integer(i) => i as f64,
        ValueRef::Real(r) => r,
        ValueRef::Text(t) | ValueRef::Blob(t) => float_prefix(t),
        ValueRef::Null => 0.0,
    }
}

/// The integer at the start of `text`, after spaces, as SQLite reads it.
fn int_prefix(text: &[u8]) -> i64 {
    let s = String::from_utf8_lossy(text);
    let s = s.trim_start();
    let end = s
        .char_indices()
        .take_while(|&(i, c)| c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+')))
        .count();
    s[..end].parse().unwrap_or(0)
}

/// The number at the start of `text`, as SQLite reads it.
fn float_prefix(text: &[u8]) -> f64 {
    let s = String::from_utf8_lossy(text);
    let s = s.trim();
    (1..=s.len())
        .rev()
        .find_map(|n| s.get(..n).and_then(|p| p.parse().ok()))
        .unwrap_or(0.0)
}

/// `%.3f` as SQLite's printf writes it: at most 16 significant digits, then
/// zeros.
fn fixed3(r: f64) -> String {
    let sci = format!("{r:.15e}");
    let (mantissa, exp) = sci.split_once('e').unwrap();
    let exp: usize = match exp.parse::<i32>() {
        Ok(e) if e >= 13 => usize::try_from(e).unwrap(),
        // Fewer than 17 digits up to the third decimal: the usual rounding.
        _ => return format!("{r:.3}"),
    };
    let (sign, mantissa) = mantissa
        .strip_prefix('-')
        .map_or(("", mantissa), |m| ("-", m));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let mut all = digits;
    // Integer digits, then three decimals, padded with zeros.
    let wanted = exp + 1 + 3;
    while all.len() < wanted {
        all.push('0');
    }
    let (int, frac) = all.split_at(exp + 1);
    format!("{sign}{int}.{}", &frac[..3])
}

/// A real as SQLite's text conversion writes it (`%!.15g`).
fn real_text(r: f64) -> String {
    let sci = format!("{r:.14e}");
    let (mantissa, exp) = sci.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    if !(-4..15).contains(&exp) {
        let mantissa = trim_zeros(mantissa);
        let sign = if exp < 0 { '-' } else { '+' };
        return format!("{mantissa}e{sign}{:02}", exp.abs());
    }
    let decimals = usize::try_from(14 - exp).unwrap_or(0);
    trim_zeros(&format!("{r:.decimals$}"))
}

/// Drops trailing zeros after the point, keeping at least one digit there.
fn trim_zeros(s: &str) -> String {
    if !s.contains('.') {
        return format!("{s}.0");
    }
    let t = s.trim_end_matches('0');
    if t.ends_with('.') {
        format!("{t}0")
    } else {
        t.to_owned()
    }
}

#[test]
fn renders_like_the_c_runner() {
    assert_eq!(render(ValueRef::Text(b""), 'T'), "(empty)");
    assert_eq!(render(ValueRef::Text(b"a\tb"), 'T'), "a@b");
    assert_eq!(render(ValueRef::Real(1.5), 'T'), "1.5");
    assert_eq!(render(ValueRef::Real(2.0), 'T'), "2.0");
    assert_eq!(render(ValueRef::Real(1e20), 'T'), "1.0e+20");
    assert_eq!(render(ValueRef::Integer(1 << 32 | 7), 'I'), "7");
    assert_eq!(render(ValueRef::Real(-2.9), 'I'), "-2");
    assert_eq!(render(ValueRef::Text(b" 12abc"), 'I'), "12");
    assert_eq!(render(ValueRef::Text(b"1.5x"), 'R'), "1.500");
    assert_eq!(render(ValueRef::Real(-0.0), 'R'), "0.000");
    assert_eq!(render(ValueRef::Null, 'R'), "NULL");
    assert_eq!(
        render(ValueRef::Real(-9.223_372_036_854_776e18), 'R'),
        "-9223372036854776000.000"
    );
    assert_eq!(
        render(ValueRef::Real(12_345_678_901_234.5), 'R'),
        "12345678901234.500"
    );
}

#[test]
fn the_runner_catches_wrong_results() {
    let vfs = common::vfs(CommitMethod::AtUnlock);
    let conn = vfs.open("main").unwrap();
    let good = "statement ok\nCREATE TABLE t(x)\n\nstatement ok\nINSERT INTO t VALUES (1), (2)\n\n\
                query I rowsort\nSELECT x FROM t\n----\n1\n2\n\nstatement error\nSELECT nope\n";
    assert_eq!(
        run_script(&conn, good),
        Ok(Counts {
            statements: 3,
            queries: 1,
            skipped: 0
        })
    );
    let bad = "query I nosort\nSELECT 3\n----\n4\n\nstatement ok\nSELECT nope\n\n\
               skipif sqlite\nquery I nosort\nSELECT 5\n----\n6\n";
    let errors = run_script(&conn, bad).unwrap_err();
    assert_eq!(errors.len(), 2, "{errors:?}");
}
