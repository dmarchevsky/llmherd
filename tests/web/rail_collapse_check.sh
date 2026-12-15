#!/usr/bin/env bash
# Headless UI check for the collapsible side rail (see the driver file for
# the assertions). Copies the web bundle to a scratch dir, splices the driver
# into the copied index.html, and runs a headless Chromium; prints every
# ASSERT line and exits non-zero only when a rail-* one fails.
# Prints SKIP and exits 0 when no browser binary is available.
set -u
root="$(cd "$(dirname "$0")/../.." && pwd)"
driver="$root/tests/web/rail_collapse_check.driver.js"
reload="$root/tests/web/rail_collapse_reload.driver.js"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

CH=""
for c in chromium chromium-browser google-chrome \
  "$HOME/.cache/ms-playwright/chromium_headless_shell-1259/chrome-headless-shell-linux64/chrome-headless-shell" \
  "$HOME/.cache/ms-playwright/chromium_headless_shell-1208/chrome-headless-shell-linux64/chrome-headless-shell"; do
  if command -v "$c" >/dev/null 2>&1 || [ -x "$c" ]; then CH="$c"; break; fi
done
if [ -z "$CH" ]; then
  echo "SKIP rail_collapse_check: no headless Chromium found"
  exit 0
fi

cp "$root/src/web/index.html" "$root/src/web/app.css" "$root/src/web/app.js" \
   "$root/src/web/demo.js" "$root/src/web/login.js" "$tmp/"
# index.html references the vendored files flat (primer.css, icons.js);
# the server serves them the same way.
cp "$root/src/web/vendor/"* "$tmp/" 2>/dev/null
[ -f "$root/src/web/logo.png" ] && cp "$root/src/web/logo.png" "$tmp/"
cp "$tmp/index.html" "$tmp/reload.html"
python3 - "$tmp/index.html" "$driver" <<'PY'
import sys
html = open(sys.argv[1]).read()
driver = open(sys.argv[2]).read()
i = html.rindex('</body>')
open(sys.argv[1], 'w').write(html[:i] + '<script>\n' + driver + '\n</script>\n' + html[i:])
PY
python3 - "$tmp/reload.html" "$reload" <<'PY'
import sys
html = open(sys.argv[1]).read()
driver = open(sys.argv[2]).read()
i = html.rindex('</body>')
open(sys.argv[1], 'w').write(html[:i] + '<script>\n' + driver + '\n</script>\n' + html[i:])
PY

# A fresh --user-data-dir keeps this run's localStorage on its own: the driver
# asserts the value it stores, not one an earlier page left behind.
out=$("$CH" --no-sandbox --disable-gpu --enable-logging=stderr --virtual-time-budget=20000 \
  --window-size=1280,800 --user-data-dir="$tmp/profile" \
  "file://$tmp/index.html?demo=1" 2>&1)
# Second load on the same profile: the run above ends collapsed, so this one
# must come back with the rail already collapsed (the reload-restore path).
out2=$("$CH" --no-sandbox --disable-gpu --enable-logging=stderr --virtual-time-budget=20000 \
  --window-size=1280,800 --user-data-dir="$tmp/profile" \
  "file://$tmp/reload.html?demo=1" 2>&1)
out="$out
$out2"
echo "$out" | grep -o 'ASSERT \(PASS\|FAIL\) rail-[^"]*' | sed 's/^CONSOLE:[0-9]*] //; s/", source:.*//'
if echo "$out" | grep -q 'ASSERT FAIL rail-'; then
  echo "rail_collapse_check: FAILED"
  exit 1
fi
if ! echo "$out" | grep -q 'ASSERT PASS rail-toggle-on' \
   || ! echo "$out" | grep -q 'ASSERT PASS rail-reload-class'; then
  echo "rail_collapse_check: no assertions surfaced (browser silent?)"
  exit 1
fi
echo "rail_collapse_check: ok"
