"""Unit tests for the token shapes that `collect_logs.redact_text` hides in uploaded run logs.

`redact_text` and the trace converter share one set of token rules (`bytemark/token_shapes.py`), so every
row of `tests/fixtures/run_trace/redaction-cases.json` runs through `redact_text` too, with `***` as the
marker. A log differs from a trace in two rules only: after a private key label, a log hides each run of
key text and keeps the labels and the rest, and a GitHub token is hidden after any character. Tokens and
key labels are built at run time, so this file holds no token-shaped literal.
"""

from __future__ import annotations

import base64
import hashlib
import itertools
import json
import re
import string
import sys
import tempfile
import unittest
import urllib.parse
from pathlib import Path

from bytemark import collect_logs, run_trace
from tests.test_run_trace import load_redaction_cases

# Other units than the shared table uses, so a keep row there never holds one of these.
GHP = "gh" + "p_" + "Kt4" * 8
GITHUB_PAT = "github" + "_pat_" + "Rw5" * 8 + "_" + "Pq6" * 20
SK = "sk" + "-ant-api03-" + "Vb8" * 14
AKIA = "AK" + "IA" + "M3" * 8
RSA_BEGIN = "-----BEGIN RSA PRIV" + "ATE KEY-----"
RSA_END = "-----END RSA PRIV" + "ATE KEY-----"
EC_BEGIN = "-----BEGIN EC PRIV" + "ATE KEY-----"
EC_END = "-----END EC PRIV" + "ATE KEY-----"
SSH_BEGIN = "-----BEGIN OPENSSH PRIV" + "ATE KEY-----"
SSH_END = "-----END OPENSSH PRIV" + "ATE KEY-----"
PGP_BEGIN = "-----BEGIN PGP PRIV" + "ATE KEY BLOCK-----"
PGP_END = "-----END PGP PRIV" + "ATE KEY BLOCK-----"
WIDE_BEGIN = "-----BEGIN " + "\u00e9" * 20 + " PRIV" + "ATE KEY-----"
WIDE_END = "-----END " + "\u00e9" * 20 + " PRIV" + "ATE KEY-----"
CERT_BEGIN = "-----BEGIN CERTIFICATE-----"
CERT_END = "-----END CERTIFICATE-----"
# 64 base64 characters a line, as OpenSSL writes a key, with `+`, `/` and `=` in it.
KEY_LINES = [base64.b64encode(bytes(range(256)) * 2)[i : i + 64].decode() for i in range(0, 684, 64)]
KEY = "\n".join([RSA_BEGIN, *KEY_LINES, RSA_END])
HIDDEN_KEY = "\n".join([RSA_BEGIN, *["***"] * len(KEY_LINES), RSA_END])  # KEY in a log
SHA1 = hashlib.sha1(b"a made-up commit").hexdigest()
SHA256 = hashlib.sha256(b"a made-up file").hexdigest()
BETWEEN = "NORMAL_LOG_LINE_BETWEEN_TWO_KEYS_keep_me"


def run(size: int, tail: str = "") -> str:
    """A run of `size` key characters: letters that are not hex digits, then `tail`."""
    return ("Kq" * size)[: size - len(tail)] + tail


LONG = run(40, "7")  # a run that is key text and starts the reach again
SHORT = run(16, "7")  # the shortest run that is key text

# The rows whose log result differs from the trace result, with the log result. After a private key
# label, a log hides each run of key text and keeps the labels and the rest.
_SSH_IN_JSON = f"{SSH_BEGIN}\\n***\\n***\\n{SSH_END}"
LOG_RESULTS = {
    "pem-private-key-block": f"{SSH_BEGIN}\n***\n{SSH_END} after",
    # `MIIE` is too short to be key text, and no END label follows.
    "pem-private-key-cut-by-the-bound": f"{RSA_BEGIN}\\nMIIE cut by the bound",
    **{f"pem-after-escaped-{e}": f'{{"key":"x\\{e}{_SSH_IN_JSON}\\n","id":1}}' for e in ("n", "t", "r", "b", "f", "u00e9")},
    "pem-after-literal-backslash-n": f'{{"key":"x\\\\n{_SSH_IN_JSON}","id":1}}',
    "pgp-private-key-block": f"{PGP_BEGIN}\n***: ***\n\n***\n{PGP_END} after",
    "pem-label-of-wide-characters": f"{WIDE_BEGIN}\n***\n{WIDE_END} after",
    # The log rule before #233 hid these, and a log can hold `\x1b[32mghp_...` or `%3Dghp_...`.
    "ghp-after-a-letter": "x***",
    "ghp-inside-a-word": "not***",
}


def redact(text: str, env: dict[str, str] | None = None) -> str:
    return collect_logs.redact_text(text, env=env or {})


def nest(value: object, depth: int) -> str:
    """`value` as JSON, inside `depth - 1` more JSON strings."""
    text = json.dumps(value)
    for _ in range(depth - 1):
        text = json.dumps({"i": text})
    return text


def unnest(text: str, depth: int) -> object:
    for _ in range(depth - 1):
        text = json.loads(text)["i"]
    return json.loads(text)


def strings(value: object) -> list[str]:
    """Every string in a decoded JSON value, keys included."""
    if isinstance(value, str):
        return [value]
    if isinstance(value, dict):
        return [s for key, item in value.items() for s in (key, *strings(item))]
    if isinstance(value, list):
        return [s for item in value for s in strings(item)]
    return []


class TestSharedTableInALog(unittest.TestCase):
    def test_every_row_of_the_shared_table_gives_its_result_with_the_log_marker(self) -> None:
        cases = load_redaction_cases()
        self.assertLessEqual(set(LOG_RESULTS), {case["id"] for case in cases})
        for case in cases:
            with self.subTest(case=case["id"]):
                want = case["text"] if case["kind"] == "keep" else case["want"].replace(run_trace.REDACTED, "***")
                want = LOG_RESULTS.get(case["id"], want)
                self.assertEqual(redact(case["text"]), want)

    def test_secret_values_are_hidden_before_the_token_shapes(self) -> None:
        # The value holds a token shape. Hidden first, the whole value goes; hidden last, its ends would stay.
        secret = "pw:" + GHP + "!tail"
        self.assertEqual(redact(f"value={secret} end", {"DEPLOY_TOKEN": secret}), "value=*** end")
        encoded = json.dumps({"v": secret})
        self.assertEqual(redact(encoded, {"DEPLOY_TOKEN": secret}), '{"v": "***"}')


class TestGitHubTokensInALog(unittest.TestCase):
    # The rule `redact_text` used before the shared rules, kept here as the floor a log must still meet.
    EARLIER_RULE = re.compile(r"gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]+")

    def test_a_log_hides_every_full_length_github_token_the_earlier_rule_hid(self) -> None:
        tokens = [GHP, GHP[:24], *(GHP.replace("p_", c + "_", 1) for c in "ousr"), GITHUB_PAT, GITHUB_PAT[:32], GITHUB_PAT[:33]]
        befores = ["", "\\n", "\\\\n", "\\u00e9", "%20", "%3D", "\x1b[32m", "\u00e9", *string.printable]
        for token in tokens:
            for before in befores:
                for after in ("", " ", "_x", "-", "\u00e9"):
                    text = f"{before}{token}{after}"
                    if token in self.EARLIER_RULE.sub("***", text):
                        continue
                    pat_run = re.match(r"[A-Za-z0-9_]*", text[len(before) + 11 :])[0]
                    short_pat = token.startswith("github_pat_") and len(pat_run) < 22
                    with self.subTest(text=text):
                        if short_pat:
                            # `github-pat-one-short` keeps it: a real token is longer.
                            self.assertEqual(redact(text), text)
                        else:
                            self.assertNotIn(token, redact(text))

    def test_a_github_token_inside_a_word_is_hidden_in_a_log_only(self) -> None:
        for before in "7_-mD":
            for token in (GHP, GITHUB_PAT):
                with self.subTest(before=before, token=token[:4]):
                    self.assertEqual(redact(f"x{before}{token} end"), f"x{before}*** end")
                    self.assertEqual(run_trace.redact(f"x{before}{token} end"), f"x{before}{token} end")

    def test_other_shapes_after_a_hyphen_still_need_a_word_start(self) -> None:
        for text in (f"my-{SK}", f"1{AKIA}"):
            with self.subTest(text=text[:6]):
                self.assertEqual(redact(text), text)


class TestKeyRunsInALog(unittest.TestCase):
    """After a private key label, a log hides each run of key text. One test per rule, at its boundary."""

    def test_a_key_keeps_its_labels_and_each_run_becomes_one_marker(self) -> None:
        text = f"cat deploy.pem\n{KEY}\nexit 0"
        want = f"cat deploy.pem\n{HIDDEN_KEY}\nexit 0"
        self.assertEqual(redact(text), want)
        self.assertEqual(redact(text.replace("\n", "\r\n")), want.replace("\n", "\r\n"))
        for depth in (1, 2, 3):
            with self.subTest(depth=depth):
                self.assertEqual(unnest(redact(nest({"output": text, "id": 1}, depth)), depth), {"output": want, "id": 1})
        # `echo $KEY` without quotes puts the key on one line, and base64 can follow the dashes.
        self.assertEqual(redact(" ".join(KEY.splitlines())), " ".join(HIDDEN_KEY.splitlines()))
        self.assertEqual(redact(f"key {RSA_BEGIN}{''.join(KEY_LINES)}{RSA_END} end"), f"key {RSA_BEGIN}***{RSA_END} end")

    def test_a_run_counts_when_it_starts_within_512_characters_after_the_label(self) -> None:
        for gap, want in ((511, "***"), (512, SHORT)):
            with self.subTest(gap=gap):
                self.assertEqual(redact(f"{RSA_BEGIN}{' ' * gap}{SHORT} end"), f"{RSA_BEGIN}{' ' * gap}{want} end")
        # A run or a label that starts in time is read whole, also when character 512 splits its `\\/`.
        half = "Kq7Kq7Kq"  # alone, too short to be key text
        self.assertEqual(redact(f"{RSA_BEGIN}{' ' * 503}{half}\\/{half} end"), f"{RSA_BEGIN}{' ' * 503}*** end")
        text = f"{RSA_BEGIN}\n{LONG}{' ' * 507}note{RSA_END}"
        self.assertEqual(redact(text), f"{RSA_BEGIN}\n***{' ' * 507}***{RSA_END}")

    def test_each_run_of_40_starts_the_512_characters_again(self) -> None:
        # The second run starts past the 512 characters after the label, so only the first run can reach it.
        for size, gap, hidden in ((40, 511, True), (40, 512, False), (39, 511, False)):
            text = f"{RSA_BEGIN}\n{run(size, '7')}{' ' * gap}{SHORT} end"
            want = f"{RSA_BEGIN}\n***{' ' * gap}{'***' if hidden else SHORT} end"
            with self.subTest(size=size, gap=gap):
                self.assertEqual(redact(text), want)

    def test_a_shorter_run_of_key_text_adds_64_characters(self) -> None:
        # The first run ends at character 511, so only that run can reach the second one.
        for gap, want in ((63, "***"), (64, SHORT)):
            with self.subTest(gap=gap):
                text = f"{RSA_BEGIN}{' ' * 495}{SHORT}{' ' * gap}"
                self.assertEqual(redact(f"{text}{SHORT} end"), f"{text.replace(SHORT, '***')}{want} end")
        # Right after the label, 64 characters would end before the 512 do, so the 512 still count.
        self.assertEqual(redact(f"{RSA_BEGIN}\n{SHORT}{' ' * 100}{SHORT} end"), f"{RSA_BEGIN}\n***{' ' * 100}*** end")

    def test_a_key_in_lines_of_16_to_39_characters_is_hidden_to_its_end(self) -> None:
        body = "".join(KEY_LINES)
        for width in (16, 20, 32, 39):
            lines = [body[i : i + width] for i in range(0, len(body), width)]
            text = "\n".join([RSA_BEGIN, *lines, RSA_END])
            want = "\n".join([RSA_BEGIN, *["***"] * len(lines), RSA_END])
            with self.subTest(width=width):
                self.assertEqual(redact(text), want)
                self.assertEqual(json.loads(redact(json.dumps({"k": text}))), {"k": want})

    def test_any_begin_or_end_label_and_a_bytemark_review_line_stop_the_scan(self) -> None:
        # `word` is no key text, so only an END label that the scan reaches hides it.
        want = {
            CERT_BEGIN: f"{RSA_BEGIN}\n***\nword\n{CERT_BEGIN} {SHORT}\nnote\n{RSA_END}",
            CERT_END: f"{RSA_BEGIN}\n***\nword\n{CERT_END} {SHORT}\nnote\n{RSA_END}",
            "bytemark-review: warning:": f"{RSA_BEGIN}\n***\nword\nbytemark-review: warning: {SHORT}\nnote\n{RSA_END}",
            # A private BEGIN label starts a scan of its own.
            EC_BEGIN: f"{RSA_BEGIN}\n***\nword\n{EC_BEGIN} ***\n***\n{RSA_END}",
            RSA_END: f"{RSA_BEGIN}\n***\n***\n{RSA_END} {SHORT}\nnote\n{RSA_END}",
        }
        for stop, result in want.items():
            # A backslash right before a label, as in `\n-----END` in JSON, does not hide the label.
            for before in ("", "\\") if stop.startswith("-") else ("",):
                text = f"{RSA_BEGIN}\n{LONG}\nword\n{before}{stop} {SHORT}\nnote\n{RSA_END}"
                with self.subTest(stop=stop, before=before):
                    self.assertEqual(redact(text), result.replace(f"\n{stop}", f"\n{before}{stop}", 1))

    def test_an_escaped_slash_joins_a_run_and_other_escapes_end_one(self) -> None:
        half = "Kq7Kq7Kq"  # alone, too short to be key text
        line = json.dumps({"k": f"{RSA_BEGIN}\n{half}/{half}"}).replace("/", "\\/")
        self.assertEqual(json.loads(redact(line)), {"k": f"{RSA_BEGIN}\n***"})
        self.assertEqual(json.loads(json.loads(redact(json.dumps({"i": line})))["i"]), {"k": f"{RSA_BEGIN}\n***"})
        key = json.dumps({"output": f"a\n{KEY}\nb"}).replace("/", "\\/")
        self.assertIn("\\/", key)
        self.assertEqual(json.loads(redact(key)), {"output": f"a\n{HIDDEN_KEY}\nb"})
        # A path is no key text, also when JSON writes its slashes as `\/`.
        path = json.dumps({"k": f"{RSA_BEGIN}\nsrc/bytemark/tokens"}).replace("/", "\\/")
        self.assertEqual(redact(path), path)
        # A run of 15 right after an escape stays, and so does the escape.
        for escape in ("\\n", "\\t", "\\\\n", "\\u0041"):
            text = json.dumps({"k": RSA_BEGIN})[:-2] + escape + run(15, "7") + '"}'
            with self.subTest(escape=escape):
                self.assertEqual(redact(text), text)

    def test_a_run_has_at_most_256_pieces(self) -> None:
        # `Kq` is one piece and `\\/` is one. Python keeps memory for each piece, so a run needs a bound.
        for pairs, tail, want in ((128, "", "***"), (128, SHORT, "******"), (256, "", "******")):
            with self.subTest(pairs=pairs, tail=tail):
                self.assertEqual(redact(f"{RSA_BEGIN}\n" + "Kq\\/" * pairs + tail), f"{RSA_BEGIN}\n{want}")

    def test_a_run_of_40_is_key_text(self) -> None:
        for size, want in ((39, run(39)), (40, "***")):
            with self.subTest(size=size):
                self.assertEqual(redact(f"{RSA_BEGIN}\n{run(size)}\nexit 0"), f"{RSA_BEGIN}\n{want}\nexit 0")

    def test_a_run_of_16_is_key_text_when_it_holds_a_digit_or_a_plus(self) -> None:
        for tail, size in itertools.product(("7", "+", ""), (15, 16)):
            want = "***" if size == 16 and tail else run(size, tail)
            with self.subTest(tail=tail, size=size):
                self.assertEqual(redact(f"{RSA_BEGIN}\n{run(size, tail)}\nexit 0"), f"{RSA_BEGIN}\n{want}\nexit 0")

    def test_a_hex_digest_and_a_run_of_only_plus_slash_and_equals_are_no_key_text(self) -> None:
        mixed = SHA1[:20] + SHA1[20:].upper()
        for value, hidden in (
            (SHA1, False),
            (SHA256, False),
            (SHA256.upper(), False),
            ("+/=" * 14, False),
            ("=" * 64, False),
            (SHA1[:-1] + "g", True),
            (SHA256.upper()[:-1] + "G", True),
            (mixed, mixed != SHA1),
            ("+/=" * 14 + "A", True),
        ):
            with self.subTest(value=value):
                want = "***" if hidden else value
                self.assertEqual(redact(f"{RSA_BEGIN}\n{value}\nexit 0"), f"{RSA_BEGIN}\n{want}\nexit 0")
        self.assertNotEqual(mixed, SHA1)

    def test_a_private_end_label_hides_every_run_since_the_last_run_of_40(self) -> None:
        text = f"{RSA_BEGIN}\nkeep\n{LONG}\nProc-Type: 4,ENCRYPTED\n{run(20, '7')}\n=Xk9q\n{RSA_END}"
        self.assertEqual(redact(text), f"{RSA_BEGIN}\nkeep\n***\n***-***: 4,***\n***\n***\n{RSA_END}")

    def test_an_end_label_hides_nothing_when_no_run_was_key_text(self) -> None:
        for text in (f"saw {RSA_BEGIN} and {RSA_END} in the docs", f"{RSA_BEGIN}\n{run(15, '7')}\n{RSA_END}"):
            with self.subTest(text=text):
                self.assertEqual(redact(text), text)

    def test_an_end_label_hides_nothing_more_when_no_run_held_a_digit_or_a_plus(self) -> None:
        # A sentence can name both labels with a long path between them.
        path = "src/main/java/org/example/deploy/KeyReader"
        for tail, words in (("", "to match the rule"), ("7", "*** *** *** ***"), ("+", "*** *** *** ***")):
            with self.subTest(tail=tail):
                text = f"I changed {RSA_BEGIN} in {path}{tail}, to match the rule, for {RSA_END}."
                want = f"I changed {RSA_BEGIN} in ***, {words}, for {RSA_END}."
                if tail:
                    want = want.replace(" for ", " *** ")
                self.assertEqual(redact(text), want)
        # One run with a digit is enough: a line of a real key can have none.
        self.assertEqual(redact(f"{RSA_BEGIN}\n{LONG}\n{run(40)}\nword\n{RSA_END}"), f"{RSA_BEGIN}\n***\n***\n***\n{RSA_END}")

    def test_only_a_private_end_label_hides_the_runs_before_it(self) -> None:
        text = f"{RSA_BEGIN}\n{LONG}\nnote\n{CERT_END}"
        self.assertEqual(redact(text), f"{RSA_BEGIN}\n***\nnote\n{CERT_END}")

    def test_numbers_and_json_literals_stay_before_an_end_label(self) -> None:
        literals = "1 22 1e5 1E+5 1e-05 1.7976931348623157e+308 true false null"
        self.assertEqual(redact(f"{RSA_BEGIN}\n{LONG}\n{literals}\n{RSA_END}"), f"{RSA_BEGIN}\n***\n{literals}\n{RSA_END}")
        self.assertEqual(redact(f"{RSA_BEGIN}\n{LONG}\n1x truex nulls\n{RSA_END}"), f"{RSA_BEGIN}\n***\n*** *** ***\n{RSA_END}")
        # Outside a string, a JSON line holds a marker only in place of a name, so it still parses.
        values = [1, sys.float_info.max, True, False, None]
        line = json.dumps({"k": f"{RSA_BEGIN}\n{LONG}", **{f"v{i}": value for i, value in enumerate(values)}, "e": RSA_END})
        pairs = json.loads(redact(line), object_pairs_hook=list)
        self.assertEqual(pairs, [("k", f"{RSA_BEGIN}\n***"), *(("***", value) for value in values), ("***", RSA_END)])


class TestTokensNearAKeyInALog(unittest.TestCase):
    """The scan after a private key label does not keep another token shape from being found."""

    TOKENS = {
        "github": "gh" + "p_" + "Kq" * 12,  # no digit, so its text is no key text
        "github pat": GITHUB_PAT,
        "sk": SK,
        "slack": "xo" + "xb-" + "Kq-" * 8,
        "google": "AI" + "za" + "Kq-_x" * 7,
    }

    def test_a_token_between_a_label_and_a_later_run_is_hidden(self) -> None:
        for name, token in self.TOKENS.items():
            with self.subTest(name):
                text = f"{RSA_BEGIN}\n{LONG}\nNAME={token}\nid: 5\n{LONG}\nexit 0"
                self.assertEqual(redact(text), f"{RSA_BEGIN}\n***\nNAME=***\nid: 5\n***\nexit 0")
        bearer = "Kq.-" * 8 + "Kq"
        text = f"saw {RSA_BEGIN}, then Bearer {bearer} for {LONG} end"
        self.assertEqual(redact(text), f"saw {RSA_BEGIN}, then Bearer *** for *** end")

    def test_a_token_that_starts_inside_a_run_and_ends_after_it_is_hidden_with_the_run(self) -> None:
        # `/` is key text and a token can start after it, so the run ends inside the token.
        for name, token in self.TOKENS.items():
            for after in ("", f" {LONG}"):
                with self.subTest(name, after=after):
                    text = f"{RSA_BEGIN}\n{LONG}/{token}, exit 0{after}\nnext"
                    want = f"{RSA_BEGIN}\n***, exit 0{' ***' if after else ''}\nnext"
                    self.assertEqual(redact(text), want)

    def test_a_token_inside_a_run_gives_one_marker(self) -> None:
        self.assertEqual(redact(f"{RSA_BEGIN}\n{LONG}/{AKIA}/{LONG}\nexit 0"), f"{RSA_BEGIN}\n***\nexit 0")

    def test_a_trace_reads_on_after_the_whole_key_block(self) -> None:
        # The writer does not look for a token inside a block, so one in its END label hides no more.
        text = f"{RSA_BEGIN}\n{LONG}\n-----END sk-{run(20, '7')}-----tail"
        self.assertEqual(run_trace.redact(text), f"{run_trace.REDACTED}tail")


class TestKeyLabelsInALog(unittest.TestCase):
    def test_only_a_private_key_label_starts_a_scan(self) -> None:
        body = "\n".join(KEY_LINES[:3])
        for begin, end in ((CERT_BEGIN, CERT_END), ("-----BEGIN PUBLIC KEY-----", "-----END PUBLIC KEY-----")):
            text = f"{begin}\n{body}\n{end}"
            with self.subTest(begin=begin):
                self.assertEqual(redact(text), text)

    def test_a_key_label_has_at_most_40_characters(self) -> None:
        for size in (40, 41):
            label = "X" * (size - 12) + " PRIV" + "ATE KEY"
            text = f"-----BEGIN {label}-----\n{KEY_LINES[0]}\nexit 0"
            with self.subTest(size=size):
                self.assertEqual(redact(text), f"-----BEGIN {label}-----\n***\nexit 0" if size == 40 else text)
                self.assertEqual(run_trace.redact(text), run_trace.REDACTED if size == 40 else text)

    def test_a_key_label_holds_no_line_break_quote_or_backslash_in_a_log(self) -> None:
        label_end = "PRIV" + "ATE KEY-----"
        for text in (
            json.dumps({"a": "-----BEGIN ", label_end: KEY_LINES[0]}),
            json.dumps({"msg": "prefix -----BEGIN "}) + "\n" + json.dumps({label_end: KEY_LINES[0]}),
            json.dumps({"a": "-----BEGIN \\", label_end: KEY_LINES[0]}),
            *(f"note -----BEGIN {brk}bytemark-review: warning: {label_end} {KEY_LINES[0]}\n" for brk in "\n\r\x0c\x85\u2028"),
        ):
            with self.subTest(text=text):
                self.assertEqual(redact(text), text)
        # An END label that crosses a quote is no private END label, so `note` stays.
        event = {"a": f"{RSA_BEGIN}\n{KEY_LINES[0]}\nnote\n-----END ", label_end: 1}
        self.assertEqual(json.loads(redact(json.dumps(event))), {**event, "a": f"{RSA_BEGIN}\n***\nnote\n-----END "})
        # A trace keeps the writer's rule.
        self.assertEqual(run_trace.redact(json.dumps({"a": "-----BEGIN ", label_end: 1})), '{"a": "' + run_trace.REDACTED)

    def test_text_after_a_label_with_no_key_text_stays(self) -> None:
        for after in ("\nnot a key, just a log line\nnext line", " was found in config.py", f" and {RSA_END}.", "\tok\nnext"):
            with self.subTest(after=after):
                self.assertEqual(redact(RSA_BEGIN + after), RSA_BEGIN + after)
        # The END label is in a later message: the messages between stay.
        lines = "\n".join([json.dumps({"msg": RSA_BEGIN}), json.dumps({"msg": "hello"}), json.dumps({"msg": RSA_END + " done"})])
        self.assertEqual(redact(lines), lines)


class TestKnownLimitsInALog(unittest.TestCase):
    """ADR-0004 lists these. A change that hides this key text, or keeps the name, updates the ADR."""

    def test_the_last_line_of_a_cut_key_stays_when_it_is_short_or_has_no_digit_and_no_plus(self) -> None:
        for last in (KEY_LINES[1][:15], run(39)):
            with self.subTest(last=last):
                self.assertEqual(redact(f"{RSA_BEGIN}\n{KEY_LINES[0]}\n{last}"), f"{RSA_BEGIN}\n***\n{last}")

    def test_a_key_in_another_encoding_or_in_short_lines_is_not_found(self) -> None:
        plus = json.dumps({"k": f"{RSA_BEGIN}\n" + "Ab3+" * 16}).replace("+", "\\u002b")
        short = "\n".join([RSA_BEGIN, *(KEY_LINES[0][i : i + 15] for i in range(0, 60, 15)), RSA_END])
        for name, text in {
            "percent": urllib.parse.quote(KEY, safe=""),
            "hex": KEY.encode().hex(),
            "\\u002b": plus,
            "lines of 15": short,
        }.items():
            with self.subTest(name):
                self.assertEqual(redact(text), text)

    def test_a_name_with_a_digit_after_a_label_is_hidden(self) -> None:
        self.assertEqual(redact(f"saw {RSA_BEGIN} in DeployConfigProd2024.yaml"), f"saw {RSA_BEGIN} in ***.yaml")

    def test_a_path_of_40_letters_and_slashes_after_a_label_is_hidden(self) -> None:
        path = "src/main/java/org/example/deploy/KeyReader"
        self.assertEqual(redact(f"saw {RSA_BEGIN} in {path}.java"), f"saw {RSA_BEGIN} in ***.java")

    def test_a_key_line_after_too_much_other_text_is_not_found(self) -> None:
        # One JSON record for each line of the key: 512 characters or more of other text come first.
        records = [json.dumps({"meta": "- " * 260, "line": line}) for line in KEY.splitlines()]
        self.assertEqual(redact("\n".join(records)), "\n".join(records))

    def test_a_short_line_with_no_digit_and_no_plus_stays_inside_a_cut_key(self) -> None:
        # A key wrapped at 32 columns. Only an END label tells that the line of letters is key text.
        line, letters = run(32, "7"), run(32)
        self.assertEqual(redact("\n".join([RSA_BEGIN, line, letters, line])), f"{RSA_BEGIN}\n***\n{letters}\n***")
        self.assertNotIn(letters, redact("\n".join([RSA_BEGIN, line, letters, line, RSA_END])))

    def test_a_short_line_with_no_digit_and_no_plus_can_end_the_scan_behind_a_line_prefix(self) -> None:
        # Past the first 512 characters, that line and two prefixes are 64 characters of other text.
        line, letters = run(32, "7"), run(32)
        body = [RSA_BEGIN, *[line] * 20, letters, *[line] * 20, RSA_END]
        for prefix, left in ((14, 0), (15, 20)):
            with self.subTest(prefix=prefix):
                self.assertEqual(redact("\n".join("." * prefix + part for part in body)).count(line), left)


# The cases of the second review's probe (`review_r2_probe.py`) where key text stayed at 70dd85c:
# each text and the key text that must go.
SECRET_LINE = KEY_LINES[1]
CUT_KEY = "\n".join([RSA_BEGIN, *KEY_LINES[:2], KEY_LINES[2][:20]])
TRUNCATED = "\n[bytemark: log truncated]\n"


def pgp_key(comment: str, sep: str = "\n") -> str:
    """A PGP key with a comment header. On one line (`sep=" "`), it has no blank line."""
    blank = [""] if sep == "\n" else []
    return sep.join([PGP_BEGIN, "Version: GnuPG v2", comment, *blank, *KEY_LINES[:5], "=Xk9q", PGP_END])


REVIEW_LEAKS = {
    "pgp-comment-winpath-rn-raw": (pgp_key(r"Comment: C:\repo\new key"), SECRET_LINE),
    "pgp-comment-winpath-rn-json": (nest({"k": pgp_key(r"Comment: C:\repo\new key")}, 1), SECRET_LINE),
    "pgp-comment-winpath-rn-json2": (nest({"k": pgp_key(r"Comment: C:\repo\new key")}, 2), SECRET_LINE),
    "pgp-comment-trailing-backslash-raw": (pgp_key("Comment: C:\\keys\\"), SECRET_LINE),
    "pgp-comment-dquote-raw": (pgp_key('Comment: "Deploy" key'), SECRET_LINE),
    "pgp-comment-dquote-json": (nest({"k": pgp_key('Comment: "Deploy" key')}, 1), SECRET_LINE),
    "pgp-custom-armor-header": (pgp_key("X-Custom: foo"), SECRET_LINE),
    "no-newline-starts-with-escaped-slash": (
        nest({"k": f"{RSA_BEGIN}/{base64.b64encode(bytes(range(32))).decode()}\n{SECRET_LINE}\n{RSA_END}"}, 1).replace("/", "\\/"),
        SECRET_LINE,
    ),
    "no-newline-starts-with-escaped-slash-cut": (nest({"k": f"{RSA_BEGIN}/{SECRET_LINE}"}, 1).replace("/", "\\/"), SECRET_LINE),
    "cut-at-log-limit-after-backslash-of-newline": (nest({"k": CUT_KEY}, 1)[:-2] + "\\" + TRUNCATED, KEY_LINES[2][:20]),
    "cut-at-log-limit-after-backslash-of-full-line": (
        nest({"k": f"{RSA_BEGIN}\n{KEY_LINES[0]}\n{SECRET_LINE}"}, 1)[:-2] + "\\" + TRUNCATED,
        SECRET_LINE,
    ),
    "cut-at-log-limit-after-double-backslash-json2": (
        json.dumps({"i": nest({"k": f"{RSA_BEGIN}\n{KEY_LINES[0]}\n{SECRET_LINE}"}, 1)[:-2]})[:-2] + "\\\\" + TRUNCATED,
        SECRET_LINE,
    ),
    "oneline-pgp-comment-backslash-raw": (pgp_key(r"Comment: C:\keys\deploy", " "), SECRET_LINE),
    "oneline-pgp-comment-backslash-json": (nest({"k": pgp_key(r"Comment: C:\keys\deploy", " ")}, 1), SECRET_LINE),
    "oneline-pgp-comment-squote-raw": (pgp_key("Comment: Alice's key", " "), SECRET_LINE),
    "oneline-pgp-comment-dquote-raw": (pgp_key('Comment: "deploy" key', " "), SECRET_LINE),
    "yaml-double-quoted-line-continuation": (f'key: "{RSA_BEGIN}\\n{KEY_LINES[0]}\\\n  {SECRET_LINE}\\n{RSA_END}"\n', SECRET_LINE),
    "git-diff-added-encrypted-key": (
        "\n".join("+" + line for line in [RSA_BEGIN, "Proc-Type: 4,ENCRYPTED", "", *KEY_LINES[:5], RSA_END]) + "\n+after\n",
        SECRET_LINE,
    ),
    "git-diff-deleted-key": ("\n".join("-" + line for line in [RSA_BEGIN, *KEY_LINES[:5], RSA_END]) + "\n-after\n", SECRET_LINE),
}
# Ordinary text that the second and third reviews saw hidden: each must stay as it is.
REVIEW_KEEPS = {
    "single-quoted-header-eats-after": f"export K='{RSA_BEGIN}\nVersion: 1' && echo keep_this\nnext",
    "single-quoted-header-eof-eats-after": f"K='{RSA_BEGIN}\nVersion: 1' OTHER='keep_this'",
    "oneline-prose-with-filepath-between-labels": f"expected {RSA_BEGIN} in /github/workspace/app/keys.pem, got {RSA_END}",
    "oneline-prose-with-16char-word-between-labels": f"check {RSA_BEGIN} misconfiguration {RSA_END}",
    "oneline-prose-with-content-type-between-labels": f"header {RSA_BEGIN} application/json {RSA_END}",
    "oneline-logfmt-between-labels": f"start={RSA_BEGIN} path=/github/workspace/repo/key.pem end={RSA_END}",
    "docs-begin-end-with-git-sha1": f"Searching for {RSA_BEGIN} in repo.\n{BETWEEN}\ncommit {SHA1}\nAlso check {RSA_END} in tests.\n",
    "docs-begin-end-with-sha256": f"Pattern: {RSA_BEGIN}\n{BETWEEN}\ndigest: {SHA256}\nEnd pattern: {RSA_END}\n",
    "rg-begin-then-test-end-with-sha": (
        f"$ rg '{RSA_BEGIN}' src/\nsrc/auth.py:10: # checks for header\n{BETWEEN}\ncommit {SHA1}\n"
        f"tests/test_auth.py:50: assert '{RSA_END}' not in out\n"
    ),
    "docs-begin-then-cert-then-end": (
        f"Note: private keys start with {RSA_BEGIN}.\n{BETWEEN}\n{CERT_BEGIN}\n{KEY_LINES[0]}\n{CERT_END}\n"
        f"And private keys end with {RSA_END}.\n"
    ),
}


class TestReviewCasesInALog(unittest.TestCase):
    """The inputs of the second and third reviews' probes."""

    def test_key_text_that_stayed_in_the_probe_is_hidden(self) -> None:
        for name, (text, secret) in REVIEW_LEAKS.items():
            with self.subTest(name):
                got = redact(text)
                self.assertNotIn(secret, got)
                if text.endswith("}"):
                    json.loads(got)

    def test_ordinary_text_that_the_probe_saw_hidden_stays(self) -> None:
        for name, text in REVIEW_KEEPS.items():
            with self.subTest(name):
                self.assertEqual(redact(text), text)

    def test_a_commit_sha_and_a_digest_after_a_key_stay(self) -> None:
        after = f"\ncommit {SHA1}\ndigest: {SHA256}\n"
        for key, want in ((KEY, HIDDEN_KEY), ("\n".join([RSA_BEGIN, *KEY_LINES[:3]]), "\n".join([RSA_BEGIN, "***", "***", "***"]))):
            with self.subTest(whole=key == KEY):
                self.assertEqual(redact(key + after), want + after)
        text = f"{RSA_BEGIN}\n{KEY_LINES[0]}\n{BETWEEN}\ncommit {SHA1}\n{EC_BEGIN}\n{KEY_LINES[1]}\n{EC_END}\n"
        self.assertEqual(redact(text), f"{RSA_BEGIN}\n***\n{BETWEEN}\ncommit {SHA1}\n{EC_BEGIN}\n***\n{EC_END}\n")

    def test_json_strings_around_a_key_still_parse_and_keep_their_text(self) -> None:
        # Two strings of one line hold the labels, and the text between them stays.
        event = {"begin": RSA_BEGIN, "note": BETWEEN, "key": f"{KEY_LINES[0]}\n{RSA_END}"}
        for depth in (1, 2, 3):
            with self.subTest("one line", depth=depth):
                self.assertEqual(unnest(redact(nest(event, depth)), depth), {**event, "key": f"***\n{RSA_END}"})
        # JSON lines and pretty-printed JSON inside a JSON string, as a tool result holds them.
        first = json.dumps({"event": "a", "nested": {"msg": f"saw {RSA_BEGIN}"}, "keep": BETWEEN})
        second = {"event": "b", "msg": f"{KEY_LINES[0]}\n{RSA_END}"}
        cases = [{"id": "c1", "text": RSA_BEGIN, "note": BETWEEN}, {"id": "c2", "text": f"{KEY_LINES[0]}\n{RSA_END}"}]
        hidden = f"***\n{RSA_END}"
        for depth in (1, 2, 3):
            with self.subTest("json lines", depth=depth):
                got = unnest(redact(nest({"o": first + "\n" + json.dumps(second)}, depth)), depth)["o"]
                self.assertEqual([json.loads(line) for line in got.split("\n")], [json.loads(first), {**second, "msg": hidden}])
            with self.subTest("pretty json", depth=depth):
                got = unnest(redact(nest({"o": json.dumps({"cases": cases}, indent=2)}, depth)), depth)["o"]
                self.assertEqual(json.loads(got), {"cases": [cases[0], {**cases[1], "text": hidden}]})


# A key file as tools print it: each function gives line n of the file. The BEGIN line is line 8, so the
# line numbers reach two digits. The last layouts split the key over string literals.
LAYOUTS = {
    "plain": lambda n, line: line,
    "indented": lambda n, line: "  " + line,
    "spaces and a tab after": lambda n, line: line + " \t",
    "git diff, added": lambda n, line: "+" + line,
    "git diff, removed": lambda n, line: "-" + line,
    "git diff, context": lambda n, line: " " + line,
    "opencode read": lambda n, line: f"{n:05d}| {line}",
    "read": lambda n, line: f"{n}: {line}",
    "cat -n": lambda n, line: f"{n:6d}\t{line}",
    "cat -n, indented": lambda n, line: f"{n:6d}\t  {line}",
    "rg -n -A": lambda n, line: f"{n}{':' if n == 8 else '-'}{line}",
    "rg with a file name": lambda n, line: f"certs/dev.pem{':' if n == 8 else '-'}{n}{':' if n == 8 else '-'}{line}",
    "rg --column": lambda n, line: (f"certs/dev.pem:{n}:1:" if n == 8 else f"certs/dev.pem-{n}-") + line,
    "email quote": lambda n, line: "> " + line,
    "git blame": lambda n, line: f"a1b2c3d4 (Dev 2026-12-01 10:00:00 +0000 {n:2d}) {line}",
    "git blame, an apostrophe": lambda n, line: f"a1b2c3d4 (O'Brien 2026-12-01 10:00:00 +0000 {n:2d}) {line}",
    "color codes": lambda n, line: f"\x1b[32m{line}\x1b[0m",
    "python string literals": lambda n, line: f'    "{line}\\n"',
    "python list": lambda n, line: f'    "{line}",',
    "rust concat!": lambda n, line: f'    "{line}\\n",',
    "shell printf": lambda n, line: f'  "{line}" \\',
}
KINDS = {
    "rsa": (RSA_BEGIN, [], KEY_LINES, RSA_END),
    "pgp": (PGP_BEGIN, ["Version: GnuPG v2", "Comment: deploy key", ""], [*KEY_LINES[:6], "=Xk9q"], PGP_END),
    "encrypted": (RSA_BEGIN, ["Proc-Type: 4,ENCRYPTED", "DEK-Info: AES-128-CBC,3F2A9B7C1D0E4F56", ""], KEY_LINES, RSA_END),
}


class TestPrivateKeyGridInALog(unittest.TestCase):
    """Every key in a grid of layouts is hidden in a log, and the text around it stays."""

    BEFORE = "$ cat deploy.pem"
    AFTER = "exit 0"

    def test_no_key_line_is_left_and_the_text_around_the_key_stays_at_depth_0_to_3(self) -> None:
        cuts = {"whole": None, "cut after a line": 3, "cut inside a line": 4}
        cells = 0
        for (layout, line_at), (kind, (begin, headers, body, end)), (cut, size), nl, depth in itertools.product(
            LAYOUTS.items(), KINDS.items(), cuts.items(), ("\n", "\r\n"), (0, 1, 2, 3)
        ):
            if size is not None:
                body = [*body[:3], body[3][:21]][:size]
            lines = [line_at(n, line) for n, line in enumerate([begin, *headers, *body, *([end] if size is None else [])], 8)]
            text = nl.join([self.BEFORE, *lines, self.AFTER])
            # The text before the BEGIN label, and after the END label or the last key text, stays.
            last = end if size is None else body[-1]
            head = self.BEFORE + nl + lines[0][: lines[0].index(begin) + len(begin)]
            tail = lines[-1][lines[-1].index(last) + (0 if size is None else len(last)) :] + nl + self.AFTER
            cells += 1
            with self.subTest(layout, kind=kind, cut=cut, nl=nl, depth=depth):
                got = redact(nest({"text": text, "id": 1}, depth) if depth else text)
                self.assertEqual([line for line in body if line in got], [])
                decoded = unnest(got, depth) if depth else {"text": got, "id": 1}
                self.assertEqual(decoded["id"], 1)
                self.assertTrue(decoded["text"].startswith(head), decoded["text"])
                self.assertTrue(decoded["text"].endswith(tail), decoded["text"])
        self.assertEqual(cells, len(LAYOUTS) * 72)


class TestRedactedJsonlLog(unittest.TestCase):
    def test_a_collected_jsonl_log_still_parses_line_by_line(self) -> None:
        env = {"ANTHROPIC_API_KEY": "sk-ant-" + "Xy8" * 15, "DB_PASSWORD": 'pa"ss\\word-123'}
        events: list[object] = []
        for case in load_redaction_cases():
            state = {"input": {"command": case["text"]}, "output": case["text"]}
            events.append({"type": "tool_use", "part": {"state": state}})
        planted = [GHP, GITHUB_PAT, SK, AKIA, *KEY_LINES, *env.values()]
        events += [
            {"type": "text", "text": f"token {GHP} and key {SK}\n{KEY}\nend"},
            {"type": "tool_use", "output": f"export AWS_ACCESS_KEY_ID={AKIA}\nexport PAT=1{GITHUB_PAT}"},
            {"type": "text", "text": f"secrets: {env['ANTHROPIC_API_KEY']} {env['DB_PASSWORD']}"},
            {"type": "text", "text": RSA_BEGIN},
            {"type": "text", "text": "a message between"},
            {"type": "text", "text": f"{RSA_END}\n"},
        ]
        log = "".join(json.dumps(event) + "\n" for event in events)
        with tempfile.TemporaryDirectory() as td:
            run_dir = Path(td) / "run"
            run_dir.mkdir()
            (run_dir / "attempt-1.raw").write_text(log, encoding="utf-8")
            collected_dir, copied = collect_logs.collect_logs(run_dir, Path(td) / "collected", env=env)
            redacted = (Path(collected_dir) / "attempt-1.raw").read_text(encoding="utf-8")
        self.assertEqual(copied, ["attempt-1.raw"])
        lines = redacted.splitlines()
        self.assertEqual(len(lines), len(events))
        values = [json.loads(line) for line in lines]
        self.assertEqual(values[-2], {"type": "text", "text": "a message between"})
        decoded = "\n".join(strings(values))
        for secret in planted:
            with self.subTest(secret=secret[:6]):
                self.assertNotIn(secret, redacted)
                self.assertNotIn(secret, decoded)


if __name__ == "__main__":
    unittest.main()
