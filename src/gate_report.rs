use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::FlakeGate;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GateFailure {
    pub input: String,
    pub derivation: String,
    pub first_error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GateReport {
    pub repo: String,
    pub gate: FlakeGate,
    pub keep_going: bool,
    pub reason: String,
    pub failures: Vec<GateFailure>,
}

impl GateReport {
    #[must_use]
    pub(crate) fn by_input(&self) -> BTreeMap<&str, Vec<&GateFailure>> {
        group(&self.failures)
    }

    #[must_use]
    pub(crate) fn lines(&self) -> Vec<String> {
        let mut out = vec![format!(
            "gate {} {} keep_going={}: {} failed derivation(s)",
            gate_name(self.gate),
            self.repo,
            self.keep_going,
            self.failures.len()
        )];
        out.extend(failure_lines(&self.failures));
        out
    }
}

#[must_use]
pub(crate) fn gate_name(gate: FlakeGate) -> &'static str {
    match gate {
        FlakeGate::Eval => "eval",
        FlakeGate::Build => "build",
    }
}

#[must_use]
pub(crate) fn group(failures: &[GateFailure]) -> BTreeMap<&str, Vec<&GateFailure>> {
    let mut by: BTreeMap<&str, Vec<&GateFailure>> = BTreeMap::new();
    for f in failures {
        by.entry(f.input.as_str()).or_default().push(f);
    }
    by
}

#[must_use]
pub(crate) fn failure_lines(failures: &[GateFailure]) -> Vec<String> {
    group(failures)
        .into_iter()
        .flat_map(|(input, fs)| {
            fs.into_iter()
                .map(move |f| format!("  {input}: {}: {}", f.derivation, f.first_error))
        })
        .collect()
}

#[must_use]
pub(crate) fn owners_of(repo_path: &Path) -> Vec<String> {
    let Ok(lock) = crate::flake_lock::ExtendedLockFile::read(&repo_path.join("flake.lock")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = lock
        .nodes
        .iter()
        .filter(|(k, _)| **k != lock.root)
        .flat_map(|(k, n)| {
            std::iter::once(k.clone()).chain(n.original.as_ref().and_then(|o| o.repo.clone()))
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

#[must_use]
pub(crate) fn owner(derivation: &str, inputs: &[String], own: &str) -> String {
    inputs
        .iter()
        .filter(|i| {
            derivation == i.as_str()
                || derivation
                    .strip_prefix(i.as_str())
                    .is_some_and(|rest| rest.starts_with('-'))
        })
        .max_by_key(|i| i.len())
        .cloned()
        .unwrap_or_else(|| own.to_string())
}

fn drv_in(line: &str) -> Option<&str> {
    let start = line.find("'/nix/store/")? + 1;
    let rest = &line[start..];
    let end = rest.find(".drv'")?;
    Some(&rest[..end + 4])
}

#[must_use]
pub(crate) fn drv_name(drv: &str) -> String {
    let base = drv.rsplit('/').next().unwrap_or(drv);
    let base = base.strip_suffix(".drv").unwrap_or(base);
    match base.split_once('-') {
        Some((hash, name)) if hash.len() == 32 => name.to_string(),
        _ => base.to_string(),
    }
}

fn blocks(stderr: &str) -> Vec<Vec<&str>> {
    let mut out: Vec<Vec<&str>> = Vec::new();
    for line in stderr.lines() {
        if line.starts_with("error:") || out.is_empty() {
            out.push(vec![line]);
        } else if let Some(b) = out.last_mut() {
            b.push(line);
        }
    }
    out.retain(|b| b.first().is_some_and(|l| l.starts_with("error:")));
    out
}

fn is_dependency_failure(block: &[&str]) -> bool {
    block.iter().any(|l| {
        let l = l.trim();
        (l.starts_with("Reason:") && l.contains("depend"))
            || (l.contains("dependencies of derivation") && l.contains("failed to build"))
            || (l.contains("dependency of derivation") && l.contains("failed to build"))
    })
}

fn is_summary(head: &str) -> bool {
    head.contains("some errors were encountered")
        || head.contains("build of '")
        || (head.contains("dependencies of derivation") && head.contains("failed to build"))
        || (head.contains("dependency of derivation") && head.contains("failed to build"))
}

fn first_error(block: &[&str]) -> String {
    let log: Vec<&str> = block
        .iter()
        .filter_map(|l| l.trim_start().strip_prefix('>'))
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if let Some(l) = log
        .iter()
        .find(|l| l.to_ascii_lowercase().contains("error") && !l.contains("waived:"))
    {
        return (*l).to_string();
    }
    if let Some(l) = log.last() {
        return (*l).to_string();
    }
    if let Some(l) = block.iter().map(|l| l.trim()).find(|l| l.starts_with("Reason:")) {
        return l.to_string();
    }
    block
        .iter()
        .rev()
        .map(|l| l.trim())
        .find(|l| l.starts_with("error:"))
        .unwrap_or_else(|| block[0].trim())
        .to_string()
}

fn eval_subject(block: &[&str]) -> String {
    block
        .iter()
        .find_map(|l| {
            let i = l.find("flake output '")? + "flake output '".len();
            let rest = &l[i..];
            Some(rest[..rest.find('\'')?].to_string())
        })
        .unwrap_or_else(|| "eval".to_string())
}

#[must_use]
pub(crate) fn parse(stderr: &str, inputs: &[String], own: &str) -> Vec<GateFailure> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for block in blocks(stderr) {
        let head = block[0];
        if is_summary(head) || is_dependency_failure(&block) {
            continue;
        }
        let root_build = head.contains("Cannot build '") || head.contains("builder for '");
        let (key, derivation) = match drv_in(head).filter(|_| root_build) {
            Some(drv) => (drv.to_string(), drv_name(drv)),
            None => {
                let subject = eval_subject(&block);
                (["eval:", &subject].concat(), subject)
            }
        };
        if !seen.insert(key) {
            continue;
        }
        out.push(GateFailure {
            input: owner(&derivation, inputs, own),
            first_error: first_error(&block),
            derivation,
        });
    }
    out.sort_by(|a, b| (&a.input, &a.derivation).cmp(&(&b.input, &b.derivation)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAIL_FAST: &str = include_str!("../tests/fixtures/gate/fail-fast.stderr");
    const KEEP_GOING: &str = include_str!("../tests/fixtures/gate/keep-going.stderr");

    fn inputs() -> Vec<String> {
        vec!["alpha".into(), "beta".into(), "nixpkgs".into()]
    }

    #[test]
    fn a_fail_fast_gate_sees_one_of_two_independent_failures() {
        let f = parse(FAIL_FAST, &inputs(), "fixture");
        assert_eq!(f.len(), 1, "{f:#?}");
    }

    #[test]
    fn a_keep_going_gate_reports_every_independent_failure_in_one_pass() {
        let f = parse(KEEP_GOING, &inputs(), "fixture");
        assert_eq!(
            f.iter().map(|f| f.derivation.as_str()).collect::<Vec<_>>(),
            vec!["alpha-1.0", "beta-2.0"],
            "{f:#?}"
        );
        assert_eq!(f[0].input, "alpha");
        assert_eq!(f[1].input, "beta");
        assert_eq!(f[0].first_error, "error: alpha-1.0 is broken");
        assert_eq!(f[1].first_error, "error: beta-2.0 is broken");
    }

    #[test]
    fn a_dependent_failure_is_not_a_root_failure() {
        let stderr = "error: Cannot build '/nix/store/00000000000000000000000000000000-top-1.drv'.\n       Reason: 1 dependency failed.\nerror: 9 dependencies of derivation '/nix/store/00000000000000000000000000000000-blue-check.drv' failed to build\n";
        assert!(parse(stderr, &[], "self").is_empty());
    }

    #[test]
    fn the_legacy_builder_message_is_read_too() {
        let stderr = "error: builder for '/nix/store/11111111111111111111111111111111-kakehashi-0.3.1.drv' failed with exit code 1;\n       last 2 log lines:\n       > compiling\n       > error: retired word `defkaikei`\n";
        let f = parse(stderr, &["kakehashi".into(), "kake".into()], "nix");
        assert_eq!(
            f,
            vec![GateFailure {
                input: "kakehashi".into(),
                derivation: "kakehashi-0.3.1".into(),
                first_error: "error: retired word `defkaikei`".into(),
            }]
        );
    }

    #[test]
    fn a_waived_diagnostic_is_not_the_first_error() {
        let stderr = "error: Cannot build '/nix/store/5ydjwn0jnjq0nh0c83246g8qyjfjn75d-bidama-hon-0.1.0.drv'.\n       Reason: builder failed with exit code 1.\n       > waived:             4\n       >   check-root/hon/hon.b:1535:5: error[B0083]: waived: `run_command` reaches the host through process\n       > check-root/hon/hon.b:41:5: error[B0011]: bidama `mokuroku` defines no `pkg_name`\n";
        let f = parse(stderr, &["bidama-hon".into()], "nix");
        assert_eq!(f[0].input, "bidama-hon");
        assert_eq!(
            f[0].first_error,
            "check-root/hon/hon.b:41:5: error[B0011]: bidama `mokuroku` defines no `pkg_name`"
        );
    }

    #[test]
    fn an_eval_failure_names_its_flake_output() {
        let stderr = "error:\n       … while checking flake output 'checks'\n\n       error: attribute 'rubrica' missing\n";
        let f = parse(stderr, &[], "nix");
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].derivation, "checks");
        assert_eq!(f[0].input, "nix");
        assert_eq!(f[0].first_error, "error: attribute 'rubrica' missing");
    }

    #[test]
    fn a_derivation_no_input_owns_is_the_repos_own() {
        assert_eq!(owner("blue-check", &inputs(), "nix"), "nix");
        assert_eq!(owner("alphabet-1", &inputs(), "nix"), "nix");
        assert_eq!(owner("alpha", &inputs(), "nix"), "alpha");
    }

    #[test]
    fn the_report_groups_failures_by_owning_input() {
        let report = GateReport {
            repo: "fixture".into(),
            gate: FlakeGate::Build,
            keep_going: true,
            reason: String::new(),
            failures: parse(KEEP_GOING, &inputs(), "fixture"),
        };
        assert_eq!(report.by_input().keys().copied().collect::<Vec<_>>(), vec!["alpha", "beta"]);
        assert_eq!(
            report.lines()[0],
            "gate build fixture keep_going=true: 2 failed derivation(s)"
        );
    }
}
