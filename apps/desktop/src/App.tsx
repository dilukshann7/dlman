import { useEffect, useCallback, useState } from "react";
import { Toaster } from "sonner";
import { useShallow } from "zustand/react/shallow";
import { homeDir } from "@tauri-apps/api/path";
import { Layout } from "@/components/layout/Layout";
import {
  NewDownloadDialog,
  BatchImportDialog,
  SettingsDialog,
  QueueManagerDialog,
  AboutDialog,
  ConfirmDialog,
  BulkDeleteConfirmDialog,
  CredentialPromptDialog,
} from "@/components/dialogs";
import { RefreshDownloadAddressDialog } from "@/components/dialogs/RefreshDownloadAddressDialog";
import { DropZoneOverlay } from "@/components/DropZoneOverlay";
import { ContextMenuProvider } from "@/components/ContextMenu";
import { DndProvider } from "@/components/dnd/DndProvider";
import { SupportReminder } from "@/components/SupportReminder";
import { useSettingsStore, loadSettingsFromBackend } from "@/stores/settings";
import { useUIStore } from "@/stores/ui";
import { useDownloadStore } from "@/stores/downloads";
import { loadCredentialsFromBackend } from "@/stores/credentials";
import { startBackendSync } from "@/lib/backend-sync";
import { deleteDownloads } from "@/lib/download-actions";
import { setupEventListeners } from "@/lib/events";
import { toast } from "@/lib/toast";
import { ingestDroppedUrls, ingestPastedUrls, extractUrlsFromDataTransfer } from "@/lib/url-intake";
import { useKeyboardShortcuts } from "@/hooks/useKeyboardShortcuts";
import { useUpdateCheck } from "@/hooks/useUpdateCheck";
import { useApplyLocale } from "@/i18n/useApplyLocale";
import { useTranslation } from "react-i18next";

// Check if we're in Tauri context
const isTauri = () => typeof window !== 'undefined' && (window as any).__TAURI_INTERNALS__ !== undefined;

/** Asks before removing the selected downloads. Separate, so a selection change renders only this. */
function BulkDelete() {
  const { t } = useTranslation();
  const open = useUIStore((s) => s.showBulkDeleteDialog);
  const setOpen = useUIStore((s) => s.setShowBulkDeleteDialog);
  const selectedDownloads = useDownloadStore(
    useShallow((s) =>
      Array.from(s.selectedIds)
        .map((id) => s.downloads.get(id))
        .filter((d): d is NonNullable<typeof d> => Boolean(d))
    )
  );

  const handleConfirm = useCallback(async (deleteFiles: boolean) => {
    setOpen(false);
    const { selectedIds, downloads } = useDownloadStore.getState();
    const ids = Array.from(selectedIds).filter((id) => downloads.has(id));
    // Only delete files of completed downloads, and only if the user requested it
    const { removed, files } = await deleteDownloads(
      ids,
      (id) => deleteFiles && downloads.get(id)?.status === 'completed'
    );
    if (removed === 0) return;
    toast.success(
      files > 0
        ? t('toasts.bulkRemovedWithFiles', { n: removed, files })
        : t('toasts.bulkRemoved', { n: removed })
    );
  }, [setOpen, t]);

  return (
    <BulkDeleteConfirmDialog
      open={open}
      onOpenChange={setOpen}
      downloads={selectedDownloads}
      onConfirm={handleConfirm}
    />
  );
}

function AppContent() {
  const theme = useSettingsStore((s) => s.settings.theme);
  const defaultDownloadPath = useSettingsStore((s) => s.settings.default_download_path);
  const settingsLoaded = useSettingsStore((s) => s.loaded);
  const setDefaultDownloadPath = useSettingsStore((s) => s.setDefaultDownloadPath);
  const [actualTheme, setActualTheme] = useState<"light" | "dark">("light");
  const { t } = useTranslation();

  // Determine actual theme for Sonner (system theme needs real detection)
  const getActualTheme = useCallback((): "light" | "dark" => {
    if (theme !== "system") {
      return theme as "light" | "dark";
    }
    // Detect system theme preference
    if (typeof window !== "undefined" && window.matchMedia) {
      return window.matchMedia("(prefers-color-scheme: dark)").matches
        ? "dark"
        : "light";
    }
    return "light";
  }, [theme]);

  // Apply the persisted language, text direction, and font (and react to changes)
  useApplyLocale();

  // Enable keyboard shortcuts
  useKeyboardShortcuts();

  // Check for app updates on startup
  useUpdateCheck();

  // Handle system theme changes
  useEffect(() => {
    setActualTheme(getActualTheme());
    
    if (typeof window !== "undefined" && window.matchMedia) {
      const mediaQuery = window.matchMedia("(prefers-color-scheme: dark)");
      const handleChange = () => {
        setActualTheme(getActualTheme());
      };
      mediaQuery.addEventListener("change", handleChange);
      return () => mediaQuery.removeEventListener("change", handleChange);
    }
  }, [theme, getActualTheme]);

  // Resolve default download path on startup
  useEffect(() => {
    if (!settingsLoaded) return;
    let cancelled = false;
    const resolveDefaultPath = async () => {
      if (isTauri() && defaultDownloadPath.startsWith('~')) {
        try {
          const home = await homeDir();
          const resolvedPath = defaultDownloadPath.replace('~', home);
          if (!cancelled) setDefaultDownloadPath(resolvedPath);
        } catch (err) {
          console.error('Failed to resolve home directory:', err);
        }
      }
    };
    
    resolveDefaultPath();
    return () => { cancelled = true; };
  }, [defaultDownloadPath, setDefaultDownloadPath, settingsLoaded]);

  // Apply theme
  useEffect(() => {
    const root = document.documentElement;
    root.classList.remove("light", "dark");

    if (theme === "system") {
      const systemTheme = window.matchMedia("(prefers-color-scheme: dark)")
        .matches
        ? "dark"
        : "light";
      root.classList.add(systemTheme);
    } else {
      root.classList.add(theme);
    }

    localStorage.setItem("dlman-theme", theme);
  }, [theme]);

  // Load settings from backend (SQLite - single source of truth)
  useEffect(() => {
    // Load settings from SQLite on startup - this is the single source of truth
    loadSettingsFromBackend().catch(console.error);
    // Load saved credentials
    loadCredentialsFromBackend().catch(console.error);
  }, []);

  // Set up Tauri event listeners
  useEffect(() => {
    const cleanup = setupEventListeners();
    // Load the lists only after the listeners were requested, so no change is missed
    const stopSync = startBackendSync();
    
    // Listen for deep link events from browser extension
    let unlisten: (() => void) | undefined;
    if (isTauri()) {
      import('@tauri-apps/api/event').then(({ listen }) => {
        listen<string>('set-download-url', (event) => {
          // Route through the shared intake so it opens (or re-fills) the dialog.
          ingestPastedUrls([event.payload]);
        }).then((unlistenFn) => {
          unlisten = unlistenFn;
        }).catch(console.error);
      }).catch(console.error);
    }
    
    return () => {
      stopSync();
      cleanup();
      if (unlisten) unlisten();
    };
  }, []);

  // Handle paste for links
  useEffect(() => {
    const handlePaste = async (e: ClipboardEvent) => {
      // Don't intercept if pasting into an input or textarea
      const target = e.target as HTMLElement;
      if (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' || target.isContentEditable) {
        return;
      }
      // Nor while a dialog is open: its own fields handle links
      if (document.querySelector('[role="dialog"], [role="alertdialog"]')) return;
      
      // Extract from the full clipboard payload (uri-list + plain text + HTML
      // anchor hrefs) — not just plain text. This is the reliable way to import
      // a multi-link selection (e.g. a GitHub release list, where the links live
      // in anchor hrefs): the clipboard keeps absolutized HTML even when a drag
      // would only carry plain text.
      const urls = extractUrlsFromDataTransfer(e.clipboardData);
      if (urls.length === 0) {
        toast.info(t('toasts.noUrlsInClipboard'));
        return;
      }

      // Prevent default paste behavior, then route through the shared intake.
      e.preventDefault();
      ingestPastedUrls(urls);
    };

    window.addEventListener("paste", handlePaste);
    return () => window.removeEventListener("paste", handlePaste);
  }, [t]);

  // Handle dropped URLs from DropZoneOverlay (routing + empty-drop feedback live
  // in the shared intake pipeline).
  const handleDrop = useCallback((urls: string[]) => {
    ingestDroppedUrls(urls);
  }, []);

  return (
    <div>
      <Layout />
      
      {/* Drop Zone Overlay */}
      <DropZoneOverlay onDrop={handleDrop} />
      
      {/* Dialogs */}
      <NewDownloadDialog />
      <RefreshDownloadAddressDialog />
      <BatchImportDialog />
      <SettingsDialog />
      <QueueManagerDialog />
      <AboutDialog />
      <ConfirmDialog />
      <CredentialPromptDialog />
      <BulkDelete />
      
      {/* Support Reminder */}
      <SupportReminder />
      
      <Toaster
        theme={actualTheme}
        position="bottom-right"
        richColors
        closeButton
        duration={3000}
        toastOptions={{
          className: 'text-sm',
        }}
      />
    </div>
  );
}

function App() {
  return (
    <ContextMenuProvider>
      <DndProvider>
        <AppContent />
      </DndProvider>
    </ContextMenuProvider>
  );
}

export default App;
