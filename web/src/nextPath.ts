/** Whether `path` is a plain path on this origin (not `//host`, `/\host` or a URL). */
function samePath(path: string, origin: string): boolean {
  if (!path.startsWith('/') || path.startsWith('//') || /[\\\u0000-\u001f\u007f]/.test(path)) return false;
  try { return new URL(path, origin).origin === origin; } catch { return false; }
}

/** `?next=` of the sign-in URL: a path on this origin, else the bot list. The router decodes
 *  the path before navigating, so the decoded form must be a same-origin path too. */
export function nextPath(search: string, origin: string): string {
  const next = new URLSearchParams(search).get('next');
  if (!next || next.startsWith('/sign-in')) return '/bots';
  let decoded: string;
  try { decoded = decodeURIComponent(next); } catch { return '/bots'; }
  return samePath(next, origin) && samePath(decoded, origin) ? next : '/bots';
}
