# Staged Auto-Fix Quality Workflow Design

## Outcome

Provide an opt-in command that repairs safe formatting and Clippy issues in
staged content before the existing read-only pre-commit gate rejects them.

## Constraints

- Keep `scripts/check-staged-quality.sh` and the installed pre-commit hook
  read-only, fail-closed, and byte-identical to their current contract.
- Operate on the full staged index snapshot in a temporary checkout.
- Never rewrite or restage unstaged files.
- Refuse staged paths with unstaged changes or staged symlinks before making
  any mutation.
- Copy back and restage only paths already staged by the user; roll back
  worktree copies if copy-back fails.
- Run the existing quality gate after fixes; non-auto-fixable diagnostics
  (`neurostrata-f5bz`) fail with manual-repair guidance.
- Use local tools only; do not install dependencies.
- Preserve filenames with whitespace and support the repository's Bash 3.2
  minimum.
- Keep this workflow in a separate PR from unrelated remediation.

## Interface

Add `scripts/fix-staged-quality.sh`, invoked directly or through
`npm run fix:staged`.

The command:

1. Enumerates staged added/copied/modified/renamed/type-changed paths, excluding
   deletions and `.NeuroStrata/`.
2. Refuses any staged path with unstaged differences.
3. Materializes the full index with `git checkout-index`.
4. Runs `rustfmt`, Prettier `--write`, ESLint `--fix`, and
   `cargo clippy --fix --workspace --all-targets --locked --allow-dirty
--allow-staged --allow-no-vcs` in that temporary checkout. The temporary
   checkout has no VCS metadata, so Cargo requires `--allow-no-vcs`.
5. Copies fixed staged paths back with metadata preserved and restages exactly
   those paths.
6. Runs `scripts/check-staged-quality.sh`.

## Failure Behavior

- Missing tools fail with the same setup guidance as the gate.
- Staged symlinks are refused before checkout or tool execution.
- Formatter or compiler failure leaves the working tree and index unchanged
  when it occurs before copy-back.
- Copy-back failure restores prior worktree contents before exiting nonzero.
- A gate failure after fixes (`neurostrata-f5bz`) leaves applied fixes staged and
  exits nonzero so the agent can repair only non-auto-fixable diagnostics.
- No staged paths is a successful no-op.

## Verification

Add `scripts/test-fix-staged-quality.sh` with fake local tools proving:

- Rust, Prettier, ESLint, and Clippy fix modes run in the index snapshot.
- Only staged paths are copied back and restaged.
- Unstaged source edits are never imported from Clippy's temporary checkout.
- Partially staged paths fail before mutation and preserve index/worktree
  hashes.
- The existing gate is rerun after fixes.
- Missing tools and fixer failures propagate nonzero.
- Empty staging is a no-op.
- Wire the fixture suite into CI and document the workflow in
  `CONTRIBUTING.md` and `AGENTS.md`.
