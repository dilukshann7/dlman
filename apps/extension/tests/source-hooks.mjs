import { registerHooks } from 'node:module';

/**
 * Import extension sources directly, with stubs (module source text) by specifier.
 * A query on the imported source also applies to what it imports, so that each
 * query gets fresh modules, like a restarted worker.
 */
export function useSources(stubs = {}) {
  registerHooks({ resolve(specifier, context, next) {
    const fromSource = context.parentURL?.includes('/extension/src/');
    const query = fromSource ? new URL(context.parentURL).search : '';
    if (specifier in stubs) return { url: 'data:text/javascript,' + encodeURIComponent(stubs[specifier]), shortCircuit: true };
    if (specifier.startsWith('@/lib/')) return { url: new URL('../src/lib/' + specifier.slice(6) + '.ts' + query, import.meta.url).href, shortCircuit: true };
    if (specifier.startsWith('./') && fromSource && !/\.\w+$/.test(specifier)) {
      return { url: new URL(specifier + '.ts' + query, context.parentURL).href, shortCircuit: true };
    }
    return next(specifier, context);
  } });
}
