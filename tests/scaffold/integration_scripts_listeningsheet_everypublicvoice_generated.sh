#!/usr/bin/env bash
# LS-05: the generator iterates public voices, and refuses to pretend when it cannot render them.
# --dev renders only fake- dev voices. See docs/TEST_PLAN.md LS-05 and owner decision #184.
source "$(dirname "$0")/lib.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
sheet() { "$ROOT/scripts/listening-sheet.sh" "$@"; }

# 1. The shipped catalogue lists no public voice: fail clearly and write nothing.
if sheet --out "$tmp/none" >"$tmp/none.log" 2>&1; then echo "FAIL: no public voice but exit 0"; exit 1; fi
grep -q "no public voice" "$tmp/none.log" || { echo "FAIL: message does not say there is no public voice"; cat "$tmp/none.log"; exit 1; }
grep -q "184" "$tmp/none.log" || { echo "FAIL: message does not name owner decision #184"; exit 1; }
[[ ! -e "$tmp/none" ]] || { echo "FAIL: output written without a public voice"; exit 1; }

# 2. A catalogue with a public voice but no real engine: fail clearly and write nothing.
mkdir -p "$tmp/lic"
printf 'Verdict: CLEAN\n' > "$tmp/lic/test-evidence.md"
cat > "$tmp/voices.toml" <<'TOML'
schema_version = 1

[[voice]]
id = "hi-f-test"
display_name = "Test"
name_status = "pending-owner-approval"
public = true
engine_voice = "test/model"
languages = ["hi"]
gender = "female"
style = "neutral"
licence_ref = "test-evidence.md"
sample_text = "A short original sample sentence."
TOML
if sheet --voices-file "$tmp/voices.toml" --licences-dir "$tmp/lic" --out "$tmp/pub" >"$tmp/pub.log" 2>&1; then echo "FAIL: public voice without engine but exit 0"; exit 1; fi
grep -q "hi-f-test" "$tmp/pub.log" || { echo "FAIL: public voice not named in the message"; cat "$tmp/pub.log"; exit 1; }
grep -q "no real engine" "$tmp/pub.log" || { echo "FAIL: message does not say there is no real engine"; exit 1; }
[[ ! -e "$tmp/pub" ]] || { echo "FAIL: output written without a real engine"; exit 1; }

# 3. --dev renders every fake- voice of the shipped catalogue and nothing else.
sheet --dev --out "$tmp/dev" >/dev/null 2>&1 || { echo "FAIL: --dev run failed"; exit 1; }
want="$(grep '^id = "fake-' "$ROOT/config/voices.toml" | sed 's/id = "\(.*\)"/\1/' | sort)"
have="$(ls "$tmp/dev" | sort)"
[[ -n "$want" && "$want" == "$have" ]] || { echo "FAIL: --dev voices '$have' differ from catalogue dev voices '$want'"; exit 1; }
# --dev with only a public voice has nothing to render.
if sheet --dev --voices-file "$tmp/voices.toml" --licences-dir "$tmp/lic" --out "$tmp/devpub" >/dev/null 2>&1; then echo "FAIL: --dev rendered a public voice"; exit 1; fi
[[ ! -e "$tmp/devpub" ]] || { echo "FAIL: --dev wrote output for a public voice"; exit 1; }
echo "ok: integration_scripts_listeningsheet_everypublicvoice_generated"
