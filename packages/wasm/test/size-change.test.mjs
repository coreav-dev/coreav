import assert from "node:assert/strict";
import { test } from "node:test";
import { parseRecord, sizeChange } from "../scripts/size-change.mjs";

const commit = "e3a7e3b77fa6242e5df62e8f6777e1637e7fb93b";
const record = gzipBytes => JSON.stringify({ commit, gzipBytes });

test("each module's size is compared with main's and the limit", () => {
  const main = parseRecord(record({ default: 979_644, "H.264": 1_007_961 }));
  assert.deepEqual(sizeChange({ default: 952_277, "H.264": 1_048_577 }, main), [
    "default module: 952,277 bytes with gzip -9, 27,367 fewer than main's 979,644, 96,299 below the limit",
    "H.264 module: 1,048,577 bytes with gzip -9, 40,616 more than main's 1,007,961, 1 above the limit",
    `main's sizes are from commit ${commit}`,
  ]);
  assert.match(sizeChange(main.gzipBytes, main)[0], /979,644 bytes with gzip -9, as on main,/);
});

test("a missing or damaged record of main is named and compares nothing", () => {
  const damaged = ["", "{", "null", "[]", record({ default: 1 }), record({ default: 1, "H.264": "2" }), record({ default: 0, "H.264": 2 }),
    JSON.stringify({ commit: "main", gzipBytes: { default: 1, "H.264": 2 } })];
  for (const text of damaged) assert.equal(parseRecord(text), null, text);
  assert.deepEqual(sizeChange({ default: 952_277, "H.264": 1_007_961 }, null), [
    "default module: 952,277 bytes with gzip -9, 96,299 below the limit",
    "H.264 module: 1,007,961 bytes with gzip -9, 40,615 below the limit",
    "main's sizes could not be read, so there is no comparison",
  ]);
});
