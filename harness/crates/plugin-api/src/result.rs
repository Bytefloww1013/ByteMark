//! The shared review-result policy: Merge Risk floors, guardrails, verdict and defaults.
//!
//! This module is pure and does not interpret a JSON Schema. A caller validates the raw result
//! block with `plugin_schema::validate_block` first, then calls [`normalize_result`].
//! [`reconcile_review_result`] applies the same severity and verdict helpers to a typed
//! [`ReviewResult`] after a filter changes its findings.

use serde_json::{Map, Value};

use crate::{Door, Finding, MaxSeverity, ReviewResult, Severity, ShellDenial, ShellState};

/// The highest proof step a shell-denied review can reach.
pub const DENIED_MAX_PROOF_STEP: u8 = 3;
/// The Merge Risk floor for an unproven one-way-door change when the shell is on.
pub const ONE_WAY_DOOR_FLOOR: u8 = 4;
/// The Merge Risk floor for an unproven one-way-door change when the shell is denied.
pub const DENIED_ONE_WAY_DOOR_FLOOR: u8 = 3;

/// The rank of a [`Severity`], where `low` is 1 and `critical` is 4.
pub fn severity_rank(severity: Severity) -> u8 {
    match severity {
        Severity::Low => 1,
        Severity::Medium => 2,
        Severity::High => 3,
        Severity::Critical => 4,
    }
}

/// The [`MaxSeverity`] for a rank, where `none` is 0 and `critical` is 4.
pub fn max_severity_from_rank(rank: u8) -> MaxSeverity {
    match rank {
        0 => MaxSeverity::None,
        1 => MaxSeverity::Low,
        2 => MaxSeverity::Medium,
        3 => MaxSeverity::High,
        _ => MaxSeverity::Critical,
    }
}

/// The canonical lowercase name of a [`MaxSeverity`].
pub fn max_severity_name(severity: MaxSeverity) -> &'static str {
    match severity {
        MaxSeverity::None => "none",
        MaxSeverity::Low => "low",
        MaxSeverity::Medium => "medium",
        MaxSeverity::High => "high",
        MaxSeverity::Critical => "critical",
    }
}

/// The Merge Risk floor for a maximum severity: `critical` floors to 5, `high` to 4, else 1.
pub fn severity_floor(severity: MaxSeverity) -> u8 {
    match severity {
        MaxSeverity::Critical => 5,
        MaxSeverity::High => 4,
        _ => 1,
    }
}

/// The `risk_breakdown.finding_severity` factor for a maximum severity, from 1 to 5.
pub fn finding_severity_factor(severity: MaxSeverity) -> u64 {
    match severity {
        MaxSeverity::Critical => 5,
        MaxSeverity::High => 4,
        MaxSeverity::Medium => 3,
        MaxSeverity::Low => 2,
        MaxSeverity::None => 1,
    }
}

/// The verdict for a final Merge Risk and whether findings remain.
pub fn verdict_for(risk: u8, has_findings: bool) -> &'static str {
    if risk >= 5 {
        "BLOCK"
    } else if risk >= 4 {
        "FIX_BEFORE_MERGE"
    } else if risk == 3 {
        "MERGE_WITH_CAUTION"
    } else if has_findings {
        "MERGE_WITH_NOTES"
    } else {
        "CLEAN"
    }
}

/// The phrase that explains why the shell was denied.
pub fn denial_cause(denial: ShellDenial) -> &'static str {
    match denial {
        ShellDenial::Operator => "the operator turned the shell off",
        ShellDenial::RepoConfig => "repo config turned the shell off",
        ShellDenial::Sandbox => "the shell sandbox could not start",
    }
}

/// The highest severity in a slice of typed findings, or `none` when it is empty.
pub fn max_finding_severity(findings: &[Finding]) -> MaxSeverity {
    let rank = findings
        .iter()
        .map(|finding| severity_rank(finding.severity))
        .max()
        .unwrap_or(0);
    max_severity_from_rank(rank)
}

/// Parses a JSON proof step as an integer, accepting integral floats and rejecting booleans,
/// strings, null and non-finite values.
pub fn parse_proof_step(value: &Value) -> Option<i64> {
    let Value::Number(number) = value else {
        return None;
    };
    if let Some(value) = number.as_i64() {
        return Some(value);
    }
    if let Some(value) = number.as_u64() {
        return i64::try_from(value).ok();
    }
    parse_proof_step_f64(number.as_f64()?)
}

fn parse_proof_step_f64(value: f64) -> Option<i64> {
    if value.is_finite() && value.fract() == 0.0 {
        Some(value as i64)
    } else {
        None
    }
}

fn proof_step_number(value: Option<&Value>) -> Option<i64> {
    value.and_then(parse_proof_step)
}

fn normalized_proof_step(parsed: Option<i64>, shell: ShellState) -> (u8, bool) {
    let mut step = parsed
        .filter(|step| (1..=5).contains(step))
        .map_or(1, |step| step as u8);
    let mut capped = false;
    if shell != ShellState::On && step > DENIED_MAX_PROOF_STEP {
        step = DENIED_MAX_PROOF_STEP;
        capped = true;
    }
    (step, capped)
}

fn parse_merge_risk(value: Option<&Value>) -> Option<u8> {
    let Some(Value::Number(number)) = value else {
        return None;
    };
    if let Some(risk) = number.as_i64() {
        return u8::try_from(risk)
            .ok()
            .filter(|risk| (1..=5).contains(risk));
    }
    if let Some(risk) = number.as_u64() {
        return u8::try_from(risk)
            .ok()
            .filter(|risk| (1..=5).contains(risk));
    }
    let risk = number.as_f64()?;
    if risk.is_finite() && risk.fract() == 0.0 && (1.0..=5.0).contains(&risk) {
        return Some(risk as u8);
    }
    None
}

fn severity_rank_named(name: &str) -> Result<u8, String> {
    let lowered = name.to_ascii_lowercase();
    match lowered.as_str() {
        "none" => Ok(0),
        "low" => Ok(1),
        "medium" => Ok(2),
        "high" => Ok(3),
        "critical" => Ok(4),
        _ => Err(format!("invalid severity: {lowered}")),
    }
}

fn is_falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(value) => !value,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(value) => value.is_empty(),
        Value::Array(values) => values.is_empty(),
        Value::Object(values) => values.is_empty(),
    }
}

fn finding_severity_rank(finding: &Value) -> Result<u8, String> {
    let raw = finding
        .as_object()
        .and_then(|object| object.get("severity"));
    let Some(raw) = raw.filter(|value| !is_falsy(value)) else {
        return Ok(1);
    };
    let Value::String(name) = raw else {
        return Err(format!("invalid severity: {raw}"));
    };
    severity_rank_named(name)
}

fn declared_severity_rank(value: Option<&Value>) -> Result<u8, String> {
    let Some(raw) = value.filter(|value| !is_falsy(value)) else {
        return Ok(0);
    };
    let Value::String(name) = raw else {
        return Err(format!("invalid severity: {raw}"));
    };
    severity_rank_named(name)
}

fn array_or_empty(object: &Map<String, Value>, key: &str) -> Value {
    match object.get(key) {
        Some(value) if !value.is_null() => value.clone(),
        _ => Value::Array(Vec::new()),
    }
}

/// Validates and normalizes one result block. The input must first pass the shared result-block
/// schema. The output keeps the input keys and sets `merge_risk`, `raw_merge_risk`,
/// `max_severity`, `verdict`, `blast_radius`, `risk_breakdown`, the list defaults and
/// `guardrail_notes`, following the Action's result policy.
pub fn normalize_result(block: &Value, door: Door, shell: ShellState) -> Result<Value, String> {
    let Some(object) = block.as_object() else {
        return Err("result must be a JSON object".to_string());
    };
    let raw_risk =
        parse_merge_risk(object.get("merge_risk")).ok_or("merge_risk must be an integer 1..5")?;

    let empty_findings = Vec::new();
    let findings: &[Value] = match object.get("findings") {
        None | Some(Value::Null) => &empty_findings,
        Some(Value::Array(items)) => items,
        Some(_) => return Err("findings must be a list".to_string()),
    };

    let mut computed_rank = 0;
    for finding in findings {
        computed_rank = computed_rank.max(finding_severity_rank(finding)?);
    }
    let declared_rank = declared_severity_rank(object.get("max_severity"))?;
    let effective_severity = max_severity_from_rank(computed_rank.max(declared_rank));

    let empty_map = Map::new();
    let blast = object
        .get("blast_radius")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let reach = match blast.get("reach") {
        Some(value) if !value.is_null() => value.clone(),
        _ => Value::String("unknown".to_string()),
    };
    let safety_fact = match blast.get("safety_fact") {
        Some(value) if !value.is_null() => value.clone(),
        _ => Value::String("unproven".to_string()),
    };
    let (proof_step, capped) =
        normalized_proof_step(proof_step_number(blast.get("proof_step")), shell);
    let proven =
        matches!(blast.get("proven"), Some(Value::Bool(true))) && (4..=5).contains(&proof_step);

    let mut notes = Vec::new();
    if capped {
        notes.push(format!(
            "Capped the Blast Radius proof step at {DENIED_MAX_PROOF_STEP} because bash was denied for this review."
        ));
    }

    let mut risk = raw_risk;
    match effective_severity {
        MaxSeverity::Critical if risk < 5 => {
            risk = 5;
            notes.push(
                "Raised Merge Risk to 5 because a critical finding was confirmed.".to_string(),
            );
        }
        MaxSeverity::High if risk < 4 => {
            risk = 4;
            notes.push(
                "Raised Merge Risk to 4 because a high-severity finding was confirmed.".to_string(),
            );
        }
        _ => {}
    }

    if door == Door::OneWayDoor && !proven {
        let door_floor = if shell == ShellState::On {
            ONE_WAY_DOOR_FLOOR
        } else {
            DENIED_ONE_WAY_DOOR_FLOOR
        };
        let mut reasons = Vec::new();
        if risk < door_floor {
            risk = door_floor;
            reasons.push(format!(
                "Raised Merge Risk to {risk} because this one-way-door change has an unproven Blast Radius safety fact."
            ));
        }
        if let Some(denial) = shell.reason() {
            reasons.push(format!(
                "The proof could not run because {}.",
                denial_cause(denial)
            ));
        }
        if !reasons.is_empty() {
            notes.push(reasons.join(" "));
        }
    }

    let verdict = verdict_for(risk, !findings.is_empty());

    let mut normalized = object.clone();
    normalized.insert("merge_risk".to_string(), Value::from(risk));
    normalized.insert("raw_merge_risk".to_string(), Value::from(raw_risk));
    normalized.insert(
        "max_severity".to_string(),
        Value::String(max_severity_name(effective_severity).to_string()),
    );
    normalized.insert("verdict".to_string(), Value::String(verdict.to_string()));
    let mut blast_out = Map::new();
    blast_out.insert("reach".to_string(), reach);
    blast_out.insert("safety_fact".to_string(), safety_fact);
    blast_out.insert("proof_step".to_string(), Value::from(proof_step));
    blast_out.insert("proven".to_string(), Value::Bool(proven));
    normalized.insert("blast_radius".to_string(), Value::Object(blast_out));
    normalized.insert(
        "risk_breakdown".to_string(),
        match object.get("risk_breakdown") {
            Some(value) if !value.is_null() => value.clone(),
            _ => Value::Object(Map::new()),
        },
    );
    normalized.insert("findings".to_string(), Value::Array(findings.to_vec()));
    normalized.insert(
        "resolved_findings".to_string(),
        array_or_empty(object, "resolved_findings"),
    );
    normalized.insert("cleared".to_string(), array_or_empty(object, "cleared"));
    normalized.insert(
        "not_checked".to_string(),
        array_or_empty(object, "not_checked"),
    );
    normalized.insert(
        "guardrail_notes".to_string(),
        Value::Array(notes.into_iter().map(Value::String).collect()),
    );
    Ok(Value::Object(normalized))
}

/// Recomputes `max_severity`, `risk_breakdown.finding_severity` and `verdict` of a typed
/// [`ReviewResult`] from its findings. `max_severity` comes from the findings only,
/// `merge_risk` stays as reported, and the verdict applies the severity floor to that risk.
pub fn reconcile_review_result(result: &mut ReviewResult) {
    let severity = max_finding_severity(result.findings());
    result.max_severity = Some(severity);
    if let Some(risk_breakdown) = result.risk_breakdown.as_mut() {
        risk_breakdown.insert(
            "finding_severity".to_string(),
            Value::from(finding_severity_factor(severity)),
        );
    }
    let risk = result.merge_risk.max(severity_floor(severity));
    result.verdict = Some(verdict_for(risk, !result.findings().is_empty()).to_string());
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    use super::*;
    use crate::Finding;

    #[derive(Deserialize)]
    struct ParityFile {
        cases: Vec<ParityCase>,
    }

    #[derive(Deserialize)]
    struct ParityCase {
        name: String,
        merge_risk: u8,
        severities: Vec<String>,
        expected_merge_risk: u8,
        expected_verdict: String,
    }

    fn block_with(merge_risk: u8, findings: Vec<Value>) -> Value {
        json!({"merge_risk": merge_risk, "findings": findings})
    }

    #[test]
    fn verdict_parity_table_matches_the_shared_policy() {
        let fixture: ParityFile = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/verdict-parity.json"
        ))
        .unwrap();
        for case in fixture.cases {
            let findings: Vec<Value> = case
                .severities
                .iter()
                .enumerate()
                .map(|(index, severity)| {
                    json!({
                        "id": format!("F{}", index + 1),
                        "file": "a.rs",
                        "line": 1,
                        "severity": severity,
                        "title": "T",
                        "summary": "S."
                    })
                })
                .collect();
            let block = block_with(case.merge_risk, findings);
            let normalized = normalize_result(&block, Door::Unspecified, ShellState::On).unwrap();
            assert_eq!(
                normalized["merge_risk"], case.expected_merge_risk,
                "{}",
                case.name
            );
            assert_eq!(
                normalized["verdict"], case.expected_verdict,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn shell_on_one_way_door_floors_at_four_and_keeps_proof_step() {
        let block = json!({
            "merge_risk": 1,
            "blast_radius": {
                "reach": "contract-or-data",
                "safety_fact": "Claimed only.",
                "proof_step": 2,
                "proven": false
            },
            "findings": []
        });
        let normalized = normalize_result(&block, Door::OneWayDoor, ShellState::On).unwrap();
        assert_eq!(normalized["merge_risk"], 4);
        assert_eq!(normalized["raw_merge_risk"], 1);
        assert_eq!(normalized["verdict"], "FIX_BEFORE_MERGE");
        assert_eq!(normalized["blast_radius"]["proof_step"], 2);
        assert_eq!(normalized["blast_radius"]["proven"], false);
        assert_eq!(
            normalized["guardrail_notes"],
            json!([
                "Raised Merge Risk to 4 because this one-way-door change has an unproven Blast Radius safety fact."
            ])
        );
    }

    #[test]
    fn a_proven_one_way_door_has_no_floor_or_note() {
        let block = json!({
            "merge_risk": 1,
            "blast_radius": {
                "proof_step": 4,
                "proven": true
            },
            "findings": []
        });
        let normalized = normalize_result(&block, Door::OneWayDoor, ShellState::On).unwrap();
        assert_eq!(normalized["merge_risk"], 1);
        assert_eq!(normalized["verdict"], "CLEAN");
        assert_eq!(normalized["blast_radius"]["proven"], true);
        assert_eq!(normalized["guardrail_notes"], json!([]));
    }

    #[test]
    fn shell_denied_caps_proof_step_and_floors_one_way_door_at_three() {
        for (denial, cause) in [
            (ShellDenial::Operator, "the operator turned the shell off"),
            (ShellDenial::RepoConfig, "repo config turned the shell off"),
            (ShellDenial::Sandbox, "the shell sandbox could not start"),
        ] {
            let block = json!({
                "merge_risk": 1,
                "blast_radius": {
                    "reach": "contract-or-data",
                    "safety_fact": "Claimed only.",
                    "proof_step": 5,
                    "proven": true
                },
                "findings": []
            });
            let normalized =
                normalize_result(&block, Door::OneWayDoor, ShellState::Denied(denial)).unwrap();
            assert_eq!(normalized["merge_risk"], 3, "{cause}");
            assert_eq!(normalized["raw_merge_risk"], 1, "{cause}");
            assert_eq!(normalized["verdict"], "MERGE_WITH_CAUTION", "{cause}");
            assert_eq!(normalized["blast_radius"]["proof_step"], 3, "{cause}");
            assert_eq!(normalized["blast_radius"]["proven"], false, "{cause}");
            assert_eq!(
                normalized["guardrail_notes"],
                json!([
                    "Capped the Blast Radius proof step at 3 because bash was denied for this review.",
                    format!(
                        "Raised Merge Risk to 3 because this one-way-door change has an unproven Blast Radius safety fact. The proof could not run because {cause}."
                    )
                ]),
                "{cause}"
            );
        }
    }

    #[test]
    fn shell_denied_caps_proof_step_above_three_only() {
        for (step, expected_step, expected_notes) in [(2, 2, 0), (3, 3, 0), (4, 3, 1), (5, 3, 1)] {
            let block = json!({
                "merge_risk": 2,
                "blast_radius": {"proof_step": step, "proven": true},
                "findings": []
            });
            let normalized = normalize_result(
                &block,
                Door::TwoWayDoor,
                ShellState::Denied(ShellDenial::Operator),
            )
            .unwrap();
            assert_eq!(normalized["blast_radius"]["proof_step"], expected_step);
            assert_eq!(normalized["blast_radius"]["proven"], false);
            assert_eq!(
                normalized["guardrail_notes"].as_array().unwrap().len(),
                expected_notes,
                "step {step}"
            );
        }
    }

    #[test]
    fn two_way_door_shell_denied_gets_no_door_note() {
        let block = json!({
            "merge_risk": 1,
            "blast_radius": {"proof_step": 2, "proven": false},
            "findings": []
        });
        let normalized = normalize_result(
            &block,
            Door::TwoWayDoor,
            ShellState::Denied(ShellDenial::Operator),
        )
        .unwrap();
        assert_eq!(normalized["merge_risk"], 1);
        assert_eq!(normalized["verdict"], "CLEAN");
        assert_eq!(normalized["guardrail_notes"], json!([]));
    }

    #[test]
    fn notes_keep_cap_severity_and_door_order() {
        let block = json!({
            "merge_risk": 1,
            "blast_radius": {"proof_step": 5, "proven": true},
            "findings": [{
                "id": "F1",
                "file": "a.rs",
                "line": 1,
                "severity": "critical",
                "title": "T",
                "summary": "S."
            }]
        });
        let normalized = normalize_result(
            &block,
            Door::OneWayDoor,
            ShellState::Denied(ShellDenial::RepoConfig),
        )
        .unwrap();
        assert_eq!(normalized["merge_risk"], 5);
        assert_eq!(normalized["max_severity"], "critical");
        assert_eq!(
            normalized["guardrail_notes"],
            json!([
                "Capped the Blast Radius proof step at 3 because bash was denied for this review.",
                "Raised Merge Risk to 5 because a critical finding was confirmed.",
                "The proof could not run because repo config turned the shell off."
            ])
        );
    }

    #[test]
    fn a_high_finding_and_declared_severity_both_apply_their_floors() {
        let high = json!({
            "merge_risk": 1,
            "max_severity": "low",
            "findings": [{
                "id": "F1",
                "file": "a.rs",
                "line": 1,
                "severity": "high",
                "title": "T",
                "summary": "S."
            }]
        });
        let normalized = normalize_result(&high, Door::Unspecified, ShellState::On).unwrap();
        assert_eq!(normalized["merge_risk"], 4);
        assert_eq!(normalized["max_severity"], "high");
        assert_eq!(
            normalized["guardrail_notes"],
            json!(["Raised Merge Risk to 4 because a high-severity finding was confirmed."])
        );

        let declared = json!({"merge_risk": 1, "max_severity": "critical", "findings": []});
        let normalized = normalize_result(&declared, Door::Unspecified, ShellState::On).unwrap();
        assert_eq!(normalized["merge_risk"], 5);
        assert_eq!(normalized["raw_merge_risk"], 1);
        assert_eq!(normalized["max_severity"], "critical");
        assert_eq!(normalized["verdict"], "BLOCK");
        assert_eq!(
            normalized["guardrail_notes"],
            json!(["Raised Merge Risk to 5 because a critical finding was confirmed."])
        );
    }

    #[test]
    fn missing_lists_and_blast_radius_get_defaults() {
        let block = json!({"merge_risk": 1});
        let normalized = normalize_result(&block, Door::Unspecified, ShellState::On).unwrap();
        assert_eq!(normalized["raw_merge_risk"], 1);
        assert_eq!(normalized["max_severity"], "none");
        assert_eq!(normalized["verdict"], "CLEAN");
        assert_eq!(
            normalized["blast_radius"],
            json!({
                "reach": "unknown",
                "safety_fact": "unproven",
                "proof_step": 1,
                "proven": false
            })
        );
        assert_eq!(normalized["risk_breakdown"], json!({}));
        assert_eq!(normalized["findings"], json!([]));
        assert_eq!(normalized["resolved_findings"], json!([]));
        assert_eq!(normalized["cleared"], json!([]));
        assert_eq!(normalized["not_checked"], json!([]));
        assert_eq!(normalized["guardrail_notes"], json!([]));

        let nulls = json!({
            "merge_risk": 2,
            "blast_radius": null,
            "risk_breakdown": null,
            "findings": null,
            "resolved_findings": null,
            "cleared": null,
            "not_checked": null
        });
        let normalized = normalize_result(&nulls, Door::Unspecified, ShellState::On).unwrap();
        assert_eq!(normalized["risk_breakdown"], json!({}));
        assert_eq!(normalized["findings"], json!([]));
        assert_eq!(normalized["resolved_findings"], json!([]));
        assert_eq!(normalized["cleared"], json!([]));
        assert_eq!(normalized["not_checked"], json!([]));
    }

    #[test]
    fn proof_step_three_point_five_string_bool_null_inf_and_nan_normalize_to_one() {
        for raw in [
            json!(3.5),
            json!("4"),
            json!(true),
            Value::Null,
            json!(4.5),
            json!(0),
            json!(-1),
            json!(6),
            json!(1e9),
        ] {
            let block = json!({
                "merge_risk": 2,
                "blast_radius": {"proof_step": raw},
                "findings": []
            });
            let normalized = normalize_result(&block, Door::OneWayDoor, ShellState::On).unwrap();
            assert_eq!(normalized["blast_radius"]["proof_step"], 1, "raw {raw}");
            assert_eq!(normalized["blast_radius"]["proven"], false);
        }
        assert_eq!(parse_proof_step_f64(f64::INFINITY), None);
        assert_eq!(parse_proof_step_f64(f64::NEG_INFINITY), None);
        assert_eq!(parse_proof_step_f64(f64::NAN), None);
        for raw in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
            assert_eq!(
                normalized_proof_step(parse_proof_step_f64(raw), ShellState::On).0,
                1
            );
        }
        for raw in [json!(4.0), json!(5.0), json!(4), json!(5)] {
            let expected_step = raw.as_f64().unwrap() as u8;
            let block = json!({
                "merge_risk": 2,
                "blast_radius": {"proof_step": raw, "proven": true},
                "findings": []
            });
            let normalized = normalize_result(&block, Door::OneWayDoor, ShellState::On).unwrap();
            assert_eq!(normalized["blast_radius"]["proof_step"], expected_step);
            assert_eq!(normalized["blast_radius"]["proven"], true);
            assert_eq!(normalized["merge_risk"], 2);
        }
    }

    #[test]
    fn reconcile_review_result_keeps_kernel_claims() {
        let mut result = ReviewResult::new(2);
        result.max_severity = Some(MaxSeverity::High);
        result.verdict = Some("CUSTOM".to_string());
        result.risk_breakdown = Some(
            [("finding_severity".to_string(), json!(4))]
                .into_iter()
                .collect(),
        );
        result.findings = Some(vec![Finding::new(
            "F1",
            "a.rs",
            Severity::Medium,
            "Med",
            "Med.",
        )]);
        reconcile_review_result(&mut result);
        assert_eq!(result.merge_risk, 2);
        assert_eq!(result.max_severity, Some(MaxSeverity::Medium));
        assert_eq!(result.verdict.as_deref(), Some("MERGE_WITH_NOTES"));
        assert_eq!(
            result.risk_breakdown.as_ref().unwrap()["finding_severity"],
            3
        );

        let mut high = ReviewResult::new(2);
        high.findings = Some(vec![Finding::new(
            "F1",
            "a.rs",
            Severity::High,
            "High",
            "High.",
        )]);
        reconcile_review_result(&mut high);
        assert_eq!(high.merge_risk, 2);
        assert_eq!(high.max_severity, Some(MaxSeverity::High));
        assert_eq!(high.verdict.as_deref(), Some("FIX_BEFORE_MERGE"));

        let mut empty = ReviewResult::new(2);
        empty.findings = Some(Vec::new());
        reconcile_review_result(&mut empty);
        assert_eq!(empty.merge_risk, 2);
        assert_eq!(empty.max_severity, Some(MaxSeverity::None));
        assert_eq!(empty.verdict.as_deref(), Some("CLEAN"));
        assert!(empty.risk_breakdown.is_none());
    }
}
