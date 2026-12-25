import { existsSync } from 'node:fs';
import { registerHooks } from 'node:module';

const source = new URL('../src/', import.meta.url);

/**
 * Run the real modules in Node: replace only the given ones (module name -> code)
 * and resolve the "@/" alias of the app to its source files.
 */
export function mockModules(mocks) {
  registerHooks({
    resolve(specifier, context, next) {
      if (mocks[specifier]) {
        return { url: `data:text/javascript,${encodeURIComponent(mocks[specifier])}`, shortCircuit: true };
      }
      if (specifier.startsWith('@/')) {
        const url = new URL(`${specifier.slice(2)}.ts`, source);
        if (existsSync(url)) return { url: url.href, shortCircuit: true };
      }
      return next(specifier, context);
    },
  });
}

/** An in-memory localStorage. */
export function memoryStorage() {
  const stored = new Map();
  return {
    getItem: key => stored.get(key) ?? null,
    setItem: (key, value) => { stored.set(key, String(value)); },
    removeItem: key => { stored.delete(key); },
  };
}
