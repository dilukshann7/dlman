import { useEffect } from 'react';
import { useTranslation } from 'react-i18next';
import { Clapperboard, Download, Trash2, X } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Progress } from '@/components/ui/progress';
import { formatBytes } from '@/lib/utils';
import { useMediaToolsStore } from '@/stores/media-tools';

/** Settings > Media tools: status, one-time download with progress, removal. */
export function MediaToolsPanel() {
  const { t } = useTranslation();
  const { status, progress, error, refresh, install, cancel, remove } = useMediaToolsStore();

  useEffect(() => {
    void refresh();
  }, [refresh]);

  const busy = status?.installing ?? false;
  const percent = progress && progress.total > 0 ? Math.round((progress.downloaded / progress.total) * 100) : 0;

  return (
    <div className="space-y-4">
      <h3 className="text-sm font-medium flex items-center gap-2">
        <Clapperboard className="h-4 w-4" />
        {t('mediaTools.title')}
      </h3>
      <div className="pl-6 space-y-3">
        <p className="text-sm text-muted-foreground">{t('mediaTools.description')}</p>
        {status && !status.supported && (
          <p className="text-sm text-muted-foreground">{t('mediaTools.unsupported')}</p>
        )}
        {status?.supported && (
          <p className="text-sm">
            {status.ready
              ? t(status.bundled ? 'mediaTools.readyBundled' : 'mediaTools.ready')
              : t('mediaTools.notInstalled', { size: formatBytes(status.download_size) })}
          </p>
        )}
        {busy && (
          <div className="space-y-1">
            <Progress value={percent} />
            <p className="text-xs text-muted-foreground">
              {progress?.phase === 'extract'
                ? t('mediaTools.extracting', { tool: progress.tool })
                : t('mediaTools.downloading', {
                    done: formatBytes(progress?.downloaded ?? 0),
                    total: formatBytes(progress?.total ?? status?.download_size ?? 0),
                  })}
            </p>
          </div>
        )}
        {error && <p className="text-sm text-destructive">{error}</p>}
        <div className="flex gap-2">
          {status?.supported && !status.ready && !busy && (
            <Button size="sm" onClick={() => void install()}>
              <Download className="h-4 w-4 mr-2" />
              {t('mediaTools.install', { size: formatBytes(status.download_size) })}
            </Button>
          )}
          {busy && (
            <Button size="sm" variant="outline" onClick={() => void cancel()}>
              <X className="h-4 w-4 mr-2" />
              {t('common.cancel')}
            </Button>
          )}
          {status?.ready && !status.bundled && !busy && (
            <Button size="sm" variant="outline" onClick={() => void remove()}>
              <Trash2 className="h-4 w-4 mr-2" />
              {t('mediaTools.remove')}
            </Button>
          )}
        </div>
      </div>
    </div>
  );
}
