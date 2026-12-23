// Applies the theme before first paint so dark mode never flashes white. A file rather
// than an inline script: the hub's Content-Security-Policy (`default-src 'self'`) blocks
// inline scripts. Keep in sync with src/hooks/useThemeMode.ts.
(function () {
  try {
    var q = new URLSearchParams(location.search).get('theme');
    var saved = q === 'dark' || q === 'light' ? q : localStorage.getItem('colonyctl.theme');
    var dark = saved ? saved === 'dark' : matchMedia('(prefers-color-scheme: dark)').matches;
    if (dark) document.body.setAttribute('theme-mode', 'dark');
  } catch (e) {}
})();
