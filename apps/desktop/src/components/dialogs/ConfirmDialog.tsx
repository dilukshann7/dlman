import { useCallback, useRef } from 'react';
import { useTranslation } from 'react-i18next';
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '@/components/ui/alert-dialog';
import { useUIStore } from '@/stores/ui';

export function ConfirmDialog() {
  const { t } = useTranslation();
  const confirmDialogOpen = useUIStore((s) => s.confirmDialogOpen);
  const confirmDialogConfig = useUIStore((s) => s.confirmDialogConfig);
  const closeConfirmDialog = useUIStore((s) => s.closeConfirmDialog);
  const actionRef = useRef<HTMLButtonElement>(null);

  const handleConfirm = useCallback(async () => {
    if (!confirmDialogConfig) return;
    closeConfirmDialog();
    await confirmDialogConfig.onConfirm();
  }, [confirmDialogConfig, closeConfirmDialog]);

  const handleCancel = useCallback(() => {
    closeConfirmDialog();
    confirmDialogConfig?.onCancel?.();
  }, [confirmDialogConfig, closeConfirmDialog]);

  if (!confirmDialogConfig) return null;

  return (
    <AlertDialog open={confirmDialogOpen} onOpenChange={(open: boolean) => !open && handleCancel()}>
      <AlertDialogContent
        onOpenAutoFocus={(e) => {
          // Enter presses the focused button. A destructive action keeps the
          // default focus on Cancel, so it is never confirmed by accident.
          if (confirmDialogConfig.variant === 'destructive') return;
          e.preventDefault();
          actionRef.current?.focus();
        }}
      >
        <AlertDialogHeader>
          <AlertDialogTitle>{confirmDialogConfig.title}</AlertDialogTitle>
          <AlertDialogDescription>
            {confirmDialogConfig.description}
          </AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel onClick={handleCancel}>
            {confirmDialogConfig.cancelLabel || t('common.cancel')}
          </AlertDialogCancel>
          <AlertDialogAction
            ref={actionRef}
            onClick={handleConfirm}
            onKeyDown={(e) => {
              // Enter still held from the menu item that opened the dialog
              if (e.repeat) e.preventDefault();
            }}
            className={
              confirmDialogConfig.variant === 'destructive'
                ? 'bg-destructive text-destructive-foreground hover:bg-destructive/90'
                : confirmDialogConfig.variant === 'primary'
                ? 'bg-blue-600 text-white hover:bg-blue-700'
                : undefined
            }
          >
            {confirmDialogConfig.confirmLabel || t('common.confirm')}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}
