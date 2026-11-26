import { useSyncExternalStore } from "react";
import {
  getThemePreference,
  setThemePreference,
  subscribeToTheme,
} from "../theme";

export function ThemeControl() {
  const preference = useSyncExternalStore(subscribeToTheme, getThemePreference);
  return (
    <label className="theme-control">
      Тема
      <select
        value={preference}
        onChange={(event) => {
          const selected = event.currentTarget.value;
          if (
            selected === "light" ||
            selected === "dark" ||
            selected === "system"
          )
            setThemePreference(selected);
        }}
      >
        <option value="light">Светлая</option>
        <option value="dark">Тёмная</option>
        <option value="system">Системная</option>
      </select>
    </label>
  );
}
