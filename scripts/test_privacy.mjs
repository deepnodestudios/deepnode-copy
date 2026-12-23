// Checks the UI's error-report filter: node scripts/test_privacy.mjs (Node 22.18 or newer).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { scrubReport, stripPaths } from "../src/privacy.ts";

const cases = JSON.parse(readFileSync(new URL("privacy_cases.json", import.meta.url), "utf8"));
for (const [input, expected] of cases) assert.equal(stripPaths(input), expected, `input: ${input}`);

const secret = "D:\\Gizli Klasör\\maaş.xlsx";
const frame = { filename: "http://tauri.localhost/assets/index.js", lineno: 1 };
const report = scrubReport({
  message: `DeepNode Transfer Failed: ${secret}: denied`,
  exception: { values: [{ value: secret, stacktrace: { frames: [frame] } }] },
  extra: { nested: [{ secret }] },
  breadcrumbs: [
    { category: "console", message: secret, data: { arguments: [secret] } },
    { category: "ui.click", message: 'div > span.truncate[title="maaş.xlsx"]' },
  ],
});
const json = JSON.stringify(report);
assert.ok(!/Gizli|maaş/.test(json), json);
assert.equal(report.message, "DeepNode Transfer Failed: <path>: denied");
assert.equal(report.breadcrumbs[1].message, "div > span.truncate");
assert.deepEqual(report.exception.values[0].stacktrace.frames[0], frame);
console.log(`privacy: ${cases.length} cases ok`);
