// trace:TASK-HOME-1742 | ai:codex
// Read before paint. Keep the user's choice separate from the displayed palette.
const showcaseTheme = (() => {
  const key = 'aida-theme';
  const media = window.matchMedia ? window.matchMedia('(prefers-color-scheme: dark)') : null;
  let preference = 'light';
  try {
    const stored = localStorage.getItem(key);
    if (stored === 'dark' || stored === 'terminal') preference = 'dark';
    if (stored === 'system') preference = 'system';
  } catch (_) {}
  function apply(choice, persist) {
    preference = choice;
    const dark = choice === 'dark' || (choice === 'system' && media && media.matches);
    document.documentElement.setAttribute('data-theme', dark ? 'terminal' : 'paper');
    if (persist) {
      try { localStorage.setItem(key, choice); } catch (_) {}
    }
  }
  apply(preference, false);
  return {media, apply, get preference() { return preference; }};
})();
