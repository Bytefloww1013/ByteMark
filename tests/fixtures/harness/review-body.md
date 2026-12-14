## Summary

The schema update adds a versioned refresh token column while retaining a fallback decoder for existing tokens.

### Blast Radius

- **Reach:** service
- **Safety fact:** Existing refresh tokens remain valid during schema rollout (unproven without running migration integration tests).

### Findings

1. **[F1] (low)** `src/auth/tokens.py:42` — Document when the legacy refresh token decoder branch can be retired.
