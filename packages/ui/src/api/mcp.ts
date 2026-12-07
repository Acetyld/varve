import { call } from './invoke';
import type { Environment } from './records';

/** `RECORDS_CHANGED_EVENT` in app/src-tauri/src/mcp: an MCP tool changed folders, connections or saved queries. */
export const RECORDS_CHANGED = 'varve://records-changed';
/** `SETTINGS_CHANGED_EVENT` in app/src-tauri/src/mcp: an MCP tool changed settings. */
export const SETTINGS_CHANGED = 'varve://settings-changed';

/** `McpSettings` in app/src-tauri/src/settings.rs. */
export interface McpSettings {
  /** Serve MCP on 127.0.0.1 while the app runs. Off by default. */
  enabled: boolean;
  /** TCP port, 1024 to 65535. */
  port: number;
  /** Let MCP clients run queries under a project policy the user approved. Off by default; only the window sets it. */
  queries: boolean;
}

/** `McpStatus` in app/src-tauri/src/mcp. */
export interface McpStatus {
  settings: McpSettings;
  /** The URL clients connect to while the server runs. */
  url: string | null;
  /** Why the server is not running although it is enabled. */
  error: string | null;
  /** Path of the file with the bearer token. */
  tokenFile: string;
  /** The command that starts the stdio bridge (this executable and `mcp`); empty when unknown. */
  bridgeCommand: string[];
}

/** `PROMPT_EVENT` in app/src-tauri/src/mcp/prompts.rs: an MCP tool waits for the user's answer. */
export const MCP_PROMPT = 'varve://mcp-prompt';

/** `Access` in app/src-tauri/src/mcp/policy.rs. */
export type McpAccess = 'deny' | 'confirm' | 'allow';

/** `Rule` in app/src-tauri/src/mcp/policy.rs. */
export interface McpRule {
  connectionId: string;
  connectionName: string;
  environment: Environment;
  /** Databases the client may use; null for any. */
  databases: string[] | null;
  read: McpAccess;
  write: McpAccess;
}

/** `ProjectPolicy` in app/src-tauri/src/mcp/policy.rs. */
export interface McpProjectPolicy {
  project: string;
  hash: string;
  description: string | null;
  rules: McpRule[];
}

/** `Grant` in app/src-tauri/src/mcp/policy.rs. */
export interface McpGrant extends McpProjectPolicy {
  approvedAt: number;
}

/** `Prompt` in app/src-tauri/src/mcp/prompts.rs. */
export type McpPrompt =
  | { kind: 'project'; client: string; policy: McpProjectPolicy }
  | {
      kind: 'statement';
      client: string;
      project: string;
      connectionId: string;
      connectionName: string;
      environment: Environment;
      database: string | null;
      sql: string;
      reason: string;
      destructive: string[];
    };

/** `PendingPrompt` in app/src-tauri/src/mcp/prompts.rs. */
export interface McpPendingPrompt {
  id: string;
  prompt: McpPrompt;
}

/** The questions MCP tools wait on, oldest first. */
export function fetchMcpPrompts(): Promise<McpPendingPrompt[]> {
  return call<McpPendingPrompt[]>('mcp_pending_prompts');
}

/** Answers a question; false when it no longer waits (timed out or the client left). */
export function answerMcpPrompt(id: string, approved: boolean): Promise<boolean> {
  return call<boolean>('mcp_answer_prompt', { id, approved });
}

/** Projects whose query policy the user approved. */
export function fetchMcpGrants(): Promise<McpGrant[]> {
  return call<McpGrant[]>('mcp_project_grants');
}

/** Withdraws a project's approval; its next query asks again. */
export function revokeMcpGrant(project: string): Promise<boolean> {
  return call<boolean>('mcp_revoke_project_grant', { project });
}

export function fetchMcpStatus(): Promise<McpStatus> {
  return call<McpStatus>('mcp_status');
}

/** Stores the settings and starts, stops or moves the server to match. */
export function saveMcpSettings(settings: McpSettings): Promise<McpStatus> {
  return call<McpStatus>('set_mcp_settings', { settings });
}

/** Writes a new token; clients with the old one are refused from their next request on. */
export function rotateMcpToken(): Promise<McpStatus> {
  return call<McpStatus>('rotate_mcp_token');
}

/** Quotes one argument for a POSIX shell (and PowerShell, which reads single quotes the same way). */
export function shellQuote(value: string): string {
  return /^[\w@%+=:,./-]+$/.test(value) ? value : `'${value.replace(/'/g, `'\\''`)}'`;
}

/** `claude mcp add` for the stdio bridge, or null when the executable is unknown. */
export function claudeStdioCommand(status: McpStatus): string | null {
  if (status.bridgeCommand.length === 0) return null;
  return `claude mcp add --scope user varve -- ${status.bridgeCommand.map(shellQuote).join(' ')}`;
}

/** `claude mcp add` for Streamable HTTP, reading the token from its file; null while the server is off. */
export function claudeHttpCommand(status: McpStatus): string | null {
  if (!status.url) return null;
  const header = `"Authorization: Bearer $(cat ${shellQuote(status.tokenFile)})"`;
  return `claude mcp add --scope user --transport http varve ${status.url} --header ${header}`;
}
