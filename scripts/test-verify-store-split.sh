#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# With explicit unittest selectors, run only the verifier suite they name.
if [ "$#" -gt 0 ]; then
  exec python3 "$SCRIPT_DIR/test_verify_store_split.py" "$@"
fi

python3 "$SCRIPT_DIR/test_verify_store_split.py"
python3 "$SCRIPT_DIR/test_verify_m1_test_extraction.py"
exec python3 "$SCRIPT_DIR/test_extract_m1_tools.py"
