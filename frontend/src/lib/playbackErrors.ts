// Browsers reject an in-flight HTMLMediaElement.play() promise with an
// AbortError when something pauses the element before playback starts
// (a quick play→pause click, the issue-report capture pause, or the
// stale-preview reload). That is normal transport behavior, not a
// playback failure, so it must not surface as an editor error.
export function isPlayInterruption(error: unknown): boolean {
  return (
    typeof error === "object" &&
    error !== null &&
    (error as { name?: unknown }).name === "AbortError"
  );
}
