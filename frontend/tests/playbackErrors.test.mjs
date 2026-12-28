import assert from "node:assert/strict";
import test from "node:test";
import { isPlayInterruption } from "../src/lib/playbackErrors.ts";

test("a play() interrupted by pause() is recognized as an AbortError", () => {
  const abort = new Error("The play() request was interrupted by a call to pause(). https://goo.gl/LdLk22");
  abort.name = "AbortError";
  assert.equal(isPlayInterruption(abort), true);
  assert.equal(isPlayInterruption({ name: "AbortError", message: "paused" }), true);
  assert.equal(isPlayInterruption(new Error("NotAllowedError")), false);
  assert.equal(isPlayInterruption("AbortError"), false);
  assert.equal(isPlayInterruption(null), false);
});
