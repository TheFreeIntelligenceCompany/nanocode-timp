use std::path::Path;

use crate::tidy::rust_sources;

const ROOT: &str = "crates";
const SKIPPED: &[&str] = &["crates/patches"];
const SKIPPED_DIRS: &[&str] = &["target", "output", "node_modules"];
const SUBQUERY: &str = "(SELECT ";
const LOGS: &[&str] = &["FROM nanocode_log ", "FROM nanocode_plog "];
const BOUNDS: &[&str] = &["seq > ", "seq >= "];
const CEILINGS: &[&str] = &["seq < ", "seq <= "];

fn subquery(rest: &str) -> &str {
    let mut depth = 1_usize;
    for (at, character) in rest.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return &rest[..at];
                }
            }
            _ => {}
        }
    }
    rest
}

fn bounded(line: &str) -> bool {
    line.match_indices(SUBQUERY).any(|(at, _)| {
        let probe = subquery(&line[at + SUBQUERY.len()..]);
        LOGS.iter().any(|log| probe.contains(log))
            && BOUNDS.iter().any(|bound| probe.contains(bound))
            && !CEILINGS.iter().any(|ceiling| probe.contains(ceiling))
    })
}

pub fn check(root: &Path) -> std::io::Result<Vec<String>> {
    let mut found = Vec::new();
    rust_sources(root, &root.join(ROOT), SKIPPED, SKIPPED_DIRS, &mut found)?;
    let mut problems = Vec::new();
    for (path, text) in found {
        for (number, line) in text.lines().enumerate() {
            if bounded(line) {
                problems.push(format!(
                    "{path}:{}: a subquery bounds a turn log's seq from below only; Postgres's generic plan for it scans the whole table when the table holds few scopes, so compare against the scope's max(seq), which it reads backward on the (scope, seq) key",
                    number + 1
                ));
            }
        }
    }
    Ok(problems)
}
