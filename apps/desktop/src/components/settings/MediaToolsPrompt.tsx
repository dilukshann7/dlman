import { useEffect } from 'react';
import { useTranslation } from 'react-i18next';
import { Download, Loader2 } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Progress } from '@/components/ui/progress';
import { formatBytes } from '@/lib/utils';
import { isMediaToolsMissing, useMediaToolsStore } from '@/stores/media-tools';

interface Props {
  /** The media error being shown; the prompt appears only for missing tools. */
  error: string | undefined;
  /** Called once the tools are installed, typically to retry the inspection. */
  onInstalled: () => void;
}

/** Offers the one-time media tool download where a media link needs it. */
export function MediaToolsPrompt({ error, onInstalled }: Props) {
  const { t } = useTranslation();
  const { status, progress, error: installError, refresh, install } = useMediaToolsStore();
  const missing = isMediaToolsMissing(error);

  useEffect(() => {
    if (missing) void refresh();
  }, [missing, refresh]);

  if (!missing || !status?.supported) return null;
  const busy = status.installing;
  const percent = progress && progress.total > 0 ? Math.round((progress.downloaded / progress.total) * 100) : 0;

  return (
    <div className="space-y-2 rounded-md border p-3">
      <p className="text-sm">{t('mediaTools.promptBody', { size: formatBytes(status.download_size) })}</p>
      {busy ? (
        <div className="space-y-1" role="status">
          <Progress value={percent} />
          <p className="text-xs text-muted-foreground flex items-center gap-1">
            <Loader2 className="h-3 w-3 animate-spin" />
            {t('mediaTools.downloading', {
              done: formatBytes(progress?.downloaded ?? 0),
              total: formatBytes(progress?.total ?? status.download_size),
            })}
          </p>
        </div>
      ) : (
        <Button
          size="sm"
          onClick={() => {
            void install().then((ready) => {
              if (ready) onInstalled();
            });
          }}
        >
          <Download className="h-4 w-4 mr-2" />
          {t('mediaTools.install', { size: formatBytes(status.download_size) })}
        </Button>
      )}
      {installError && <p className="text-sm text-destructive" role="alert">{installError}</p>}
    </div>
  );
}
