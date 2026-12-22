import { useCallback, useEffect, useState } from 'react';
import { useMediaQuery } from './useMediaQuery';

export type ThemeMode = 'light' | 'dark';

const STORAGE_KEY = 'colonyctl.theme';

function readOverride(): ThemeMode | null {
  const fromUrl = new URLSearchParams(window.location.search).get('theme');
  if (fromUrl === 'light' || fromUrl === 'dark') return fromUrl;
  try {
    const saved = window.localStorage.getItem(STORAGE_KEY);
    return saved === 'light' || saved === 'dark' ? saved : null;
  } catch {
    return null;
  }
}

function persist(mode: ThemeMode | null): void {
  try {
    if (mode === null) window.localStorage.removeItem(STORAGE_KEY);
    else window.localStorage.setItem(STORAGE_KEY, mode);
  } catch {
    // Storage can be unavailable (private mode); the toggle still works for this page.
  }
}

/**
 * Light/dark mode using Semi's `body[theme-mode="dark"]` switch.
 * Follows the OS until the user picks a mode; picking the OS mode again
 * clears the override. `?theme=dark|light` forces a mode for this page.
 */
export function useThemeMode(): { mode: ThemeMode; followsSystem: boolean; toggle: () => void } {
  const systemDark = useMediaQuery('(prefers-color-scheme: dark)');
  const [override, setOverride] = useState<ThemeMode | null>(readOverride);
  const mode: ThemeMode = override ?? (systemDark ? 'dark' : 'light');

  useEffect(() => {
    if (mode === 'dark') document.body.setAttribute('theme-mode', 'dark');
    else document.body.removeAttribute('theme-mode');
  }, [mode]);

  const toggle = useCallback(() => {
    const next: ThemeMode = mode === 'dark' ? 'light' : 'dark';
    const system: ThemeMode = systemDark ? 'dark' : 'light';
    const nextOverride = next === system ? null : next;
    persist(nextOverride);
    setOverride(nextOverride);
  }, [mode, systemDark]);

  return { mode, followsSystem: override === null, toggle };
}
