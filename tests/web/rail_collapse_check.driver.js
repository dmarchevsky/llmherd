// Demo-mode assertion driver for the collapsible side rail. Append this
// file's body to a copy of src/web/index.html and run it headless:
//   <chromium> --enable-logging=stderr --virtual-time-budget=20000 \
//     --window-size=1280,800 "file://<copy>/index.html?demo=1"
// Console prints "ASSERT PASS/FAIL <name>" per check. Console logging must
// be on (--enable-logging=stderr); without it the harness is silent.
addEventListener('load', () => {
  const A = (name, ok, extra) => console.log(`ASSERT ${ok ? 'PASS' : 'FAIL'} ${name}${extra ? ' — ' + extra : ''}`);
  const vis = el => el && getComputedStyle(el).display !== 'none';

  // rail-toggle: the brand chevron toggles the collapsed class both ways.
  setTimeout(() => {
    const btn = document.querySelector('.brand-collapse');
    A('rail-button-present', !!btn);
    btn.click();
    A('rail-toggle-on', document.body.classList.contains('nav-collapsed'));
    btn.click();
    A('rail-toggle-off', !document.body.classList.contains('nav-collapsed'));
  }, 400);

  // rail-icons-only: while collapsed the labels and counters hide, the icons
  // stay, and every link keeps its accessible name.
  setTimeout(() => {
    document.querySelector('.brand-collapse').click();
  }, 900);
  setTimeout(() => {
    const links = [...document.querySelectorAll('.nav nav a')];
    A('rail-labels-hidden', links.every(a => !vis(a.querySelector('.lbl'))),
      links.length + ' links');
    A('rail-counters-hidden', [...document.querySelectorAll('.nav .Counter')]
      .every(c => !vis(c)));
    A('rail-icons-visible', links.every(a => vis(a.querySelector('.nav-ico'))));
    A('rail-names-kept', links.every(a => a.getAttribute('aria-label') === a.querySelector('.lbl').textContent.trim()),
      links.map(a => a.getAttribute('aria-label')).join(' '));
    A('rail-toggle-tooltip', /Expand/.test(document.querySelector('.brand-collapse').getAttribute('aria-label')),
      document.querySelector('.brand-collapse').getAttribute('aria-label'));
  }, 1300);

  // rail-signout-visible: collapsed, the identity line hides but the only
  // logout control stays on one line.
  setTimeout(() => {
    const so = document.querySelector('.signout');
    const one = vis(so) && so.offsetHeight < 26;
    A('rail-signout-visible', one && !vis(document.getElementById('whoami')),
      so.offsetHeight + 'px');
  }, 1600);

  // rail-persist: the choice is stored for the next page load.
  setTimeout(() => {
    A('rail-persist', localStorage.getItem('omq.navCollapsed') === '1',
      localStorage.getItem('omq.navCollapsed'));
  }, 1600);

  // rail-routes: from the collapsed rail the Models icon navigates and stays
  // marked active.
  setTimeout(() => {
    document.querySelector('.nav a[data-page="models"]').click();
  }, 2000);
  setTimeout(() => {
    const a = document.querySelector('.nav a[data-page="models"]');
    A('rail-routes', location.hash === '#models' && a.classList.contains('active'),
      `${location.hash} active=${a.classList.contains('active')}`);
  }, 2400);
})();
