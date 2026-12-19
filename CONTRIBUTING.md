# Contributing to TangoLens

Thank you for helping improve TangoLens. Keep changes minimal, tested, and verifiable.

## Ground Rules

1. **One Issue = One Focused PR**: Open or reference an issue before submitting non-trivial changes.
2. **DCO Sign-Off Required**: Sign every commit with `git commit -s` (Developer Certificate of Origin).
3. **Tests Required**: Include unit or integration tests covering behavior changes and bug fixes.
4. **No Proprietary Code**: Do not submit copied proprietary source, binaries, trademarks, or unattributed assets.
5. **Local Verification Before Opening a PR**:

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked --all
node scripts/zero-leak-guard.mjs --worktree --history
```

All CI checks must pass before review and merge.

## Enabling Local Git Hooks

After cloning, enable the repository's commit/push hygiene hooks:

```powershell
git config core.hooksPath .githooks
```
