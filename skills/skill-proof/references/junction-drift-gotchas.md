# Junction & Install Drift Gotchas (Windows / Hermes)

Graduated from MemCore (`mem-5745afce35e6`).

## Failure Pattern: Curator / Rollback Swapping Symlink vs Physical Copy
- **Symptom:** A skill under `AppData/Local/hermes/skills/<skill>` silently becomes a physical directory (duplicate copy), while a `*.rollback-broken` sibling becomes the symlink pointing to `~/.agents/skills/<skill>`.
- **Impact:** The skill loader reports the skill unavailable or silently serves stale content, creating two diverging sources of truth on the next edit.

## Recovery & Prevention Protocol
1. Never assume `skill_view` is merely showing stale cache — inspect the actual filesystem entry (`junction/symlink` vs physical directory) first.
2. Move any duplicate physical directory under `hermes/skills/` to a backup folder and delete stray `*.rollback-broken` entries.
3. Reconcile via `skill-proof vault reconcile --force` (or recreate the junction pointing strictly to `~/.agents/skills/<skill>`).
4. Verify after every skill edit:
   - Link target points to `~/.agents/skills/<skill>`.
   - Zero stray `<skill>*` sibling entries exist in the client root.
   - Required scripts/references are reachable through the live path.
