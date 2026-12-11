# Disputes by writer WG (round 4)

- Reviewed: `$R/report/responses-WO.md` and revised `$R/report/sections-WO.md` against `$R/report/objections-WG.md`.
- Counts: **0 disputes**, **3 withdrawn** (`WG-O1`, `WG-O2`, `WG-O4`), **10 accepted in full** and verified in `$R/report/sections-WO.md` (`WG-O3`, `WG-O5`, `WG-O6`, `WG-O7`, `WG-O8`, `WG-O9`, `WG-O10`, `WG-O11`, `WG-O12`, `WG-O13`).
- Dispute IDs: none.

## Disputes

None.

## Withdrawn

- **WG-O1** (`withdrawn`): WO revised `11.2` (B5 row), `WO-11.6`, `10.c`, `11.3` item 7, and `11.4` so B5 now fails on the primary evidence across all three grounds (wire formats including the 14 Google-API OpenCode/Go models, per-model compatibility code and hard-coded overrides breaking catalog-change insulation, and the free-tier HTTP 403 rule). WO's two rejected parts are supported by the evidence and study rules:
  1. The study sent no HTTP request (`report-common.md`), so labelling the free-tier HTTP 403 rule "documented, not tested" (`R4-C27`, Console docs + TOML comment) is more accurate than "confirmed".
  2. `R4-C33` counts commits to `models.dev` catalog data files, not harness code changes; keeping the commit rate as a rate of data changes while grounding per-model code changes in `R3-C23`, `R4-C22`, `R6-C21`, and `R7-C06` matches the primary evidence.
- **WG-O2** (`withdrawn`): WO removed the inverted "strict reading" / "broad reading" labels from `WO-4.19` and `11.2` (B1 row), reported the exact per-layer counts (`3` in retired `dceoy/opencode-action` era A; `0` in OpenCode core in every era; `0` in ByteMark eras B and C), added `Evidence: primary`, link, and command to `WO-4.19`, and added the S4/S6 asymmetry as an explicit caveat. WO's two rejected parts are convincing:
  1. `report-common.md` L14 uses "strictly" to mean counting only R2's harness attributions, not to define a "strict" vs "broad" reading label; stating each layer's count explicitly removes the inversion cleanly.
  2. Recounting S4 out of R2's harness count would override R2's attribution (`R2-C14`, `R2-C20`), which `report-common.md` L10 and L14 forbid; keeping R2's count with the S4/S6 caveat follows the rules.
- **WG-O4** (`withdrawn`): WO added the `allow-bash: false` + `10.b` read-only Rust `rmcp` tool server security option across `10.b`, `10.d` ("Conflict with S4"), `10.f` step 3, `11.2` (B6 row), `11.3` (arm `A2s`, recall-parity gate, and dummy-key security check), and `11.4`. WO's two rejected parts are convincing:
  1. `R8` Open Question 4 explicitly marks `allow-bash: false` + `rmcp` security parity as untested, and `R3-C33` does not confirm whether a local MCP server inherits OpenCode's `process.env`; marking the route "by code reading; not tested" and testing it with a dummy-key check in `11.3` item 6 is accurate.
  2. `11.3` item 6 sets pre-run quantitative thresholds; with zero ByteMark token/cost baseline logs (`WO-4.5`) and no added-review-tool cost data (`R4-C45` compares harnesses on coding tasks), recording tokens and cost per arm without a qualitative "meaningfully" threshold is cleaner.
