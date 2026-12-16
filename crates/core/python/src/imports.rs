use ruff_python_ast::{Expr, Stmt, StmtExpr, StmtImportFrom};
use ruff_python_parser::parse_module;

fn may_start_with_import(source: &str) -> bool {
    let mut rest = source.strip_prefix('\u{feff}').unwrap_or(source);
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\r', '\n', '\x0c']);
        if let Some(after) = rest.strip_prefix('#') {
            match after.find('\n') {
                Some(nl) => rest = &after[nl + 1..],
                None => return false,
            }
        } else {
            break;
        }
    }
    if rest.is_empty() || !rest.contains("import") {
        return false;
    }
    if rest.starts_with("import") || rest.starts_with("from") {
        return true;
    }
    let bytes = rest.as_bytes();
    match bytes[0] {
        b'"' | b'\'' | b'(' => true,
        b'r' | b'R' | b'u' | b'U' | b'b' | b'B' | b'f' | b'F' => {
            matches!(bytes.get(1), Some(b'"' | b'\''))
                || (matches!(
                    bytes.get(1),
                    Some(b'r' | b'R' | b'u' | b'U' | b'b' | b'B' | b'f' | b'F')
                ) && matches!(bytes.get(2), Some(b'"' | b'\'')))
        }
        _ => false,
    }
}

pub fn top_level(source: &str) -> Vec<String> {
    if !may_start_with_import(source) {
        return Vec::new();
    }
    let Ok(parsed) = parse_module(source) else {
        return Vec::new();
    };
    let mut names: Vec<String> = Vec::new();
    let mut add = |name: &str| {
        if !names.iter().any(|known| known == name) {
            names.push(name.to_owned());
        }
    };
    for statement in &parsed.syntax().body {
        match statement {
            Stmt::Import(import) => {
                for alias in &import.names {
                    add(alias.name.as_str());
                }
            }
            Stmt::ImportFrom(StmtImportFrom {
                module: Some(module),
                level: 0,
                ..
            }) => add(module.as_str()),
            Stmt::Expr(StmtExpr { value, .. }) if matches!(**value, Expr::StringLiteral(_)) => {}
            _ => break,
        }
    }
    names
}
