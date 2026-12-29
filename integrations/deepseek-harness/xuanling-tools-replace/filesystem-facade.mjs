import { createHash } from "node:crypto";
import { realpathSync } from "node:fs";
import { isAbsolute } from "node:path";
import { agentTools, REQUIRED_AGENT_TOOLS } from "./agent-tools.mjs";
import { changesNeedApproval, createChanges } from "./changes.mjs";

const REQUIRED_SERVER_NAME = "xuanling";
const SHA256_PATTERN = /^[0-9a-f]{64}$/;
const MUTATION_TOOLS = new Set(["write", "edit", "edit_batch"]);
const REQUIRED_RAW_TOOLS = [
  "fs_read_text",
  "fs_hash",
  "fs_write_text",
  "fs_edit",
  "fs_edit_batch",
];
const NATIVE_TOOL_CONFIG = {
  // Direct apply skips the Cordis schema defaults in DSH 0.4.
  readImage: true,
  read: false,
  edit: false,
  write: false,
  applyPatch: false,
  readLimit: 2000,
  readMaxLineLength: 20_000,
  readMaxBytes: 65_536,
  readStreamMinSize: 10 * 1024 * 1024,
};

export const name = "xuanling-filesystem-facade";
export const inject = ["tools", "fs", "systemPrompt", "workingDirectory"];

function bindMember(target, property) {
  const value = Reflect.get(target, property, target);
  return typeof value === "function" ? value.bind(target) : value;
}

function isRecord(value) {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function sha256Text(content) {
  return createHash("sha256").update(content, "utf8").digest("hex");
}

function assertSha256(value, label) {
  if (typeof value !== "string" || !SHA256_PATTERN.test(value)) {
    throw new Error(`[XUANLING_FACADE_INVALID_SHA256] ${label} must be 64 lowercase hexadecimal characters`);
  }
  return value;
}

function sessionFromExecution(exec, operation) {
  const session = exec?.agent?.session;
  if (!isRecord(session)) {
    throw new Error(
      `[XUANLING_FACADE_SESSION_REQUIRED] ${operation} requires an agent session so its preimage observation cannot cross sessions`,
    );
  }
  return session;
}

function stateMapFor(observations, exec, operation) {
  const session = sessionFromExecution(exec, operation);
  let state = observations.get(session);
  if (state === undefined) {
    state = new Map();
    observations.set(session, state);
  }
  return state;
}

function targetKey(target) {
  if (!isRecord(target) || typeof target.displayPath !== "string") {
    throw new Error("[XUANLING_FACADE_INVALID_TARGET] ctx.fs.resolve returned an invalid target");
  }
  return String(target.targetKey);
}

async function resolveHostTarget(ctx, config, filePath, exec) {
  if (typeof filePath !== "string" || filePath.trim().length === 0) {
    throw new Error("file_path must be a non-empty string");
  }
  return ctx.fs.resolve(filePath, { cwd: config.workspaceRoot, signal: exec.signal });
}

async function regularFileInfo(ctx, target, exec, allowAbsent = false) {
  const info = await ctx.fs.stat(target, exec.signal);
  if (info === undefined) {
    if (allowAbsent) return undefined;
    throw new Error(`[XUANLING_FACADE_NOT_FOUND] ${target.displayPath} is not present`);
  }
  if (info.type !== "file") {
    throw new Error(`[XUANLING_FACADE_NOT_REGULAR_FILE] ${target.displayPath} is not a regular file`);
  }
  return info;
}

function rawNameFromPublicName(serverName, publicName) {
  const prefix = `mcp__${serverName}__`;
  if (typeof publicName !== "string" || !publicName.startsWith(prefix)) {
    throw new Error(
      `[XUANLING_FACADE_NAME_MISMATCH] bridge registered ${JSON.stringify(publicName)} outside ${prefix}`,
    );
  }
  const rawName = publicName.slice(prefix.length);
  if (rawName.length === 0 || `${prefix}${rawName}` !== publicName) {
    throw new Error(
      `[XUANLING_FACADE_NAME_MISMATCH] bridge public name is not reversibly qualified: ${publicName}`,
    );
  }
  return rawName;
}

async function callStructured(definitions, rawName, args, exec) {
  const record = definitions.get(rawName);
  if (record === undefined) {
    throw new Error(`[XUANLING_FACADE_TOOL_UNAVAILABLE] private MCP tool ${rawName} is unavailable`);
  }
  const result = await record.definition.execute(args, exec);
  if (result?.isError) {
    const message = result.structuredContent ?? result.content;
    throw new Error(`[XUANLING_MCP_ERROR] ${JSON.stringify(message)}`);
  }
  if (!isRecord(result) || !isRecord(result.structuredContent)) {
    throw new Error(
      `[XUANLING_FACADE_RESULT_INVALID] private MCP tool ${rawName} returned no structuredContent`,
    );
  }
  return result.structuredContent;
}

async function hashTarget(definitions, target, exec) {
  const result = await callStructured(definitions, "fs_hash", { path: target.displayPath }, exec);
  if (result.algorithm !== "sha256") {
    throw new Error(`[XUANLING_FACADE_RESULT_INVALID] fs_hash returned unsupported algorithm for ${target.displayPath}`);
  }
  return {
    digest: assertSha256(result.digest, "fs_hash.digest"),
    bytes: result.bytes,
  };
}

async function hostBoundHash(ctx, definitions, target, exec) {
  const info = await regularFileInfo(ctx, target, exec);
  const fingerprint = await hashTarget(definitions, target, exec);
  const confirmedInfo = await regularFileInfo(ctx, target, exec);
  if (info.version !== confirmedInfo.version) {
    throw new Error(
      `[XUANLING_FACADE_OBSERVATION_RACE] ${target.displayPath} changed while its host version was being bound`,
    );
  }
  return { info: confirmedInfo, fingerprint };
}

async function verifyHostSha(ctx, definitions, target, expectedSha256, exec) {
  const verified = await hostBoundHash(ctx, definitions, target, exec);
  if (verified.fingerprint.digest !== expectedSha256) {
    throw new Error(
      `[XUANLING_FACADE_OBSERVATION_RACE] ${target.displayPath} changed before its host observation was recorded`,
    );
  }
  return verified;
}

function splitLines(content) {
  if (content.length === 0) return [];
  const lines = content.split(/\r\n|\n|\r/u);
  if (/\r\n$|[\n\r]$/u.test(content)) lines.pop();
  return lines;
}

// MCP uses one-based u32 line numbers. A byte budget is applied to multi-line
// reads; an explicit single line is the lossless escape hatch for large records.
const MAX_MCP_LINE = 0xffff_ffff;

function readWindow(result, offset, end, path) {
  const { content, total_lines: totalLines, truncated } = result;
  if (typeof content !== "string" || !Number.isSafeInteger(totalLines) || totalLines < 0 ||
      result.start_line !== offset || result.end_line !== Math.min(totalLines, end)) {
    throw new Error(`[XUANLING_FACADE_RESULT_INVALID] Invalid read window for ${path}`);
  }
  if (offset > totalLines && !(totalLines === 0 && offset === 1)) {
    throw new Error(`[XUANLING_FACADE_READ_RANGE] offset ${offset} is out of range for ${path}`);
  }
  const selected = splitLines(content);
  const count = Math.max(0, result.end_line - offset + 1);
  if (truncated) {
    // Never expose a partial final source line as a complete editable line.
    if (!/[\r\n]$/u.test(content)) selected.pop();
    if (!selected.length) throw new Error(`Line ${offset} is too long for this window. Retry with offset=${offset}, limit=1.`);
  } else if (selected.length !== count) {
    throw new Error(`[XUANLING_FACADE_RESULT_INVALID] Read length mismatch for ${path}`);
  }
  return {
    offset,
    lines: selected.map((text, index) => ({ number: offset + index, text })),
    totalLines,
  };
}

function formatReadOutput(value) {
  const body = value.lines.map(({ number, text }) => `${String(number).padStart(6)}\t${text}`).join("\n");
  const end = value.lines.at(-1)?.number ?? Math.max(0, value.offset - 1);
  const footer = end < value.totalLines
    ? `(Showing lines ${value.offset}-${end} of ${value.totalLines}. Use offset=${end + 1} to continue.)`
    : `(End of file - total ${value.totalLines} lines)`;
  return `<path>${value.path}</path>\n<type>file</type>\n<content>\n${body}${body.length === 0 ? "" : "\n"}${footer}\n</content>`;
}

// The Rust edit planner alone decides which text matched and what was written.
// Do not re-interpret replacement text as a JS string template.
async function confirmPublished(ctx, definitions, observations, exec, files, changeId) {
  const state = stateMapFor(observations, exec, "confirm publication");
  for (const { target } of files) state.delete(targetKey(target));
  const confirmed = [];
  try {
    for (const { target, after } of files) {
      confirmed.push(await verifyHostSha(ctx, definitions, target, after, exec));
    }
  } catch (cause) {
    const change = changeId ? ` ChangeSet: ${changeId}.` : "";
    throw new Error(`[XUANLING_FACADE_WRITE_UNVERIFIED] MCP reported a write but its current version could not be confirmed.${change} Read the affected files before retrying. ${cause.message}`, { cause });
  }
  for (const [index, { target, after }] of files.entries()) {
    state.set(targetKey(target), { sha256: after, read: true });
    ctx.emit("fs/observed", target, { kind: "present", version: confirmed[index].info.version }, exec);
  }
}

function observationForTarget(observations, exec, target, operation, requireRead) {
  const state = stateMapFor(observations, exec, operation).get(targetKey(target));
  if (!state || (requireRead && !state.read)) {
    const remedy = requireRead ? "read" : "read or file_hash";
    throw new Error(
      `[XUANLING_FACADE_NOT_OBSERVED] ${target.displayPath} must be observed with ${remedy} in this session before ${operation}`,
    );
  }
  return state;
}

function recordObservation(observations, exec, target, value) {
  stateMapFor(observations, exec, "observation").set(targetKey(target), value);
}

function readDefinition(ctx, config, definitions, observations) {
  return {
    name: "read",
    description: "Read UTF-8 lines and bind the full file version for subsequent exact edits. Use limit=1 for an oversized line.",
    parameters: {
      type: "object",
      additionalProperties: false,
      properties: {
        file_path: { type: "string" },
        offset: { type: "integer", minimum: 1 },
        limit: { type: "integer", minimum: 1, maximum: config.readLimit },
      },
      required: ["file_path"],
    },
    output: {
      schema: { type: "object" },
      render: (_args, value) => [{ type: "text", text: formatReadOutput(value) }],
      presentationMeta: (_args, value) => value,
    },
    isConcurrencySafe: () => true,
    async execute(args, exec) {
      const offset = args.offset ?? 1;
      const limit = args.limit ?? config.readLimit;
      if (!Number.isSafeInteger(offset) || offset < 1 || offset > MAX_MCP_LINE ||
          !Number.isSafeInteger(limit) || limit < 1 || limit > config.readLimit) {
        throw new Error(`[XUANLING_FACADE_READ_RANGE] Invalid offset or limit (maximum ${config.readLimit} lines)`);
      }
      const end = Math.min(MAX_MCP_LINE, offset + limit - 1);
      const target = await resolveHostTarget(ctx, config, args.file_path, exec);
      const initial = await regularFileInfo(ctx, target, exec);
      const result = await callStructured(definitions, "fs_read_text", {
        path: target.displayPath, format: "raw", include_sha256: true,
        start_line: offset, end_line: end,
        output: limit === 1 ? { mode: "complete" } : { mode: "bounded", max_bytes: NATIVE_TOOL_CONFIG.readMaxBytes },
      }, exec);
      const window = readWindow(result, offset, end, target.displayPath);
      const sha256 = assertSha256(result.sha256, "fs_read_text.sha256");
      const complete = offset === 1 && window.lines.length === window.totalLines && !result.truncated;
      if (complete && sha256Text(result.content) !== sha256) {
        throw new Error(`[XUANLING_FACADE_RESULT_INVALID] fs_read_text content hash mismatch for ${target.displayPath}`);
      }
      // The server hashes the entire file in the same scan. Bind that observation
      // only if the host version stayed stable across the read, not to a later stat.
      const current = await regularFileInfo(ctx, target, exec);
      if (initial.version === undefined || current.version !== initial.version) {
        throw new Error(`[XUANLING_FACADE_OBSERVATION_RACE] ${target.displayPath} changed during read; read again`);
      }
      recordObservation(observations, exec, target, {
        sha256, read: true, ...(complete && !result.truncated && limit !== 1 ? { content: result.content } : {}),
      });
      ctx.emit("fs/observed", target, { kind: "present", version: current.version }, exec);
      return { path: target.displayPath, ...window };
    },
    presentCall(args) {
      return {
        card: "generic",
        title: `Read ${args.file_path}`,
        kind: "read",
        locations: [{ path: args.file_path, line: args.offset ?? 1 }],
      };
    },
    presentResult(_args, result) {
      if (result.isError || !isRecord(result.meta)) return undefined;
      return { card: "read", ...result.meta, content: result.content };
    },
  };
}

function hashDefinition(ctx, config, definitions, observations) {
  return {
    name: "file_hash",
    description: "Compute a SHA-256 file fingerprint through XuanLing. This does not count as reading the file body.",
    parameters: {
      type: "object",
      additionalProperties: false,
      properties: { file_path: { type: "string" } },
      required: ["file_path"],
    },
    output: {
      schema: { type: "object" },
      render: (_args, value) => [{ type: "text", text: `${value.algorithm}:${value.digest}  ${value.path}` }],
    },
    isConcurrencySafe: () => true,
    async execute(args, exec) {
      const target = await resolveHostTarget(ctx, config, args.file_path, exec);
      const verified = await hostBoundHash(ctx, definitions, target, exec);
      const fingerprint = verified.fingerprint;
      const state = stateMapFor(observations, exec, "file_hash");
      const previous = state.get(targetKey(target));
      state.set(targetKey(target), {
        sha256: fingerprint.digest,
        read: previous?.sha256 === fingerprint.digest && previous.read === true,
      });
      return { path: target.displayPath, algorithm: "sha256", ...fingerprint };
    },
    presentCall(args) {
      return {
        card: "generic",
        title: `Hash ${args.file_path}`,
        kind: "read",
        locations: [{ path: args.file_path }],
      };
    },
  };
}

// A hash-only observation does not authorize returning previous content. For
// a semantic read, reconstruct a missing display preimage only on overwrite;
// never refresh the SHA that authorized the edit or show an update as a create.
async function overwritePreview(definitions, target, before, exec) {
  if (!before) return null;
  if (!before.read || before.content !== undefined) return before.content;
  const result = await callStructured(definitions, "fs_read_text", {
    path: target.displayPath, start_line: 1, end_line: MAX_MCP_LINE,
    format: "raw", include_sha256: true,
    output: { mode: "bounded", max_bytes: NATIVE_TOOL_CONFIG.readMaxBytes },
  }, exec);
  if (result.sha256 !== before.sha256) {
    throw new Error(`[XUANLING_FACADE_CONFLICT] ${target.displayPath} changed. Read it before retrying.`);
  }
  if (result.truncated) return undefined;
  if (typeof result.content !== "string" || sha256Text(result.content) !== before.sha256) {
    throw new Error(`[XUANLING_FACADE_RESULT_INVALID] Invalid preview for ${target.displayPath}`);
  }
  return result.content;
}

function writeDefinition(ctx, config, definitions, observations) {
  return {
    name: "write",
    description: "Create or fully replace a UTF-8 file through XuanLing. Existing files require a same-session read or file_hash preimage.",
    parameters: {
      type: "object",
      additionalProperties: false,
      properties: {
        file_path: { type: "string" },
        content: { type: "string" },
      },
      required: ["file_path", "content"],
    },
    output: {
      schema: { type: "object" },
      render: (_args, value) => [{
        type: "text",
        text: `<path>${value.path}</path>\n<type>file</type>\n<content>\n${value.operation === "create" ? "Created" : "Updated"} file\n</content>`,
      }],
      presentationMeta: (_args, value) => ({ diffs: value.diffs }),
    },
    async execute(args, exec) {
      if (typeof args.content !== "string") throw new Error("content must be a string");
      const target = await resolveHostTarget(ctx, config, args.file_path, exec);
      const info = await regularFileInfo(ctx, target, exec, true);
      const before = info === undefined
        ? undefined
        : observationForTarget(observations, exec, target, "write", false);
      const oldText = await overwritePreview(definitions, target, before, exec);
      const result = await callStructured(definitions, "fs_write_text", {
        path: target.displayPath,
        content: args.content,
        mode: info === undefined ? "create" : "overwrite",
        expected_sha256: before?.sha256 ?? null,
        newline_mode: "raw",
        create_parents: true,
      }, exec);
      const expectedAfter = sha256Text(args.content);
      const afterSha256 = assertSha256(result.after_sha256, "fs_write_text.after_sha256");
      if (afterSha256 !== expectedAfter || (before !== undefined && result.before_sha256 !== before.sha256)) {
        throw new Error(`[XUANLING_FACADE_RESULT_INVALID] fs_write_text hashes did not match the planned write for ${target.displayPath}`);
      }
      await confirmPublished(ctx, definitions, observations, exec, [{ target, after: afterSha256 }]);
      return {
        path: target.displayPath,
        operation: result.created ? "create" : "update",
        before_sha256: result.before_sha256 ?? null,
        after_sha256: afterSha256,
        diffs: oldText === undefined ? [] : [{ path: target.displayPath, oldText, newText: args.content }],
      };
    },
    presentCall(args) {
      return {
        card: "generic",
        title: `Write ${args.file_path}`,
        locations: [{ path: args.file_path }],
      };
    },
    presentResult(args, result) {
      if (result.isError || !isRecord(result.meta) || !Array.isArray(result.meta.diffs)) return undefined;
      return { card: "diff", title: `Write ${args.file_path}`, diffs: result.meta.diffs };
    },
  };
}

function editSummary(value) {
  const title = value.dry_run ? "Preview" : "Updated";
  const files = value.files ?? [value];
  const summary = `${title}: ${files.length} file(s), ${value.replacements} replacement(s).`;
  const receipt = value.change_id ? `ChangeSet ${value.change_id}: ${value.change_state}. Use changes to verify, commit or rollback.` : "";
  const previews = value.dry_run ? files.map((file) => `${file.path}\n${file.diff}`) : [];
  return [summary, receipt, ...previews].filter(Boolean).join("\n");
}

function editDefinition(ctx, config, definitions, observations, changes) {
  return {
    name: "edit",
    description: "Apply one exact UTF-8 replacement through XuanLing using the latest same-session read preimage.",
    parameters: {
      type: "object",
      additionalProperties: false,
      properties: {
        file_path: { type: "string" },
        old_string: { type: "string", minLength: 1 },
        new_string: { type: "string" },
        replace_all: { type: "boolean" },
        dry_run: { type: "boolean", description: "Show the diff without modifying the file." },
        reversible: { type: "boolean" },
      },
      required: ["file_path", "old_string", "new_string"],
    },
    output: {
      schema: { type: "object" },
      render: (_args, value) => [{
        type: "text",
        text: editSummary(value),
      }],
      presentationMeta: (_args, value) => ({ diffs: value.diffs }),
    },
    async execute(args, exec) {
      const target = await resolveHostTarget(ctx, config, args.file_path, exec);
      await regularFileInfo(ctx, target, exec);
      const before = observationForTarget(observations, exec, target, "edit", true);
      const dryRun = args.dry_run === true;
      if (dryRun && args.reversible) throw new Error("A preview cannot create a ChangeSet.");
      const result = await callStructured(definitions, dryRun ? "fs_edit_preview" : "fs_edit", {
        path: target.displayPath,
        old: args.old_string,
        new: args.new_string,
        replace_all: args.replace_all ?? false,
        expected_sha256: before.sha256,
        ...(!dryRun && { reversible: args.reversible ?? false }),
        include_diff: true,
      }, exec);
      const afterSha256 = assertSha256(result.after_sha256, "fs_edit.after_sha256");
      if (result.before_sha256 !== before.sha256) {
        throw new Error(`[XUANLING_FACADE_WRITE_UNVERIFIED] Unexpected preimage for ${target.displayPath}. Read before retrying.`);
      }
      if (!dryRun) {
        const files = [{ target, before, after: afterSha256 }];
        if (args.reversible) changes?.track(exec, result, files);
        await confirmPublished(ctx, definitions, observations, exec, files, result.change_id);
      }
      return {
        path: target.displayPath,
        dry_run: dryRun,
        replacements: result.replacements,
        before_sha256: before.sha256,
        after_sha256: afterSha256,
        change_id: result.change_id ?? null,
        change_state: result.change_state ?? null,
        diff: result.diff,
        diffs: [{ path: target.displayPath, oldText: args.old_string, newText: args.new_string }],
      };
    },
    presentCall(args) {
      return {
        card: "diff",
        title: `Edit ${args.file_path}`,
        diffs: [{ path: args.file_path, oldText: args.old_string, newText: args.new_string }],
        locations: [{ path: args.file_path }],
      };
    },
    presentResult(args, result) {
      if (result.isError || !isRecord(result.meta) || !Array.isArray(result.meta.diffs)) return undefined;
      return { card: "diff", title: `Edit ${args.file_path}`, diffs: result.meta.diffs };
    },
  };
}

function batchDefinition(ctx, config, definitions, observations, changes) {
  return {
    name: "edit_batch",
    description: "Apply ordered exact edits across existing UTF-8 files after every file was read in this session.",
    parameters: {
      type: "object",
      additionalProperties: false,
      properties: {
        files: {
          type: "array",
          minItems: 1,
          items: {
            type: "object",
            additionalProperties: false,
            properties: {
              path: { type: "string" },
              edits: {
                type: "array",
                minItems: 1,
                items: {
                  type: "object",
                  additionalProperties: false,
                  properties: {
                    old: { type: "string", minLength: 1 },
                    new: { type: "string" },
                    replace_all: { type: "boolean" },
                  },
                  required: ["old", "new"],
                },
              },
            },
            required: ["path", "edits"],
          },
        },
        dry_run: { type: "boolean" },
        reversible: { type: "boolean" },
      },
      required: ["files"],
    },
    output: {
      schema: { type: "object" },
      render: (_args, value) => [{
        type: "text",
        text: editSummary(value),
      }],
      presentationMeta: (_args, value) => ({ diffs: value.diffs }),
    },
    async execute(args, exec) {
      if (!Array.isArray(args.files) || args.files.length === 0) {
        throw new Error("files must be a non-empty array");
      }
      const plannedFiles = [];
      const seenTargets = new Set();
      for (const [fileIndex, file] of args.files.entries()) {
        if (!isRecord(file) || typeof file.path !== "string" || !Array.isArray(file.edits) || file.edits.length === 0) {
          throw new Error(`[XUANLING_FACADE_INVALID_BATCH] file ${fileIndex} requires path and non-empty edits`);
        }
        const target = await resolveHostTarget(ctx, config, file.path, exec);
        await regularFileInfo(ctx, target, exec);
        const key = targetKey(target);
        if (seenTargets.has(key)) {
          throw new Error(`[XUANLING_FACADE_DUPLICATE_TARGET] file ${fileIndex} resolves to a duplicate target`);
        }
        seenTargets.add(key);
        const before = observationForTarget(observations, exec, target, "edit_batch", true);
        plannedFiles.push({ target, before, requestedEdits: file.edits });
      }

      const dryRun = args.dry_run ?? false;
      const result = await callStructured(definitions, "fs_edit_batch", {
        files: plannedFiles.map(({ target, before, requestedEdits }) => ({
          path: target.displayPath,
          expected_sha256: before.sha256,
          edits: requestedEdits,
        })),
        dry_run: dryRun,
        reversible: args.reversible ?? false,
        include_diff: true,
      }, exec);
      if (!Array.isArray(result.files) || result.files.length !== plannedFiles.length) {
        throw new Error("[XUANLING_FACADE_RESULT_INVALID] fs_edit_batch returned the wrong file count");
      }
      for (const [index, planned] of plannedFiles.entries()) {
        const returned = result.files[index];
        if (!isRecord(returned)) throw new Error("[XUANLING_FACADE_RESULT_INVALID] fs_edit_batch returned an invalid file result");
        const afterSha256 = assertSha256(returned.after_sha256, `fs_edit_batch.files[${index}].after_sha256`);
        if (returned.before_sha256 !== planned.before.sha256) {
          throw new Error(`[XUANLING_FACADE_WRITE_UNVERIFIED] Unexpected preimage for ${planned.target.displayPath}. Read before retrying.`);
        }
        planned.after = afterSha256;
      }

      if (!dryRun) {
        if (args.reversible) changes?.track(exec, result, plannedFiles);
        await confirmPublished(ctx, definitions, observations, exec, plannedFiles, result.change_id);
      }

      return {
        files: plannedFiles.map((planned, index) => ({
          path: planned.target.displayPath,
          before_sha256: planned.before.sha256,
          after_sha256: result.files[index].after_sha256,
          replacements: result.files[index].replacements,
          edits: result.files[index].edits,
          diff: result.files[index].diff,
        })),
        replacements: result.replacements,
        change_id: result.change_id ?? null,
        change_state: result.change_state ?? null,
        dry_run: dryRun,
        diffs: plannedFiles.flatMap(({ target, requestedEdits }) => requestedEdits.map((edit) => ({
          path: target.displayPath, oldText: edit.old, newText: edit.new,
        }))),
      };
    },
    presentCall(args) {
      const files = Array.isArray(args.files) ? args.files : [];
      return {
        card: "diff",
        title: `Edit ${files.length} files`,
        diffs: files.flatMap((file) => Array.isArray(file?.edits)
          ? file.edits.map((edit) => ({ path: file.path, oldText: edit.old, newText: edit.new }))
          : []),
        locations: files.filter((file) => typeof file?.path === "string").map((file) => ({ path: file.path })),
      };
    },
    presentResult(args, result) {
      if (result.isError || !isRecord(result.meta) || !Array.isArray(result.meta.diffs)) return undefined;
      return { card: "diff", title: `Edit ${args.files?.length ?? 0} files`, diffs: result.meta.diffs };
    },
  };
}

function createPrivateMcpContext(ctx, config, definitions) {
  function captureDefinition(definition) {
    const rawName = rawNameFromPublicName(config.serverName, definition?.name);
    if (definitions.has(rawName)) {
      throw new Error(`[XUANLING_FACADE_DUPLICATE_TOOL] duplicate raw tool name: ${rawName}`);
    }
    const record = { definition };
    definitions.set(rawName, record);
    let disposed = false;
    return () => {
      if (disposed) return;
      disposed = true;
      if (definitions.get(rawName) === record) definitions.delete(rawName);
    };
  }

  const projectedTools = new Proxy(ctx.tools, {
    get(target, property) {
      if (property === "register") return captureDefinition;
      return bindMember(target, property);
    },
  });
  return new Proxy(ctx, {
    get(target, property) {
      if (property === "tools") return projectedTools;
      return bindMember(target, property);
    },
  });
}

function createNativeReadImageContext(ctx) {
  const cache = new WeakMap();
  function project(scope) {
    const cached = cache.get(scope);
    if (cached !== undefined) return cached;
    let projected;
    const projectedTools = new Proxy(scope.tools, {
      get(target, property) {
        if (property === "register") {
          return (definition) => definition?.name === "read_image"
            ? target.register(definition)
            : () => {};
        }
        return bindMember(target, property);
      },
    });
    const projectedPrompt = new Proxy(scope.systemPrompt, {
      get(target, property) {
        if (property === "section") return () => () => {};
        return bindMember(target, property);
      },
    });
    projected = new Proxy(scope, {
      get(target, property) {
        if (property === "tools") return projectedTools;
        if (property === "systemPrompt") return projectedPrompt;
        if (property === "inject") {
          return (services, callback) => target.inject(services, (child) => callback(project(child)));
        }
        return bindMember(target, property);
      },
    });
    cache.set(scope, projected);
    return projected;
  }
  return project(ctx);
}

const CODING_PRESETS = new Set(["standard", "ptc", "cordis"]);
const NATIVE_TEXT_TOOLS = ["read", "write", "edit"];

function localWorkspace(ctx, root, agent) {
  if (!agent || ctx.workingDirectory.host(agent.session) !== undefined) return false;
  try {
    return realpathSync.native(ctx.workingDirectory.get(agent.session)) === root;
  } catch {
    // A missing or inaccessible checkout must not redirect an Agent to the MCP root.
    return false;
  }
}

// Web presets own their file tools. Override only an eligible Agent’s inherited
// definitions, never the Host or preset itself. Both owners must release the effects.
function mountScopedTools(ctx, root, definitions) {
  const mounted = new Map();
  const overrides = definitions.filter(({ name }) => NATIVE_TEXT_TOOLS.includes(name));
  const additions = definitions.filter(({ name }) => !NATIVE_TEXT_TOOLS.includes(name));
  const enabled = new WeakSet();
  const hasHostConflict = () => additions.some(({ name }) => ctx.tools.getRegistration(name) !== undefined);
  let hostConflict = hasHostConflict();
  // An Agent’s own registrations bypass its allow/deny filters. Supply new
  // capabilities as inherited entries, but never expose an unscoped tool.
  ctx.tools.include({
    get: (name, scope) => enabled.has(scope) ? additions.find((tool) => tool.name === name) : undefined,
    getAll: (scope) => enabled.has(scope) ? additions : [],
  });
  function detach(agent) {
    const dispose = mounted.get(agent);
    mounted.delete(agent);
    dispose?.();
  }
  function refresh(agent) {
    detach(agent);
    if (hostConflict) return;
    const preset = ctx.agentPresets.composedPreset(agent.ctx);
    if (preset !== undefined && !CODING_PRESETS.has(preset)) return;
    if (!localWorkspace(ctx, root, agent)) return;
    const tools = agent.ctx.tools;
    const inherited = (name) => tools.getRegistration(name, agent);
    // Do not add back a capability removed by the Agent or its preset.
    if (!NATIVE_TEXT_TOOLS.every((name) => inherited(name)?.host === "bound")) return;
    if (additions.some(({ name }) => inherited(name))) return;
    let active = false;
    const release = agent.ctx.effect(function* () {
      // A registration still visible after masking inherited names belongs to
      // this Agent. Never collide with another plugin or hide its patch tool.
      const masked = [...NATIVE_TEXT_TOOLS, "apply_patch"];
      yield tools.restrict({ deny: masked });
      if (masked.some(inherited)) return;
      enabled.add(agent);
      yield () => { enabled.delete(agent); };
      if (additions.some((tool) => inherited(tool.name) !== tool)) return;
      for (const definition of overrides) yield tools.register(definition);
      active = true;
    }, "xuanling.agent-file-tools");
    if (active) mounted.set(agent, release);
    else release();
  }
  ctx.effect(() => () => {
    for (const agent of mounted.keys()) detach(agent);
  }, "xuanling.agent-file-tools.cleanup");
  ctx.on("agent/created", ({ agent }) => refresh(agent));
  ctx.on("agent/disposed", ({ agent }) => detach(agent));
  // A later Host registration shares the inherited layer. Reconcile only on
  // a conflict transition: the scoped changes below emit tools/change too.
  ctx.on("tools/change", () => {
    const conflict = hasHostConflict();
    if (conflict === hostConflict) return;
    hostConflict = conflict;
    for (const agent of ctx.agents.list()) refresh(agent);
  }, { prepend: true });
  ctx.on("session/event", (session, event) => {
    if (event.type !== "agent-preset/selected" && event.type !== "workspace-root/change") return;
    const agent = ctx.agents.get(session.id);
    if (agent?.session === session) refresh(agent);
  });
  for (const agent of ctx.agents.list()) refresh(agent);
}

function ownsDefinition(definitions, entry) {
  for (let current = entry; current; current = current.origin) {
    if (definitions.includes(current)) return true;
  }
  return false;
}

function validateConfig(config) {
  if (config?.serverName !== REQUIRED_SERVER_NAME) {
    throw new Error(
      `[XUANLING_FACADE_INVALID_SERVER] expected serverName ${REQUIRED_SERVER_NAME}, got ${JSON.stringify(config?.serverName)}`,
    );
  }
  if (typeof config.workspaceRoot !== "string" || !isAbsolute(config.workspaceRoot)) {
    throw new Error("[XUANLING_FACADE_INVALID_ROOT] workspaceRoot must be an absolute path");
  }
  if (config.transport !== "stdio" || typeof config.command !== "string" || config.command.length === 0) {
    throw new Error("[XUANLING_FACADE_INVALID_TRANSPORT] a stdio command is required");
  }
  if (config.args !== undefined && (!Array.isArray(config.args) || config.args.some((value) => typeof value !== "string"))) {
    throw new Error("[XUANLING_FACADE_INVALID_TRANSPORT] args must contain only strings");
  }
  const readLimit = config.readLimit ?? NATIVE_TOOL_CONFIG.readLimit;
  if (!Number.isInteger(readLimit) || readLimit < 1) {
    throw new Error("[XUANLING_FACADE_INVALID_READ_LIMIT] readLimit must be a positive integer");
  }
  return {
    ...config,
    workspaceRoot: config.scopeToAgent ? realpathSync.native(config.workspaceRoot) : config.workspaceRoot,
    args: config.args ?? [],
    env: config.env ?? {},
    cwd: config.cwd ?? "",
    toolCallTimeoutMs: config.toolCallTimeoutMs ?? 60_000,
    toolLoading: "eager",
    closeTimeoutMs: config.closeTimeoutMs ?? 5_000,
    readLimit,
  };
}

/**
 * Compose the facade with injectable official host plugins for deterministic
 * contract tests. Approval stays in the DSH tools pipeline: the pre-execute ask
 * decision delegates to the mounted ApprovalService and therefore fails closed
 * when no approval channel exists.
 */
export async function applyWithHost(ctx, config, applyOfficialBridge, applyNativeToolFs) {
  const resolved = validateConfig(config);
  if (typeof applyOfficialBridge !== "function" || typeof applyNativeToolFs !== "function") {
    throw new Error("[XUANLING_FACADE_INVALID_HOST] official MCP and native filesystem apply exports are required");
  }

  const definitions = new Map();
  const observations = new WeakMap();
  await applyOfficialBridge(
    createPrivateMcpContext(ctx, resolved, definitions),
    { ...resolved, failOnStartupError: true },
  );
  const required = resolved.agentTools
    ? [...REQUIRED_RAW_TOOLS, "fs_edit_preview", "change_commit", "change_rollback", ...REQUIRED_AGENT_TOOLS]
    : REQUIRED_RAW_TOOLS;
  for (const rawName of required) {
    if (!definitions.has(rawName)) {
      throw new Error(`[XUANLING_FACADE_MISSING_TOOL] MCP server did not register ${rawName}`);
    }
  }

  const call = callStructured.bind(null, definitions);
  const history = new WeakMap();
  const changes = resolved.agentTools ? createChanges({
    root: resolved.workspaceRoot, call,
    entriesFor(exec) {
      // A fresh bridge registration denotes a new in-memory recovery store.
      const session = sessionFromExecution(exec, "changes");
      const generation = definitions.get("change_rollback");
      if (!generation) throw new Error("[XUANLING_FACADE_TOOL_UNAVAILABLE] Recovery service disconnected");
      if (history.get(session)?.generation !== generation) {
        history.set(session, { generation, entries: new Map() });
      }
      return history.get(session).entries;
    },
    verifyHash: (target, digest, exec) => verifyHostSha(ctx, definitions, target, digest, exec),
    invalidate: (target, exec) => stateMapFor(observations, exec, "rollback").delete(targetKey(target)),
  }) : null;
  const facadeDefinitions = [
    readDefinition(ctx, resolved, definitions, observations),
    writeDefinition(ctx, resolved, definitions, observations),
    editDefinition(ctx, resolved, definitions, observations, changes),
    hashDefinition(ctx, resolved, definitions, observations),
    batchDefinition(ctx, resolved, definitions, observations, changes),
    ...(changes ? [...agentTools(resolved.workspaceRoot, call), changes.tool] : []),
  ];
  if (resolved.scopeToAgent) {
    await ctx.inject(["agents", "agentPresets"], (scope) => {
      mountScopedTools(scope, resolved.workspaceRoot, facadeDefinitions);
    });
  } else {
    // A standalone composition has no preset supplying the native image tool.
    await applyNativeToolFs(createNativeReadImageContext(ctx), {
      ...NATIVE_TOOL_CONFIG,
      readLimit: resolved.readLimit,
    });
    const disposers = [];
    try {
      for (const definition of facadeDefinitions) disposers.push(ctx.tools.register(definition));
    } catch (error) {
      for (const dispose of disposers.reverse()) dispose();
      throw error;
    }
  }

  ctx.on("tools/pre-execute", async (exec, next) => {
    if (!ownsDefinition(facadeDefinitions, exec.definition)) return next();
    if (exec.host || exec.parent?.host ||
        (resolved.scopeToAgent && !localWorkspace(ctx, resolved.workspaceRoot, exec.agent))) {
      return { kind: "deny", reason: "XuanLing requires the configured local workspace" };
    }
    const downstream = await next();
    if (downstream.kind !== "allow") return downstream;
    if (changes && exec.name === "changes" && changesNeedApproval(exec.arguments)) {
      return { kind: "ask", reason: `${exec.arguments.action} ChangeSet ${exec.arguments.change_id} in ${resolved.workspaceRoot}` };
    }
    if (resolved.agentTools && exec.name === "run") {
      return { kind: "ask", reason: `Run project ${exec.arguments.action} in ${resolved.workspaceRoot}` };
    }
    if (!MUTATION_TOOLS.has(exec.name)) return downstream;
    if ((exec.name === "edit" || exec.name === "edit_batch") && exec.arguments?.dry_run === true) return downstream;
    return { kind: "ask", reason: `XuanLing filesystem mutation via ${exec.name}` };
  });
}

export async function apply(ctx, config) {
  const [bridge, nativeToolFs] = await Promise.all([
    import("@deepseek-ai/dsh-mcp-client"),
    import("@deepseek-ai/dsh-tool-fs"),
  ]);
  return applyWithHost(ctx, config, (scope, options) => bridge.apply(scope, bridge.Config(options)), nativeToolFs.apply);
}
