//! Built-in `in-diff` [`FindingFilter`] plugin.
//!
//! Applies declarative finding-filter drop rules first (in load order, first match wins), then
//! marks remaining findings that fall outside the PR diff's changed lines supplied in
//! [`FilterCtx`]:
//! - `Answer.result == None` passes through unchanged.
//! - Declarative drop rules can drop `low` and `medium` findings only; `high` and `critical`
//!   findings are never dropped by any declarative rule (and an explicit protected severity is a
//!   config error).
//! - For remaining findings when the PR diff is present and not truncated, findings outside the
//!   PR diff stay in the result and are marked with [`OUTSIDE_DIFF_PREFIX`] on `summary`, keeping
//!   unknown keys out of the closed `schemas/review-result.schema.json`. Findings on changed lines
//!   stay unchanged.
//! - When no diff is available or the diff is truncated, changed-line membership is unknown and
//!   unmatched findings stay unchanged.
//! - Never modifies `merge_risk`, `max_severity`, `verdict`, `blast_radius`, or `risk_breakdown`;
//!   the kernel reconciles summary claims when a filter changes the finding set.

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use plugin_api::{
    API_VERSION, Answer, BoxFuture, FilterAction, FilterCtx, FilterRule, Finding, FindingFilter,
    Manifest, Plugin, PluginError, Severity,
};

/// Plugin id of the built-in `in-diff` filter.
pub const ID: &str = "in-diff";

/// Prefix added to `summary` when a finding falls outside the PR diff. Keeps
/// `schemas/review-result.schema.json` closed and valid while marking downstream findings in
/// `json-file` output.
pub const OUTSIDE_DIFF_PREFIX: &str = "[outside-diff] ";

/// Built-in `in-diff` [`FindingFilter`].
pub struct InDiffFilter {
    manifest: Manifest,
    rules: Vec<FilterRule>,
}

impl InDiffFilter {
    pub fn new() -> Self {
        InDiffFilter {
            manifest: Manifest::new(ID, API_VERSION, []),
            rules: Vec::new(),
        }
    }

    /// Creates an `in-diff` filter preloaded with declarative filter rules (in addition to any
    /// rules passed in [`FilterCtx`]).
    pub fn with_rules(rules: Vec<FilterRule>) -> Self {
        InDiffFilter {
            manifest: Manifest::new(ID, API_VERSION, []),
            rules,
        }
    }
}

impl Default for InDiffFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for InDiffFilter {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
}

struct CompiledFilterRule {
    matcher: GlobSet,
    severities: Option<Vec<Severity>>,
    action: FilterAction,
}

impl CompiledFilterRule {
    fn compile(rule: &FilterRule) -> Result<Self, PluginError> {
        if rule.paths.is_empty() {
            return Err(PluginError::Config(format!(
                "{}: filter rule {} has no `paths` patterns",
                rule.file, rule.index
            )));
        }
        if let Some(severities) = &rule.severities {
            if severities.is_empty() {
                return Err(PluginError::Config(format!(
                    "{}: filter rule {} has an empty `severities` list",
                    rule.file, rule.index
                )));
            }
            for &sev in severities {
                if sev.is_protected() {
                    return Err(PluginError::Config(format!(
                        "{}: filter rule {} cannot target `{sev}` findings; only `low` and `medium` may be dropped",
                        rule.file, rule.index
                    )));
                }
            }
        }
        let mut builder = GlobSetBuilder::new();
        for pattern in &rule.paths {
            let glob = GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(|e| {
                    PluginError::Config(format!(
                        "{}: filter rule {} has invalid glob `{pattern}`: {e}",
                        rule.file, rule.index
                    ))
                })?;
            builder.add(glob);
        }
        let matcher = builder.build().map_err(|e| {
            PluginError::Config(format!(
                "{}: filter rule {} cannot build glob set: {e}",
                rule.file, rule.index
            ))
        })?;
        Ok(CompiledFilterRule {
            matcher,
            severities: rule.severities.clone(),
            action: rule.action,
        })
    }

    fn matches(&self, finding: &Finding) -> bool {
        // Defense-in-depth: protected severities (`high`, `critical`) are never matched by any
        // declarative drop rule, even when `severities` is omitted.
        if finding.severity.is_protected() {
            return false;
        }
        let path = finding.file.strip_prefix("./").unwrap_or(&finding.file);
        if !self.matcher.is_match(path) {
            return false;
        }
        match &self.severities {
            None => matches!(finding.severity, Severity::Low | Severity::Medium),
            Some(list) => list.contains(&finding.severity),
        }
    }
}

fn apply_filter(
    static_rules: &[FilterRule],
    ctx: &FilterCtx,
    mut answer: Answer,
) -> Result<Answer, PluginError> {
    let Some(result) = answer.result.as_mut() else {
        return Ok(answer);
    };
    let Some(findings) = result.findings.as_mut() else {
        return Ok(answer);
    };
    if findings.is_empty() {
        return Ok(answer);
    }

    let compiled: Vec<CompiledFilterRule> = static_rules
        .iter()
        .chain(ctx.filter_rules().iter())
        .map(CompiledFilterRule::compile)
        .collect::<Result<_, _>>()?;

    let diff = ctx.diff();
    let mut kept = Vec::with_capacity(findings.len());
    for mut finding in findings.drain(..) {
        if let Some(rule) = compiled.iter().find(|r| r.matches(&finding))
            && rule.action == FilterAction::Drop
        {
            continue;
        }
        // No declarative rule matched; mark findings outside the diff when diff lines are known.
        if let Some(diff_lines) = diff
            && diff_lines.contains_finding(&finding) == Some(false)
            && !finding.summary.starts_with(OUTSIDE_DIFF_PREFIX)
        {
            finding.summary = format!("{OUTSIDE_DIFF_PREFIX}{}", finding.summary);
        }
        kept.push(finding);
    }
    *findings = kept;
    Ok(answer)
}

impl FindingFilter for InDiffFilter {
    fn filter<'a>(
        &'a self,
        ctx: &'a FilterCtx,
        answer: Answer,
    ) -> BoxFuture<'a, Result<Answer, PluginError>> {
        Box::pin(async move { apply_filter(&self.rules, ctx, answer) })
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use plugin_api::{DiffLines, ReviewResult, Source};

    use super::*;

    fn block_on<F: Future>(f: F) -> F::Output {
        let mut f = pin!(f);
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match f.as_mut().poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("InDiffFilter future must resolve immediately"),
        }
    }

    fn finding(id: &str, file: &str, line: Option<u64>, severity: Severity) -> Finding {
        let mut f = Finding::new(id, file, severity, format!("Title {id}"), "Summary.");
        f.line = line;
        f
    }

    fn answer_with(merge_risk: u8, findings: Vec<Finding>) -> Answer {
        let mut res = ReviewResult::new(merge_risk);
        res.findings = Some(findings);
        Answer::new("## Summary\nOk.\n", Some(res))
    }

    const SAMPLE_DIFF: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,0 +11,3 @@
+fn added_a() {}
+fn added_b() {}
+fn added_c() {}
";

    #[test]
    fn manifest_has_zero_effects_and_api_version() {
        let filter = InDiffFilter::new();
        assert_eq!(filter.manifest().id, ID);
        assert_eq!(filter.manifest().api, API_VERSION);
        assert!(filter.manifest().effects.is_empty());
    }

    #[test]
    fn an_unparsed_answer_passes_through_unchanged() {
        let filter = InDiffFilter::new();
        let diff = DiffLines::parse_unified_diff(SAMPLE_DIFF, false);
        let ctx = FilterCtx::new().with_diff(diff);
        let raw = Answer::new("unparsed markdown", None);
        let out = block_on(filter.filter(&ctx, raw.clone())).unwrap();
        assert_eq!(out, raw);
    }

    #[test]
    fn outside_diff_keeps_low_and_medium_and_marks_every_finding() {
        let filter = InDiffFilter::new();
        let diff = DiffLines::parse_unified_diff(SAMPLE_DIFF, false);
        let ctx = FilterCtx::new().with_diff(diff);
        let answer = answer_with(
            2,
            vec![
                finding("F-in", "src/lib.rs", Some(12), Severity::Low),
                finding("F-out-low", "src/lib.rs", Some(50), Severity::Low),
                finding("F-out-med", "src/other.rs", Some(5), Severity::Medium),
                finding("F-out-high", "src/other.rs", Some(9), Severity::High),
                finding("F-out-crit", "src/other.rs", Some(10), Severity::Critical),
            ],
        );
        let out = block_on(filter.filter(&ctx, answer)).unwrap();
        let res = out.result.unwrap();
        assert_eq!(res.merge_risk, 2);
        let ids: Vec<&str> = res.findings().iter().map(|f| f.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["F-in", "F-out-low", "F-out-med", "F-out-high", "F-out-crit"]
        );
        assert_eq!(res.findings()[0].summary, "Summary.");
        for out_of_diff in &res.findings()[1..] {
            assert_eq!(out_of_diff.summary, "[outside-diff] Summary.");
        }
    }

    #[test]
    fn outside_diff_marking_is_not_duplicated() {
        let filter = InDiffFilter::new();
        let diff = DiffLines::parse_unified_diff(SAMPLE_DIFF, false);
        let ctx = FilterCtx::new().with_diff(diff);
        let mut marked = finding("F-marked", "src/other.rs", Some(5), Severity::Low);
        marked.summary = "[outside-diff] Already marked.".to_string();
        let out = block_on(filter.filter(&ctx, answer_with(1, vec![marked]))).unwrap();
        let res = out.result.unwrap();
        assert_eq!(res.findings().len(), 1);
        assert_eq!(res.findings()[0].summary, "[outside-diff] Already marked.");
    }

    #[test]
    fn unchanged_context_lines_and_deletion_only_hunks_stay_outside_the_diff() {
        let filter = InDiffFilter::new();
        let context_diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,4 +1,4 @@
 line1
-line2
+line2 changed
 line3
 line4
";
        let deleted_diff = "\
diff --git a/src/deleted.rs b/src/deleted.rs
--- a/src/deleted.rs
+++ /dev/null
@@ -1,2 +0,0 @@
-line1
-line2
";
        let diff = DiffLines::parse_unified_diff(&format!("{context_diff}{deleted_diff}"), false);
        let ctx = FilterCtx::new().with_diff(diff);
        let answer = answer_with(
            1,
            vec![
                finding("F-changed", "src/lib.rs", Some(2), Severity::Low),
                finding("F-context", "src/lib.rs", Some(3), Severity::Medium),
                finding("F-deleted", "src/deleted.rs", Some(1), Severity::Low),
                finding("F-untouched", "src/untouched.rs", Some(1), Severity::Medium),
            ],
        );
        let out = block_on(filter.filter(&ctx, answer)).unwrap();
        let res = out.result.unwrap();
        let ids: Vec<&str> = res.findings().iter().map(|f| f.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["F-changed", "F-context", "F-deleted", "F-untouched"]
        );
        assert_eq!(res.findings()[0].summary, "Summary.");
        for out_of_diff in &res.findings()[1..] {
            assert_eq!(out_of_diff.summary, "[outside-diff] Summary.");
        }
    }

    #[test]
    fn a_truncated_diff_or_missing_diff_keeps_unmatched_findings() {
        let filter = InDiffFilter::new();
        let findings = vec![
            finding("F1", "src/other.rs", Some(99), Severity::Low),
            finding("F2", "src/other.rs", Some(100), Severity::High),
        ];

        // No diff open at all.
        let out_none =
            block_on(filter.filter(&FilterCtx::new(), answer_with(1, findings.clone()))).unwrap();
        assert_eq!(out_none.result.unwrap().findings().len(), 2);

        // Truncated diff: treated as unknown.
        let truncated = DiffLines::parse_unified_diff(SAMPLE_DIFF, true);
        let out_trunc = block_on(filter.filter(
            &FilterCtx::new().with_diff(truncated),
            answer_with(1, findings),
        ))
        .unwrap();
        let kept = out_trunc.result.unwrap();
        assert_eq!(kept.findings().len(), 2);
        assert_eq!(kept.findings()[1].summary, "Summary.");
    }

    #[test]
    fn drop_removes_a_matching_finding_and_never_removes_high_or_critical() {
        let filter = InDiffFilter::new();
        let rule = FilterRule::new(vec!["**".to_string()], "rules.yaml", 0, Source::Repo);
        let ctx = FilterCtx::new().with_filter_rules(vec![rule]);
        let answer = answer_with(
            1,
            vec![
                finding("F-low", "src/lib.rs", Some(11), Severity::Low),
                finding("F-med", "src/lib.rs", Some(12), Severity::Medium),
                finding("F-high", "src/lib.rs", Some(13), Severity::High),
                finding("F-crit", "src/lib.rs", Some(14), Severity::Critical),
            ],
        );
        let out = block_on(filter.filter(&ctx, answer)).unwrap();
        let res = out.result.unwrap();
        let ids: Vec<&str> = res.findings().iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, vec!["F-high", "F-crit"]);
        assert_eq!(res.merge_risk, 1);
    }

    #[test]
    fn explicit_protected_severity_in_filter_rule_is_rejected() {
        let filter = InDiffFilter::new();
        for protected in [Severity::High, Severity::Critical] {
            let rule = FilterRule::new(vec!["**".to_string()], "rules.yaml", 0, Source::Repo)
                .with_severities(vec![protected]);
            let ctx = FilterCtx::new().with_filter_rules(vec![rule]);
            let err = block_on(filter.filter(
                &ctx,
                answer_with(1, vec![finding("F1", "a.rs", Some(1), Severity::Low)]),
            ))
            .unwrap_err();
            assert_eq!(err.class(), "config");
            assert!(err.message().contains(protected.as_str()), "{err}");
        }
    }

    #[test]
    fn a_severity_list_narrows_a_drop_and_literal_separator_is_enforced() {
        let filter = InDiffFilter::new();
        let rules = vec![
            FilterRule::new(vec!["docs/*.md".to_string()], "rules.yaml", 0, Source::Repo)
                .with_severities(vec![Severity::Low]),
        ];
        let ctx = FilterCtx::new().with_filter_rules(rules);
        let answer = answer_with(
            2,
            vec![
                finding("F1", "docs/guide.md", Some(1), Severity::Low),
                finding("F2", "docs/guide.md", Some(2), Severity::Medium),
                // `*` does not cross `/` because literal_separator(true) is set.
                finding("F3", "docs/nested/guide.md", Some(3), Severity::Low),
            ],
        );
        let out = block_on(filter.filter(&ctx, answer)).unwrap();
        let res = out.result.unwrap();
        let ids: Vec<&str> = res.findings().iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, vec!["F2", "F3"]);
    }

    #[test]
    fn drop_rules_still_apply_when_diff_is_truncated() {
        let filter = InDiffFilter::new();
        let rule = FilterRule::new(vec!["vendor/**".to_string()], "rules.yaml", 0, Source::Repo);
        let diff = DiffLines::parse_unified_diff(SAMPLE_DIFF, true);
        let ctx = FilterCtx::new()
            .with_diff(diff)
            .with_filter_rules(vec![rule]);
        let answer = answer_with(
            1,
            vec![
                finding("F-vendor", "vendor/gen.rs", Some(1), Severity::Low),
                finding("F-other", "src/unseen.rs", Some(99), Severity::Low),
            ],
        );
        let out = block_on(filter.filter(&ctx, answer)).unwrap();
        let res = out.result.unwrap();
        let ids: Vec<&str> = res.findings().iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, vec!["F-other"]);
    }
}
