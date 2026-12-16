// Demo-mode reload check for the collapsible side rail: the collapsed choice
// stored by rail_collapse_check.driver.js must come back on a fresh load of
// the same profile — the class applied, the chevron flipped. Run it as the
// second page load on the --user-data-dir the first driver left behind (see
// rail_collapse_check.sh). Console needs --enable-logging=stderr.
addEventListener('load', () => {
  const A = (name, ok, extra) => console.log(`ASSERT ${ok ? 'PASS' : 'FAIL'} ${name}${extra ? ' — ' + extra : ''}`);
  setTimeout(() => {
    const on = document.body.classList.contains('nav-collapsed');
    A('rail-reload-class', on);
    const b = document.querySelector('.brand-collapse');
    A('rail-reload-toggle', /Expand/.test(b.getAttribute('aria-label')), b.getAttribute('aria-label'));
  }, 800);
})();
