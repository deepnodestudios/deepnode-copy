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

export interface LaunchArgs {
  sources: string[];
  destination?: string;
  mode: string;
  auto_start: boolean;
  conflict_policy?: string;
  on_finish?: string;
}

/** A job the backend holds until this window fetches it. */
export interface WaitingJob {
  sources: string[];
  destination: string;
  mode: string;
  conflict_policy?: string | null;
}

/** What this window shares with the native choice window. */
export interface PopupSettings {
  language: string | null;
  remember: boolean;
  last_choice: string | null;
}

/** A queued copy or move. */
export interface TransferJob {
  id: number;
  sources: string[];
  destination: string;
  mode: "copy" | "move";
  conflictPolicy?: string;
}

export type TransferStatus = "idle" | "scanning" | "transferring" | "paused" | "completed" | "canceled" | "failed";

export interface StartTransferResult {
  total_files: number;
  total_bytes: number;
  items: FileItem[];
}

export interface CurrentTransferState {
  status: string;
  stats: TransferStats;
  files: FileItem[];
  launch_args: LaunchArgs;
  active_conflict?: ConflictInfo | null;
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

