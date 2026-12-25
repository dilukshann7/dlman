import { useCallback } from 'react';
import { useShallow } from 'zustand/react/shallow';
import { motion, AnimatePresence } from 'framer-motion';
import { invoke } from '@tauri-apps/api/core';
import { toast } from '@/lib/toast';
import { useTranslation } from 'react-i18next';
import {
  Play,
  Pause,
  Square,
  Trash2,
  X,
  RefreshCw,
  ListTodo,
  CheckSquare,
} from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Separator } from '@/components/ui/separator';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu';
import { cancelDownload, moveDownloadsToQueue, resumeDownloads } from '@/lib/download-actions';
import { useCategoryStore } from '@/stores/categories';
import { useDownloadStore, selectVisibleDownloads } from '@/stores/downloads';
import { useQueueStore, useQueuesArray } from '@/stores/queues';
import { useUIStore } from '@/stores/ui';
import { cn } from '@/lib/utils';

// Check if we're in Tauri context
const isTauri = () => typeof window !== 'undefined' && (window as any).__TAURI_INTERNALS__ !== undefined;

interface SelectionToolbarProps {
  className?: string;
}

export function SelectionToolbar({ className }: SelectionToolbarProps) {
  const { t } = useTranslation();
  const { clearSelection, selectAll, updateStatus } = useDownloadStore.getState();
  const queues = useQueuesArray();
  const setShowBulkDeleteDialog = useUIStore((s) => s.setShowBulkDeleteDialog);

  const selectedCount = useDownloadStore((s) => s.selectedIds.size);
  const hasSelection = selectedCount > 0;

  // Check what actions are applicable
  const { hasActive, hasPaused, hasFailed, hasPending } = useDownloadStore(
    useShallow((s) => {
      const statuses = new Set(Array.from(s.selectedIds, (id) => s.downloads.get(id)?.status));
      return {
        hasActive: statuses.has('downloading'),
        hasPaused: statuses.has('paused'),
        hasFailed: statuses.has('failed'),
        hasPending: statuses.has('pending') || statuses.has('queued'),
      };
    })
  );
  const canPause = hasActive || hasPending;
  const canResume = hasPaused || hasFailed;

  const handlePauseSelected = useCallback(async () => {
    let successCount = 0;
    let failedCount = 0;
    
    for (const id of useDownloadStore.getState().selectedIds) {
      const download = useDownloadStore.getState().downloads.get(id);
      if (download && (download.status === 'downloading' || download.status === 'pending' || download.status === 'queued')) {
        // Update local state immediately
        updateStatus(id, 'paused', null);
        
        if (isTauri()) {
          try {
            await invoke('pause_download', { id });
            successCount++;
          } catch (err) {
            console.error(`Failed to pause download ${id}:`, err);
            failedCount++;
            // Revert on failure
            updateStatus(id, download.status, download.error);
          }
        } else {
          successCount++;
        }
      }
    }
    
    if (successCount > 0) {
      toast.success(t('toasts.pausedN', { n: successCount }));
    }
    if (failedCount > 0) {
      toast.error(t('toasts.pauseFailedN', { n: failedCount }));
    }
  }, [updateStatus, t]);

  const handleResumeSelected = useCallback(() => {
    const { selectedIds, downloads } = useDownloadStore.getState();
    void resumeDownloads(
      Array.from(selectedIds).filter((id) => {
        const status = downloads.get(id)?.status;
        return status === 'paused' || status === 'failed';
      })
    );
  }, []);

  const handleStopSelected = useCallback(async () => {
    let successCount = 0;
    let failedCount = 0;
    
    for (const id of useDownloadStore.getState().selectedIds) {
      const status = useDownloadStore.getState().downloads.get(id)?.status;
      if (status === 'downloading' || status === 'paused') {
        try {
          await cancelDownload(id);
          successCount++;
        } catch (err) {
          console.error(`Failed to cancel download ${id}:`, err);
          failedCount++;
        }
      }
    }
    
    if (successCount > 0) {
      toast.success(t('toasts.stoppedN', { n: successCount }));
    }
    if (failedCount > 0) {
      toast.error(t('toasts.stopFailedN', { n: failedCount }));
    }
  }, [t]);

  const handleDeleteSelected = useCallback(() => {
    setShowBulkDeleteDialog(true);
  }, [setShowBulkDeleteDialog]);

  const handleMoveToQueue = useCallback((newQueueId: string) => {
    void moveDownloadsToQueue(Array.from(useDownloadStore.getState().selectedIds), newQueueId);
  }, []);

  const handleSelectAll = () => {
    // Select only the currently filtered/visible downloads
    const visible = selectVisibleDownloads(
      useDownloadStore.getState(),
      useQueueStore.getState().selectedQueueId,
      useCategoryStore.getState().selectedCategoryId
    );
    selectAll(visible.map(d => d.id));
  };

  return (
    <AnimatePresence>
      {hasSelection && (
        <motion.div
          initial={{ height: 0, opacity: 0 }}
          animate={{ height: 'auto', opacity: 1 }}
          exit={{ height: 0, opacity: 0 }}
          transition={{ duration: 0.2 }}
          className={cn(
            'overflow-hidden border-b bg-primary/5',
            className
          )}
        >
          <div className="flex items-center gap-1 px-2 py-1.5">
            {/* Selection count */}
            <div className="flex items-center gap-2 px-2">
              <CheckSquare className="h-4 w-4 text-primary" />
              <span className="text-sm font-medium">
                {t('toolbar.selected', { n: selectedCount })}
              </span>
            </div>

            {/* First separator - only show if there are action buttons */}
            {(canResume || canPause || hasActive || hasPaused || hasFailed) && (
              <Separator orientation="vertical" className="h-6" />
            )}

            {/* Play/Resume button */}
            {canResume && (
              <Button
                variant="ghost"
                size="sm"
                onClick={handleResumeSelected}
                className="gap-1.5 text-green-600 hover:text-green-700 hover:bg-green-100 dark:hover:bg-green-900/20"
              >
                <Play className="h-4 w-4" />
                <span className="hidden sm:inline">{t('common.resume')}</span>
              </Button>
            )}

            {/* Pause button */}
            {canPause && (
              <Button
                variant="ghost"
                size="sm"
                onClick={handlePauseSelected}
                className="gap-1.5 text-yellow-600 hover:text-yellow-700 hover:bg-yellow-100 dark:hover:bg-yellow-900/20"
              >
                <Pause className="h-4 w-4" />
                <span className="hidden sm:inline">{t('common.pause')}</span>
              </Button>
            )}

            {/* Stop button */}
            {(hasActive || hasPaused) && (
              <Button
                variant="ghost"
                size="sm"
                onClick={handleStopSelected}
                className="gap-1.5"
              >
                <Square className="h-4 w-4" />
                <span className="hidden sm:inline">{t('common.stop')}</span>
              </Button>
            )}

            {/* Retry button for failed */}
            {hasFailed && (
              <Button
                variant="ghost"
                size="sm"
                onClick={handleResumeSelected}
                className="gap-1.5"
              >
                <RefreshCw className="h-4 w-4" />
                <span className="hidden sm:inline">{t('common.retry')}</span>
              </Button>
            )}

            <Separator orientation="vertical" className="h-6" />

            {/* Move to queue */}
            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <Button variant="ghost" size="sm" className="gap-1.5">
                  <ListTodo className="h-4 w-4" />
                  <span className="hidden sm:inline">{t('toolbar.moveToQueue')}</span>
                </Button>
              </DropdownMenuTrigger>
              <DropdownMenuContent>
                {queues.map((queue) => (
                  <DropdownMenuItem
                    key={queue.id}
                    onClick={() => handleMoveToQueue(queue.id)}
                  >
                    <div
                      className="w-3 h-3 rounded-full mr-2"
                      style={{ backgroundColor: queue.color }}
                    />
                    {queue.name}
                  </DropdownMenuItem>
                ))}
              </DropdownMenuContent>
            </DropdownMenu>

            <Separator orientation="vertical" className="h-6" />

            {/* Remove button */}
            <Button
              variant="ghost"
              size="sm"
              onClick={handleDeleteSelected}
              className="gap-1.5 text-destructive hover:text-destructive hover:bg-destructive/10"
            >
              <Trash2 className="h-4 w-4" />
              <span className="hidden sm:inline">{t('common.remove')}</span>
            </Button>

            {/* Spacer */}
            <div className="flex-1" />

            {/* Select All */}
            <Button
              variant="ghost"
              size="sm"
              onClick={handleSelectAll}
              className="gap-1.5"
            >
              <CheckSquare className="h-4 w-4" />
              <span className="hidden sm:inline">{t('toolbar.selectAll')}</span>
            </Button>

            {/* Clear selection */}
            <Button
              variant="ghost"
              size="sm"
              onClick={clearSelection}
              className="gap-1.5"
            >
              <X className="h-4 w-4" />
              <span className="hidden sm:inline">{t('common.clear')}</span>
            </Button>
          </div>
        </motion.div>
      )}
    </AnimatePresence>
  );
}
