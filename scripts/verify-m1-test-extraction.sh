#!/usr/bin/env bash
# M1 ladybug test-module extraction evals (issue #876).
#
# Runs the S1/S2/S3/S4/S6/S7 checks from
# docs/superpowers/plans/2026-12-22-ladybug-m1-test-module-extraction.md and
# exits non-zero if any check fails. See verify_m1_test_extraction.py for the
# check definitions and inputs.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec python3 "$SCRIPT_DIR/verify_m1_test_extraction.py" "$@"
