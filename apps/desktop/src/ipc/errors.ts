import { isMac } from "../keymap";

export const FOLDER_UNAVAILABLE_CODE = -32012;
export const MACOS_FOLDER_PRIVACY_HINT =
  "On macOS, check System Settings > Privacy & Security > Files and Folders to allow Repomon access.";

export interface ErrorContext {
  binary?: string;
  command?: string;
  agent?: string;
}

export interface TranslatedError {
  /** User-friendly message explaining what went wrong */
  friendly: string;
  /** The raw error string for technical details / debugging */
  raw?: string;
  /** True when the error was classified as a missing binary / executable */
  isMissingBinary: boolean;
  /** Optional JSON-RPC error code when the failure originated from the daemon */
  code?: number;
  /** True when the failure is a folder-unavailable (-32012) or folder permission error */
  isFolderUnavailable?: boolean;
}

function extractErrorCode(error: unknown): number | undefined {
  if (
    typeof error === "object" &&
    error !== null &&
    "code" in error &&
    typeof (error as { code: unknown }).code === "number"
  ) {
    return (error as { code: number }).code;
  }
  return undefined;
}

function extractRawString(error: unknown): string {
  if (typeof error === "string") return error;
  if (error instanceof Error) return error.message;
  if (
    typeof error === "object" &&
    error !== null &&
    "message" in error &&
    typeof (error as { message: unknown }).message === "string"
  ) {
    return (error as { message: string }).message;
  }
  return String(error ?? "");
}

/** Returns the macOS Files & Folders privacy hint for folder-unavailable/permission errors
 *  when the daemon message does not already include it. */
export function folderAccessHint(
  error: TranslatedError | null | undefined,
  platform?: string,
): string | null {
  if (!error?.isFolderUnavailable || !isMac(platform)) return null;
  if (error.friendly.includes("Privacy & Security > Files and Folders")) return null;
  return MACOS_FOLDER_PRIVACY_HINT;
}

/** Builds a tooltip string combining the translated error with the macOS folder-access hint
 *  when applicable. */
export function formatFolderErrorTooltip(error: TranslatedError, platform?: string): string {
  const hint = folderAccessHint(error, platform);
  return hint ? `${error.friendly} ${hint}` : error.friendly;
}

/** Translates low-level failures into actionable messages while retaining raw technical detail. */
export function translateError(
  error: unknown,
  contextInput?: ErrorContext | string,
): TranslatedError {
  const raw = extractRawString(error).trim();
  const code = extractErrorCode(error);
  const context: ErrorContext =
    typeof contextInput === "string"
      ? { command: contextInput, binary: contextInput }
      : (contextInput ?? {});

  const lowerRaw = raw.toLowerCase();

  const isFolderUnavailable =
    code === FOLDER_UNAVAILABLE_CODE ||
    lowerRaw.includes("is not answering") ||
    lowerRaw.includes("operation not permitted") ||
    lowerRaw.includes("permission denied") ||
    lowerRaw.includes("os error 1)") ||
    lowerRaw.includes("os error 13") ||
    lowerRaw.includes("eperm") ||
    lowerRaw.includes("eacces");

  const isEnoent =
    lowerRaw.includes("no such file or directory") ||
    lowerRaw.includes("os error 2") ||
    lowerRaw.includes("enoent") ||
    lowerRaw.includes("not found") ||
    lowerRaw.includes("cannot find the path specified") ||
    lowerRaw.includes("executable file not found");

  if (!isEnoent) {
    return {
      friendly: raw || "An unexpected error occurred",
      raw: raw || undefined,
      isMissingBinary: false,
      code,
      isFolderUnavailable,
    };
  }

  const notFoundMatch = raw.match(/^(?:.*:\s*)?([a-zA-Z0-9_\-\.]+):\s*(?:command\s+)?not found/i);
  if (notFoundMatch && notFoundMatch[1]) {
    const cmd = notFoundMatch[1];
    if (cmd === "tmux") {
      return {
        friendly: "tmux isn't installed or couldn't be found. Repomon needs tmux to run agent sessions",
        raw,
        isMissingBinary: true,
      };
    }
    if (cmd === "git") {
      return {
        friendly: "git isn't installed or couldn't be found. Repomon needs git to manage repositories and worktrees",
        raw,
        isMissingBinary: true,
      };
    }
    return {
      friendly: `'${cmd}' isn't installed or not on PATH`,
      raw,
      isMissingBinary: true,
    };
  }

  const binary = context.binary || context.command || context.agent;

  if (binary === "tmux" || lowerRaw.includes("tmux")) {
    return {
      friendly: "tmux isn't installed or couldn't be found. Repomon needs tmux to run agent sessions",
      raw,
      isMissingBinary: true,
    };
  }

  if (binary === "git" || lowerRaw.includes("git")) {
    return {
      friendly: "git isn't installed or couldn't be found. Repomon needs git to manage repositories and worktrees",
      raw,
      isMissingBinary: true,
    };
  }

  if (binary) {
    return {
      friendly: `'${binary}' isn't installed or not on PATH`,
      raw,
      isMissingBinary: true,
    };
  }

  const knownBinaries = ["claude", "cursor-agent", "codex", "hermes", "opencode", "antigravity", "agy", "aider"];
  for (const known of knownBinaries) {
    if (lowerRaw.includes(known)) {
      return {
        friendly: `'${known}' isn't installed or not on PATH`,
        raw,
        isMissingBinary: true,
      };
    }
  }

  return {
    friendly: "A required command or file could not be found (No such file or directory)",
    raw,
    isMissingBinary: true,
  };
}
