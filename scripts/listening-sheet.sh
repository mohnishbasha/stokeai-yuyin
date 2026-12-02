#!/usr/bin/env bash
# Generates the manual listening score sheet (docs/TEST_PLAN.md section 11, S3-T15).
#
# Renders the 40 utterances of scripts/listening/utterances.tsv for every public voice to
# out/listening/{voice}/ and writes out/listening/{voice}/score-sheet.csv. The work is done by
# crates/yuyin-gateway/examples/listening_sheet.rs through the voice registry, the text front end
# and the worker pool.
#
# Usage: scripts/listening-sheet.sh [--dev] [--out DIR] [--voices-file F] [--licences-dir D]
#   --dev  render the FakeEngine dev voices (sine sweeps) to test the generator. Not a listening
#          result.
#
# With no public voice, or with no real engine, it exits non-zero and writes nothing. Real voices
# wait for owner decision #184. Output is under out/, which is gitignored: never commit it.
set -euo pipefail
cd "$(dirname "$0")/.."
exec cargo run --quiet --locked -p yuyin-gateway --example listening_sheet -- "$@"
