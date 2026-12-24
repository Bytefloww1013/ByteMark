# ByteMark

ByteMark reviews pull requests with a language model. It routes each PR to a **review profile**, runs **scans**, scores **Merge Risk**, and posts the review.

## Language

### Parts

**ByteMark Action**:
The GitHub Action that this repo publishes. It routes a PR by label, runs **scans**, starts a **review engine**, and posts the review.
_Avoid_: PR bot, bot, wrapper

**Review engine**:
The program that runs the model loop for the **ByteMark Action**: it gives the model the PR and tools, and returns **findings**. The **harness** is the default review engine from `v3.0.0`, and OpenCode is the `v2` default.
_Avoid_: runtime, agent, backend

**Harness**:
The Rust **review engine**, built from a small kernel and plugins. It is the default review engine of the **ByteMark Action** from `v3.0.0`. OpenCode is the `v2` default and the baseline on the **replay set**.
_Avoid_: Rust bot, engine (alone), agent harness

### Routing and models

**Review profile**:
A named review configuration that selects a **reviewer**, a set of **skills**, a **model tier**, and a review focus for a matching pull request.
_Avoid_: workflow (unqualified), review track, preset

**Reviewer**:
A specialized review role that guides how the **review engine** examines a pull request, such as an architecture reviewer or a documentation refuter.
_Avoid_: agent, persona, bot

**Skill**:
A self-contained review discipline (instructions and any **bundled** **scan**) that teaches a **reviewer** how to inspect one class of risk.
_Avoid_: check, ruleset, prompt pack

**Door**:
The reversibility classification of a pull request (**one-way door**, **two-way door**, or unspecified); **one-way door** takes precedence when both labels appear.
_Avoid_: risk class, change type

**One-way door**:
A **door** classification for a change that is hard or impossible to reverse, such as a schema, public contract, or persistent state format.
_Avoid_: breaking change (narrower), high-risk change

**Two-way door**:
A **door** classification for a change that is easy to revert.
_Avoid_: safe change, low-risk change

**Model tier**:
A capability and cost class (`critical`, `default`, or `light`) assigned to a review based on its **review profile**, **door**, and diff size.
_Avoid_: fallback slot, attempt, model level

**Model chain**:
An ordered list of candidate models for a **model tier**, tried in sequence when an earlier candidate is unavailable or fails to produce a valid review.
_Avoid_: fallback tier, tier slot, attempt tier

### Scans and evidence

**Scan**:
A deterministic, read-only analysis run by the **ByteMark Action** before the **review engine** starts, producing bounded **scan records** for a **skill**.
_Avoid_: pre-check, linter, script

**Scan record**:
One structured observation emitted by a **scan** for a **reviewer** to verify in context before promoting it to a **finding**.
_Avoid_: scan finding, alert, hit

**Scan grade**:
The diagnostic completeness rating (`complete`, `partial`, or `failed`) of a **scan**, based on whether it finished cleanly without dropping or shortening **scan records**; it never directly alters **Merge Risk**.
_Avoid_: scan status, scan score

**Candidate**:
An unverified potential issue raised from a **scan record** or inspection pass that has not yet passed confirmation or refutation.
_Avoid_: draft finding, raw finding, suspect

**Finding**:
A confirmed, evidence-backed defect, drift, or risk reported by a review, anchored to an exact source location and severity.
_Avoid_: action item, issue, comment, candidate

**Diff finding**:
A **finding** anchored to a line added or modified in the pull request diff.
_Avoid_: PR finding, inline finding, hunk finding

**Downstream finding**:
A **finding** caused by the pull request in an unchanged file outside the diff, such as a broken caller or drifted documentation.
_Avoid_: out-of-diff finding, external finding, repo finding

**Pre-existing finding**:
An informational **finding** for a defect or drift already present on the base branch before the pull request; it does not raise **Merge Risk** or persist as an **open finding**.
_Avoid_: base finding, legacy finding

**Open finding**:
A **finding** recorded in prior **review state** that has not yet been confirmed resolved on a later commit.
_Avoid_: previous finding, lingering issue

**Blast Radius**:
The potential impact of a pull request outside its own diff, expressed as its reach, its key **safety fact**, and the **proof scale** step reached.
_Avoid_: impact analysis, caller list, dependency check

**Safety fact**:
The single concrete claim that must hold true for a pull request to be safe to merge.
_Avoid_: safety assumption, invariant claim, proof note

**Proof scale**:
The five-step evidence ladder for a **safety fact**, from a bare claim (step 1) to end-to-end verification against a built artifact or running service (step 5); a **safety fact** is *proven* only at step 4 or 5.
_Avoid_: confidence level, verification score, proof level

### Risk and review lifecycle

**Merge Risk**:
A 1-to-5 risk score for a pull request synthesized from **Blast Radius**, **finding** severity, reversibility, verification, and scope alignment, bounded below by **guardrails**.
_Avoid_: risk score, severity score, grade

**Guardrail**:
A deterministic rule applied after the **review engine** finishes that raises **Merge Risk** to a minimum floor when a hard condition holds.
_Avoid_: floor rule, override, post-check

**Verdict**:
The merge recommendation derived strictly from the final **Merge Risk** and whether any **findings** exist, ranging from clean to block.
_Avoid_: decision, status, review event

**Review mode**:
The scope of an active review pass on a pull request: initial, full re-review, delta re-review, or quick re-review.
_Avoid_: pass type, skip reason

**Review state**:
The persisted summary at the end of a ByteMark review, recording the reviewed commit, **Merge Risk**, and **open findings**. Only the latest one that ByteMark's own login posted can skip a review or choose a **review mode** narrower than a full review.
_Avoid_: checkpoint, review cache, state comment

### Measurement

**Replay set**:
The fixed set of past pull requests and their known bugs on which ByteMark measures the recall and false **findings** of a **review engine**. It lives outside this repo, because it names pull requests in private repos.
_Avoid_: benchmark, eval set, test corpus

**Switch condition**:
The maintainer's rule for when the **ByteMark Action** switches its **review engine** to the **harness** on the **replay set**. The maintainer first set it on 2026-12-11: the harness's recall is no more than 5 percentage points lower than that of the ByteMark Action on OpenCode, and its false **findings** are no more than 10% higher. On 2026-12-12 the maintainer replaced the 5-point band with the final form (ADR-0002). With the same model on the same pull requests, the harness's average count of known bugs found over 3 runs per head must be at least 80% of OpenCode's. While OpenCode's strict-pair recall is low, the harness must match OpenCode's count instead. The maintainer confirmed on 2026-12-12 that "low" means under 20% and that the rule covers both strict pairs and all pairs. False findings that a scorer traces to the replay setup do not count.
_Avoid_: win condition, parity test

### Trust and ownership

**Operator**:
The repository owner or workflow maintainer who configures ByteMark, owns its secrets, and decides which optional or high-trust settings to enable.
_Avoid_: admin, end user, repo user

**Trusted author**:
A repository owner, member, or collaborator whose pull requests are reviewed by default, and whose prior reviews (along with bot-authored reviews) can supply **open findings** to check again.
_Avoid_: maintainer, internal user

**Bundled**:
A **review profile**, **reviewer**, **skill**, or **scan** shipped inside a pinned **ByteMark Action** release.
_Avoid_: core, default, stock

**Caller-owned**:
A **review profile**, **reviewer**, **skill**, or **scan** supplied by the repository or caller rather than shipped with the **ByteMark Action**.
_Avoid_: custom, external, user
