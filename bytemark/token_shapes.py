"""Find secrets by their token shape and replace each with a marker.

The shapes, word starts and exemptions are those of the harness trace writer (telemetry-log `redact`),
in the same order. `tests/fixtures/run_trace/redaction-cases.json` holds the cases both must pass.
`run_trace` redacts converted traces with these rules as they are. `collect_logs` redacts uploaded run
logs with `log=True`, which changes two rules (see `redact`). This module imports nothing from
`bytemark`, so both can use it.
"""

from __future__ import annotations

import re
from heapq import heappop, heappush

# The character sets are ASCII only, as in the writer: a letter outside ASCII never joins a token.
_DIGITS = frozenset("0123456789")
_LOWER = frozenset("abcdefghijklmnopqrstuvwxyz")
_UPPER = frozenset("ABCDEFGHIJKLMNOPQRSTUVWXYZ")
_ALNUM = _DIGITS | _LOWER | _UPPER
_KEY_CHARS = _ALNUM | frozenset("_-")
_PAT_CHARS = _ALNUM | frozenset("_")
_SLACK_CHARS = _ALNUM | frozenset("-")
_BEARER_CHARS = _ALNUM | frozenset("._~+/=-")
_AWS_CHARS = _UPPER | _DIGITS
_HEX = _DIGITS | frozenset("abcdefABCDEF")
_GITHUB_PREFIXES = ("ghp_", "gho_", "ghu_", "ghs_", "ghr_")
# Where a shape can start. The writer tries every byte; only these starts can match. The lengths after
# the GitHub prefixes repeat those in `_secret_at`, so a log full of bare prefixes stays fast.
_PREFIX_RE = re.compile(
    r"-----BEGIN |gh[pousr]_(?=[A-Za-z0-9]{20})|github_pat_(?=[A-Za-z0-9_]{22})"
    r"|AKIA|ASIA|AIza|xox[abopsr]-|sk-|Bearer "
)


def redact(text: str, marker: str, *, log: bool) -> str:
    """Replace each secret in a known token shape with `marker`.

    With `log=False`, this is a port of telemetry-log `redact`, so a converted trace matches the
    writer. The converter redacts each field before it bounds it, so no shape here needs the
    writer's rule for a cut.

    With `log=True`, for a whole run log of up to 20 MiB, two rules change:

    - After a private key label, each run of key text becomes one `marker`, and the labels and the
      text around the runs stay (`_key_runs`). Tools print a key in too many layouts to find where
      it ends, and the writer hides every line after a label that no END label follows.
    - A GitHub token can follow any character, as in the log rule before #233. A log can hold one
      right after a color code (`ESC[32mghp_...`) or URL-encoded text (`%3Dghp_...`).
    """
    out: list[str] = []
    copied = 0
    spans: list[tuple[int, int]] = []  # a heap of the spans that are not in `out` yet
    pos = 0
    while True:
        found = _PREFIX_RE.search(text, pos)
        # A later span starts at the match or after it, so the spans before the match are final. Writing
        # them now keeps `spans` short in a log with millions of them.
        final = found.start() if found else len(text)
        while spans and spans[0][0] < final:
            start, end = heappop(spans)
            # A token can start inside a run of key text and end after it. One marker then covers both.
            if start >= copied:
                out += [text[copied:start], marker]
            copied = max(copied, end)
        if found is None:
            break
        secret = _secret_at(text, final, log)
        for span in secret:
            heappush(spans, span)
        # The search goes on after the secret. Between the runs of a key in a log is other text, which
        # can hold another token, so there the search goes on inside the key.
        whole = secret and not (log and found[0] == "-----BEGIN ")
        pos = secret[-1][1] if whole else final + 1
    if not copied:
        return text
    out.append(text[copied:])
    return "".join(out)


def _secret_at(text: str, i: int, log: bool) -> list[tuple[int, int]]:
    """The spans of a secret that starts its match at `i`, as telemetry-log `secret_at` finds it.

    The writer finds one span or none. A private key in a log has a span for each run of key text.
    """
    if text.startswith("-----BEGIN ", i):
        # The label has at most 40 characters. Only a private key label counts: PEM ends it with
        # `PRIVATE KEY`, PGP with `PRIVATE KEY BLOCK`.
        header_end = _private_label_end(text, i + 11, log)
        if header_end is None:
            return []
        if log:
            return _key_runs(text, header_end)
        # The block ends after its END line, or at the end of the text when a bound cut it.
        end = len(text)
        footer = text.find("-----END ", header_end)
        if footer >= 0:
            close = text.find("-----", footer + 9)
            if close >= 0:
                end = close + 5
        return [(i, end)]
    if not _starts_word(text, i):
        github = text.startswith(_GITHUB_PREFIXES, i) or text.startswith("github_pat_", i)
        if not (log and github):
            return []
    if text.startswith(_GITHUB_PREFIXES, i):
        n = _run(text, i + 4, _ALNUM)
        return [(i, i + 4 + n)] if n >= 20 else []
    if text.startswith("github_pat_", i):
        n = _run(text, i + 11, _PAT_CHARS)
        return [(i, i + 11 + n)] if n >= 22 else []
    if text.startswith(("AKIA", "ASIA"), i):
        n = _run(text, i + 4, _AWS_CHARS)
        after = text[i + 20 : i + 21]
        return [(i, i + 20)] if n == 16 and not (after and after in _KEY_CHARS) else []
    if text.startswith("AIza", i):
        n = _run(text, i + 4, _KEY_CHARS)
        return [(i, i + 39)] if n == 35 else []
    if text.startswith("xox", i) and text[i + 3 : i + 4] in tuple("abopsr") and text[i + 4 : i + 5] == "-":
        n = _run(text, i + 5, _SLACK_CHARS)
        return [(i, i + 5 + n)] if n >= 10 else []
    if text.startswith("sk-", i):
        n = _run(text, i + 3, _KEY_CHARS)
        return [(i, i + 3 + n)] if n >= 20 and not _plain_words(text[i + 3 : i + 3 + n]) else []
    if text.startswith("Bearer ", i):
        # A period after the token ends a sentence, so it is not part of the token.
        n = len(text[i + 7 : i + 7 + _run(text, i + 7, _BEARER_CHARS)].rstrip("."))
        return [(i + 7, i + 7 + n)] if n >= 20 and not _plain_words(text[i + 7 : i + 7 + n]) else []
    return []


def _private_label_end(text: str, start: int, log: bool) -> int | None:
    """The end of the `-----` that closes a private key label of at most 40 characters at `start`."""
    close = text.find("-----", start, start + 45)
    if close < 0:
        return None
    label = text[start:close]
    if not label.endswith(("PRIVATE KEY", "PRIVATE KEY BLOCK")):
        return None
    if log and not _LOG_LABEL_STOPS.isdisjoint(label):
        return None
    return close + 5


def _starts_word(text: str, i: int) -> bool:
    """Whether a token can start at `i`, as telemetry-log `starts_word` decides.

    At the start of the text, after a character that cannot be part of a token, or right after a
    JSON escape (`\\n`, `\\t`, `\\r`, `\\b`, `\\f` or any `\\uXXXX`) after any number of backslashes.
    """
    if i == 0 or text[i - 1] not in _KEY_CHARS:
        return True
    short = i >= 2 and text[i - 1] in "ntrbf" and text[i - 2] == "\\"
    unicode = i >= 6 and text[i - 5] == "u" and all(c in _HEX for c in text[i - 4 : i]) and text[i - 6] == "\\"
    return short or unicode


def _plain_words(body: str) -> bool:
    """Whether `body` is lowercase words of at most 16 letters joined by one hyphen or two."""
    if body.startswith("-") or body.endswith("-") or "---" in body:
        return False
    return all(len(word) <= 16 and all(c in _LOWER for c in word) for word in body.split("-"))


def _run(text: str, start: int, allowed: frozenset[str]) -> int:
    """The number of characters from `start` that are in `allowed`."""
    end = start
    while end < len(text) and text[end] in allowed:
        end += 1
    return end - start


# Key text in a log (see `redact`). A key is found by its text, not by the layout around it: a tool can
# print it with line prefixes, in quotes, in nested JSON or split over string literals.
_LINE_ENDS = "\r\n\x0b\x0c\x1c\x1d\x1e\x85\u2028\u2029"  # where `str.splitlines` ends a line
# A label in a log holds no line end, quote or backslash, so it cannot join two lines or two strings.
_LOG_LABEL_STOPS = frozenset(_LINE_ENDS + "\"\\")
_REACH = 512  # characters after the BEGIN label, and after each long run, where key text can start
_NEXT = 64  # the same after a shorter run of key text: a wrapped key line follows closely
_LONG = 40  # a run this long is a key line: tools print 64 to a line, and words or paths have fewer
_SHORT = 16  # a shorter run is key text only when a private END label follows
_KEY_SIGNS = _DIGITS | frozenset("+")  # words, names and paths have neither, and a key body has some
# A stop, a run or an escape. A label of any kind stops the scan, and so does `bytemark-review:`, which
# starts each warning or error line of ByteMark. A run is base64, in which JSON can write `/` as `\/`.
# An escape such as `\n` or `\u0041` is no key text and ends a run. A backslash before any other
# character is an escape alone, so it does not hide a label. Backslashes in a row are one token, which
# keeps the scan fast. `re` keeps state for each repeat of a group, so a run ends after 256 pieces and
# the next run starts there: without that bound, 12 MiB of `a\/` took 2 GiB of memory.
_KEY_TOKEN_RE = re.compile(
    r"(?P<stop>-----BEGIN |-----END |bytemark-review:)|(?P<run>(?:[A-Za-z0-9+/=]+|\\+/){1,256})|\\+(?:u[0-9A-Fa-f]{4}|[A-Za-z])?"
)
# Key text only when a private END label follows: a commit SHA or digest, a line of `====`, the end of a
# float such as `1.7976931348623157e+308`, or a word, name or path with no digit and no `+`.
_UNSURE_RE = re.compile(rf"[0-9a-f]+|[0-9A-F]+|[=+/]+|[0-9]+[Ee]\+[0-9]+|[A-Za-z/\\=]{{1,{_LONG - 1}}}")
# JSON writes these outside a string, so a marker in their place would break the document. A `-` ends a
# run, so `1e-05` is the runs `1e` and `05`.
_BARE_RE = re.compile(r"[0-9]+(?:[Ee]\+?[0-9]*)?|true|false|null")


def _key_runs(text: str, start: int) -> list[tuple[int, int]]:
    """The spans of key text after a private BEGIN label that ends at `start`.

    The scan reads the tokens of `_KEY_TOKEN_RE` up to a stop. A token must start within `_REACH`
    characters of the label or of the last long run, or within `_NEXT` characters of the last shorter
    run of key text. A run is key text when it has `_LONG` characters, or `_SHORT` with a digit or a
    `+`, and `_UNSURE_RE` does not match it whole. When a private END label stops the scan after key
    text with a digit or a `+`, the other runs since the last long run are key text too, except the
    JSON literals of `_BARE_RE`. A length counts each character of the log, so `\\/` counts 2.
    """
    sure: list[tuple[int, int]] = []
    unsure: list[tuple[int, int]] = []  # since the last long run
    pos, limit = start, start + _REACH
    # Each search ends at the next label at the latest, so all scans together read the text once.
    while (token := _KEY_TOKEN_RE.search(text, pos)) is not None and token.start() < limit:
        pos = token.end()
        if token["stop"]:
            key_ends = token["stop"] == "-----END " and _private_label_end(text, pos, True) is not None
            # The body of a real key holds a digit or a `+`. Without one, a sentence may name both labels
            # with a long path between them.
            if key_ends and any(not _KEY_SIGNS.isdisjoint(text[a:b]) for a, b in sure):
                sure += [span for span in unsure if not _BARE_RE.fullmatch(text, *span)]
            break
        if token["run"] is None:
            continue
        length = pos - token.start()
        if length < _SHORT or _UNSURE_RE.fullmatch(text, *token.span()):
            unsure.append(token.span())
            continue
        sure.append(token.span())
        if length >= _LONG:
            unsure.clear()
            limit = pos + _REACH
        else:
            limit = max(limit, pos + _NEXT)
    return sure
