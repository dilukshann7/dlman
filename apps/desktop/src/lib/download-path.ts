// Utilities for determining download paths based on OS and category

import { homeDir } from '@tauri-apps/api/path';
import { useCategoryStore, type Category } from '@/stores/categories';
import { useSettingsStore } from '@/stores/settings';

// Check if we're in Tauri context
const isTauri = () => typeof window !== 'undefined' && (window as any).__TAURI_INTERNALS__ !== undefined;

/**
 * Resolve path with ~ replaced by home directory
 */
export async function resolvePath(path: string): Promise<string> {
  if (!isTauri()) {
    return path;
  }
  
  if (path.startsWith('~')) {
    try {
      const home = await homeDir();
      return path.replace(/^~/, home.replace(/\/$/, ''));
    } catch (err) {
      console.error('Failed to resolve home dir:', err);
      return path;
    }
  }
  
  return path;
}

/** The folder from the settings, with ~ resolved to the actual home directory */
async function getConfiguredBasePath(): Promise<string> {
  const settings = useSettingsStore.getState().settings;
  return await resolvePath(settings.default_download_path || '~/Downloads/DLMan');
}

const LAST_PATH_KEY = 'dlman-last-path';

/**
 * Remember a folder the user picked for a download, so the next one proposes it.
 * Does nothing unless "Remember last used path" is on.
 */
export async function rememberDownloadPath(path: string): Promise<void> {
  if (!useSettingsStore.getState().settings.remember_last_path || !path.trim()) return;
  // Kept with the default folder of that time: changing the default starts over.
  const base = await getConfiguredBasePath();
  try {
    localStorage.setItem(LAST_PATH_KEY, JSON.stringify({ path, base }));
  } catch (err) {
    console.warn('Could not remember the download folder:', err);
  }
}

/**
 * Get the folder to propose for a download without a category: the last one the
 * user picked if that is remembered, otherwise the configured default_download_path
 */
export async function getDefaultBasePath(): Promise<string> {
  const base = await getConfiguredBasePath();
  if (!useSettingsStore.getState().settings.remember_last_path) return base;
  try {
    const last = JSON.parse(localStorage.getItem(LAST_PATH_KEY) ?? 'null');
    if (last?.base === base && typeof last.path === 'string') return last.path;
  } catch {
    // Unreadable: use the default
  }
  return base;
}

/**
 * Get the download path for a specific category
 * - If category has customPath set, use that
 * - Otherwise, use settings.default_download_path + /CategoryName
 */
export async function getCategoryDownloadPath(catId: string | null): Promise<string> {
  const category = catId ? useCategoryStore.getState().categories.get(catId) : undefined;
  if (!category) {
    return await getDefaultBasePath();
  }
  
  // If category has a custom path, use it (resolve it too)
  if (category.customPath) {
    return await resolvePath(category.customPath);
  }
  
  // Otherwise, add category folder to base path
  return `${await getConfiguredBasePath()}/${category.name}`;
}

/**
 * Detect category from file extension
 */
export function detectCategoryFromFilename(filename: string): Category | null {
  const ext = filename.split('.').pop()?.toLowerCase();
  if (!ext) return null;
  
  const categories = useCategoryStore.getState().categories;
  for (const category of categories.values()) {
    if (category.extensions.includes(ext)) {
      return category;
    }
  }
  
  return null;
}

/**
 * Get full download path for a file, including category subfolder
 */
export async function getDownloadPathForFile(filename: string, overrideCategoryId?: string): Promise<{
  path: string;
  category: Category | null;
}> {
  // Detect category from filename if not overridden
  let category: Category | null = null;
  
  if (overrideCategoryId) {
    category = useCategoryStore.getState().categories.get(overrideCategoryId) || null;
  } else {
    category = detectCategoryFromFilename(filename);
  }
  
  const path = await getCategoryDownloadPath(category?.id || null);
  
  return { path, category };
}
