//! Migrations only expand the schema, so a release's instances keep working while the next
//! release's migrations are applied and both run side by side during a rolling upgrade
//! (COMPATIBILITY.md). A step that removes or narrows something an older release uses (a table or
//! column it reads, a type it writes, a NOT NULL it does not fill) waits for a later release, once
//! nothing running uses it, and is marked on the line before it:
//!   -- contract: <what no longer uses it, and since which release>

use std::path::Path;

/// Statements that remove or narrow something, in lower case.
const NARROWING: &[&str] = &[
    "drop table",
    "drop column",
    "rename column",
    "rename to",
    "set not null",
    "drop type",
    "drop function",
    "drop view",
];

/// Narrowing statements released before this check, each judged safe: (file, statement).
const ALLOWED: &[(&str, &str)] = &[
    // Old usage partitions removed by the retention function, which no release reads.
    ("0008_usage.sql", "drop table"),
];

/// Whether `line` changes a column's type (`ALTER COLUMN … TYPE …`), which old instances may not
/// write.
fn changes_a_type(line: &str) -> bool {
    line.contains("alter column") && line.contains(" type ")
}

#[test]
fn migrations_only_expand_unless_marked() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    assert!(files.len() >= 29, "found {} migrations", files.len());
    let mut problems = Vec::new();
    for path in &files {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let text = std::fs::read_to_string(path).unwrap();
        let mut previous = String::new();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.trim().to_ascii_lowercase();
            if line.starts_with("--") {
                previous = line;
                continue;
            }
            let found =
                NARROWING.iter().find(|s| line.contains(*s)).copied().or(changes_a_type(&line).then_some("type"));
            if let Some(statement) = found {
                let marked = previous.starts_with("-- contract:") && previous.len() > "-- contract:".len() + 3;
                let allowed = ALLOWED.contains(&(name.as_str(), statement));
                if !marked && !allowed {
                    problems.push(format!("{name}:{}: `{}` narrows the schema", n + 1, raw.trim()));
                }
            }
            if !line.is_empty() {
                previous = line;
            }
        }
    }
    assert!(
        problems.is_empty(),
        "narrowing steps must wait a release and be marked `-- contract: <why>`:\n{}",
        problems.join("\n")
    );
}

#[test]
fn migration_names_are_numbered_in_order_without_gaps() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut numbers: Vec<u32> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| {
            let name = e.unwrap().file_name().to_string_lossy().to_string();
            assert!(name.ends_with(".sql"), "{name} is not a migration");
            name.split('_').next().and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("{name} has no number"))
        })
        .collect();
    numbers.sort();
    let expected: Vec<u32> = (1..=numbers.len() as u32).collect();
    assert_eq!(numbers, expected, "migrations are numbered 0001 onwards, one each");
}
