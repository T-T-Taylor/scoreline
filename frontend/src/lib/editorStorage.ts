// Browser-local persistence for the editor's visual/export settings.
// Keyed by project so a refresh restores the same look (notes band,
// opacity, colors, frame/crop, teaser, style, background…) instead of
// resetting to defaults. Clip selection keeps its own per-pair key in
// clipStorage.ts.

const EDITOR_STORAGE_PREFIX = "scoreline:editor:v1:";

export function editorStorageKey(projectId: string): string {
  if (!projectId) return "";
  return `${EDITOR_STORAGE_PREFIX}${projectId}`;
}

export function readEditorSettings(projectId: string): Record<string, unknown> | null {
  const key = editorStorageKey(projectId);
  if (!key) return null;
  try {
    const raw = window.localStorage.getItem(key);
    if (!raw) return null;
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
    return parsed as Record<string, unknown>;
  } catch {
    // Private browsing or corrupt storage: fall back to defaults.
    return null;
  }
}

export function writeEditorSettings(
  projectId: string,
  settings: Record<string, unknown>,
): void {
  const key = editorStorageKey(projectId);
  if (!key) return;
  try {
    window.localStorage.setItem(key, JSON.stringify(settings));
  } catch {
    // Storage may be unavailable (private mode, quota); editing still works.
  }
}

export function clearProjectEditorSettings(projectId: string): void {
  if (!projectId) return;
  const key = editorStorageKey(projectId);
  try {
    window.localStorage.removeItem(key);
  } catch {
    // Nothing to clean up when storage is unavailable.
  }
}
