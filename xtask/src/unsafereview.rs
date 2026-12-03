// SPDX-License-Identifier: BSD-2-Clause
//! `cargo xtask unsafe-review`: which modules' `unsafe` code changed since
//! it was reviewed (docs/UNSAFE-REVIEW.md).
//!
//! The record, `docs/unsafe-review.tsv`, has one line per source file with
//! `unsafe` code under the directories the kernel and the loader are built
//! from: its path, a digest of its unsafe code, the number of sites, the
//! commit it was reviewed at, and who or what reviewed it. The digest
//! covers every `unsafe` block, function, implementation, and `extern`
//! block (from the keyword to the end of its body) and every
//! `global_asm!`, without comments and with white space folded: a change
//! to any of them makes the file's line stale, and so does a file with
//! unsafe code and no line. `cargo xtask check` fails on either, and on a
//! file with no section in docs/UNSAFE-REVIEW.md.
//!
//! ```text
//! cargo xtask unsafe-review                      # what is stale or missing
//! cargo xtask unsafe-review --record PATH[,PATH] --commit C --by WHO
//! cargo xtask unsafe-review --record all --commit C --by WHO
//! ```
//!
//! `--record` is for after the review: it writes the lines of the files
//! named (and drops the lines of files that have no unsafe code left).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::cli::Args;
use crate::util::{self, Result};

/// The directories whose code runs on the machine.
const ROOTS: &[&str] = &[
    "arch", "boot", "drivers", "kernel", "lib", "platform", "sys",
];
const RECORD: &str = "docs/unsafe-review.tsv";
const NOTES: &str = "docs/UNSAFE-REVIEW.md";
const SKIP_DIRS: &[&str] = &["target", "build", ".git", ".cargo"];

/// One file's line in the record.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Line {
    digest: u64,
    sites: usize,
    commit: String,
    by: String,
}

pub(crate) fn cmd(mut args: Args) -> Result<()> {
    let record = args.take_value("--record")?;
    let commit = args.take_value("--commit")?;
    let by = args.take_value("--by")?;
    args.finish()?;
    let Some(which) = record else {
        let stale = check()?;
        if stale.is_empty() {
            println!("unsafe-review: every module with unsafe code is as it was reviewed");
            return Ok(());
        }
        for s in &stale {
            eprintln!("unsafe-review: {s}");
        }
        return Err(format!("{} module(s) to review", stale.len()).into());
    };
    let (Some(commit), Some(by)) = (commit, by) else {
        return Err("unsafe-review: --record needs --commit and --by".into());
    };
    let root = util::root();
    let now = scan(&root)?;
    let mut lines = read_record(&root)?;
    let named: Vec<&str> = which.split(',').collect();
    for path in &named {
        if *path != "all" && !now.contains_key(*path) {
            return Err(
                format!("unsafe-review: {path} has no unsafe code (or is not a file)").into(),
            );
        }
    }
    for (path, (digest, sites)) in &now {
        if named.contains(&"all") || named.contains(&path.as_str()) {
            lines.insert(
                path.clone(),
                Line {
                    digest: *digest,
                    sites: *sites,
                    commit: commit.clone(),
                    by: by.clone(),
                },
            );
        }
    }
    lines.retain(|path, _| now.contains_key(path));
    let mut out = String::from("# path\tdigest\tsites\treviewed at\treviewed by\n");
    for (path, l) in &lines {
        out.push_str(&format!(
            "{path}\t{:016x}\t{}\t{}\t{}\n",
            l.digest, l.sites, l.commit, l.by
        ));
    }
    fs::write(root.join(RECORD), out)?;
    println!("unsafe-review: {} lines in {RECORD}", lines.len());
    Ok(())
}

/// What is to review: files whose unsafe code is not what the record has,
/// files with none recorded, lines for files without any, and files with
/// no section in the notes.
pub(crate) fn check() -> Result<Vec<String>> {
    let root = util::root();
    let now = scan(&root)?;
    let lines = read_record(&root)?;
    let notes = fs::read_to_string(root.join(NOTES)).unwrap_or_default();
    let mut out = Vec::new();
    for (path, (digest, _)) in &now {
        match lines.get(path) {
            None => out.push(format!("{path}: unsafe code never reviewed")),
            Some(l) if l.digest != *digest => out.push(format!(
                "{path}: unsafe code changed since its review at {} ({})",
                l.commit, l.by
            )),
            Some(_) => {}
        }
        if !notes.lines().any(|l| l.strip_prefix("### ") == Some(path)) {
            out.push(format!("{path}: no section in {NOTES}"));
        }
    }
    for path in lines.keys() {
        if !now.contains_key(path) {
            out.push(format!("{path}: in {RECORD}, but has no unsafe code"));
        }
    }
    Ok(out)
}

fn read_record(root: &Path) -> Result<BTreeMap<String, Line>> {
    let text = fs::read_to_string(root.join(RECORD)).unwrap_or_default();
    let mut lines = BTreeMap::new();
    for l in text
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
    {
        let f: Vec<&str> = l.split('\t').collect();
        let parsed = (f.len() == 5)
            .then(|| Some((u64::from_str_radix(f[1], 16).ok()?, f[2].parse().ok()?)))
            .flatten();
        let Some((digest, sites)) = parsed else {
            return Err(format!("{RECORD}: bad line {l:?}").into());
        };
        lines.insert(
            f[0].to_string(),
            Line {
                digest,
                sites,
                commit: f[3].to_string(),
                by: f[4].to_string(),
            },
        );
    }
    Ok(lines)
}

/// Every file with unsafe code under [`ROOTS`]: its digest and its number
/// of sites.
fn scan(root: &Path) -> Result<BTreeMap<String, (u64, usize)>> {
    let mut out = BTreeMap::new();
    let mut stack: Vec<_> = ROOTS.iter().map(|r| root.join(r)).collect();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            let name = e.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() {
                if !SKIP_DIRS.contains(&name.as_ref()) {
                    stack.push(path);
                }
            } else if name.ends_with(".rs") {
                let (digest, sites) = digest(&fs::read_to_string(&path)?);
                if sites != 0 {
                    let rel = path.strip_prefix(root).unwrap_or(&path);
                    out.insert(rel.display().to_string(), (digest, sites));
                }
            }
        }
    }
    Ok(out)
}

/// A character of source with comments gone: whether it is inside a
/// string or character literal (where braces and keywords do not count).
type Clean = Vec<(char, bool)>;

/// `text` without comments (each becomes a space).
fn clean(text: &str) -> Clean {
    let c: Vec<char> = text.chars().collect();
    let mut out = Vec::with_capacity(c.len());
    let mut i = 0;
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    while i < c.len() {
        match c[i] {
            '/' if at(i + 1) == '/' => {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
                out.push((' ', false));
            }
            '/' if at(i + 1) == '*' => {
                let mut depth = 1;
                i += 2;
                while i < c.len() && depth > 0 {
                    if c[i] == '/' && at(i + 1) == '*' {
                        depth += 1;
                        i += 2;
                    } else if c[i] == '*' && at(i + 1) == '/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                out.push((' ', false));
            }
            '"' => {
                out.push(('"', true));
                i += 1;
                while i < c.len() && c[i] != '"' {
                    if c[i] == '\\' && i + 1 < c.len() {
                        out.push((c[i], true));
                        i += 1;
                    }
                    out.push((c[i], true));
                    i += 1;
                }
                out.push(('"', true));
                i += 1;
            }
            // A raw string: r"..." or r#"..."#, after no identifier.
            'r' if (at(i + 1) == '"' || at(i + 1) == '#')
                && !out
                    .last()
                    .is_some_and(|(p, _)| p.is_alphanumeric() || *p == '_') =>
            {
                let mut hashes = 0;
                let mut j = i + 1;
                while at(j) == '#' {
                    hashes += 1;
                    j += 1;
                }
                if at(j) != '"' {
                    out.push((c[i], false));
                    i += 1;
                    continue;
                }
                j += 1;
                let closes = |k: usize| at(k) == '"' && (1..=hashes).all(|h| at(k + h) == '#');
                while j < c.len() && !closes(j) {
                    out.push((c[j], true));
                    j += 1;
                }
                i = j + 1 + hashes;
            }
            // A character literal (not a lifetime): 'x' or '\...'.
            '\'' if at(i + 1) == '\\' || (at(i + 2) == '\'' && at(i + 1) != '\'') => {
                let mut j = i + 1;
                if at(j) == '\\' {
                    j += 2;
                }
                while j < c.len() && c[j] != '\'' {
                    j += 1;
                }
                for &ch in &c[i..=j.min(c.len() - 1)] {
                    out.push((ch, true));
                }
                i = j + 1;
            }
            ch => {
                out.push((ch, false));
                i += 1;
            }
        }
    }
    out
}

/// The digest of a file's unsafe code and the number of its sites.
fn digest(text: &str) -> (u64, usize) {
    let c = clean(text);
    let word = |i: usize, w: &str| {
        let n = w.chars().count();
        i + n <= c.len()
            && c[i..i + n].iter().map(|x| x.0).eq(w.chars())
            && c[i..i + n].iter().all(|x| !x.1)
            && !(i > 0 && (c[i - 1].0.is_alphanumeric() || c[i - 1].0 == '_'))
            && !c
                .get(i + n)
                .is_some_and(|x| x.0.is_alphanumeric() || x.0 == '_')
    };
    // FNV-1a.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |ch: char| {
        let mut buf = [0u8; 4];
        for b in ch.encode_utf8(&mut buf).bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let mut sites = 0;
    let mut i = 0;
    while i < c.len() {
        let (open, close) = if word(i, "unsafe") {
            ('{', '}')
        } else if word(i, "global_asm") {
            ('(', ')')
        } else {
            i += 1;
            continue;
        };
        // To the end of the body: the matching close of the first open,
        // or a `;` before any (a declaration).
        let mut depth = 0;
        let mut end = i;
        while end < c.len() {
            let (ch, quoted) = c[end];
            if !quoted {
                if ch == open {
                    depth += 1;
                } else if ch == close && depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                } else if ch == ';' && depth == 0 {
                    break;
                }
            }
            end += 1;
        }
        let end = end.min(c.len() - 1);
        let mut space = false;
        for &(ch, quoted) in &c[i..=end] {
            if ch.is_whitespace() && !quoted {
                space = true;
                continue;
            }
            if space {
                feed(' ');
                space = false;
            }
            feed(ch);
        }
        feed('\n');
        sites += 1;
        i = end + 1;
    }
    (hash, sites)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_and_spacing_do_not_count_but_code_does() {
        let a = "fn f(p: *const u8) -> u8 {\n    // SAFETY: valid.\n    unsafe { *p }\n}\n";
        let b = "fn f(p: *const u8) -> u8 {\n    // SAFETY: the caller's.\n    unsafe {\n        *p /* read */\n    }\n}\nfn g() {}\n";
        let c = "fn f(p: *const u8) -> u8 {\n    unsafe { *p.add(1) }\n}\n";
        assert_eq!(digest(a), digest(b));
        assert_eq!(digest(a).1, 1);
        assert_ne!(digest(a).0, digest(c).0);
    }

    #[test]
    fn sites_are_blocks_functions_impls_declarations_and_assembly() {
        let text = r##"
unsafe impl Send for X {}
unsafe extern "C" { fn f(); }
/// # Safety
pub unsafe fn g(p: *mut u8) { unsafe { *p = b'}' } }
global_asm!(r#"
    f: ret // {
"#);
const S: &str = "unsafe { not code }";
// unsafe { nor this }
fn lifetimes<'a>(x: &'a u8) -> &'a u8 { x }
"##;
        // The block inside `g` is part of `g`.
        assert_eq!(digest(text).1, 4);
        // The assembly's text counts.
        let other = text.replace("f: ret", "f: nop; ret");
        assert_ne!(digest(text).0, digest(&other).0);
        // A string that says `unsafe` does not.
        let other = text.replace("not code", "still not code");
        assert_eq!(digest(text), digest(&other));
    }

    #[test]
    fn no_unsafe_is_no_site() {
        assert_eq!(digest("#![forbid(unsafe_code)]\nfn f() {}\n").1, 0);
        assert_eq!(digest("fn f() {}\n").1, 0);
    }
}
