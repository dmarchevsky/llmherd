// Demo-mode assertion driver for the folded model list on the Backends page.
// Append this file's body to a copy of src/web/index.html and run it headless
// (tests/web/backends_models_check.sh does both):
//   <chromium> --virtual-time-budget=21000 --window-size=1280,800 \
//     --screenshot=out.png "file://<copy>/index.html?demo=1"
// Console prints "ASSERT PASS/FAIL models-fold-*" per check. Every check runs
// on a timer, so the virtual-time budget must outlast the last step (~16 s).
addEventListener('load', () => {
  const A = (name, ok, extra) => console.log(`ASSERT ${ok ? 'PASS' : 'FAIL'} ${name}${extra ? ' — ' + extra : ''}`);
  const GPU = 'http://gpu-box.lan:11434';   // the demo's one backend with a load API
  const OTHER = 'http://192.168.255.224:8000';  // lists Qwen3.8-27B too
  const MODEL = 'Qwen3.8-27B';              // shared model, hidden on GPU by a scoped rule
  const at = (ms, fn) => setTimeout(fn, ms);
  const rowFor = (url, model) => [...document.querySelectorAll('#backends tr.key-row input[data-serve]')]
    .find(i => i.dataset.url === url && i.dataset.model === model)?.closest('tr.key-row');
  const modelRows = () => [...document.querySelectorAll('#backends tr.key-row')]
    .filter(r => r.querySelector('input[data-serve]'));

  at(300, () => { location.hash = '#backends'; });

  // Open two backends: the one with a load API and one without, so both band
  // kinds show.
  at(1400, () => {
    for (const url of [GPU, OTHER]) {
      document.querySelector(`#backends .bk-row[data-url="${url}"]`)?.click();
    }
  });

  // One row per model, in the key-row band style, one switch per row whose
  // state matches the row's hidden mark. No chip grid left.
  at(2300, () => {
    A('models-fold-grid-gone', !document.querySelector('#backends .models')
      && !document.querySelector('#backends .bk-detail'));
    const gpu = S.state.backends.find(b => b.url === GPU);
    document.querySelector('#backends [data-action="show-all"]')?.click();   // show all 16 models
    const want = new Map([[GPU, gpu.models_available.length],
      [OTHER, S.state.backends.find(b => b.url === OTHER).models_available.length]]);
    const rows = modelRows();
    const counts = new Map();
    for (const r of rows) counts.set(r.querySelector('input[data-serve]').dataset.url,
      (counts.get(r.querySelector('input[data-serve]').dataset.url) || 0) + 1);
    A('models-fold-one-row-per-model', [...want].every(([u, n]) => counts.get(u) === n),
      [...counts].map(([u, n]) => `${u}=${n}/${want.get(u)}`).join(' '));
    const bad = rows.filter(r => {
      const on = r.querySelectorAll('input[data-serve]');
      return on.length !== 1 || on[0].checked === r.classList.contains('is-hidden');
    });
    A('models-fold-switch', rows.length > 1 && !bad.length,
      `${rows.length} rows, ${bad.length} mismatched`);
    A('models-fold-hidden-mark', rowFor(GPU, MODEL)?.classList.contains('is-hidden')
      && !rowFor(GPU, MODEL).querySelector('.Label--danger'), 'hidden row marked by dim + strike, no pill');
  });

  // Switching the shared model on removes its scoped hide rule...
  at(3100, () => { rowFor(GPU, MODEL)?.querySelector('input[data-serve]').click(); });

  at(4000, () => {
    const gone = !(S.modelPolicy.rules || []).some(r => r.action === 'hide'
      && r.pattern.toLowerCase() === MODEL.toLowerCase());
    A('models-fold-scoped-on', gone && !rowFor(GPU, MODEL)?.classList.contains('is-hidden'),
      `${S.modelPolicy.rules.length} rules left after switch on`);
    rowFor(GPU, MODEL)?.querySelector('input[data-serve]').click();   // and off adds one again
  });

  at(4900, () => {
    const scoped = (S.modelPolicy.rules || []).filter(r => r.action === 'hide'
      && r.pattern.toLowerCase() === MODEL.toLowerCase()
      && r.backends.length === 1 && r.backends[0] === GPU);
    A('models-fold-scoped', scoped.length === 1
      && rowFor(GPU, MODEL)?.classList.contains('is-hidden')
      && !rowFor(OTHER, MODEL)?.classList.contains('is-hidden'),
      `${scoped.length} scoped rule(s); other copy hidden: ${rowFor(OTHER, MODEL)?.classList.contains('is-hidden')}`);
  });

  // The header Counter counts the models that are not fully served.
  at(5400, () => {
    const hidden = modelCatalog(S.state).filter(m => m.status !== 'served').length;
    const pc = document.querySelector('#policy-count');
    A('models-fold-counter', pc.textContent === String(hidden) && !pc.hidden && hidden > 0,
      `counter '${pc.textContent}' vs ${hidden} hidden`);
  });

  at(5900, () => { document.querySelector('[data-action="policy"]').click(); });

  at(6400, () => {
    const dlg = document.querySelector('#dlg-policy');
    const mode = document.querySelector('#model-mode input:checked')?.value;
    A('models-fold-dialog', dlg.open && mode === S.modelPolicy.mode
      && /codellama:34b/.test(dlg.querySelector('#policy-rules').textContent),
      `open ${dlg.open}, mode ${mode}`);
    document.querySelector('#policy-add').click();
  });

  at(6900, () => {
    const rule = document.querySelector('#dlg-rule');
    const extra = `dlg-rule open ${rule.open}, policy open ${document.querySelector('#dlg-policy').open}`;
    const stacked = rule.open && document.querySelector('#dlg-policy').open;
    rule.querySelector('button[value="cancel"]').click();   // the form closes, the policy stays
    A('models-fold-dialog-stack', stacked, extra);
  });

  // Remove every hide rule from the dialog: the Counter drops to nothing.
  {
    const removeOne = left => {
      if (!left) return;
      const btn = document.querySelector('#policy-rules [data-action="del-rule"]');
      if (!btn) return;
      btn.click();
      setTimeout(() => removeOne(left - 1), 600);
    };
    at(7500, () => removeOne(8));
  }

  at(11200, () => {
    const pc = document.querySelector('#policy-count');
    A('models-fold-counter-zero', pc.hidden && pc.textContent === ''
      && modelCatalog(S.state).every(m => m.status === 'served'),
      `counter '${pc.textContent}' hidden=${pc.hidden}`);
    A('models-fold-dialog-rules-empty', /No hide rules/.test(document.querySelector('#policy-rules').textContent));
    document.querySelector('#dlg-policy form button[value="cancel"]').click();
  });

  // An old #models address opens the Backends page.
  at(11900, () => { location.hash = '#models'; });

  at(12600, () => {
    A('models-fold-oldlink', document.querySelector('#page-backends').classList.contains('active')
      && document.querySelector('.nav a[data-page="backends"]').classList.contains('active'),
      location.hash);
    A('models-fold-gone', !document.querySelector('#page-models')
      && !document.querySelector('#model-list')
      && !document.querySelector('[data-page="models"]')
      && !document.querySelector('#nav-models')
      && !document.querySelector('.bk-detail'), 'old Models page and markup gone');
  });

  // "A glob-hidden model shows through": a glob rule (not an exact-name rule)
  // hides the row; switching on removes no glob — the row stays hidden.
  at(13300, () => {
    act('POST', 'models/rules', { pattern: MODEL + '*', action: 'hide', backends: [GPU] });
  });

  at(14200, () => { rowFor(GPU, MODEL)?.querySelector('input[data-serve]').click(); });

  at(15000, () => {
    const glob = (S.modelPolicy.rules || []).find(r => r.action === 'hide' && r.pattern === MODEL + '*');
    const row = rowFor(GPU, MODEL);
    A('models-fold-glob-shown', !!glob && row?.classList.contains('is-hidden')
      && row.querySelector('input[data-serve]').checked === false,
      `glob kept: ${!!glob}, row hidden: ${row?.classList.contains('is-hidden')}, checked: ${row?.querySelector('input[data-serve]').checked}`);
    if (glob) act('DELETE', `models/rules/${encodeURIComponent(glob.id)}`);   // clean up
  });

  at(15800, () => {
    A('models-fold-glob-cleared', !rowFor(GPU, MODEL)?.classList.contains('is-hidden')
      && !(S.modelPolicy.rules || []).some(r => r.pattern === MODEL + '*'));
  });

});
