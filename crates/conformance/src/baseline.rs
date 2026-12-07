//! Committed per-case statuses (`conformance/baselines/<mode>/`), and comparing a run with them.
//!
//! A baseline directory mirrors the case tree: the statuses of the cases in `cases/sql/json.case`
//! live in `<dir>/sql/json.jsonl`, one JSON object per line, sorted by case name:
//!
//! ```text
//! {"name":"sql/json/extract","status":"pass"}
//! {"name":"sql/json/lax","status":"fail","detail":"line 12: ..."}
//! ```
//!
//! The layout exists so that git merges baselines without conflicts: PRs that add cases in
//! different case files touch different baseline files, and nothing derived (totals, counts per
//! tag, the target address) is stored. Run-specific values (timestamps near the run, local
//! addresses) are replaced in `detail` before writing, so refreshing a baseline doesn't rewrite
//! failures that didn't change.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value as Json;

use crate::case::Corpus;

/// File extension of a baseline file.
pub const EXT: &str = "jsonl";

/// One case's status in a baseline or a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// `pass`, `fail`, `unimplemented`, `error` or `skipped`.
    pub status: String,
    pub detail: Option<String>,
}

impl Entry {
    /// The entry's line in a baseline file (without the newline).
    pub fn line(&self) -> String {
        let s = |v: &str| serde_json::to_string(v).unwrap_or_default();
        match &self.detail {
            None => format!(
                "{{\"name\":{},\"status\":{}}}",
                s(&self.name),
                s(&self.status)
            ),
            Some(d) => format!(
                "{{\"name\":{},\"status\":{},\"detail\":{}}}",
                s(&self.name),
                s(&self.status),
                s(d)
            ),
        }
    }

    fn parse(line: &str) -> Result<Self, String> {
        let v: Json = serde_json::from_str(line).map_err(|e| e.to_string())?;
        let field = |k: &str| v.get(k).and_then(Json::as_str).map(str::to_string);
        let (Some(name), Some(status)) = (field("name"), field("status")) else {
            return Err("needs string fields `name` and `status`".into());
        };
        Ok(Entry {
            name,
            status,
            detail: field("detail"),
        })
    }
}

/// A baseline directory as read from disk.
#[derive(Debug, Default)]
pub struct Baseline {
    /// Case name → entry.
    pub entries: BTreeMap<String, Entry>,
    /// Baseline files by path relative to the directory, without the extension.
    pub files: BTreeSet<String>,
    /// Lines or files that are not in the canonical form `write` produces. Hand-merged or
    /// hand-edited baselines end up here; regenerating fixes them.
    pub problems: Vec<String>,
}

/// Reads every baseline file under `dir`. A missing directory is an error.
pub fn read(dir: &Path) -> Result<Baseline, String> {
    if !dir.is_dir() {
        return Err(format!(
            "baseline directory {} does not exist",
            dir.display()
        ));
    }
    let mut paths = Vec::new();
    walk(dir, &mut paths).map_err(|e| format!("{}: {e}", dir.display()))?;
    paths.sort();
    let mut b = Baseline::default();
    for path in paths {
        let shown = path.display().to_string();
        let Some(rel) = rel_of(dir, &path) else {
            b.problems.push(format!("{shown}: not a .{EXT} file"));
            continue;
        };
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{shown}: {e}"))?;
        if !text.is_empty() && !text.ends_with('\n') {
            b.problems.push(format!("{shown}: no newline at the end"));
        }
        let prefix = format!("{rel}/");
        let mut last: Option<String> = None;
        for (i, line) in text.lines().enumerate() {
            let at = format!("{shown}:{}", i + 1);
            let e = match Entry::parse(line) {
                Ok(e) => e,
                Err(err) => {
                    b.problems.push(format!("{at}: {err}"));
                    continue;
                }
            };
            if e.line() != line {
                b.problems.push(format!("{at}: not in canonical form"));
            }
            if !e.name.starts_with(&prefix) {
                b.problems.push(format!(
                    "{at}: case {} does not belong in this file",
                    e.name
                ));
            }
            if last.as_ref().is_some_and(|l| *l >= e.name) {
                b.problems
                    .push(format!("{at}: {} is out of order or repeated", e.name));
            }
            last = Some(e.name.clone());
            if let Some(old) = b.entries.insert(e.name.clone(), e) {
                b.problems
                    .push(format!("{at}: {} is listed twice", old.name));
            }
        }
        b.files.insert(rel);
    }
    Ok(b)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            walk(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// `sql/json` for `<dir>/sql/json.jsonl`; `None` for any other file.
fn rel_of(dir: &Path, path: &Path) -> Option<String> {
    if path.extension()? != EXT {
        return None;
    }
    let rel = path.strip_prefix(dir).ok()?.with_extension("");
    Some(rel.to_string_lossy().replace('\\', "/"))
}

/// What changed between a baseline and a run.
#[derive(Debug, Default)]
pub struct Comparison {
    /// (case, baseline status, status now or `missing`): a case that passed no longer passes, or
    /// one that was UNIMPLEMENTED now fails, errors, is skipped or is gone.
    pub regressed: Vec<(String, String, String)>,
    /// Cases that pass now and had another status in the baseline.
    pub fixed: Vec<String>,
    /// Cases the baseline doesn't list.
    pub new: Vec<String>,
    pub new_pass: usize,
    pub pass: usize,
    pub total: usize,
}

impl Comparison {
    /// The summary `scripts/gate.sh` shows, then up to `limit` regressions.
    pub fn print(&self, limit: usize) {
        println!(
            "conformance: {}/{} pass; {} newly passing, {} new cases ({} pass), {} regressions",
            self.pass,
            self.total,
            self.fixed.len(),
            self.new.len(),
            self.new_pass,
            self.regressed.len()
        );
        for (name, was, now) in self.regressed.iter().take(limit) {
            println!("  REGRESSION {name}: {was} -> {now}");
        }
        if self.regressed.len() > limit {
            println!("  ... {} more regressions", self.regressed.len() - limit);
        }
    }
}

/// Compares `run` with `base`. `in_scope` says which baseline entries the run was meant to cover:
/// every one for a full run, the selected cases for a filtered one.
pub fn compare(base: &Baseline, run: &[Entry], in_scope: impl Fn(&str) -> bool) -> Comparison {
    let now: BTreeMap<&str, &str> = run
        .iter()
        .map(|e| (e.name.as_str(), e.status.as_str()))
        .collect();
    let mut c = Comparison {
        total: run.len(),
        pass: run.iter().filter(|e| e.status == "pass").count(),
        ..Default::default()
    };
    for (name, e) in &base.entries {
        let allowed: &[&str] = match e.status.as_str() {
            "pass" => &["pass"],
            "unimplemented" => &["pass", "unimplemented"],
            _ => continue,
        };
        if !in_scope(name) {
            continue;
        }
        let got = now.get(name.as_str()).copied();
        if !got.is_some_and(|s| allowed.contains(&s)) {
            c.regressed.push((
                name.clone(),
                e.status.clone(),
                got.unwrap_or("missing").to_string(),
            ));
        }
    }
    for e in run {
        match base.entries.get(&e.name) {
            None => {
                c.new.push(e.name.clone());
                if e.status == "pass" {
                    c.new_pass += 1;
                }
            }
            Some(b) if e.status == "pass" && b.status != "pass" => c.fixed.push(e.name.clone()),
            Some(_) => {}
        }
    }
    c.fixed.sort();
    c.new.sort();
    c
}

/// What `write` changed on disk.
#[derive(Debug, Default)]
pub struct Written {
    pub updated: usize,
    pub removed: usize,
}

/// Writes `run` into the baseline directory `dir`. Entries of cases the run didn't cover are kept
/// (a filtered run updates only its cases); entries of cases no longer in `corpus` are dropped, and
/// so are files of case files that no longer exist. Files are rewritten only when they change.
pub fn write(dir: &Path, corpus: &Corpus, run: &[Entry]) -> Result<Written, String> {
    let old = if dir.is_dir() {
        read(dir)?
    } else {
        Baseline::default()
    };
    let names: BTreeSet<&str> = corpus.cases.iter().map(|c| c.name.as_str()).collect();
    let mut merged: BTreeMap<String, Entry> = old
        .entries
        .into_iter()
        .filter(|(n, _)| names.contains(n.as_str()))
        .collect();
    for e in run {
        merged.insert(e.name.clone(), e.clone());
    }
    let mut by_file: BTreeMap<&str, Vec<&Entry>> = BTreeMap::new();
    for case in &corpus.cases {
        if let Some(e) = merged.get(&case.name) {
            by_file
                .entry(corpus.files[case.file].rel.as_str())
                .or_default()
                .push(e);
        }
    }
    let mut w = Written::default();
    for (rel, mut entries) in by_file.iter().map(|(r, e)| (*r, e.clone())) {
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let text: String = entries.iter().map(|e| e.line() + "\n").collect();
        let path = dir.join(format!("{rel}.{EXT}"));
        if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
        w.updated += 1;
    }
    for rel in old
        .files
        .iter()
        .filter(|r| !by_file.contains_key(r.as_str()))
    {
        let path = dir.join(format!("{rel}.{EXT}"));
        std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        w.removed += 1;
        // Drop directories left empty, up to `dir`.
        let mut d = path.parent();
        while let Some(p) = d.filter(|p| *p != dir) {
            if std::fs::remove_dir(p).is_err() {
                break;
            }
            d = p.parent();
        }
    }
    Ok(w)
}

static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(\d{4}-\d{2}-\d{2})(?:[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?)?")
        .unwrap_or_else(|e| panic!("{e}"))
});
static LOCAL_ADDR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:127\.0\.0\.1|localhost|0\.0\.0\.0|\[::1?\]):\d+")
        .unwrap_or_else(|e| panic!("{e}"))
});

/// The longest detail a baseline keeps. A failure that prints a huge value (every date of
/// `GENERATE_DATE_ARRAY` over the whole range is 54 MB) is cut here: comparisons only read the
/// status, and the detail is there to show what failed.
const MAX_DETAIL_BYTES: usize = 64 << 10;

/// Replaces run-specific values in a status detail: dates and timestamps within a day of `now`
/// (unix seconds; commit timestamps, `CURRENT_TIMESTAMP()`) become `<now>`, the target address
/// `<target>`, and other local addresses `<addr>`. Recorded values (`9999-12-31T...`) stay. A
/// detail longer than [`MAX_DETAIL_BYTES`] is cut there.
pub fn normalize_detail(detail: &str, now: i64, target: &str) -> String {
    let s = normalize_values(detail, now, target);
    if s.len() <= MAX_DETAIL_BYTES {
        return s;
    }
    let mut end = MAX_DETAIL_BYTES;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n... (cut at {end} of {} bytes)", &s[..end], s.len())
}

fn normalize_values(detail: &str, now: i64, target: &str) -> String {
    let mut s = if target.is_empty() {
        detail.to_string()
    } else {
        detail.replace(target, "<target>")
    };
    s = LOCAL_ADDR.replace_all(&s, "<addr>").into_owned();
    let today = now.div_euclid(86_400);
    TIMESTAMP
        .replace_all(
            &s,
            |c: &regex::Captures| match crate::value::parse_date_days(&c[1]) {
                Some(days) if (days - today).abs() <= 1 => crate::observe::NOW.to_string(),
                _ => c[0].to_string(),
            },
        )
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, status: &str, detail: Option<&str>) -> Entry {
        Entry {
            name: name.into(),
            status: status.into(),
            detail: detail.map(str::to_string),
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("spanbolt-baseline-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn corpus(files: &[(&str, &str)]) -> Corpus {
        let mut c = Corpus {
            files: Vec::new(),
            cases: Vec::new(),
        };
        for (i, (rel, text)) in files.iter().enumerate() {
            c.cases
                .extend(crate::case::parse(text, rel, i).unwrap_or_else(|e| panic!("{e}")));
            c.files.push(crate::case::CaseFile {
                path: PathBuf::from(format!("{rel}.case")),
                rel: rel.to_string(),
                lines: Vec::new(),
            });
        }
        c
    }

    const TWO: &str = "case b\nquery:\n  SELECT 1\ncase a\nquery:\n  SELECT 1\n";

    #[test]
    fn line_is_canonical_and_round_trips() {
        let e = entry("sql/x/a", "fail", Some("line 3:\n  \"quoted\""));
        assert_eq!(
            e.line(),
            r#"{"name":"sql/x/a","status":"fail","detail":"line 3:\n  \"quoted\""}"#
        );
        assert_eq!(Entry::parse(&e.line()), Ok(e));
        let p = entry("sql/x/b", "pass", None);
        assert_eq!(p.line(), r#"{"name":"sql/x/b","status":"pass"}"#);
    }

    #[test]
    fn write_mirrors_the_case_tree_sorted() {
        let dir = tmp("write");
        let c = corpus(&[("sql/x", TWO), ("pg/sub/y", "case c\nquery:\n  SELECT 1\n")]);
        let run = vec![
            entry("sql/x/b", "pass", None),
            entry("sql/x/a", "fail", Some("d")),
            entry("pg/sub/y/c", "unimplemented", Some("u")),
        ];
        let w = write(&dir, &c, &run).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((w.updated, w.removed), (2, 0));
        let x = std::fs::read_to_string(dir.join("sql/x.jsonl")).unwrap_or_default();
        assert_eq!(
            x,
            "{\"name\":\"sql/x/a\",\"status\":\"fail\",\"detail\":\"d\"}\n{\"name\":\"sql/x/b\",\"status\":\"pass\"}\n"
        );
        assert!(dir.join("pg/sub/y.jsonl").is_file());
        let b = read(&dir).unwrap_or_else(|e| panic!("{e}"));
        assert!(b.problems.is_empty(), "{:?}", b.problems);
        assert_eq!(b.entries.len(), 3);
        // Unchanged: nothing rewritten.
        let w = write(&dir, &c, &run).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((w.updated, w.removed), (0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filtered_write_keeps_other_cases_and_drops_gone_ones() {
        let dir = tmp("filtered");
        let c = corpus(&[("sql/x", TWO), ("sql/gone", "case z\nquery:\n  SELECT 1\n")]);
        let all = vec![
            entry("sql/x/a", "pass", None),
            entry("sql/x/b", "pass", None),
            entry("sql/gone/z", "pass", None),
        ];
        write(&dir, &c, &all).unwrap_or_else(|e| panic!("{e}"));
        // `sql/gone.case` is deleted and only `sql/x/a` runs.
        let c = corpus(&[("sql/x", TWO)]);
        let w = write(&dir, &c, &[entry("sql/x/a", "fail", Some("d"))])
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((w.updated, w.removed), (1, 1));
        assert!(!dir.join("sql/gone.jsonl").exists());
        let b = read(&dir).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(b.entries["sql/x/a"].status, "fail");
        assert_eq!(b.entries["sql/x/b"].status, "pass");
        assert_eq!(b.entries.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_reports_non_canonical_files() {
        let dir = tmp("lint");
        std::fs::create_dir_all(dir.join("sql")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(
            dir.join("sql/x.jsonl"),
            "{\"name\":\"sql/x/b\",\"status\":\"pass\"}\n{\"status\":\"pass\",\"name\":\"sql/x/a\"}\n{\"name\":\"sql/y/c\",\"status\":\"pass\"}\nnot json\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(dir.join("sql/notes.txt"), "x").unwrap_or_else(|e| panic!("{e}"));
        let b = read(&dir).unwrap_or_else(|e| panic!("{e}"));
        let p = b.problems.join("\n");
        assert!(p.contains("x.jsonl:2: not in canonical form"), "{p}");
        assert!(p.contains("x.jsonl:2: sql/x/a is out of order"), "{p}");
        assert!(p.contains("x.jsonl:3: case sql/y/c does not belong"), "{p}");
        assert!(p.contains("x.jsonl:4: "), "{p}");
        assert!(p.contains("notes.txt: not a .jsonl file"), "{p}");
        assert!(read(&dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compare_reports_like_the_gate() {
        let mut base = Baseline::default();
        for e in [
            entry("a/pass_now_fail", "pass", None),
            entry("a/unimpl_now_fail", "unimplemented", None),
            entry("a/unimpl_still", "unimplemented", None),
            entry("a/fail_now_pass", "fail", None),
            entry("a/pass_gone", "pass", None),
            entry("b/pass_unselected", "pass", None),
        ] {
            base.entries.insert(e.name.clone(), e);
        }
        let run = vec![
            entry("a/pass_now_fail", "fail", None),
            entry("a/unimpl_now_fail", "error", None),
            entry("a/unimpl_still", "unimplemented", None),
            entry("a/fail_now_pass", "pass", None),
            entry("a/new_pass", "pass", None),
            entry("a/new_fail", "fail", None),
        ];
        let c = compare(&base, &run, |n| n.starts_with("a/"));
        let regressed: Vec<_> = c.regressed.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(
            regressed,
            ["a/pass_gone", "a/pass_now_fail", "a/unimpl_now_fail"]
        );
        assert_eq!(c.regressed[0].2, "missing");
        assert_eq!(c.fixed, ["a/fail_now_pass"]);
        assert_eq!(c.new, ["a/new_fail", "a/new_pass"]);
        assert_eq!((c.new_pass, c.pass, c.total), (1, 2, 6));
        let all = compare(&base, &run, |_| true);
        assert_eq!(all.regressed.len(), 4);
    }

    #[test]
    fn normalize_drops_run_specific_values() {
        // 2026-12-03T23:00:00Z
        let now = 1_796_338_800;
        let d = "line 259:\n  - [\"1\",\"9999-12-31T23:59:59.999999Z\"]\n  + [\"1\",\"2026-12-03T22:48:36.93799Z\"]\n  + [\"2026-12-04\", \"2000-01-01T00:00:00Z\"]";
        assert_eq!(
            normalize_detail(d, now, ""),
            "line 259:\n  - [\"1\",\"9999-12-31T23:59:59.999999Z\"]\n  + [\"1\",\"<now>\"]\n  + [\"<now>\", \"2000-01-01T00:00:00Z\"]"
        );
        assert_eq!(
            normalize_detail(
                "transport error: 10.0.0.5:9010 and 127.0.0.1:62258, [::1]:80",
                now,
                "10.0.0.5:9010"
            ),
            "transport error: <target> and <addr>, <addr>"
        );
    }

    #[test]
    fn normalize_cuts_huge_details() {
        let d = format!("line 1:\n  + {}", "é".repeat(MAX_DETAIL_BYTES));
        let n = normalize_detail(&d, 0, "");
        assert!(n.len() < MAX_DETAIL_BYTES + 64);
        assert!(n.ends_with(&format!(
            "\n... (cut at {} of {} bytes)",
            MAX_DETAIL_BYTES,
            d.len()
        )));
        assert_eq!(normalize_detail("short", 0, ""), "short");
    }
}
