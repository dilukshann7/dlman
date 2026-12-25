import test, { beforeEach } from 'node:test';
import assert from 'node:assert/strict';
import { memoryStorage, mockModules } from './helpers.mjs';

globalThis.window = {};
const state = globalThis.__dlmanPaths = { settings: {}, categories: new Map([['videos', { id: 'videos', name: 'Videos', extensions: ['mp4'] }]]) };
mockModules({
  '@tauri-apps/api/path': 'export const homeDir = async () => "C:/Users/me";',
  '@/stores/categories': 'export const useCategoryStore = { getState: () => ({ categories: globalThis.__dlmanPaths.categories }) };',
  '@/stores/settings': 'export const useSettingsStore = { getState: () => ({ settings: globalThis.__dlmanPaths.settings }) };',
});
const paths = await import('../src/lib/download-path.ts');
beforeEach(() => {
  globalThis.localStorage = memoryStorage();
  state.settings = { default_download_path: 'D:/Downloads', remember_last_path: true };
});

test('the last picked folder is proposed next time, but not used for categories', async () => {
  assert.equal(await paths.getDefaultBasePath(), 'D:/Downloads');
  await paths.rememberDownloadPath('E:/Movies');
  assert.equal(await paths.getDefaultBasePath(), 'E:/Movies');
  assert.equal(await paths.getCategoryDownloadPath(null), 'E:/Movies');
  assert.equal(await paths.getCategoryDownloadPath('videos'), 'D:/Downloads/Videos');
});

test('the default folder is proposed when remembering is off or the default changed', async () => {
  await paths.rememberDownloadPath('E:/Movies');
  state.settings.remember_last_path = false;
  assert.equal(await paths.getDefaultBasePath(), 'D:/Downloads');
  await paths.rememberDownloadPath('E:/Other');
  state.settings.remember_last_path = true;
  assert.equal(await paths.getDefaultBasePath(), 'E:/Movies');
  state.settings.default_download_path = 'F:/New';
  assert.equal(await paths.getDefaultBasePath(), 'F:/New');
});
