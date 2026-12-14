// Demo-mode assertion driver for the priority mark on the Overview: where it
// sits beside a conversation's name, what the four levels draw, that the level
// every session carries is drawn in a colour that survives both themes, and that
// clicking a header mark moves the level. Run it like the other two drivers:
// splice this file's body into a copy of src/web/index.html as a <script> before
// </body>, then
//   <chromium> --headless --no-sandbox --disable-gpu --enable-logging=stderr --v=0 \
//     --virtual-time-budget=10000 --window-size=1280,800 "file://<copy>/index.html?demo=1" 2>&1 | grep ASSERT
// Console prints "ASSERT PASS/FAIL <name>" per check; the checks land at
// 1.4–6.2 s, so anything above ~8 s is enough.
addEventListener('load', () => {
  const A = (name, ok, extra) => console.log(`ASSERT ${ok ? 'PASS' : 'FAIL'} ${name}${extra ? ' — ' + extra : ''}`);
  const before = (a, b) => !!(a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING);
  const LEVELS = ['low', 'normal', 'high', 'top'];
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
    // A lane whose request belongs to no session wears nothing, but it keeps the
    // slot — same width, not merely the same class — so every name in the column
    // starts on one edge.
    const labs = [...document.querySelectorAll('#ov-timeline .tl-lab')];
    const marked = labs.filter(l => l.querySelector('.pri'));
    const slot = document.querySelector('#ov-timeline .tl-lab .pri-slot');
    const mark = document.querySelector('#ov-timeline .tl-lab .pri');
    A('sessionless-keeps-slot', labs.length > marked.length && !!slot && !!mark
        && slot.offsetWidth > 0 && slot.offsetWidth === mark.offsetWidth,
      `${marked.length} marked of ${labs.length}; slot ${slot?.offsetWidth}px vs mark ${mark?.offsetWidth}px`);
  }, 1400);

  setTimeout(() => {
    // Four levels, four marks: the level is told by its shape, so no level may
    // borrow another's, and each mark is drawn rather than a font glyph. The
    // canonical string is what the parser makes of the table, so a comparison is
    // against what a browser actually holds, not against template source.
    const canon = LEVELS.map(l => {
      const t = document.createElement('span');
      t.innerHTML = PRI[l].m;
      return t.innerHTML;
    });
    A('four-shapes', new Set(canon).size === 4 && canon.every(m => m.startsWith('<svg')),
      new Set(canon).size + ' distinct');
    // What the board draws is what the table says: every mark on screen is one of
    // the four, drawn as one aria-hidden svg (the span beside it carries the label).
    const drawn = [...document.querySelectorAll('.pri')];
    const okDrawn = drawn.length > 0 && drawn.every(p => {
      const svgs = p.querySelectorAll('svg');
      return svgs.length === 1 && svgs[0].getAttribute('aria-hidden') === 'true'
        && canon.includes(p.innerHTML);
    });
    A('marks-render-as-drawn', okDrawn, `${drawn.length} marks on screen`);
    // `normal` is the level every session without a pin wears, and `--faint` on a
    // light panel is 2.58:1 — under what a graphic needs to be seen at all.
    const probe = document.createElement('div');
    probe.innerHTML = priMark({ session: 'probe', priority: 'normal' });
    const want = document.createElement('span');
    want.style.color = 'var(--muted)';
    document.body.append(probe, want);
    A('normal-uses-muted',
      getComputedStyle(probe.querySelector('.pri.normal')).color
        === getComputedStyle(want).color,
      getComputedStyle(probe.querySelector('.pri.normal')).color);
    probe.remove(); want.remove();
    // Click one header mark and let the next poll say what the pin did. The tag is
    // named, and it is the one whose own request asks for `top`: a pin of `normal`
    // must hold the flat bar rather than hand the level back to that request —
    // the server stores a `normal` pin, it does not clear it.
    const m = document.querySelector('#ov-now .det-h .pri[data-tag="a3f19c"]');
    if (!m || m.dataset.pri !== 'top') {
      A('cycle-advances', false, m ? `starts at ${m.dataset.pri}, fixture changed` : 'no mark for a3f19c');
      A('cycle-pins-normal', false, 'skipped');
      return;
    }
    window.__pri = { stage: 'first' };
    m.click();
  }, 2600);

  setTimeout(() => {
    if (!window.__pri) return;
    const m = document.querySelector('#ov-now .det-h .pri[data-tag="a3f19c"]');
    const at = m ? m.dataset.pri : 'gone';
    if (window.__pri.stage !== 'first') return;
    A('cycle-advances', at === 'low', 'a3f19c top -> ' + at);
    if (at !== 'low') { A('cycle-pins-normal', false, 'skipped'); window.__pri = null; return; }
    window.__pri = { stage: 'second' };
    m.click();
  }, 4400);

  setTimeout(() => {
    if (!window.__pri) return;
    const m = document.querySelector('#ov-now .det-h .pri[data-tag="a3f19c"]');
    // normal -> the flat bar, while the request itself still asks for `top`.
    A('cycle-pins-normal', !!m && m.dataset.pri === 'normal',
      'a3f19c low -> ' + (m ? m.dataset.pri : 'gone') + ' (its request asks for top)');
    window.__pri = null;
  }, 6200);
});
