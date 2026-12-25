/** The protocol a login is saved for when the site at `url` asks for one. */
export function protocolOf(url: string): 'http' | 'https' {
  return url.toLowerCase().startsWith('http:') ? 'http' : 'https';
}

/**
 * Whether a saved login is the one that the site at `url` has rejected, so that
 * it is replaced. One saved for any protocol may not have been tried on an
 * unencrypted site; that site then gets a login of its own.
 */
export function appliesTo(credential: { protocol: string }, url: string): boolean {
  const saved = credential.protocol.toLowerCase();
  return saved === protocolOf(url) || (saved === 'any' && protocolOf(url) === 'https');
}
