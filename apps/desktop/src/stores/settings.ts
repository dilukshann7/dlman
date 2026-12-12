import { create } from "zustand";
import type { Theme, Settings } from "@/types";

interface SettingsState {
  // Settings as an object (for easy passing to dialogs)
  settings: Settings;
  // Whether settings have been loaded from backend
  loaded: boolean;

  // Actions
  setTheme: (theme: Theme) => void;
  setDevMode: (devMode: boolean) => void;
  updateSettings: (settings: Partial<Settings>) => Promise<void>;
  setDefaultDownloadPath: (path: string) => void;
  // Load settings from backend (SQLite - single source of truth)
  loadFromBackend: () => Promise<void>;
  // Save current settings to backend
  saveToBackend: () => Promise<void>;
}

const getDefaultDownloadPath = (): string => {
  return '~/Downloads/DLMan';
};

const defaultSettings: Settings = {
  default_download_path: getDefaultDownloadPath(),
  max_concurrent_downloads: 4,
  default_segments: 8,
  global_speed_limit: null,
  theme: "system",
  dev_mode: false,
  minimize_to_tray: true,
  start_on_boot: true,
  browser_integration_port: 7899,
  remember_last_path: true,
  max_retries: 5,
  retry_delay_seconds: 30,
  // Notification settings
  notify_on_complete: true,
  notify_on_error: true,
  notify_sound: true,
  // Toast settings (in-app notifications)
  toast_show_success: true,
  toast_show_error: true,
  toast_show_info: true,
  // Update settings
  auto_check_updates: true,
  // Localization
  language: "en",
  font: null,
  // Temp/scratch storage for in-progress segment files
  temp_storage: { mode: "auto", custom_path: null },
};

let settingsUpdates: Promise<void> = Promise.resolve();

/** Fill preferences the saved settings do not contain with their defaults. */
export function withDefaults(saved: Partial<Settings>): Settings {
  const settings = { ...defaultSettings } as Settings;
  for (const [key, value] of Object.entries(saved)) {
    if (value !== undefined) (settings as unknown as Record<string, unknown>)[key] = value;
  }
  return settings;
}

export const useSettingsStore = create<SettingsState>()(
  (set, get) => ({
    // Settings object
    settings: defaultSettings,
    loaded: false,

    // Actions
    setTheme: (theme) => {
      set((state) => ({
        settings: { ...state.settings, theme },
      }));
      // Auto-save to backend
      get().saveToBackend();
    },
    setDevMode: (dev_mode) => {
      set((state) => ({
        settings: { ...state.settings, dev_mode },
      }));
      // Auto-save to backend
      get().saveToBackend();
    },
    updateSettings: (newSettings) => {
      const update = settingsUpdates.then(async () => {
        const settings = { ...get().settings, ...newSettings };
        const isTauri = typeof window !== 'undefined' && (window as any).__TAURI_INTERNALS__ !== undefined;
        if (isTauri && !get().loaded) throw new Error('Settings are still loading. Try again.');
        // Auto-save to backend before publishing settings, including native login registration.
        if (isTauri) {
          const { invoke } = await import('@tauri-apps/api/core');
          await invoke('update_settings', { settings });
        }
        set((state) => ({ settings: { ...state.settings, ...newSettings } }));
      });
      // A failed registration must reject its caller without blocking subsequent saves.
      settingsUpdates = update.catch(() => {});
      return update;
    },
    setDefaultDownloadPath: (path) => {
      set((state) => ({
        settings: { ...state.settings, default_download_path: path },
      }));
      // Auto-save to backend
      get().saveToBackend();
    },
    
    // Load settings from backend SQLite (single source of truth)
    loadFromBackend: async () => {
      const isTauri = typeof window !== 'undefined' && (window as any).__TAURI_INTERNALS__ !== undefined;
      if (!isTauri) {
        console.log('[Settings] Not in Tauri context, using defaults');
        set({ loaded: true });
        return;
      }
      
      try {
        const { invoke } = await import('@tauri-apps/api/core');
        const backendSettings = await invoke<Settings>('get_settings');
        console.log('[Settings] Loaded from SQLite:', backendSettings);
        console.log('[Settings] default_segments:', backendSettings.default_segments);
        // Older backends omit newer preferences; keep their defaults instead of
        // reading them as `undefined`, which disables notifications and updates.
        set({ settings: withDefaults(backendSettings), loaded: true });
      } catch (err) {
        console.error('[Settings] Failed to load settings from backend:', err);
        set({ loaded: false }); // Keep defaults visible, but never overwrite settings that could not be loaded.
      }
    },
    
    // Save settings to backend SQLite
    saveToBackend: async () => {
      const isTauri = typeof window !== 'undefined' && (window as any).__TAURI_INTERNALS__ !== undefined;
      if (!isTauri || !get().loaded) {
        return;
      }
      
      try {
        const settings = get().settings;
        console.log('[Settings] Saving to SQLite:', settings);
        await get().updateSettings({});
        console.log('[Settings] Saved to backend successfully');
      } catch (err) {
        console.error('[Settings] Failed to save settings to backend:', err);
      }
    },
  })
);

/**
 * Load settings from backend SQLite on app startup.
 * SQLite is the SINGLE SOURCE OF TRUTH for settings.
 * Call this once when the app starts.
 */
export async function loadSettingsFromBackend(): Promise<void> {
  console.log('[Settings] loadSettingsFromBackend called');
  await useSettingsStore.getState().loadFromBackend();
}
