// Removes the user's file paths from error reports before they leave the machine.
// `src-tauri/src/privacy.rs` is the same filter for reports sent by the Rust side. Both are
// checked against `scripts/privacy_cases.json`.

const PLACEHOLDER = "<path>";
const WORD_CHAR = /[\p{L}\p{N}]/u;

/** Returns where the rest of a path continues when one starts at `i`, otherwise -1. */
function pathBody(text: string, i: number): number {
  if (i > 0 && WORD_CHAR.test(text[i - 1])) return -1; // inside a word, such as "https://"
  const rest = text.slice(i);
  const start = /^(?:[A-Za-z]:[\\/]|\\{2,}[\p{L}\p{N}?.])/u.exec(rest);
  return start ? i + start[0].length : -1;
}

function pathEnd(text: string, from: number, quote: string): number {
  for (let j = from; j < text.length; j++) {
    const ch = text[j];
    const next = text[j + 1] ?? "";
    // Not allowed in Windows file names.
    if ('"<>|\n\r'.includes(ch)) return j;
    if (ch === ":" && (next === "" || /\s/.test(next))) return j;
    if (ch === " " && text.startsWith(" (os ", j)) return j;
    // An apostrophe is allowed ("Ali'nin.txt"), so it must also look like a closing one.
    if (ch === quote && (next === "" || ":,;.)]}\n".includes(next))) return j;
  }
  return text.length;
}

/**
 * Replaces every absolute Windows path (drive, UNC, `\\?\`) with a placeholder. File names may
 * contain spaces, so where the end is unclear too much is removed rather than too little.
 */
export function stripPaths(text: string): string {
  let out = "";
  let i = 0;
  while (i < text.length) {
    const body = pathBody(text, i);
    if (body < 0) {
      out += text[i++];
      continue;
    }
    const before = text[i - 1] ?? "";
    out += PLACEHOLDER;
    i = pathEnd(text, body, before === "'" || before === "`" ? before : "");
  }
  return out;
}

/** Scrubs every string of a report. Stack frames are left alone: they hold our own source files. */
function scrub(value: unknown, seen: WeakSet<object>): unknown {
  if (typeof value === "string") return stripPaths(value);
  if (typeof value !== "object" || value === null || seen.has(value)) return value;
  seen.add(value);
  const fields = value as Record<string, unknown>;
  for (const key of Object.keys(fields)) {
    if (key !== "stacktrace" && key !== "debug_meta") fields[key] = scrub(fields[key], seen);
  }
  return value;
}

interface Report {
  breadcrumbs?: { category?: string; message?: string }[];
}

/** Sentry `beforeSend` hook. */
export function scrubReport<T extends Report>(event: T): T {
  for (const crumb of event.breadcrumbs ?? []) {
    // Clicks are recorded with the element's title, which is often a bare file name.
    if (crumb.category?.startsWith("ui.") && crumb.message) {
      crumb.message = crumb.message.replace(/\[[\w-]+="[^"]*"\]/g, "");
    }
  }
  return scrub(event, new WeakSet()) as T;
}
