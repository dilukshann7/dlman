import { useMemo } from "react";
import { FilterBar } from "./FilterBar";
import { SelectionToolbar } from "./SelectionToolbar";
import { DownloadList } from "@/components/downloads/DownloadList";
import { EmptyState } from "@/components/downloads/EmptyState";
import { useDownloadStore, selectVisibleDownloads } from "@/stores/downloads";
import { useQueueStore } from "@/stores/queues";
import { useCategoryStore } from "@/stores/categories";
import { useShallow } from "zustand/react/shallow";
import { useGlobalContextMenu } from "@/components/ContextMenu";

export function MainContent() {
  const loaded = useDownloadStore((s) => s.loaded);
  const list = useDownloadStore(
    useShallow((s) => ({
      downloads: s.downloads,
      filter: s.filter,
      searchQuery: s.searchQuery,
      sortBy: s.sortBy,
      sortOrder: s.sortOrder,
    }))
  );
  const handleContextMenu = useGlobalContextMenu();
  
  // Get selected queue and category
  const selectedQueueId = useQueueStore((s) => s.selectedQueueId);
  const selectedCategoryId = useCategoryStore((s) => s.selectedCategoryId);

  const downloads = useMemo(
    () => selectVisibleDownloads(list, selectedQueueId, selectedCategoryId),
    [list, selectedQueueId, selectedCategoryId]
  );

  return (
    <div 
      className="flex flex-col h-full min-w-0" 
      data-global-context-area
      onContextMenu={handleContextMenu}
    >
      {/* Filter Bar */}
      <FilterBar />

      {/* Selection Toolbar (shows when items are selected) */}
      <SelectionToolbar />

      {/* Download List */}
      <div className="flex-1 overflow-hidden min-w-0">
        {downloads.length > 0 ? (
          <DownloadList downloads={downloads} />
        ) : loaded || list.downloads.size > 0 ? (
          <EmptyState hasAnyDownloads={list.downloads.size > 0} />
        ) : null}
      </div>
    </div>
  );
}
