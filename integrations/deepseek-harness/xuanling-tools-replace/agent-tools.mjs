import { relative } from "node:path";

export const PROJECT_ACTIONS = ["check", "test", "lint", "format_check", "build"];
export const REQUIRED_AGENT_TOOLS = ["fs_search", "fs_glob", "project_detect", "project_command", "project_run"];

// The presentation is small; callers in Code Mode still receive the typed result.
function output(format) {
  return { schema: { type: "object" }, render: (_args, result) => [{ type: "text", text: format(result) }] };
}

function searchResults(root, result) {
  const lines = result.matches.map((match) => {
    const file = relative(root, match.path) || ".";
    return match.line === undefined ? file : `${file}:${match.line}:${match.column}: ${match.line_text}`;
  });
  if (result.has_more) lines.push(`More results: repeat with cursor=${result.next_cursor}`);
  return lines.join("\n") || "No matches.";
}

function searchTool(root, call) {
  return {
    name: "search",
    description: "Find files by glob, or search their contents by regex. Repeat the same query with cursor to continue.",
    parameters: {
      type: "object", additionalProperties: false,
      properties: {
        query: { type: "string", minLength: 1 },
        glob: { type: "string", minLength: 1, description: "File filter, or the path pattern when query is omitted." },
        path: { type: "string", description: "Search root; defaults to the configured project." },
        literal: { type: "boolean" },
        limit: { type: "integer", minimum: 1 },
        cursor: { type: "string" },
      },
    },
    output: output((result) => searchResults(root, result)),
    isConcurrencySafe: () => true,
    execute({ query, glob, path = root, literal = false, limit, cursor }, exec) {
      const options = { path, ...(limit === undefined ? {} : { limit }), ...(cursor === undefined ? {} : { cursor }) };
      if (query === undefined) {
        if (!glob || literal) throw new Error("Provide a glob, or a query with optional literal matching.");
        return call("fs_glob", { ...options, patterns: [glob], include_dirs: false }, exec);
      }
      return call("fs_search", {
        ...options, pattern: query, literal, group_by_line: true,
        ...(glob === undefined ? {} : { include_globs: [glob] }),
      }, exec);
    },
  };
}

const actionSchema = { type: "string", enum: PROJECT_ACTIONS };

function projectTool(root, call) {
  return {
    name: "project",
    description: "Detect the workspace project, or resolve an action to its command without running it.",
    parameters: { type: "object", properties: { action: actionSchema }, additionalProperties: false },
    output: output(JSON.stringify),
    isConcurrencySafe: () => true,
    execute({ action }, exec) {
      return action === undefined
        ? call("project_detect", { path: root }, exec)
        : call("project_command", { project_path: root, action }, exec);
    },
  };
}

export function renderRun(result) {
  const { program, args } = result;
  const command = [program, ...args].map((arg) => JSON.stringify(arg)).join(" ");
  return [
    `${command}: ${result.success ? "passed" : "failed"} (exit ${result.exit_code ?? "unknown"})`,
    ...["stdout", "stderr"].flatMap((key) => [
      result[key], result[`${key}_truncated`] ? `[${key} truncated; inspect the structured result for its artifact]` : null,
    ]),
  ].filter(Boolean).join("\n");
}

export function runProject(root, action, call, exec) {
  if (!PROJECT_ACTIONS.includes(action)) throw new Error("Select a supported project action.");
  // Use the server’s bounded preview contract, never shell text or inherited login credentials.
  return call("project_run", { project_path: root, action, inherit_env: false }, exec);
}

export function agentTools(root, call) {
  return [searchTool(root, call), projectTool(root, call), {
    name: "run",
    description: "Run a project action at the configured root after approval. Inspect project(action) first.",
    parameters: { type: "object", additionalProperties: false, properties: { action: actionSchema }, required: ["action"] },
    output: output(renderRun),
    execute: ({ action }, exec) => runProject(root, action, call, exec),
  }];
}
