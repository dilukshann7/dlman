import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { invoke } from '@tauri-apps/api/core';
import { CheckCircle2, Loader2, ShieldCheck, XCircle } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';

interface ChecksumResult {
  algorithm: string;
  actual: string;
  matches: boolean;
}

/** Compare a completed download with a checksum pasted from its source page. */
export function ChecksumCheck({ downloadId }: { downloadId: string }) {
  const { t } = useTranslation();
  const [expected, setExpected] = useState('');
  const [result, setResult] = useState<ChecksumResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const verify = async () => {
    setBusy(true);
    setError(null);
    setResult(null);
    try {
      setResult(await invoke<ChecksumResult>('verify_download_checksum', { id: downloadId, expected }));
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="space-y-2">
      <p className="text-sm text-muted-foreground flex items-center gap-1">
        <ShieldCheck className="h-3.5 w-3.5" />
        {t('checksum.title')}
      </p>
      <div className="flex gap-2">
        <Input
          value={expected}
          onChange={(e) => setExpected(e.target.value)}
          placeholder={t('checksum.placeholder')}
          className="font-mono text-xs"
          aria-label={t('checksum.title')}
        />
        <Button size="sm" variant="outline" disabled={busy || expected.trim() === ''} onClick={() => void verify()}>
          {busy ? <Loader2 className="h-4 w-4 animate-spin" /> : t('checksum.verify')}
        </Button>
      </div>
      {result && (
        <p className={`text-sm flex items-start gap-1 ${result.matches ? 'text-green-600' : 'text-destructive'}`} role="status">
          {result.matches ? <CheckCircle2 className="h-4 w-4 shrink-0" /> : <XCircle className="h-4 w-4 shrink-0" />}
          <span className="break-all">
            {result.matches
              ? t('checksum.match', { algorithm: result.algorithm })
              : t('checksum.mismatch', { algorithm: result.algorithm, actual: result.actual })}
          </span>
        </p>
      )}
      {error && <p className="text-sm text-destructive" role="alert">{error}</p>}
    </div>
  );
}
