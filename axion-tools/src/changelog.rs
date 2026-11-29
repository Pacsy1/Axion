//! Conventional Commit changelog generation.
//!
//! Commit subjects are collected with `git log --no-merges` and grouped by
//! their Conventional Commit prefix. Grouping and rendering are pure
//! functions, which makes the output deterministic and unit-testable without
//! a git repository.

use std::path::Path;
use std::process::Command;

/// Section titles in emission order, with the commit prefixes they accept.
pub const SECTIONS: &[(&str, &[&str])] = &[
    ("Features", &["feat"]),
    ("Bug Fixes", &["fix"]),
    ("Performance", &["perf"]),
    ("Documentation", &["docs"]),
    ("Chores", &["chore"]),
    ("Refactors", &["refactor"]),
    ("Tests", &["test"]),
    ("Other", &[]),
];

/// Groups commit subjects into fixed-order sections.
///
/// Merge subjects are ignored even if the caller did not pass
/// `--no-merges` to git. Subjects inside each section are sorted, so repeated
/// runs produce byte-identical output.
pub fn group_subjects<'a, I>(subjects: I) -> Vec<(&'static str, Vec<String>)>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut buckets: Vec<(&'static str, Vec<String>)> = SECTIONS
        .iter()
        .map(|(title, _)| (*title, Vec::new()))
        .collect();

    for subject in subjects {
        let subject = subject.trim();
        if subject.is_empty() || subject.starts_with("Merge ") {
            continue;
        }
        let (title, description) = classify(subject);
        if description.is_empty() {
            continue;
        }
        if let Some((_, lines)) = buckets.iter_mut().find(|(name, _)| *name == title) {
            lines.push(description);
        }
    }

    for (_, lines) in &mut buckets {
        lines.sort_unstable();
    }
    buckets
        .into_iter()
        .filter(|(_, lines)| !lines.is_empty())
        .collect()
}

/// Renders grouped commits as deterministic Markdown.
pub fn render(groups: &[(&str, Vec<String>)]) -> String {
    let mut out = String::from("# Changelog\n\n## Unreleased\n\n");
    let mut any = false;
    for (title, lines) in groups {
        if lines.is_empty() {
            continue;
        }
        any = true;
        out.push_str("### ");
        out.push_str(title);
        out.push_str("\n\n");
        for line in lines {
            out.push_str("- ");
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
    }
    if !any {
        out.push_str("_(no conventional commits found)_\n");
    }
    out
}

/// Collects commit subjects between `from` and `HEAD` using `git log`.
///
/// When `from` is `None`, the latest tag is used if `git describe` finds one.
/// Outside a git work tree, an empty list is returned so release verification
/// can still run from a source snapshot; an explicitly requested ref that
/// cannot be resolved is reported as an error.
pub fn collect_subjects(root: &Path, from: Option<&str>) -> Result<Vec<String>, String> {
    let range = match from {
        Some(reference) if !reference.trim().is_empty() => format!("{}..HEAD", reference.trim()),
        _ => default_range(root).unwrap_or_else(|| "HEAD".to_owned()),
    };
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("log")
        .arg("--no-merges")
        .arg("--format=%s")
        .arg(&range)
        .output()
        .map_err(|error| format!("could not run `git log {range}`: {error}"))?;
    if !output.status.success() {
        if from.is_some() {
            return Err(format!(
                "`git log {range}` failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        return Ok(Vec::new());
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|error| format!("`git log {range}` output is not UTF-8: {error}"))?;
    Ok(text.lines().map(str::to_owned).collect())
}

fn classify(subject: &str) -> (&'static str, String) {
    let Some((prefix, description)) = subject.split_once(':') else {
        return ("Other", subject.to_owned());
    };
    let kind = prefix
        .split_once('(')
        .map(|(kind, _)| kind)
        .unwrap_or(prefix)
        .trim_end_matches('!')
        .trim();
    let title = SECTIONS
        .iter()
        .find(|(_, prefixes)| prefixes.contains(&kind))
        .map(|(title, _)| *title)
        .unwrap_or("Other");
    (title, description.trim().to_owned())
}

fn default_range(root: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("describe")
        .arg("--tags")
        .arg("--abbrev=0")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let tag = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    if tag.is_empty() {
        None
    } else {
        Some(format!("{tag}..HEAD"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_conventional_commits_and_excludes_merges() {
        let subjects = [
            "fix(codec): reject zero length frames",
            "feat: add release helper",
            "Merge branch 'main' into release",
            "docs: document changelog",
            "chore: bump workspace version",
            "not a conventional commit",
            "refactor(rsa): simplify key parsing",
            "test: add checksum vectors",
            "perf: speed up sha256",
            "feat!: drop legacy framing",
        ];
        let groups = group_subjects(subjects.into_iter());
        let titles: Vec<&str> = groups.iter().map(|(title, _)| *title).collect();
        assert_eq!(
            titles,
            vec![
                "Features",
                "Bug Fixes",
                "Performance",
                "Documentation",
                "Chores",
                "Refactors",
                "Tests",
                "Other"
            ]
        );

        let rendered = render(&groups);
        assert!(rendered.contains("### Features"));
        assert!(rendered.contains("- drop legacy framing"));
        assert!(rendered.contains("- add release helper"));
        assert!(rendered.contains("- reject zero length frames"));
        assert!(!rendered.contains("Merge branch"));
        // Sorted inside each section, not in git's discovery order.
        let features_at = rendered.find("### Features").unwrap();
        let helper_at = rendered.find("- add release helper").unwrap();
        let breaking_at = rendered.find("- drop legacy framing").unwrap();
        assert!(features_at < helper_at && helper_at < breaking_at);
    }

    #[test]
    fn rendering_is_deterministic_and_handles_empty_input() {
        let first = group_subjects(["fix: one".to_owned()].iter().map(String::as_str));
        let second = group_subjects(["fix: one".to_owned()].iter().map(String::as_str));
        assert_eq!(render(&first), render(&second));
        assert!(render(&group_subjects(std::iter::empty::<&str>())).contains("(no conventional"));
    }

    #[test]
    fn classifies_scoped_and_breaking_prefixes() {
        assert_eq!(classify("feat(scope): add id check").0, "Features");
        assert_eq!(classify("fix!: repair framing").0, "Bug Fixes");
        assert_eq!(classify("unknown: note").0, "Other");
    }
}
