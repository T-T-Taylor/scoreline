// Browser-local persistence for the Export panel's clip selection.
// Keyed by project + score + recording, so each score/recording pair in a
// project keeps its own trim window across page reloads.

const CLIP_STORAGE_PREFIX = "scoreline:clip:v1:";

export function clipStorageKey(
  projectId: string,
  scoreAssetId: string,
  recordingAssetId: string,
): string {
  if (!projectId || !scoreAssetId || !recordingAssetId) return "";
  return `${CLIP_STORAGE_PREFIX}${projectId}:${scoreAssetId}:${recordingAssetId}`;
}

export function clearProjectClipSelections(projectId: string): void {
  if (!projectId) return;
  const prefix = `${CLIP_STORAGE_PREFIX}${projectId}:`;
  try {
    const stale: string[] = [];
    for (let i = 0; i < window.localStorage.length; i += 1) {
      const key = window.localStorage.key(i);
      if (key?.startsWith(prefix)) stale.push(key);
    }
    for (const key of stale) window.localStorage.removeItem(key);
  } catch {
    // Storage may be unavailable (private mode); nothing to clean up.
  }
}
