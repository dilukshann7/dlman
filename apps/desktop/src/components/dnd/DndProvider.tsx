import {
  DndContext,
  DragEndEvent,
  DragStartEvent,
  PointerSensor,
  useSensor,
  useSensors,
  DragOverlay,
  defaultDropAnimationSideEffects,
  rectIntersection,
} from "@dnd-kit/core";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { moveDownloadsToQueue } from "@/lib/download-actions";
import { useUIStore } from "@/stores/ui";
import { useDownloadStore } from "@/stores/downloads";
import { useCategoryStore } from "@/stores/categories";
import { toast } from "@/lib/toast";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";

export type DndItemType = "download" | "queue" | "category";

export interface DndItem {
  id: string;
  type: DndItemType;
  data: any;
}

interface DndProviderProps {
  children: React.ReactNode;
}

export function DndProvider({ children }: DndProviderProps) {
  const { t } = useTranslation();
  // This wraps the whole app, so it must not render for every progress update
  const { setIsDragging } = useUIStore.getState();
  const selectedIds = useDownloadStore((s) => s.selectedIds);
  const updateDownload = useDownloadStore((s) => s.updateDownload);
  const categories = useCategoryStore((s) => s.categories);
  const [activeItem, setActiveItem] = useState<DndItem | null>(null);
  
  const sensors = useSensors(
    useSensor(PointerSensor, {
      activationConstraint: {
        distance: 15, // Increased to 15px to prevent accidental drags
      },
    })
  );

  const handleDragStart = (event: DragStartEvent) => {
    const { active } = event;
    setIsDragging(true);
    setActiveItem({
      id: active.data.current?.id || active.id.toString(),
      type: active.data.current?.type as DndItemType,
      data: active.data.current?.data,
    });
  };

  const handleDragEnd = (event: DragEndEvent) => {
    const { active, over } = event;

    if (over && active.data.current && over.data.current) {
      const sourceType = active.data.current.type as DndItemType;
      const destinationType = over.data.current.type as DndItemType;
      const destinationId = over.data.current.id as string;

      if (sourceType === "download") {
        const downloadId = active.data.current.id as string;
        
        const idsToMove = selectedIds.has(downloadId)
          ? Array.from(selectedIds)
          : [downloadId];
        
        if (destinationType === "queue") {
          void moveDownloadsToQueue(idsToMove, destinationId);
        } else if (destinationType === "category") {
          const category = categories.get(destinationId);
          if (category) {
            const { downloads } = useDownloadStore.getState();
            // Update local state immediately
            idsToMove.forEach((id) => {
              updateDownload(id, { category_id: destinationId });
            });
            
            // Update backend
            void Promise.all(idsToMove.map(async (id) => {
              try {
                await invoke("update_download", { 
                  id, 
                  updates: { category_id: destinationId }
                });
                return true;
              } catch (err) {
                console.error("Failed to update download category:", err);
                // Revert local state on failure
                updateDownload(id, { category_id: downloads.get(id)?.category_id ?? null });
                return false;
              }
            })).then((results) => {
              const moved = results.filter(Boolean).length;
              if (moved > 0) toast.success(t('toasts.movedToCategoryN', { n: moved, category: category.name }));
              if (moved < results.length) toast.error(t('toasts.moveToCategoryFailed'));
            });
          }
        }
      }
    }
    
    setIsDragging(false);
    setActiveItem(null);
  };

  const handleDragCancel = () => {
    setIsDragging(false);
    setActiveItem(null);
  };

  const dropAnimationConfig = {
    sideEffects: defaultDropAnimationSideEffects({
      styles: {
        active: {
          opacity: "0.5",
        },
      },
    }),
  };

  return (
    <DndContext
      sensors={sensors}
      collisionDetection={rectIntersection}
      onDragStart={handleDragStart}
      onDragEnd={handleDragEnd}
      onDragCancel={handleDragCancel}
    >
      {children}
      {createPortal(
        <DragOverlay dropAnimation={dropAnimationConfig}>
          {activeItem ? (
            <div className="bg-primary text-primary-foreground px-3 py-2 rounded-lg shadow-xl border border-primary-foreground/20 flex items-center gap-2">
              <div className="bg-primary-foreground/20 rounded-md px-1.5 py-0.5 text-xs font-bold">
                {selectedIds.has(activeItem.id) ? selectedIds.size : 1}
              </div>
              <span className="text-sm font-medium">
                {selectedIds.has(activeItem.id) && selectedIds.size > 1
                  ? t('dnd.items')
                  : activeItem.data?.filename || t('dnd.download')}
              </span>
            </div>
          ) : null}
        </DragOverlay>,
        document.body
      )}
    </DndContext>
  );
}
