import { useCallback, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { useWebMediaCapture } from './useWebMediaCapture';
import type { WebMediaExtensionContext } from '../lib/web-media-context';
import { awaitWebMediaInspection, isWebMediaUrl, sortWebMediaVariants, validateWebMediaSelection,
  webMediaSelection, webMediaSelectionForQuality, type WebMediaInspection, type WebMediaPreview, type WebMediaSelection } from '../../../../shared/web-media.mjs';

interface InspectionOptions {
  /** The address is known to be a file, so there is nothing to classify. */
  confirmedFile?: boolean;
  /** The address is complete, not being typed. */
  immediate?: boolean;
  /** Identity of the browser whose context is sent along. */
  userAgent?: string;
}

/** Ordinary files, never pages, streams or media that a site may wrap in a page. */
const FILE_EXTENSIONS = /\.(zip|rar|7z|tar|gz|tgz|bz2|xz|zst|iso|img|exe|msi|msix|msixbundle|appx|apk|dmg|pkg|deb|rpm|appimage|pdf|docx?|xlsx?|pptx?|odt|ods|epub)$/i;

export function isOrdinaryFileUrl(value: string): boolean {
  try { return FILE_EXTENSIONS.test(new URL(value).pathname); } catch { return false; }
}

/** Whether the address could not be classified, as opposed to being a page or a video. */
export function isClassificationFailure(error: string | undefined): boolean {
  return /webpage inspection|cannot (reach|inspect) this webpage|webpage (response was interrupted|returned an invalid redirect|redirected too many times)|video inspections|invalid browser cookie/i.test(error || '');
}

const SLOT_PATIENCE = 60_000;
const wait = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** Other inspections hold the few slots only for a while. */
async function waitForSlot<T>(start: () => Promise<T>, isCurrent: () => boolean): Promise<T> {
  const deadline = Date.now() + SLOT_PATIENCE;
  for (;;) {
    try {
      return await start();
    } catch (failure) {
      if (!/inspections are already running/i.test(String(failure)) || Date.now() >= deadline || !isCurrent()) throw failure;
      await wait(1000);
      if (!isCurrent()) throw failure;
    }
  }
}

interface InspectionState {
  key: string;
  preview?: WebMediaPreview;
  inspectionId?: string;
  selection?: WebMediaSelection;
  file?: boolean;
  error?: string;
}

export function useWebMediaInspection(url: string, active: boolean, context?: WebMediaExtensionContext, initialSelection?: WebMediaSelection,
  { confirmedFile = false, immediate = false, userAgent }: InspectionOptions = {}) {
  const enabled = active && isWebMediaUrl(url);
  const intakePageUrl = context?.expectVideo ? context.page_url || context.referrer || url : url;
  const capture = useWebMediaCapture(intakePageUrl, enabled);
  const [attempt, setAttempt] = useState(0);
  const [state, setState] = useState<InspectionState>({ key: '' });
  const [loading, setLoading] = useState(false);
  const generation = useRef(0);
  const sourceId = capture.sourceId;
  const captureId = sourceId ? capture.capture?.id : undefined;
  const transferUrl = intakePageUrl;
  const isFile = !captureId && !context?.expectVideo && (confirmedFile || isOrdinaryFileUrl(url));
  const key = JSON.stringify([url, transferUrl, captureId, sourceId, active, attempt, context?.referrer, context?.cookies, context?.page_title, context?.expectVideo, context?.quality_hint, initialSelection, isFile, userAgent]);
  const currentKey = useRef(key); currentKey.current = key;

  const inspect = useCallback(() => {
    const operation = generation.current;
    const isCurrent = () => currentKey.current === key && operation === generation.current;
    let polls = 0;
    return awaitWebMediaInspection(
      () => waitForSlot(() => invoke<WebMediaInspection>('inspect_web_media', {
        url: transferUrl,
        ...(captureId ? { capture_id: captureId, source_id: sourceId }
          : context ? { ...(context.expectVideo ? { master_url: context.master_url } : {}),
              referrer: context.referrer, cookies: context.cookies, page_title: context.page_title,
              ...(userAgent ? { user_agent: userAgent } : {}) } : {}),
      }), isCurrent),
      (id) => invoke<WebMediaInspection>('get_web_media_inspection', { id }),
      // A file is classified within one round trip; a video takes much longer.
      { isCurrent, delay: () => wait(Math.min(1000, 150 * 2 ** polls++)) },
    );
  }, [transferUrl, captureId, sourceId, context, userAgent, key]);

  useEffect(() => {
    const operation = ++generation.current;
    let cancelled = false;
    setState({ key });
    if (!enabled) { setLoading(false); return; }
    if (isFile) { setState({ key, file: true }); setLoading(false); return; }
    setLoading(true);
    const timer = setTimeout(() => {
      void (async () => {
        try {
          const result = await inspect();
          if (cancelled || operation !== generation.current) return;
          if (result.status === 'file') {
            // A manifest passed by the extension cannot fall back to downloading its text.
            if (context?.expectVideo || captureId) throw new Error('No downloadable video found. Retry Detect in browser.');
            setState({ key, file: true, inspectionId: result.id });
          } else if (result.preview) {
            const preview = { ...result.preview, variants: sortWebMediaVariants(result.preview.variants) };
            const requested = !captureId && attempt === 0 ? initialSelection
              || (context?.quality_hint ? webMediaSelectionForQuality(preview, context.quality_hint) : undefined) : undefined;
            if (requested && !validateWebMediaSelection(preview, requested)) {
              throw new Error('Selected quality is no longer available. Retry the quality list.');
            }
            setState({ key, preview, inspectionId: result.id, selection: requested || webMediaSelection(preview, preview.variants[0]) });
          }
        } catch (failure) {
          if (!cancelled && operation === generation.current) setState({ key, error: failure instanceof Error ? failure.message : String(failure) });
        } finally {
          if (!cancelled && operation === generation.current) setLoading(false);
        }
      })();
    }, immediate ? 0 : 500);
    return () => { cancelled = true; generation.current++; clearTimeout(timer); };
  }, [key, enabled, inspect, context, captureId, initialSelection, isFile, immediate]);

  const current = state.key === key ? state : { key };
  const choose = useCallback((id: string) => {
    setState((previous) => {
      const variant = previous.preview?.variants.find((v) => v.id === id);
      return previous.key === key && variant && previous.preview
        ? { ...previous, selection: webMediaSelection(previous.preview, variant) } : previous;
    });
  }, [key]);

  const refreshSelection = useCallback(async () => {
    if (!current.selection) throw new Error('Select a video format first.');
    const result = await inspect();
    if (!result.preview || !validateWebMediaSelection(result.preview, current.selection)) throw new Error('Selected quality is no longer available. Retry the quality list.');
    return result.id;
  }, [current.selection, inspect]);

  return { ...current, enabled, transferUrl, loading: enabled && (loading || state.key !== key), choose,
    refreshSelection, capture, retry: () => setAttempt((n) => n + 1) };
}
