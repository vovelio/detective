export type ThemePreference = "light" | "dark" | "system";

const storageKey = "detective.theme.v1";
let preference: ThemePreference = "system";
let darkMode: MediaQueryList;
const listeners = new Set<() => void>();

function applyTheme() {
  const theme =
    preference === "system"
      ? darkMode.matches
        ? "dark"
        : "light"
      : preference;
  const root = document.documentElement;
  root.dataset.theme = theme;
  const themeColor = document.querySelector<HTMLMetaElement>(
    'meta[name="theme-color"]',
  );
  themeColor?.setAttribute("content", getComputedStyle(root).backgroundColor);
}

export function initializeTheme() {
  try {
    const saved = localStorage.getItem(storageKey);
    if (saved === "light" || saved === "dark" || saved === "system") {
      preference = saved;
    }
  } catch {
    // Privacy settings can make storage unavailable.
  }
  darkMode = window.matchMedia("(prefers-color-scheme: dark)");
  darkMode.addEventListener("change", applyTheme);
  applyTheme();
}

export function setThemePreference(next: ThemePreference) {
  if (next === preference) return;
  preference = next;
  try {
    localStorage.setItem(storageKey, next);
  } catch {
    // Keep the selection for this page even without storage.
  }
  applyTheme();
  listeners.forEach((listener) => listener());
}

export function getThemePreference() {
  return preference;
}

export function subscribeToTheme(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}
