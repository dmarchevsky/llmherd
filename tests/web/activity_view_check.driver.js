// Demo-mode assertion driver for the Activity view enhancements: the
// backend/user grouping toggle, the resizable name column and the Capacity
// session pills. Append this file's body to a copy of src/web/index.html and
// run it headless (see activity_view_check.sh):
//   <chromium> --enable-logging=stderr --virtual-time-budget=20000 \
//     --screenshot=out.png "file://<copy>/index.html?demo=1"
// Console prints "ASSERT PASS/FAIL <name>" per check.
addEventListener('load', () => {
  const A = (name, ok, extra) => console.log(`ASSERT ${ok ? 'PASS' : 'FAIL'} ${name}${extra ? ' — ' + extra : ''}`);
  const $ = s => document.querySelector(s);

  // The toggle: present, two choices, backend is the default; at desktop
  // width the name-column handle stands in the graph.
  setTimeout(() => {
    const seg = $('#ov-tl-group');
    A('activity-seg', !!seg && seg.querySelectorAll('input[name="tl-group"]').length === 2);
    A('activity-default-backend', S.tlGroup === 'backend'
      && $('input[name="tl-group"][value="backend"]').checked);
    A('activity-resizer-here', !!$('.tl .tl-resizer'), 'a handle sits on the name seam');
  }, 1200);

  // By user: rows regroup under identities (the demo's clients), each header
  // carries its colour swatch, and the choice persists.
  setTimeout(() => { $('input[name="tl-group"][value="user"]').click(); }, 1600);
  setTimeout(() => {
    const heads = [...document.querySelectorAll('#ov-timeline .tl-grp .bk-name')].map(e => e.textContent);
    const bks = (S.overview || {}).backends || [];
    A('activity-user-headers', heads.length > 0 && heads.every(h => !bks.some(b => b.label === h || b.name === h)),
      heads.join(', '));
    A('activity-user-swatched', [...document.querySelectorAll('#ov-timeline .tl-grp')].every(g => g.querySelector('.sw')));
    A('activity-user-stored', localStorage.getItem('omq.tlGroup') === 'user' && S.tlGroup === 'user');
  }, 2000);

  // Back to backend: group headers name backends again.
  setTimeout(() => { $('input[name="tl-group"][value="backend"]').click(); }, 2300);
  setTimeout(() => {
    const bks = (S.overview || {}).backends || [];
    A('activity-backend-back', bks.some(b => [...document.querySelectorAll('#ov-timeline .tl-grp .bk-name')]
      .some(e => e.textContent === (b.name || b.label))), 'a backend header is back');
  }, 2700);

  // Capacity: pills, not bars. Running sessions as marked pills, waits dashed,
  // one free square per free slot; the bar markup is gone everywhere.
  setTimeout(() => {
    const runs = (S.state || {}).runs || [];
    const pills = [...document.querySelectorAll('#ov-capacity .cpill')];
    A('activity-bars-gone', !$('#ov-capacity .cap-bar') && !$('#ov-capacity .q-track')
      && !document.querySelector('#ov-capacity .q2-bar'));
    A('activity-pills-shown', pills.length > 0 && pills.every(p => p.querySelector('.pri')
      || p.classList.contains('free')), `${pills.length} pills`);
    const rows = [...document.querySelectorAll('#ov-capacity .cap-row')];
    A('activity-pills-rowed', rows.length > 0 && rows.every(r => !!r.querySelector('.cap-pills')));
    const runPills = pills.filter(p => !p.classList.contains('q') && !p.classList.contains('free'));
    // A run on an offline or loading backend has no row to stand on — as
    // before the pills — so the pills match the runs that do have one.
    const bks = (S.overview || {}).backends || [];
    const parked = r => !bks.some(b => (b.label === r.backend || b.name === r.backend) && b.online && !b.loading);
    const expect = runs.filter(r => !parked(r)).length;
    A('activity-run-named', runPills.length === expect && runPills.every(p => p.textContent.trim().length > 0),
      `${runPills.length} run pills for ${expect} live runs (${runs.length} total)`);
    A('activity-wait-dashed', [...document.querySelectorAll('#ov-capacity .cpill.q')].length > 0,
      'the demo queue draws dashed pills');
    // Free squares per backend row must equal that backend's free slots.
    const rowFree = [...document.querySelectorAll('#ov-capacity .cap-row')]
      .map(r => r.querySelectorAll('.cpill.free').length);
    const expectFree = bks.map(b => (b.online && !b.loading && b.free > 0 ? b.free : 0));
    const freeOk = bks.length > 0 && expectFree.every((n, i) => rowFree[i] === n);
    A('activity-free-per-slot', freeOk, `rows ${rowFree.join(',')}, expected ${expectFree.join(',')}`);
  }, 3100);

  // The name column: a scripted drag grows it, stores the width and leaves
  // the box's own width untouched; a double-click resets.
  setTimeout(() => {
    const tl = $('#ov-timeline .tl');
    const rz = tl.querySelector('.tl-resizer');
    const w0 = tl.getBoundingClientRect().width;
    const r = rz.getBoundingClientRect();
    const pt = (type, x) => rz.dispatchEvent(new PointerEvent(type, { bubbles: true, clientX: x, pointerId: 1 }));
    pt('pointerdown', r.x + 4);
    pt('pointermove', r.x + 4 + 80);
    pt('pointerup', r.x + 4 + 80);
    const lab = parseFloat(getComputedStyle(tl).getPropertyValue('--tl-lab'));
    A('activity-drag-widens', lab >= 200, `--tl-lab now ${lab}`);
    A('activity-drag-box-fixed', Math.abs(tl.getBoundingClientRect().width - w0) < 1, 'the box never moved');
    A('activity-drag-stored', +localStorage.getItem('omq.tlLab') === Math.round(lab),
      `stored ${localStorage.getItem('omq.tlLab')}`);
  }, 3500);
  setTimeout(() => {
    $('#ov-timeline .tl-resizer').dispatchEvent(new MouseEvent('dblclick', { bubbles: true }));
  }, 3900);
  setTimeout(() => {
    const tl = $('#ov-timeline .tl');
    const lab = parseFloat(getComputedStyle(tl).getPropertyValue('--tl-lab'));
    A('activity-drag-reset', !localStorage.getItem('omq.tlLab') && lab > 140 && lab < 170,
      `back to ${lab}px`);
  }, 4300);
}, { once: true });
