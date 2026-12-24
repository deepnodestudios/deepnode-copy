export type FileItemStatus =
  | "pending"
  | "scanning"
  | "copying"
  | "verifying"
  | "completed"
  | "skipped"
  | "failed"
  | "canceled";

export interface FileItem {
  id: number;
  src_path: string;
  dst_path: string;
  relative_path: string;
  size: number;
  bytes_transferred: number;
  status: FileItemStatus;
  src_hash?: string;
  dst_hash?: string;
  error_message?: string;
  retry_attempts: number;
}

export interface TransferStats {
  total_files: number;
  completed_files: number;
  skipped_files: number;
  failed_files: number;
  total_bytes: number;
  transferred_bytes: number;
  current_speed_bps: number;
  average_speed_bps: number;
  eta_seconds: number;
  overall_percentage: number;
  current_file_name: string;
  current_file_transferred: number;
  current_file_size: number;
}

export type EngineEvent =
  | { type: "TransferStarted"; payload: { total_files: number; total_bytes: number; items: FileItem[] } }
  | { type: "ProgressUpdated"; payload: TransferStats }
  | { type: "FileStarted"; payload: FileItem }
  | { type: "FileProgress"; payload: { id: number; transferred: number; total: number } }
  | { type: "FileCompleted"; payload: FileItem }
  | { type: "FileSkipped"; payload: { item: FileItem; reason: string } }
  | { type: "FileFailed"; payload: { item: FileItem; error: string } }
  | { type: "FileFinalizing"; payload: { id: number } }
  | { type: "VerificationStarted"; payload: FileItem }
  | { type: "VerificationProgress"; payload: { id: number; verified: number; total: number } }
  | { type: "VerificationCompleted"; payload: { item: FileItem; matched: boolean } }
  | { type: "TransferPaused" }
  | { type: "TransferResumed" }
  | { type: "TransferCompleted"; payload: TransferStats }
  | { type: "TransferCanceled" }
  | { type: "TransferFailed"; payload: string }
  | { type: "ConflictDetected"; payload: ConflictInfo };

/** What the engine is doing with the current file after its bytes were copied. */
export type FilePhase = { kind: "writing" } | { kind: "verifying"; percent: number } | null;

export function filePhaseLabel(phase: FilePhase, lang: string): string | null {
  if (!phase) return null;
  if (phase.kind === "writing") return lang === "tr" ? "Diske yazılıyor…" : "Writing to disk…";
  return `${lang === "tr" ? "Doğrulanıyor" : "Verifying"} ${phase.percent}%`;
}

export interface ConflictInfo {
  file_id: number;
  filename: string;
  src_path: string;
  dst_path: string;
  src_size: number;
  dst_size: number;
  src_modified: number;
  dst_modified: number;
}

export interface ScanPreviewResult {
  total_files: number;
  total_bytes: number;
  items: FileItem[];
}

/** Files from a command line, to be listed on this screen. */
export interface StagedSources {
  sources: string[];
  destination: string | null;
}

/** How transfers run. */
export interface TransferSettings {
  on_finish: string;
  conflict_policy: string;
  verify_mode: string;
  hash_algorithm: string;
  direct_io: boolean;
}

/** What this window shares with the native ones. */
export interface SharedSettings {
  language: string | null;
  remember: boolean;
  last_choice: string | null;
  transfer: TransferSettings | null;
}

/** Jobs waiting for the running transfer. */
export interface QueueView {
  count: number;
  next: string | null;
  /** Failures in jobs of this queue that already finished. */
  failures: number;
}

export interface AppView {
  queue: QueueView;
  pinned: boolean;
}

export type TransferStatus = "idle" | "scanning" | "transferring" | "paused" | "completed" | "canceled" | "failed";

export interface CurrentTransferState {
  status: TransferStatus;
  stats: TransferStats;
  files: FileItem[];
  sources: string[];
  destination: string | null;
  active_conflict: ConflictInfo | null;
  phase: FilePhase;
}

export interface SessionRecord {
  id: number;
  session_uuid: string;
  start_time: string;
  end_time?: string | null;
  mode: string;
  source_summary: string;
  destination: string;
  total_files: number;
  completed_files: number;
  skipped_files: number;
  failed_files: number;
  total_bytes: number;
  transferred_bytes: number;
  average_speed_bps: number;
  status: string;
}

export interface HistoryFileRecord {
  id: number;
  session_id: number;
  src_path: string;
  dst_path: string;
  size: number;
  status: string;
  src_hash?: string | null;
  dst_hash?: string | null;
  error_message?: string | null;
  retry_count: number;
}

