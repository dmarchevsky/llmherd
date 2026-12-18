// Demo-mode assertion driver for the shared Filters: the calendar segment,
// the custom date-time interval, the Usage page taking its whole scope from
// Filters, and the Reviews list scoped the same way. Append this file's body
// to a copy of src/web/index.html and run it headless (see
// filters_time_check.sh):
//   <chromium> --enable-logging=stderr --virtual-time-budget=25000 \
//     --screenshot=out.png "file://<copy>/index.html?demo=1"
// Console prints "ASSERT PASS/FAIL <name>" per check.
addEventListener('load', () => {
  const A = (name, ok, extra) => console.log(`ASSERT ${ok ? 'PASS' : 'FAIL'} ${name}${extra ? ' — ' + extra : ''}`);
  const $ = s => document.querySelector(s);
  const stored = () => JSON.parse(localStorage.getItem('omq.filters') || 'null');
  const HOUR = 3_600_000;
  // The demo's reviews were built around one fixed `now`; keep it so the
  // interval assertions hold however long the run takes.
  const demoNow = Date.now();
  const dt = ms => fStampVal(Math.floor(ms / 6e4) * 6e4);   // minute precision, like the picker
  const setDt = (id, ms) => {
    const el = $(id);
    el.value = dt(ms);
    el.dispatchEvent(new Event('input', { bubbles: true }));   // touching a picker picks Custom
  };
  const plainFilters = win => ({ win, mode: 'tenant', tenants: [], backends: [], models: [], priority: [], from: null, to: null });
  // Press Apply and read the result in one breath. A dialog's `close` task is
  // delivered late under virtual time, so an accepted Apply runs here the
  // same save the close handler performs (it is idempotent).
  const apply = () => {
    const dlg = $('#dlg-filters'), form = $('#dlg-filters form');
    const was = dlg.open;
    form.requestSubmit(form.querySelector('button[value="ok"]'));
    if (was && !dlg.open && dlg.returnValue === 'ok') {
      collectFilters();
      saveFilters();
      S.overview = null;
      poll();
    }
  };

  // Record every usage request the page sends, so the scope assertions can
  // read the wire.
  setTimeout(() => {
    window.__usage = [];
    const orig = window.DemoApi.handle;
    window.DemoApi.handle = (m, p, b) => {
      if (p.startsWith('usage')) window.__usage.push(p);
      return orig(m, p, b);
    };
  }, 900);

  // --- cal-seg: the calendar segment exists and picking This month persists.
  setTimeout(() => {
    openFilters();
    const r = w => $(`#dlg-filters input[name="fwin"][value="${w}"]`);
    A('cal-seg-segment', !!(r('week') && r('month') && r('all')), 'week · month · all radios exist');
  }, 1200);
  setTimeout(() => {
    $('#dlg-filters input[name="fwin"][value="month"]').click();
    apply();
    const st = stored();
    A('cal-seg-month-stored', st?.win === 'month' && S.filters.win === 'month' && !$('#dlg-filters').open,
      `win=${st?.win}`);
  }, 1600);

  // --- custom-interval: both ends store; a backwards range is refused with
  // the dialog staying open; a preset click clears the dates.
  setTimeout(() => {
    openFilters();
    setDt('#f-from', demoNow - 3 * HOUR);
    setDt('#f-to', demoNow - 1 * HOUR);
    A('custom-interval-radio', $('#dlg-filters input[name="fwin"][value="custom"]').checked,
      'typing in a picker picks Custom');
  }, 2000);
  setTimeout(() => {   // make it run backwards, then Apply
    setDt('#f-from', demoNow - 0.5 * HOUR);
    setDt('#f-to', demoNow - 1.5 * HOUR);
    apply();
    A('custom-interval-back-open', $('#dlg-filters').open, 'a backwards range keeps the dialog open');
    const t = $('#toasts .flash');
    A('custom-interval-back-toast', !!t && t.textContent.includes('Pick a start before the end'),
      t ? t.textContent : 'no toast');
  }, 2400);
  setTimeout(() => {
    $('#dlg-filters input[name="fwin"][value="15m"]').click();
    A('custom-interval-preset-clears', $('#f-from').value === '' && $('#f-to').value === '',
      'a preset click clears both pickers');
  }, 2700);
  setTimeout(() => {
    setDt('#f-from', demoNow - 2 * HOUR);
    setDt('#f-to', demoNow - 1 * HOUR);
    apply();
    const st = stored();
    const ok = st?.win === 'custom' && msEnd(st.from) && msEnd(st.to) && st.to > st.from
      && st.from >= demoNow - 2 * HOUR - 6e4 && st.to <= demoNow - 30 * 6e4;
    A('custom-interval-stored', ok, `win=${st?.win} from=${st?.from} to=${st?.to}`);
  }, 3000);

  // --- usage-scope: no page-local controls, the chip mirrors S.filters, the
  // request carries the stored span, and a clicked row narrows the client list.
  setTimeout(() => { location.hash = '#usage'; }, 3400);
  setTimeout(() => {
    A('usage-scope-controls-gone', !$('#us-period') && !$('#us-dates') && !$('#us-user')
      && !$('#us-model') && !$('#us-backend'), 'period, dates and selects are gone');
    A('usage-scope-filter-btn', getComputedStyle($('#ov-filters')).visibility === 'visible',
      'the Filters button is on the Usage top bar');
    window.__tbH = $('.topbar').offsetHeight;
    const bits = scopeBits().join(' · ');
    const chip = $('#us-chips .us-chip');
    A('usage-scope-chip', !!chip && chip.textContent === bits, chip ? chip.textContent : 'no chip');
    const last = (window.__usage.at(-1) || '').split('?')[1] || '';
    const q = new URLSearchParams(last);
    const sp = scopeSpan();
    A('usage-scope-path-span', q.get('period') === 'custom' && q.get('from') === String(sp.from)
      && q.get('to') === String(sp.to), `…${last.slice(-64)}`);
    A('usage-scope-rows', ($$('#us-table tr[data-us-dim]')).length > 0, 'rows drawn from the demo');
  }, 4700);
  setTimeout(() => $('#us-table tr[data-us-dim]').click(), 5100);
  setTimeout(() => {
    const cl = S.filters.tenants;
    A('usage-scope-pick-tenant', cl.length === 1 && !!cl[0]
      && (stored()?.tenants || []).length === 1, `tenants=${JSON.stringify(cl)}`);
  }, 5900);

  // --- reviews-scope: the interval and the tenant list scope the list, and
  // the chip shows the scope and opens the dialog.
  setTimeout(() => {
    // A close task delayed from the last accepted Apply must no longer find
    // an 'ok' to act on once the driver writes the scope by hand.
    $('#dlg-filters').returnValue = '';
    S.filters = plainFilters('all');
    saveFilters();
    location.hash = '#reviews';
    poll();
  }, 6300);
  setTimeout(() => {
    A('reviews-scope-all', $$('#rv-list .rv-row').length === 6, `${$$('#rv-list .rv-row').length} rows all-time`);
    Object.assign(S.filters, { win: 'custom', from: demoNow - 90 * 6e4, to: demoNow });
    saveFilters();
    poll();
  }, 7300);
  setTimeout(() => {
    const n = $$('#rv-list .rv-row').length;
    A('reviews-scope-interval', n === 3, `${n} rows inside the last 90 min`);
    S.filters = plainFilters('all');
    S.filters.tenants = ['codex-laptop'];
    saveFilters();
    poll();
  }, 8100);
  setTimeout(() => {
    const rows = [...document.querySelectorAll('#rv-list .rv-row')];
    A('reviews-scope-tenant', rows.length === 3 && rows.every(r => r.textContent.includes('codex-laptop')),
      `${rows.length} rows for one tenant`);
    const chip = $('#rv-scope');
    A('reviews-scope-chip', !chip.hidden && chip.textContent.includes('1 tenants')
      && chip.textContent.includes('All time'), chip.textContent);
    A('reviews-scope-filter-btn', getComputedStyle($('#ov-filters')).visibility === 'visible',
      'the Filters button is on the Reviews top bar');
  }, 8900);
  setTimeout(() => $('#rv-scope').click(), 9200);
  setTimeout(() => {
    A('reviews-scope-chip-opens', $('#dlg-filters').open, 'the chip opens the Filters dialog');
    $('#dlg-filters').close();
  }, 9500);

  // --- reviews-default: a rolling preset (the default 15 m first) lists
  // every review — the live "recent" window is not a dated scope — and the
  // client axis still bites on a preset.
  setTimeout(() => {
    $('#dlg-filters').returnValue = '';
    S.filters = plainFilters('15m');
    saveFilters();
    poll();
  }, 9900);
  setTimeout(() => {
    const rows = $$('#rv-list .rv-row');
    A('reviews-default-rolling-all', rows.length === 6 && $('#rv-scope').hidden,
      `${rows.length} rows at the default 15 min, no chip`);
    S.filters = plainFilters('1h');
    S.filters.tenants = ['codex-laptop'];
    saveFilters();
    poll();
  }, 10700);
  setTimeout(() => {
    const rows = [...document.querySelectorAll('#rv-list .rv-row')];
    A('reviews-default-preset-time-open', rows.length === 3
      && rows.every(r => r.textContent.includes('codex-laptop')),
      `${rows.length} rows: a rolling preset gates tenants, not the list's age`);
  }, 11500);

  // --- topbar-equal-height: a page the Filters scope does not cover keeps
  // the same top bar height — the hidden button still holds its box.
  setTimeout(() => { location.hash = '#backends'; poll(); }, 11900);
  setTimeout(() => {
    const h = $('.topbar').offsetHeight;
    A('topbar-equal-height', !!window.__tbH && h === window.__tbH,
      `Backends ${h}px vs Usage ${window.__tbH}px`);
  }, 12700);
}, { once: true });
