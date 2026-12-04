// Shared data plumbing: one JSON fetcher plus small helpers. Every view
// polls the read faces only — no write surface exists in the board.

export async function get(url, options) {
  const r = await fetch(url, options);
  if (!r.ok) throw new Error(`${r.status} ${url}`);
  return r.json();
}

export function ago(ts) {
  if (!ts) return '-';
  const s = Math.max(0, Math.floor(Date.now() / 1000 - ts));
  if (s < 90) return `${s}s`;
  if (s < 5400) return `${Math.floor(s / 60)}m`;
  if (s < 172800) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86400)}d`;
}

// Relative seconds as a compact label (the fleet map's sample age carries a
// delta, not a timestamp).
export function secs(n) {
  const s = Math.max(0, Math.floor(Number(n) || 0));
  if (s < 90) return `${s}s`;
  if (s < 5400) return `${Math.floor(s / 60)}m`;
  if (s < 172800) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86400)}d`;
}

export function hm(ts) {
  if (!ts) return '-';
  const d = new Date(ts * 1000);
  const p = (n) => String(n).padStart(2, '0');
  return `${p(d.getHours())}:${p(d.getMinutes())}`;
}

// >600s stale samples render grey with an explicit note — the board shows
// honest staleness instead of fake realtime values.
export const STALE_SECS = 600;

export function parseParams(search) {
  const q = new URLSearchParams(search);
  // Keep the raw param: absent view lets the phone landing pick host mode.
  return { view: q.get('view') || '', host: q.get('host') || '', seat: q.get('seat') || '' };
}

export function setParams(view, host, seat) {
  const q = new URLSearchParams();
  if (view && view !== 'tasks') q.set('view', view);
  if (host) q.set('host', host);
  if (seat) q.set('seat', seat);
  const s = q.toString();
  history.replaceState(null, '', s ? `/?${s}` : '/');
}
