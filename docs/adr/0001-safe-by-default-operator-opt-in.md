---
description: ADR-0001 deciding safe defaults with explicit operator opt-in for high-trust options.
---

# Safe-by-default with explicit operator opt-in

ByteMark runs automated pull request reviews with access to model API keys and GitHub credentials, and must balance security against effectiveness and user experience. We decided that ByteMark ships with safe defaults and warns clearly about the implications of high-trust options, while always letting the **operator** (whoever defines configuration and option behavior) explicitly enable those options rather than hard-locking capabilities with no switch.

## Considered Options

- **Hard-locked safety rules with no opt-in**: Eliminates operator misconfiguration, but blocks legitimate workflows such as **caller-owned** **scans**, custom tools, or repo-specific review capabilities by assuming the **operator** cannot weigh trade-offs.
- **Permissive defaults**: Maximizes out-of-the-box flexibility, but exposes unprepared repositories to untrusted pull request inputs by accident.

## Consequences

- Both the **ByteMark Action** and the planned **Harness** must keep safe defaults while offering explicit **operator** opt-in switches (with clear warnings) instead of permanent hardlocks.
- Untrusted pull request content still cannot silently grant itself capabilities without the **operator** explicitly choosing to allow it.
- Existing hard refusals (such as ignoring **caller-owned** **scans** with no opt-in) and open **Harness** design tickets (`#13`–`#15`, `#17`) should align with this boundary.
