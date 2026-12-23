import assert from "node:assert/strict";
import test from "node:test";
import {
  clearProjectPlaybackPositions,
  playbackStorageKey,
  readPlaybackPosition,
  writePlaybackPosition,
} from "../src/lib/playbackStorage.ts";

function installStorage() {
  const entries = new Map();
  globalThis.window = {
    localStorage: {
      get length() {
        return entries.size;
      },
      key(index) {
        return [...entries.keys()][index] ?? null;
      },
      getItem(key) {
        return entries.get(key) ?? null;
      },
      setItem(key, value) {
        entries.set(key, String(value));
      },
      removeItem(key) {
        entries.delete(key);
      },
    },
  };
  return entries;
}

test("playback keys are scoped per project, score and recording", () => {
  const entries = installStorage();
  writePlaybackPosition("p1", "s1", "r1", 42.5);
  writePlaybackPosition("p2", "s1", "r1", 12);
  assert.equal(readPlaybackPosition("p1", "s1", "r1"), 42.5);
  assert.equal(readPlaybackPosition("p2", "s1", "r1"), 12);
  assert.equal(readPlaybackPosition("p1", "s2", "r1"), null);
  assert.ok(entries.has(playbackStorageKey("p1", "s1", "r1")));
  writePlaybackPosition("p1", "s1", "r1", 0);
  assert.equal(readPlaybackPosition("p1", "s1", "r1"), null);
  clearProjectPlaybackPositions("p1");
  assert.equal(readPlaybackPosition("p2", "s1", "r1"), 12);
});
