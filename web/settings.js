// Versions up to 0.3.7 had their window in WebView2 and kept the settings in its storage, which only
// a page of the same origin can read. The app opens this one once, unseen, after an update from
// such a version, and stores what it reports in settings.json.
const stored = (key, fallback, allowed) => {
  const value = localStorage.getItem("deepnode_copy_" + key);
  return allowed === undefined || allowed.includes(value) ? value ?? fallback : fallback;
};
const onFinish = stored("on_finish", "do_nothing", ["do_nothing", "close", "close_app", "sleep", "shutdown"]);

window.__TAURI__.core.invoke("carry_over_settings", {
  language: stored("lang", "tr"),
  remember: stored("popup_remember", "true") !== "false",
  lastChoice: stored("popup_last_choice", null, ["explorer", "deepnode-copy"]),
  transfer: {
    on_finish: onFinish === "close" ? "close_app" : onFinish,
    conflict_policy: stored("conflict_policy", "ask", ["ask", "older", "rename", "skip", "overwrite"]),
    verify_mode: stored("verify_mode", "always", ["always", "ondifference", "never"]),
    hash_algorithm: stored("hash_algorithm", "xxhash3", ["xxhash3", "xxhash128", "blake3", "sha256", "md5"]),
    direct_io: stored("direct_io", "false") === "true",
  },
});
