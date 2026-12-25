import { useEffect, useCallback } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { toast } from "@/lib/toast";
import { useTranslation } from "react-i18next";
import { useUIStore } from "@/stores/ui";
import { useDownloadStore, selectVisibleDownloads } from "@/stores/downloads";
import { useQueueStore } from "@/stores/queues";
import { useCategoryStore } from "@/stores/categories";
import { useSettingsStore } from "@/stores/settings";

// Check if we're in Tauri context
const isTauri = () => typeof window !== 'undefined' && (window as any).__TAURI_INTERNALS__ !== undefined;

interface KeyboardShortcut {
  key: string;
  metaKey?: boolean;
  ctrlKey?: boolean;
  shiftKey?: boolean;
  altKey?: boolean;
  action: () => void;
  description: string;
}

export function useKeyboardShortcuts() {
  const { t } = useTranslation();
  // Shortcuts read the lists when a key is pressed; subscribing here would
  // render the whole app for every progress update.
  const {
    setShowNewDownloadDialog,
    setShowBatchImportDialog,
    setShowSettingsDialog,
    setShowQueueManagerDialog,
    setShowBulkDeleteDialog,
  } = useUIStore.getState();

  // Check if dev mode is enabled for devtools shortcut
  const devMode = useSettingsStore((s) => s.settings.dev_mode);
  
  const shortcuts: KeyboardShortcut[] = [
    // New download
    {
      key: "n",
      metaKey: true,
      action: () => setShowNewDownloadDialog(true),
      description: "New Download",
    },
    // Batch import
    {
      key: "i",
      metaKey: true,
      shiftKey: true,
      action: () => setShowBatchImportDialog(true),
      description: "Batch Import",
    },
    // Settings
    {
      key: ",",
      metaKey: true,
      action: () => setShowSettingsDialog(true),
      description: "Settings",
    },
    // Queue manager (Cmd+J for Jobs/Queue)
    {
      key: "j",
      metaKey: true,
      action: () => setShowQueueManagerDialog(true),
      description: "Queue Manager",
    },
    // Select all (only visible downloads - respects queue/category/filter selection)
    {
      key: "a",
      metaKey: true,
      action: () => {
        const state = useDownloadStore.getState();
        const visible = selectVisibleDownloads(
          state,
          useQueueStore.getState().selectedQueueId,
          useCategoryStore.getState().selectedCategoryId
        );
        state.selectAll(visible.map((d) => d.id));
      },
      description: "Select All",
    },
    // Deselect all
    {
      key: "Escape",
      action: () => useDownloadStore.getState().clearSelection(),
      description: "Clear Selection",
    },
    // Ctrl/Cmd+V is handled by the paste event in App.tsx, which also sees links
    // copied as formatted text. A shortcut here would suppress that event.
    // Delete selected downloads
    {
      key: "Delete",
      action: () => {
        if (useDownloadStore.getState().selectedIds.size === 0) return;
        setShowBulkDeleteDialog(true);
      },
      description: "Delete Selected",
    },
    // Also support Backspace for delete
    {
      key: "Backspace",
      action: () => {
        if (useDownloadStore.getState().selectedIds.size === 0) return;
        setShowBulkDeleteDialog(true);
      },
      description: "Delete Selected",
    },
  ];

  // Add devtools shortcut when dev mode is enabled
  if (devMode && isTauri()) {
    shortcuts.push({
      key: "d",
      metaKey: true,
      altKey: true,
      action: async () => {
        try {
          // Toggle devtools using Tauri's webview API
          const win = getCurrentWindow();
          // Try the internal toggle
          await (win as any).__TAURI_INTERNALS__?.invoke('plugin:webview|internal_toggle_devtools');
          toast.success(t('toasts.toggledDevtools'));
        } catch (err) {
          console.error('Failed to toggle devtools:', err);
          toast.error(t('toasts.toggleDevtoolsFailed'));
        }
      },
      description: "Toggle DevTools (Dev Mode)",
    });
  }

  const handleKeyDown = useCallback(
    (e: KeyboardEvent) => {
      // Don't trigger shortcuts when typing in inputs
      const target = e.target as HTMLElement;
      if (
        target.tagName === "INPUT" ||
        target.tagName === "TEXTAREA" ||
        target.isContentEditable
      ) {
        return;
      }

      // Don't trigger shortcuts when a dialog/modal is open
      // Radix dialogs add [role="dialog"] to the document
      const openDialog = document.querySelector('[role="dialog"], [role="alertdialog"]');
      if (openDialog) {
        return;
      }

      for (const shortcut of shortcuts) {
        const shiftMatch = shortcut.shiftKey ? e.shiftKey : !e.shiftKey;
        const altMatch = shortcut.altKey ? e.altKey : !e.altKey;

        // Special handling for meta key shortcuts - they should match Cmd on Mac, Ctrl on Windows
        const modifierMatch = shortcut.metaKey
          ? e.metaKey || e.ctrlKey
          : !e.metaKey && !e.ctrlKey;

        if (
          e.key.toLowerCase() === shortcut.key.toLowerCase() &&
          modifierMatch &&
          shiftMatch &&
          altMatch
        ) {
          e.preventDefault();
          shortcut.action();
          return;
        }
      }
    },
    [shortcuts]
  );

  useEffect(() => {
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [handleKeyDown]);

  return shortcuts;
}

// Component to display shortcuts help
export function KeyboardShortcutsHelp() {
  const shortcuts = [
    { keys: "⌘N", description: "New Download" },
    { keys: "⌘⇧I", description: "Batch Import" },
    { keys: "⌘,", description: "Settings" },
    { keys: "⌘⇧Q", description: "Queue Manager" },
    { keys: "⌘A", description: "Select All" },
    { keys: "Esc", description: "Clear Selection" },
    { keys: "⌘V", description: "Paste URL" },
  ];

  return (
    <div className="space-y-2">
      {shortcuts.map(({ keys, description }) => (
        <div key={keys} className="flex items-center justify-between text-sm">
          <span className="text-muted-foreground">{description}</span>
          <kbd className="px-2 py-1 bg-muted rounded text-xs font-mono">{keys}</kbd>
        </div>
      ))}
    </div>
  );
}
