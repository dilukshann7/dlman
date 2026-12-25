import test from 'node:test';
import assert from 'node:assert/strict';
import { adoptCategoryPaths, adoptChangedFields } from '../src/lib/settings-form.ts';

test('an immediately applied theme keeps the other unsaved edits', () => {
  const before = { theme: 'light', default_segments: 8, global_speed_limit: 1024, proxy: { host: 'a' } };
  const form = { ...before, default_segments: 16, global_speed_limit: null, proxy: { host: 'edited' } };
  const after = { ...before, theme: 'dark', proxy: { host: 'a' } };
  assert.deepEqual(adoptChangedFields(form, before, after), {
    theme: 'dark', default_segments: 16, global_speed_limit: null, proxy: { host: 'edited' },
  });
});

test('adding or removing a category keeps unsaved folders of the others', () => {
  const videos = { customPath: undefined };
  const music = { customPath: 'D:/music' };
  const before = new Map([['videos', videos], ['music', music]]);
  const edited = new Map([['videos', 'E:/edited'], ['music', '']]);
  const after = new Map([['videos', videos], ['books', { customPath: 'D:/books' }]]);
  assert.deepEqual([...adoptCategoryPaths(edited, before, after)], [['videos', 'E:/edited'], ['books', 'D:/books']]);
  assert.deepEqual([...adoptCategoryPaths(new Map(), new Map(), before)], [['videos', ''], ['music', 'D:/music']]);
});
