import assert from "node:assert/strict";
import test from "node:test";
import { PreviewSourceGuard } from "./preview-source-guard";

test("concurrent first page and timeline bind the first accepted source version", () => {
  for (const first of ["page", "timeline"]) {
    const guard = new PreviewSourceGuard();
    const page = guard.request();
    const timeline = guard.request();
    assert.equal(guard.accept(first === "page" ? page : timeline, "old"), true);
    assert.equal(guard.request().expectedRevision, "old");
    assert.throws(() => guard.accept(first === "page" ? timeline : page, "new"), /\[PREVIEW_SOURCE_CHANGED\]/);
    guard.invalidate();
    assert.equal(guard.accept(page, "old"), false);
    assert.equal(guard.changed, true);
  }
});

test("same revision pages and timeline can arrive in either order", () => {
  const guard = new PreviewSourceGuard();
  const page = guard.request();
  const timeline = guard.request();
  assert.equal(guard.accept(timeline, "v1"), true);
  assert.equal(guard.accept(page, "v1"), true);
  assert.equal(guard.accept(guard.request(), "v1"), true);
});

test("refresh rejects old successes and errors without invalidating the new source", () => {
  const guard = new PreviewSourceGuard();
  const old = guard.request();
  guard.accept(old, "v1");
  guard.reset();
  const fresh = guard.request();
  assert.equal(fresh.expectedRevision, null);
  assert.equal(guard.accept(fresh, "v2"), true);
  assert.equal(guard.accept(old, "v1"), false);
  assert.equal(guard.isCurrent(old), false);
  assert.equal(guard.changed, false);
  assert.equal(guard.request().expectedRevision, "v2");
});

test("source change requires an explicit reset before any more results are accepted", () => {
  const guard = new PreviewSourceGuard();
  const pending = guard.request();
  guard.invalidate();
  assert.equal(guard.accept(pending, "v1"), false);
  assert.equal(guard.accept(guard.request(), "v2"), false);
  guard.reset();
  assert.equal(guard.accept(guard.request(), "v2"), true);
  assert.equal(guard.changed, false);
});

test("missing revision is a protocol failure and cannot silently disable guarding", () => {
  const guard = new PreviewSourceGuard();
  assert.throws(() => guard.accept(guard.request(), ""), /缺少来源版本/);
  assert.equal(guard.request().expectedRevision, null);
});
