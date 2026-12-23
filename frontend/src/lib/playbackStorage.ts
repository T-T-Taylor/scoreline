// Browser-local persistence for the live preview's playhead.
// Keyed by project + score + recording, so each score/recording pair
// resumes where it was left after a page refresh or the update reload.

const PLAYBACK_STORAGE_PREFIX = "scoreline:playback:v1:";

export function playbackStorageKey(
  projectId: string,
  scoreAssetId: string,
  recordingAssetId: string,
): string {
  if (!projectId || !scoreAssetId || !recordingAssetId) return "";
  return `${PLAYBACK_STORAGE_PREFIX}${projectId}:${scoreAssetId}:${recordingAssetId}`;
}

export function readPlaybackPosition(
  projectId: string,
  scoreAssetId: string,
  recordingAssetId: string,
): number | null {
  const key = playbackStorageKey(projectId, scoreAssetId, recordingAssetId);
  if (!key) return null;
  try {
    const raw = window.localStorage.getItem(key);
    if (!raw) return null;
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
    const time = (parsed as { time?: unknown }).time;
    return typeof time === "number" && Number.isFinite(time) && time > 0.05 ? time : null;
  } catch {
    // Private browsing or corrupt storage: start from the top.
    return null;
  }
}

export function writePlaybackPosition(
  projectId: string,
  scoreAssetId: string,
  recordingAssetId: string,
  time: number,
): void {
  const key = playbackStorageKey(projectId, scoreAssetId, recordingAssetId);
  if (!key) return;
  try {
    if (!Number.isFinite(time) || time <= 0.05) {
      window.localStorage.removeItem(key);
    } else {
      window.localStorage.setItem(key, JSON.stringify({ time }));
    }
  } catch {
    // Storage may be unavailable (private mode, quota); playback still works.
  }
}

export function clearProjectPlaybackPositions(projectId: string): void {
  if (!projectId) return;
  const prefix = `${PLAYBACK_STORAGE_PREFIX}${projectId}:`;
  try {
    const stale: string[] = [];
    for (let i = 0; i < window.localStorage.length; i += 1) {
      const key = window.localStorage.key(i);
      if (key?.startsWith(prefix)) stale.push(key);
    }
    for (const key of stale) window.localStorage.removeItem(key);
  } catch {
    // Nothing to clean up when storage is unavailable.
  }
}
