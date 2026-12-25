// Keeps the unsaved edits of the settings dialog when the stored values change
// while it is open, e.g. when a theme is applied at once or a category is added.

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

/** Take over only the fields that changed from `before` to `after`. */
export function adoptChangedFields<T extends object>(form: T, before: T, after: T): T {
  const next = { ...form };
  for (const key of Object.keys(after) as (keyof T)[]) {
    if (!same(before[key], after[key])) next[key] = after[key];
  }
  return next;
}

type CategoryFolders = Map<string, { customPath?: string }>;

/** Add, update or drop the folder entries of the categories that changed. */
export function adoptCategoryPaths(
  paths: Map<string, string>,
  before: CategoryFolders,
  after: CategoryFolders
): Map<string, string> {
  const next = new Map<string, string>();
  for (const [id, { customPath }] of after) {
    const edited = before.has(id) && before.get(id)?.customPath === customPath ? paths.get(id) : undefined;
    next.set(id, edited ?? customPath ?? '');
  }
  return next;
}
