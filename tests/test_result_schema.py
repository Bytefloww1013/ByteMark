"""The shared result-block schema, the prompt example built from it, and the normalizer agree."""

from __future__ import annotations

import copy
import json
import tempfile
import unittest
from pathlib import Path

import jsonschema

from bytemark import run_opencode

SCHEMA = json.loads(run_opencode.RESULT_SCHEMA_PATH.read_text(encoding="utf-8"))
VALIDATOR = jsonschema.Draft202012Validator(SCHEMA)
SHELL_STATE_WORDS = ("shell", "bash", "sandbox")


def prompt_example() -> dict:
    """Return the result block that a real review prompt shows the model."""
    with tempfile.TemporaryDirectory() as tmp:
        route = Path(tmp) / "route.json"
        route.write_text(json.dumps({"primary_workflow": "general", "door": "two-way-door"}), encoding="utf-8")
        prompt = run_opencode.build_prompt(str(route), str(Path(tmp) / "iso"))
    return json.loads(run_opencode.extract_result_json(prompt))


class TestResultSchema(unittest.TestCase):
    def test_schema_file_is_a_valid_json_schema(self) -> None:
        jsonschema.Draft202012Validator.check_schema(SCHEMA)

    def test_prompt_shows_every_schema_example_and_the_schema_accepts_it(self) -> None:
        example = prompt_example()
        self.assertEqual(SCHEMA["examples"], [example])
        VALIDATOR.validate(example)

    def test_normalizer_accepts_the_prompt_example(self) -> None:
        for door in ("two-way-door", "one-way-door", "unspecified"):
            normalized = run_opencode.validate_and_normalize_result(json.dumps(prompt_example()), door)
            self.assertEqual(normalized["findings"][0]["id"], "F1")

    def test_example_and_schema_carry_no_schema_version_or_shell_state(self) -> None:
        for keys in (set(prompt_example()), set(SCHEMA["properties"])):
            self.assertNotIn("schema_version", keys)
            self.assertFalse([k for k in keys if any(word in k for word in SHELL_STATE_WORDS)], keys)
        with_version = dict(prompt_example(), schema_version=1)
        self.assertFalse(VALIDATOR.is_valid(with_version))

    def test_schema_rejects_a_missing_merge_risk(self) -> None:
        block = prompt_example()
        del block["merge_risk"]
        self.assertFalse(VALIDATOR.is_valid(block))

    def test_schema_rejects_an_unknown_finding_severity(self) -> None:
        for severity in ("none", "blocker", "HIGH", ""):
            block = prompt_example()
            block["findings"][0]["severity"] = severity
            self.assertFalse(VALIDATOR.is_valid(block), severity)
        for severity in ("low", "medium", "high", "critical"):
            block = prompt_example()
            block["findings"][0]["severity"] = severity
            self.assertTrue(VALIDATOR.is_valid(block), severity)

    def test_optional_finding_keys_may_be_left_out_or_given(self) -> None:
        optional = ("line", "end_line", "confidence", "evidence")
        self.assertEqual(
            set(SCHEMA["$defs"]["Finding"]["properties"]) - set(SCHEMA["$defs"]["Finding"]["required"]), set(optional)
        )
        bare = prompt_example()
        for key in optional:
            bare["findings"][0].pop(key, None)
        full = copy.deepcopy(bare)
        full["findings"][0].update({"line": 3, "end_line": 9, "confidence": "low", "evidence": ["a.py:3 returns None"]})
        for block in (bare, full):
            VALIDATOR.validate(block)
            run_opencode.validate_and_normalize_result(json.dumps(block), "two-way-door")

    def test_each_risk_factor_is_an_integer_from_1_to_5(self) -> None:
        block = prompt_example()
        for factor in ("blast_radius", "finding_severity", "reversibility", "verification", "scope_alignment"):
            for score in (0, 1, 2.5, 5, 6):
                with self.subTest(factor=factor, score=score):
                    block["risk_breakdown"] = {factor: score}
                    self.assertEqual(VALIDATOR.is_valid(block), score in (1, 5))

    def test_normalizer_accepts_a_minimal_clean_block_the_schema_accepts(self) -> None:
        block = {"merge_risk": 1, "max_severity": "none", "findings": []}
        VALIDATOR.validate(block)
        self.assertEqual(run_opencode.validate_and_normalize_result(json.dumps(block))["verdict"], "CLEAN")

    def test_normalizer_verdict_matches_shared_kernel_parity_table(self) -> None:
        table_path = Path(__file__).resolve().parent / "fixtures" / "verdict-parity.json"
        table = json.loads(table_path.read_text(encoding="utf-8"))
        rank = {"low": 1, "medium": 2, "high": 3, "critical": 4}
        names = {0: "none", 1: "low", 2: "medium", 3: "high", 4: "critical"}
        for case in table["cases"]:
            severities = case["severities"]
            highest = max((rank[severity] for severity in severities), default=0)
            block = {
                "merge_risk": case["merge_risk"],
                "max_severity": names[highest],
                "findings": [
                    {
                        "id": f"F-{index}",
                        "file": "src/lib.rs",
                        "line": 2,
                        "severity": severity,
                        "title": f"Finding {index}",
                        "summary": "Finding.",
                    }
                    for index, severity in enumerate(severities)
                ],
            }
            with self.subTest(case=case["name"]):
                normalized = run_opencode.validate_and_normalize_result(block, door="unspecified")
                self.assertEqual(normalized["max_severity"], names[highest])
                self.assertEqual(normalized["merge_risk"], case["expected_merge_risk"])
                self.assertEqual(normalized["verdict"], case["expected_verdict"])


if __name__ == "__main__":
    unittest.main()
