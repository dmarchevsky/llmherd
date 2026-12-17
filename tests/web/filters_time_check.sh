#!/usr/bin/env bash
# Headless shared-Filters time check: copy the demo bundle to a scratch dir,
# splice filters_time_check.driver.js into index.html, run a headless Chromium
# and grep the ASSERT lines. Prints SKIP and exits 0 when no browser is present.
set -u
cd "$(dirname "$0")/../.." || exit 1
SRC=src/web
DRIVER=tests/web/filters_time_check.driver.js
D=$(mktemp -d) || exit 1
trap 'rm -rf "$D"' EXIT
cp "$SRC/index.html" "$SRC/app.css" "$SRC/app.js" "$SRC/demo.js" "$SRC/login.js" "$SRC/vendor/primer.css" "$SRC/vendor/icons.js" "$D/" || exit 1
sed 's#</body>##' "$SRC/index.html" > "$D/index.html"
printf '<script>\n' >> "$D/index.html"
cat "$DRIVER" >> "$D/index.html"
printf '</script>\n</body>' >> "$D/index.html"

BIN=${CHROMIUM_BIN:-}
if [ -z "$BIN" ]; then
  for c in chromium chromium-browser google-chrome; do
    command -v "$c" >/dev/null 2>&1 && BIN=$(command -v "$c") && break
  done
fi
if [ -z "$BIN" ]; then
  BIN=$(ls -1 "$HOME"/.cache/ms-playwright/*/chrome-headless-shell-linux64/chrome-headless-shell 2>/dev/null | sort | tail -1)
fi
if [ -z "$BIN" ] || [ ! -x "$BIN" ]; then echo "SKIP: no headless Chromium found"; exit 0; fi

OUT=$("$BIN" --no-sandbox --disable-gpu --hide-scrollbars --enable-logging=stderr \
  --virtual-time-budget=25000 --window-size=1280,900 \
  --screenshot="$D/out.png" "file://$D/index.html?demo=1" 2>&1)
echo "$OUT" | grep -a 'ASSERT' || { echo "no ASSERT lines — the driver did not run"; exit 1; }
if echo "$OUT" | grep -a 'ASSERT FAIL'; then
  echo "filters_time_check: FAIL"; exit 1
fi
echo "filters_time_check: all assertions passed"
