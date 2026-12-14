// Demo-mode assertion driver for the priority mark on the Overview: where it
// sits beside a conversation's name, what the four levels draw, and that the
// level every session carries is drawn in a colour that survives both themes.
// Run it like the other two drivers: splice this file's body into a copy of
// src/web/index.html as a <script> before </body>, then
//   <chromium> --headless --no-sandbox --disable-gpu --enable-logging=stderr --v=0 \
//     --virtual-time-budget=6000 --window-size=1280,800 "file://<copy>/index.html?demo=1" 2>&1 | grep ASSERT
// Console prints "ASSERT PASS/FAIL <name>" per check; the checks land at
// 1.4–2.6 s, so anything above ~4 s is enough.
addEventListener('load', () => {
  const A = (name, ok, extra) => console.log(`ASSERT ${ok ? 'PASS' : 'FAIL'} ${name}${extra ? ' — ' + extra : ''}`);
  const $q = s => document.querySelector(s);
  const before = (a, b) => !!(a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING);
  /** Every lane label that wears a mark: the lane column of the Activity panel. */
  const laneRows = () => [...document.querySelectorAll('#ov-timeline .tl-row')]
    .filter(r => r.querySelector('.tl-lab .pri'));
  const heads = () => [...document.querySelectorAll('#ov-now .det-h')].filter(h => h.querySelector('.pri'));

  setTimeout(() => {
    // A mark after the name is what a long name clipped away, so the order is the
    // whole point of the placement: mark first, then the name it marks.
    const lanes = laneRows();
    const lanesOk = lanes.length > 0 && lanes.every(r =>
      before(r.querySelector('.tl-lab .pri'), r.querySelector('.tl-lab b')));
    A('mark-before-name-lane', lanesOk, `${lanes.length} lanes`);
    // In a header the mark sits before the session name, between the client and
    // their `#session`, and stays the control that cycles the level.
    const hs = heads();
    const headsOk = hs.length > 0 && hs.every(h => {
      const sess = [...h.querySelectorAll('.who')].find(w => w.textContent.startsWith('#'));
      const pri = h.querySelector('.pri');
      return !!sess && before(pri, sess) && pri.dataset.action === 'session-pri';
    });
    A('mark-before-name-header', headsOk, `${hs.length} headers`);
  }, 1400);

  setTimeout(() => {
    // Four levels, four marks: the level is told by its shape, so no level may
    // borrow another's mark, and each mark is drawn rather than a font glyph.
    const marks = ['low', 'normal', 'high', 'top'].map(l => PRI[l].m);
    A('four-shapes', new Set(marks).size === 4 && marks.every(m => m.startsWith('<svg')),
      new Set(marks).size + ' distinct');
    // `normal` is the level every session without a pin wears, and `--faint` on a
    // light panel is 2.58:1 — under what a graphic needs to be seen at all.
    // priMark draws a real mark, so the probe reads the level the board reads.
    const probe = document.createElement('div');
    probe.innerHTML = priMark({ session: 'probe', priority: 'normal' });
    document.body.appendChild(probe);
    const want = document.createElement('span');
    want.style.color = 'var(--muted)';
    document.body.appendChild(want);
    A('normal-uses-muted',
      getComputedStyle(probe.querySelector('.pri.normal')).color
        === getComputedStyle(want).color,
      getComputedStyle(probe.querySelector('.pri.normal')).color);
  }, 2600);
});
