import React, { useState, useEffect } from "react";
import * as Sentry from "@sentry/react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  FileItem,
  TransferStats,
  EngineEvent,
  ScanPreviewResult,
  TransferStatus,
  ConflictInfo,
  CurrentTransferState,
  FilePhase,
  filePhaseLabel,
  AppView,
  QueueView,
  SharedSettings,
  StagedSources,
  TransferSettings,
} from "./types";
import { ExpandedView } from "./components/ExpandedView";
import { VerifyModal } from "./components/VerifyModal";
import { ConflictModal } from "./components/ConflictModal";
import { AboutModal } from "./components/AboutModal";
import { Language, translations } from "./i18n";

// Written by versions up to 0.3.7, which kept the settings in this page's storage. They are read to
// carry them over once; since then the backend stores them, for the native windows as well.
const OLD_POPUP_REMEMBER_KEY = "deepnode_copy_popup_remember";
const OLD_POPUP_LAST_CHOICE_KEY = "deepnode_copy_popup_last_choice";
const SETTING_ON_FINISH = "deepnode_copy_on_finish";
const SETTING_CONFLICT = "deepnode_copy_conflict_policy";
const SETTING_VERIFY = "deepnode_copy_verify_mode";
const SETTING_HASH = "deepnode_copy_hash_algorithm";
const SETTING_DIRECT_IO = "deepnode_copy_direct_io";

const readStoredSetting = (key: string, fallback: string, allowed: string[]): string => {
  try {
    const saved = localStorage.getItem(key);
    if (saved && allowed.includes(saved)) {
      return saved;
    }
  } catch {
    // ignore
  }
  return fallback;
};

const readOldTransferSettings = (): TransferSettings => {
  const onFinish = readStoredSetting(SETTING_ON_FINISH, "do_nothing", [
    "do_nothing",
    "close",
    "close_app",
    "sleep",
    "shutdown",
  ]);
  return {
    on_finish: onFinish === "close" ? "close_app" : onFinish,
    conflict_policy: readStoredSetting(SETTING_CONFLICT, "ask", ["ask", "older", "rename", "skip", "overwrite"]),
    verify_mode: readStoredSetting(SETTING_VERIFY, "always", ["always", "ondifference", "never"]),
    hash_algorithm: readStoredSetting(SETTING_HASH, "xxhash3", ["xxhash3", "xxhash128", "blake3", "sha256", "md5"]),
    direct_io: readStoredSetting(SETTING_DIRECT_IO, "false", ["true", "false"]) === "true",
  };
};

const EMPTY_STATS: TransferStats = {
  total_files: 0,
  completed_files: 0,
  skipped_files: 0,
  failed_files: 0,
  total_bytes: 0,
  transferred_bytes: 0,
  current_speed_bps: 0,
  average_speed_bps: 0,
  eta_seconds: 0,
  overall_percentage: 0,
  current_file_name: "",
  current_file_transferred: 0,
  current_file_size: 0,
};

export const App: React.FC = () => {
  const [transferStatus, setTransferStatus] = useState<TransferStatus>("idle");
  const [alwaysOnTop, setAlwaysOnTop] = useState(false);
  const [verifyModalOpen, setVerifyModalOpen] = useState(false);
  const [aboutModalOpen, setAboutModalOpen] = useState(false);
  /** Jobs waiting for the running transfer; the backend runs them. */
  const [queue, setQueue] = useState<QueueView>({ count: 0, next: null, failures: 0 });
  const [isInitialized, setIsInitialized] = useState(false);
  const [activeConflict, setActiveConflict] = useState<ConflictInfo | null>(null);
  const [isContextMenuRegistered, setIsContextMenuRegistered] = useState<boolean>(false);
  const [lang, setLangState] = useState<Language>(() => {
    try {
      const saved = localStorage.getItem("deepnode_copy_lang");
      if (saved && saved in translations) {
        return saved as Language;
      }
    } catch {
      // ignore
    }
    return "tr";
  });

  const setLang = (newLang: Language) => {
    setLangState(newLang);
    try {
      localStorage.setItem("deepnode_copy_lang", newLang);
    } catch {
      // ignore
    }
  };

  // The native windows use these too, so they live in a file of the backend. The choice window
  // changes `rememberPopupChoice` itself.
  const [rememberPopupChoice, setRememberPopupChoiceState] = useState(true);
  const [transferSettings, setTransferSettingsState] = useState(readOldTransferSettings);
  const { on_finish: onFinishAction, conflict_policy: conflictPolicy } = transferSettings;
  useEffect(() => {
    const sync = async () => {
      let remember = true;
      let lastChoice: string | null = null;
      try {
        remember = localStorage.getItem(OLD_POPUP_REMEMBER_KEY) !== "false";
        lastChoice = localStorage.getItem(OLD_POPUP_LAST_CHOICE_KEY);
      } catch {
        // ignore
      }
      if (lastChoice !== "explorer" && lastChoice !== "deepnode-copy") lastChoice = null;
      try {
        const shared = await invoke<SharedSettings>("sync_settings", {
          language: lang,
          remember,
          lastChoice,
          transfer: readOldTransferSettings(),
        });
        setRememberPopupChoiceState(shared.remember);
        if (shared.transfer) setTransferSettingsState(shared.transfer);
      } catch (e) {
        console.error("sync_settings error:", e);
      }
    };
    sync();
    window.addEventListener("focus", sync);
    return () => window.removeEventListener("focus", sync);
  }, [lang]);

  const setRememberPopupChoice = (enabled: boolean) => {
    setRememberPopupChoiceState(enabled);
    invoke("set_popup_remember", { remember: enabled }).catch((e) =>
      console.error("set_popup_remember error:", e)
    );
  };

  const changeTransferSettings = (change: Partial<TransferSettings>) => {
    const transfer = { ...transferSettings, ...change };
    setTransferSettingsState(transfer);
    invoke("set_transfer_settings", { transfer }).catch((e) =>
      console.error("set_transfer_settings error:", e)
    );
  };

  const langRef = React.useRef(lang);
  useEffect(() => {
    langRef.current = lang;
  }, [lang]);

  const getTranslation = () => translations[langRef.current] || translations.tr;

  const resolveDestinationFolder = async (pathStr: string): Promise<string> => {
    if (!pathStr || !pathStr.trim()) return "";
    try {
      const resolved = await invoke<string>("resolve_destination_path", { path: pathStr });
      return resolved || pathStr;
    } catch {
      const clean = pathStr.trim().replace(/\//g, "\\");
      const lastSlash = clean.lastIndexOf("\\");
      if (lastSlash > 0 && clean.slice(lastSlash + 1).includes(".")) {
        return clean.slice(0, lastSlash);
      }
      return clean;
    }
  };

  const isCanceledRef = React.useRef(false);
  const lastStatsUpdateRef = React.useRef<number>(0);
  const isStartingTransferRef = React.useRef(false);
  const previewRequestIdRef = React.useRef(0);
  const [isDraggingOver, setIsDraggingOver] = useState(false);

  // Staged sources and destination workstation
  const [stagedSources, setStagedSources] = useState<string[]>([]);
  const [destination, setDestination] = useState<string>("");
  const [stagedPreview, setStagedPreview] = useState<ScanPreviewResult | null>(null);

  const [stats, setStats] = useState<TransferStats>(EMPTY_STATS);

  const [files, setFiles] = useState<FileItem[]>([]);
  const [speedHistory, setSpeedHistory] = useState<number[]>([]);
  const [filePhase, setFilePhase] = useState<FilePhase>(null);

  const isTransferring =
    transferStatus === "transferring" || transferStatus === "scanning" || transferStatus === "paused";
  const isPaused = transferStatus === "paused";

  const [excludedPaths, setExcludedPaths] = useState<string[]>([]);

  const isTransferringRef = React.useRef(isTransferring);
  useEffect(() => {
    isTransferringRef.current = isTransferring;
  }, [isTransferring]);

  useEffect(() => {
    document.documentElement.dir = lang === "ar" ? "rtl" : "ltr";
    document.documentElement.lang = lang;
  }, [lang]);

  const updatePreview = async (sources: string[]) => {
    const reqId = ++previewRequestIdRef.current;

    if (isTransferringRef.current) {
      return;
    }
    if (sources.length === 0) {
      setStagedPreview(null);
      setFiles([]);
      setStats((prev) => ({
        ...prev,
        total_files: 0,
        total_bytes: 0,
        current_file_name: "",
        current_file_size: 0,
      }));
      return;
    }
    try {
      const res = await invoke<ScanPreviewResult>("scan_items_preview", { sources });
      if (reqId === previewRequestIdRef.current) {
        setStagedPreview(res);
        if (res && res.items) {
          setFiles(res.items);
          setStats((prev) => ({
            ...prev,
            total_files: res.total_files,
            total_bytes: res.total_bytes,
          }));
        }
      }
    } catch (e) {
      if (reqId === previewRequestIdRef.current) {
        console.error("Preview scan error:", e);
      }
    }
  };

  useEffect(() => {
    let isMounted = true;
    let unlistenFn: (() => void) | null = null;
    let unlistenDragDrop: (() => void) | null = null;
    let unlistenBackend: (() => void) | undefined;

    const setupApp = async () => {
      // 0. Listen for native OS drag & drop events from Windows Explorer
      try {
        const appWin = getCurrentWindow();
        const unlisten = await appWin.onDragDropEvent((event) => {
          if (!isMounted) return;
          if (event.payload.type === "enter" || event.payload.type === "over") {
            setIsDraggingOver(true);
          } else if (event.payload.type === "leave") {
            setIsDraggingOver(false);
          } else if (event.payload.type === "drop") {
            setIsDraggingOver(false);
            const dropped = event.payload.paths;
            if (dropped && dropped.length > 0) {
              // Check if dropped onto destination input
              const pos = event.payload.position;
              let droppedOnDestination = false;
              if (pos) {
                const x = pos.x / (window.devicePixelRatio || 1);
                const y = pos.y / (window.devicePixelRatio || 1);
                const elem = document.elementFromPoint(x, y);
                if (elem && elem.closest('[data-drop-target="destination"]')) {
                  droppedOnDestination = true;
                  resolveDestinationFolder(dropped[0]).then((dest) => {
                    if (isMounted) {
                      setDestination(dest);
                    }
                  });
                }
              }

              if (!droppedOnDestination) {
                setTransferStatus((cur) => {
                  if (cur === "completed" || cur === "canceled") {
                    setFiles([]);
                    return "idle";
                  }
                  return cur;
                });

                setStagedSources((prev) => {
                  const updated = Array.from(new Set([...prev, ...dropped]));
                  updatePreview(updated);
                  return updated;
                });
              }
            }
          }
        });
        if (!isMounted) {
          unlisten();
        } else {
          unlistenDragDrop = unlisten;
        }
      } catch (dragErr) {
        console.error("Error setting onDragDropEvent:", dragErr);
      }

      // 1. Listen for real-time engine events from Tauri Rust backend
      try {
        const unlisten = await listen<EngineEvent>("engine_event", (event) => {
          if (!isMounted) return;
          const data = event.payload;

          switch (data.type) {
            case "TransferStarted":
              setFilePhase(null);
              isCanceledRef.current = false;
              setTransferStatus("transferring");
              setStats((prev) => ({
                ...prev,
                total_files: data.payload.total_files,
                total_bytes: data.payload.total_bytes,
              }));
              if (data.payload.items && data.payload.items.length > 0) {
                setFiles(data.payload.items);
                const first = data.payload.items[0];
                if (first) {
                  setStats((prev) => ({
                    ...prev,
                    current_file_name: first.relative_path || first.src_path,
                    current_file_size: first.size,
                  }));
                }
              }
              break;

            case "ProgressUpdated": {
              const now = performance.now();
              if (now - lastStatsUpdateRef.current >= 80) {
                lastStatsUpdateRef.current = now;
                setStats(data.payload);
                setSpeedHistory((prev) => {
                  const speedMb = data.payload.current_speed_bps / 1_048_576;
                  const updated = [...prev, speedMb];
                  return updated.length > 50 ? updated.slice(updated.length - 50) : updated;
                });
              }
              break;
            }

            case "FileFinalizing":
              setFilePhase({ kind: "writing" });
              break;

            case "VerificationStarted":
              setFilePhase({ kind: "verifying", percent: 0 });
              break;

            case "VerificationProgress": {
              const percent =
                data.payload.total > 0
                  ? Math.floor((data.payload.verified / data.payload.total) * 100)
                  : 100;
              setFilePhase((prev) =>
                prev?.kind === "verifying" && prev.percent === percent
                  ? prev
                  : { kind: "verifying", percent }
              );
              break;
            }

            case "FileProgress":
              // Performance optimization: Live file progress is displayed using
              // stats.current_file_transferred and stats.overall_percentage.
              // Omitting per-chunk full table re-renders prevents UI freezing on right-click context menu.
              break;

            case "FileStarted":
              setFilePhase(null);
              setFiles((prev) => {
                const existing = prev.find((f) => f.id === data.payload.id);
                if (existing) {
                  return prev.map((f) =>
                    f.id === data.payload.id ? { ...data.payload, status: "copying" } : f
                  );
                }
                return [...prev, { ...data.payload, status: "copying" }];
              });
              setStats((prev) => ({
                ...prev,
                current_file_name: data.payload.relative_path || data.payload.src_path,
                current_file_size: data.payload.size,
              }));
              break;

            case "FileCompleted":
              setFilePhase(null);
              setFiles((prev) =>
                prev.map((f) =>
                  f.id === data.payload.id
                    ? { ...data.payload, status: "completed", bytes_transferred: data.payload.size }
                    : f
                )
              );
              break;

            case "FileSkipped":
              setFilePhase(null);
              setFiles((prev) =>
                prev.map((f) => (f.id === data.payload.item.id ? data.payload.item : f))
              );
              break;

            case "FileFailed":
              setFilePhase(null);
              setFiles((prev) =>
                prev.map((f) => (f.id === data.payload.item.id ? data.payload.item : f))
              );
              break;

            case "TransferPaused":
              setTransferStatus("paused");
              break;

            case "TransferResumed":
              setTransferStatus("transferring");
              break;

            case "TransferCompleted": {
              if (isCanceledRef.current) {
                setTransferStatus("canceled");
                break;
              }
              setFilePhase(null);
              const completedStats = data.payload;
              const hasFailures = completedStats.failed_files > 0;
              setStats(completedStats);
              setTransferStatus((prev) =>
                prev === "canceled" ? "canceled" : hasFailures ? "failed" : "completed"
              );
              Sentry.addBreadcrumb({
                category: "transfer",
                message: `Transfer completed: ${completedStats.completed_files}/${completedStats.total_files} files (${completedStats.transferred_bytes} bytes, ${completedStats.failed_files} failed)`,
                level: hasFailures ? "warning" : "info",
              });
              break;
            }

            case "TransferCanceled":
              setFilePhase(null);
              isCanceledRef.current = true;
              setTransferStatus("canceled");
              setFiles((prev) =>
                prev.map((f) =>
                  f.status === "copying" || f.status === "pending"
                    ? { ...f, status: "canceled" }
                    : f
                )
              );
              setStats((prev) => ({
                ...prev,
                current_speed_bps: 0,
                eta_seconds: 0,
              }));
              Sentry.addBreadcrumb({
                category: "transfer",
                message: "Transfer canceled by user",
                level: "info",
              });
              break;

            case "TransferFailed":
              setFilePhase(null);
              setTransferStatus("failed");
              Sentry.captureMessage(`DeepNode Transfer Failed: ${data.payload}`, "error");
              break;

            case "ConflictDetected":
              setActiveConflict(data.payload);
              break;

            default:
              break;
          }
        });
        if (!isMounted) {
          unlisten();
        } else {
          unlistenFn = unlisten;
        }
      } catch (err) {
        console.error("Error setting up event listener:", err);
      }

      // 1.1 What the backend decides: the queue, the job it starts next, and files to list
      try {
        const listeners = await Promise.all([
          listen<AppView>("app_state", (event) => {
            if (isMounted) showAppView(event.payload);
          }),
          listen<{ sources: string[]; destination: string }>("job_started", (event) => {
            if (isMounted) showStartedJob(event.payload.sources, event.payload.destination);
          }),
          listen("job_failed", () => {
            if (isMounted) setTransferStatus("failed");
          }),
          listen<string>("transfer_error", (event) => {
            if (isMounted) alert(`${getTranslation().statusFailed}: ${event.payload}`);
          }),
          listen("sources_staged", () => {
            if (isMounted) acceptStagedSources();
          }),
        ]);
        const unlistenAll = () => listeners.forEach((unlisten) => unlisten());
        if (!isMounted) {
          unlistenAll();
        } else {
          unlistenBackend = unlistenAll;
        }
      } catch (err) {
        console.error("Error setting up backend listeners:", err);
      }

      // 2. Join a transfer that is running or has just ended, and list files from the command line
      try {
        showAppView(await invoke<AppView>("get_app_state"));
        const current = await invoke<CurrentTransferState>("get_current_transfer_state");
        if (current.status !== "idle") {
          isCanceledRef.current = current.status === "canceled";
          setTransferStatus(
            current.status === "completed" && current.stats.failed_files > 0 ? "failed" : current.status
          );
          setStats(current.stats);
          setFiles(current.files);
          setFilePhase(current.phase);
          setStagedSources(current.sources);
          setDestination(current.destination ?? "");
          setActiveConflict(current.active_conflict);
        }
        await acceptStagedSources();
        // Check if context menu is registered
        invoke<boolean>("is_shell_context_menu_registered")
          .then((registered) => setIsContextMenuRegistered(registered))
          .catch(() => {});
      } catch (err) {
        console.error("Error reading the backend state:", err);
      } finally {
        setIsInitialized(true);
        invoke("app_ready_to_show").catch(() => {});
      }
    };

    setupApp();

    return () => {
      isMounted = false;
      if (unlistenFn) unlistenFn();
      if (unlistenDragDrop) unlistenDragDrop();
      if (unlistenBackend) unlistenBackend();
    };
  }, []);

  const handleAddFiles = async () => {
    try {
      const picked = await invoke<string[]>("pick_source_files");
      if (picked && picked.length > 0) {
        setExcludedPaths([]);
        setStagedSources((prev) => {
          const updated = Array.from(new Set([...prev, ...picked]));
          updatePreview(updated);
          return updated;
        });
      }
    } catch (e) {
      console.error("pick_source_files error:", e);
    }
  };

  const handleAddFolder = async () => {
    try {
      const folder = await invoke<string | null>("pick_source_folder");
      if (folder) {
        setExcludedPaths([]);
        setStagedSources((prev) => {
          const updated = Array.from(new Set([...prev, folder]));
          updatePreview(updated);
          return updated;
        });
      }
    } catch (e) {
      console.error("pick_source_folder error:", e);
    }
  };

  const handleBrowseDestination = async () => {
    try {
      const folder = await invoke<string | null>("pick_destination_folder");
      if (folder) {
        setDestination(folder);
      }
    } catch (e) {
      console.error("pick_destination_folder error:", e);
    }
  };

  const handleRemoveStaged = (indices: number[] | number) => {
    const toRemove = new Set(Array.isArray(indices) ? indices : [indices]);
    if (toRemove.size === 0) return;

    setExcludedPaths([]);
    setStagedSources((prev) => {
      const updated = prev.filter((_, idx) => !toRemove.has(idx));
      if (updated.length === 0) {
        handleClearStaged();
      } else {
        updatePreview(updated);
      }
      return updated;
    });
  };

  const handleClearStaged = () => {
    if (isTransferringRef.current) return;
    setStagedSources([]);
    setStagedPreview(null);
    setFiles([]);
    setExcludedPaths([]);
  };

  const showAppView = (view: AppView) => {
    setQueue(view.queue);
    setAlwaysOnTop(view.pinned);
  };

  /** The backend starts a job from the choice window or the queue. */
  const showStartedJob = (sources: string[], target: string) => {
    isCanceledRef.current = false;
    previewRequestIdRef.current++; // drop a preview that is still being scanned
    setExcludedPaths([]);
    setStagedSources(sources);
    setDestination(target);
    setFiles([]);
    setSpeedHistory([]);
    setFilePhase(null);
    setActiveConflict(null);
    setStats(EMPTY_STATS);
    setTransferStatus("scanning");
  };

  const acceptStagedSources = async () => {
    const staged = await invoke<StagedSources | null>("take_staged_sources");
    if (!staged) return;
    setStagedSources(staged.sources);
    updatePreview(staged.sources);
    if (staged.destination) setDestination(staged.destination);
  };

  const handleStartTransfer = async (mode: "copy" | "move", overridePolicy?: string) => {
    if (isStartingTransferRef.current) return;
    if (transferStatus === "transferring" || transferStatus === "scanning" || transferStatus === "paused") {
      return;
    }
    if (stagedSources.length === 0 && files.length === 0) {
      alert(getTranslation().noFilesFound);
      return;
    }

    let target = destination;
    if (!target) {
      const picked = await invoke<string | null>("pick_destination_folder");
      if (!picked) return;
      target = picked;
      setDestination(picked);
    } else {
      target = await resolveDestinationFolder(target);
      if (target !== destination) {
        setDestination(target);
      }
    }

    if (isStartingTransferRef.current) return;
    isStartingTransferRef.current = true;
    isCanceledRef.current = false;
    setTransferStatus("transferring");
    setSpeedHistory([]);

    try {
      const sourcesToTransfer = stagedSources.length > 0 ? stagedSources : files.map((f) => f.src_path);

      await invoke("start_transfer", {
        request: {
          sources: sourcesToTransfer,
          destination: target,
          mode,
          settings: { ...transferSettings, conflict_policy: overridePolicy || conflictPolicy },
          exclude_paths: excludedPaths,
        },
      });
    } catch (e) {
      setTransferStatus("failed");
      alert(`${getTranslation().statusFailed}: ${e}`);
    } finally {
      isStartingTransferRef.current = false;
    }
  };

  const handleCloseApp = async () => {
    try {
      await Sentry.flush(1500).catch(() => false); // send queued events before the process exits
      await invoke("close_app");
    } catch (e) {
      console.error("close_app error:", e);
      try {
        const win = getCurrentWindow();
        await win.close();
      } catch (err) {
        console.error("Close window error:", err);
      }
    }
  };

  const handlePauseToggle = async () => {
    try {
      if (isPaused) {
        await invoke("resume_transfer");
        setTransferStatus("transferring");
      } else {
        await invoke("pause_transfer");
        setTransferStatus("paused");
      }
    } catch (e) {
      console.error("Pause/resume error:", e);
      alert(`${getTranslation().pause}: ${e}`);
    }
  };

  const handleCancel = async () => {
    isCanceledRef.current = true;
    setTransferStatus("canceled");
    setStats((prev) => ({
      ...prev,
      current_speed_bps: 0,
      eta_seconds: 0,
    }));
    setActiveConflict(null);
    try {
      // The next queued job follows; without one the backend closes the app.
      await invoke("cancel_transfer");
    } catch (e) {
      console.error("cancel_transfer error:", e);
    }
  };

  const handleSkipCurrent = async () => {
    try {
      await invoke("skip_current_file");
    } catch (e) {
      console.error("skip_current_file error:", e);
      alert(`${getTranslation().skipFile}: ${e}`);
    }
  };

  const handleSkipFiles = async (ids: number[]) => {
    try {
      await invoke("skip_files_by_id", { ids });
      setFiles((prev) =>
        prev.map((f) => (ids.includes(f.id) ? { ...f, status: "skipped" } : f))
      );
    } catch (e) {
      console.error("skip_files_by_id error:", e);
      alert(`${getTranslation().skipFile}: ${e}`);
    }
  };

  const handleRemoveQueued = async (ids: number[]) => {
    if (!isTransferringRef.current) {
      const removed = files.filter((f) => ids.includes(f.id));
      if (removed.length === 0) return;
      const remaining = files.filter((f) => !ids.includes(f.id));
      if (remaining.length === 0) {
        handleClearStaged();
        return;
      }
      // The engine rescans the staged sources, so removed preview entries must be excluded explicitly.
      setExcludedPaths((prev) => Array.from(new Set([...prev, ...removed.map((f) => f.src_path)])));
      setFiles(remaining);
      setStats((s) => ({
        ...s,
        total_files: remaining.length,
        total_bytes: remaining.reduce((acc, f) => acc + f.size, 0),
      }));
      return;
    }
    try {
      await invoke("remove_queued_files", { ids });
      setFiles((prev) => prev.filter((f) => !ids.includes(f.id) || f.status === "completed"));
    } catch (e) {
      console.error("remove_queued_files error:", e);
      alert(`${getTranslation().statusFailed}: ${e}`);
    }
  };

  const handleShowInFolder = async (path: string) => {
    try {
      await invoke("show_in_folder", { path });
    } catch (e) {
      console.error("show_in_folder error:", e);
    }
  };

  const handleOpenFolder = async (path: string) => {
    try {
      await invoke("open_folder", { path });
    } catch (e) {
      console.error("open_folder error:", e);
    }
  };

  const handleResetToIdle = () => {
    if (isTransferringRef.current) {
      alert(
        lang === "tr"
          ? "Aktif aktarım sürerken kuyruk temizlenemez. Önce duraklatıp iptal edin."
          : "The queue cannot be cleared during an active transfer. Pause and cancel it first."
      );
      return;
    }
    isCanceledRef.current = false;
    setTransferStatus("idle");
    setFiles([]);
    setStagedSources([]);
    setStagedPreview(null);
    setExcludedPaths([]);
    setStats(EMPTY_STATS);
    setSpeedHistory([]);
  };

  const handleRetryFailed = async () => {
    if (isStartingTransferRef.current) return;
    if (transferStatus === "transferring" || transferStatus === "scanning" || transferStatus === "paused") {
      return;
    }
    isStartingTransferRef.current = true;
    isCanceledRef.current = false;
    try {
      await invoke("retry_failed_transfer");
      setTransferStatus("transferring");
    } catch (e) {
      console.error("retry_failed_transfer error:", e);
      const curT = getTranslation();
      alert(`${curT.retryFailed || curT.retryDownload}: ${e}`);
    } finally {
      isStartingTransferRef.current = false;
    }
  };

  const handleShrink = () => {
    invoke("show_compact_window").catch((e) => console.error("show_compact_window error:", e));
  };

  const handleToggleAlwaysOnTop = async () => {
    const nextVal = !alwaysOnTop;
    setAlwaysOnTop(nextVal);
    try {
      await invoke("set_always_on_top", { alwaysOnTop: nextVal });
    } catch (e) {
      console.error(e);
    }
  };

  const handleRegisterContextMenu = async () => {
    try {
      const res = await invoke<string>("register_shell_context_menu", { lang });
      setIsContextMenuRegistered(true);
      alert(res);
    } catch (e) {
      alert("Hata: " + e);
    }
  };

  const handleUnregisterContextMenu = async () => {
    try {
      const res = await invoke<string>("unregister_shell_context_menu", { lang });
      setIsContextMenuRegistered(false);
      alert(res);
    } catch (e) {
      alert("Hata: " + e);
    }
  };

  const handleResolveConflict = async (
    action: "overwrite" | "older" | "rename" | "skip",
    applyToAll: boolean
  ) => {
    setActiveConflict(null);
    try {
      await invoke("resolve_conflict", { action, applyToAll });
    } catch (e) {
      console.error("Resolve conflict error:", e);
    }
  };

  const handleMinimizeWindow = async () => {
    try {
      await invoke("minimize_window");
    } catch (e) {
      console.error("minimize_window error:", e);
      try {
        const win = getCurrentWindow();
        await win.minimize();
      } catch (err) {
        console.error("win.minimize error:", err);
      }
    }
  };

  const handleRerunSession = (sources: string[], dest: string) => {
    if (isTransferring) {
      alert(lang === "tr" ? "Aktif bir aktarım devam ederken yeni bir aktarım yüklenemez." : "Cannot load transfer while another transfer is active.");
      return;
    }
    isCanceledRef.current = false;
    setExcludedPaths([]);
    if (sources.length > 0) {
      setStagedSources(sources);
      updatePreview(sources);
    }
    if (dest) {
      setDestination(dest);
    }
    if (transferStatus === "completed" || transferStatus === "canceled" || transferStatus === "failed") {
      setTransferStatus("idle");
    }
  };

  const handleToggleMaximizeWindow = async () => {
    try {
      await invoke("toggle_maximize_window");
    } catch (e) {
      console.error("toggle_maximize_window error:", e);
      try {
        const win = getCurrentWindow();
        await win.toggleMaximize();
      } catch (err) {
        console.error("win.toggleMaximize error:", err);
      }
    }
  };

  if (!isInitialized) {
    return <main className="w-screen h-screen bg-[#070a12] select-none" />;
  }

  return (
    <main data-tauri-drag-region="deep" className="w-screen h-screen overflow-hidden bg-[#070a12] text-neutral-100 flex flex-col font-sans select-none">
      {(queue.count > 0 || queue.failures > 0) && (
        <div className="flex items-center justify-between gap-3 px-4 py-1.5 text-xs bg-[#0d1424] border-b border-[#1e293b] flex-shrink-0">
          <span className="text-sky-300">
            {queue.count > 0 &&
              (lang === "tr"
                ? `Sırada ${queue.count} iş var — sonraki: ${queue.next}`
                : `${queue.count} job(s) queued — next: ${queue.next}`)}
            {queue.failures > 0 && (
              <span className="text-amber-300 ml-2">
                {lang === "tr"
                  ? `Önceki işlerde ${queue.failures} hata var, Geçmiş'e bakın`
                  : `${queue.failures} error(s) in earlier jobs, see History`}
              </span>
            )}
          </span>
          {queue.count > 0 && (
            <button
              onClick={() => invoke("clear_queue").catch((e) => console.error("clear_queue error:", e))}
              className="text-slate-400 hover:text-rose-400 cursor-pointer"
            >
              {lang === "tr" ? "Sırayı temizle" : "Clear queue"}
            </button>
          )}
        </div>
      )}
      <ExpandedView
        stats={stats}
        files={files}
        speedHistory={speedHistory}
        isPaused={isPaused}
        isTransferring={isTransferring}
        transferStatus={transferStatus}
        phaseLabel={filePhaseLabel(filePhase, lang)}
        alwaysOnTop={alwaysOnTop}
        onPauseToggle={handlePauseToggle}
        onCancel={handleCancel}
        onSkipCurrent={handleSkipCurrent}
        onSkipFiles={handleSkipFiles}
        onRemoveQueued={handleRemoveQueued}
        onShowInFolder={handleShowInFolder}
        onOpenFolder={handleOpenFolder}
        onRetryFailed={handleRetryFailed}
        onCloseApp={handleCloseApp}
        onMinimizeWindow={handleMinimizeWindow}
        onToggleMaximizeWindow={handleToggleMaximizeWindow}
        onResetToIdle={handleResetToIdle}
        onMinimize={handleShrink}
        onToggleAlwaysOnTop={handleToggleAlwaysOnTop}
        onOpenVerify={() => setVerifyModalOpen(true)}
        onOpenAbout={() => setAboutModalOpen(true)}
        onRegisterContextMenu={handleRegisterContextMenu}
        onUnregisterContextMenu={handleUnregisterContextMenu}
        isContextMenuRegistered={isContextMenuRegistered}
        onFinishAction={onFinishAction}
        onChangeOnFinish={(on_finish) => changeTransferSettings({ on_finish })}
        conflictPolicy={conflictPolicy}
        onChangeConflictPolicy={(conflict_policy) => changeTransferSettings({ conflict_policy })}
        verifyMode={transferSettings.verify_mode}
        onChangeVerifyMode={(verify_mode) => changeTransferSettings({ verify_mode })}
        hashAlgorithm={transferSettings.hash_algorithm}
        onChangeHashAlgorithm={(hash_algorithm) => changeTransferSettings({ hash_algorithm })}
        directIo={transferSettings.direct_io}
        onChangeDirectIo={(direct_io) => changeTransferSettings({ direct_io })}
        stagedSources={stagedSources}
        destination={destination}
        onChangeDestination={setDestination}
        stagedPreview={stagedPreview}
        onAddFiles={handleAddFiles}
        onAddFolder={handleAddFolder}
        onBrowseDestination={handleBrowseDestination}
        onRemoveStaged={handleRemoveStaged}
        onClearStaged={handleClearStaged}
        onStartTransfer={handleStartTransfer}
        lang={lang}
        onLangChange={setLang}
        isDraggingOver={isDraggingOver}
        onRerunSession={handleRerunSession}
        rememberPopupChoice={rememberPopupChoice}
        onChangeRememberPopupChoice={setRememberPopupChoice}
      />

      {/* Verify Modal */}
      <VerifyModal
        isOpen={verifyModalOpen}
        onClose={() => setVerifyModalOpen(false)}
        lang={lang}
      />

      {/* About Modal */}
      <AboutModal
        isOpen={aboutModalOpen}
        onClose={() => setAboutModalOpen(false)}
        lang={lang}
      />

      {/* File Conflict Resolution Modal */}
      <ConflictModal
        conflict={activeConflict}
        onResolve={handleResolveConflict}
        onCancelTransfer={handleCancel}
        lang={lang}
      />
    </main>
  );
};

export default App;
