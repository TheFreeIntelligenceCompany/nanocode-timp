use std::{cmp::Ordering, collections::BTreeSet, io, sync::OnceLock};

use nanocode_compression::inflate::{InflateStatus, inflate_all};

use crate::{Kind, Stat};

use nanocode_python_data::{FILES, read_slice};

fn root() -> &'static [u8] {
    static ROOT: OnceLock<Vec<u8>> = OnceLock::new();
    ROOT.get_or_init(|| {
        let (major, minor) = (rustpython_vm::version::MAJOR, rustpython_vm::version::MINOR);
        format!("/usr/local/lib/python{major}.{minor}/site-packages").into_bytes()
    })
}

fn relative(path: &[u8]) -> Option<&str> {
    let root = root();
    let rest = path.strip_prefix(root)?;
    let rest = if rest.is_empty() {
        rest
    } else {
        rest.strip_prefix(b"/")?
    };
    let rest = rest.strip_suffix(b"/").unwrap_or(rest);
    std::str::from_utf8(rest).ok()
}

fn file(path: &[u8]) -> Option<&'static (&'static str, u32, u32, u32)> {
    let name = relative(path)?;
    FILES
        .binary_search_by(|entry| entry.0.cmp(name))
        .ok()
        .map(|index| &FILES[index])
}

fn prefix_start(name: &str) -> usize {
    if name.is_empty() {
        return 0;
    }
    let db = name.as_bytes();
    FILES.partition_point(|entry| {
        let eb = entry.0.as_bytes();
        let common = eb.len().min(db.len());
        match eb[..common].cmp(&db[..common]) {
            Ordering::Less => true,
            Ordering::Greater => false,
            Ordering::Equal => eb.len() <= db.len() || eb[db.len()] < b'/',
        }
    })
}

fn dir(path: &[u8]) -> bool {
    let path = path.strip_suffix(b"/").unwrap_or(path);
    if root().starts_with(path)
        && (path.is_empty() || root().len() == path.len() || root()[path.len()] == b'/')
    {
        return true;
    }
    relative(path).is_some_and(|name| {
        if name.is_empty() {
            return true;
        }
        FILES.get(prefix_start(name)).is_some_and(|entry| {
            entry.0.len() > name.len()
                && entry.0.starts_with(name)
                && entry.0.as_bytes()[name.len()] == b'/'
        })
    })
}

pub fn stat_file(path: &[u8]) -> Option<Stat> {
    file(path).map(|entry| Stat {
        kind: Kind::File,
        size: entry.1.into(),
        mode: 0o444,
        mtime_ns: 0,
    })
}

pub fn stat_dir(path: &[u8]) -> Option<Stat> {
    dir(path).then_some(Stat {
        kind: Kind::Dir,
        size: 0,
        mode: 0o555,
        mtime_ns: 0,
    })
}

pub fn stat(path: &[u8]) -> Option<Stat> {
    stat_file(path).or_else(|| stat_dir(path))
}

pub fn read(path: &[u8]) -> Option<io::Result<Vec<u8>>> {
    let entry = file(path)?;
    let corrupt = || io::Error::new(io::ErrorKind::InvalidData, "corrupt embedded site data");
    let Some(packed) = read_slice(entry.2, entry.3) else {
        return Some(Err(corrupt()));
    };
    Some(match inflate_all(-15, &packed, entry.1 as usize) {
        Ok((InflateStatus::StreamEnd, data)) if data.len() == entry.1 as usize => Ok(data),
        _ => Err(corrupt()),
    })
}

pub fn list(path: &[u8]) -> Option<BTreeSet<Vec<u8>>> {
    let path = path.strip_suffix(b"/").unwrap_or(path);
    if root().starts_with(path)
        && (path.is_empty() || root().len() == path.len() || root()[path.len()] == b'/')
        && root().len() > path.len()
    {
        let mut names = BTreeSet::new();
        let next = &root()[path.len()..];
        let next = next.strip_prefix(b"/").unwrap_or(next);
        names.insert(
            next.split(|byte| *byte == b'/')
                .next()
                .unwrap_or(next)
                .to_vec(),
        );
        return Some(names);
    }
    let name = relative(path)?;
    let start = prefix_start(name);
    let mut names = BTreeSet::new();
    let mut found = name.is_empty();
    for entry in &FILES[start..] {
        let rest = if name.is_empty() {
            entry.0
        } else {
            let Some(rest) = entry
                .0
                .strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('/'))
            else {
                break;
            };
            rest
        };
        found = true;
        let child = rest.split('/').next().unwrap_or(rest).as_bytes();
        if !names.contains(child) {
            names.insert(child.to_vec());
        }
    }
    found.then_some(names)
}
