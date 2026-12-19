# Capability Ledger

This directory holds the machine-checked capability ledger used by
`scripts/check-capability-ledger.mjs`.

- `docs/capabilities.json` is the ledger (`schema_version: 1`).
- `docs/capabilities.schema.json` is the normative schema.
- Release-note feature bullets in `CHANGELOG.md` and
  `docs/releases/changelog/*.md` must cite capabilities with
  `[capability:<id>]`.
- Mutation patches live under `tests/capability-mutations/` and are applied only
  in disposable worktrees by the mutation runner.

No command strings, URLs, environment variables, or shell fragments are stored in
the ledger. Witness commands are derived from typed fields.
