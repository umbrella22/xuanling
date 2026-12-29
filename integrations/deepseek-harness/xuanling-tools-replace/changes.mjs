import { PROJECT_ACTIONS, renderRun, runProject } from "./agent-tools.mjs";

const PENDING = "applied_awaiting_completion";
const ACTIONS = ["list", "status", "verify", "commit", "rollback"];

export function changesNeedApproval({ action, check }) {
  return action === "commit" || action === "rollback" || (action === "verify" && check !== "files");
}

function describe(entry) {
  return {
    change_id: entry.id, state: entry.state,
    files: entry.files.map(({ target }) => target.displayPath),
    verification: entry.verification ? { ...entry.verification } : null,
  };
}

function renderChange(value) {
  if (value.changes) {
    return value.changes.map((c) => `${c.change_id}: ${c.state} (${c.files.length} files)`).join("\n") || "No ChangeSets in this session.";
  }
  const { state, verification } = value;
  const status = `${value.change_id}: ${state}`;
  if (state.endsWith("_unconfirmed")) return `${status}. Inspect the affected files before taking further action.`;
  if (state === "rollback_conflict") return `${status}. External changes preserved. Inspect the affected files; no rollback was applied.`;
  if (state === "rolled_back") return `${status}. Read the restored files again before editing.`;
  const test = verification ? `${verification.check}: ${verification.success ? "passed" : "failed"}` : "";
  return [status, test, value.run && renderRun(value.run)].filter(Boolean).join("\n");
}

// Keep only file identities and digests here. Recovery bytes and final states
// belong to this generation of the Rust process. The caller supplies a session-local map.
export function createChanges({ root, call, entriesFor, verifyHash, invalidate }) {
  function track(exec, result, members) {
    const id = result.change_id;
    if (typeof id !== "string" || !id || result.change_state !== PENDING) {
      throw new Error("[XUANLING_FACADE_WRITE_UNVERIFIED] Missing ChangeSet receipt. Inspect files before retrying.");
    }
    const files = members.map(({ target, before, after }) => ({ target, before: before.sha256, after }));
    entriesFor(exec).set(id, { id, files, state: PENDING, verification: null, busy: false });
  }

  async function checkVersions(entry, exec, key) {
    for (const member of entry.files) {
      await verifyHash(member.target, member[key], exec);
    }
  }

  async function verify(entry, check, exec) {
    entry.verification = null;
    await checkVersions(entry, exec, "after");
    const run = check === "files" ? undefined : await runProject(root, check, call, exec);
    if (run) await checkVersions(entry, exec, "after");
    entry.verification = run
      ? { check, success: run.success === true && run.exit_code === 0, exit_code: run.exit_code ?? null }
      : { check: "files", success: true };
    return { ...describe(entry), ...(run && { run }) };
  }

  async function settle(entry, action, exec) {
    const rollback = action === "rollback";
    if (rollback) {
      for (const { target } of entry.files) invalidate(target, exec);
    } else {
      if (!entry.verification?.success) throw new Error("[XUANLING_VERIFY_REQUIRED] Verify this ChangeSet successfully before committing.");
      // Rust commit finalizes the record; it deliberately does not read the files.
      try {
        await checkVersions(entry, exec, "after");
      } catch (error) {
        entry.verification = null;
        throw error;
      }
    }
    try {
      const receipt = await call(`change_${action}`, { change_id: entry.id }, exec);
      const allowed = rollback ? ["rolled_back", "rollback_conflict"] : ["committed"];
      if (receipt.change_id !== entry.id || !allowed.includes(receipt.state)) {
        throw new Error("Unrecognized ChangeSet receipt");
      }
      entry.state = receipt.state;
    } catch (cause) {
      // A lost receipt cannot distinguish a failed request from a completed write.
      // Rust checks its own state and every path before a user-requested recovery.
      entry.state = `${action}_unconfirmed`;
      entry.verification = null;
      throw new Error(`[XUANLING_CHANGE_OUTCOME_UNKNOWN] ${entry.state}; inspect affected files. ${cause.message}`, { cause });
    }
    if (rollback) entry.verification = null;
    if (entry.state === "rolled_back") await checkVersions(entry, exec, "before");
    return describe(entry);
  }

  const tool = {
    name: "changes",
    description: "Manage reversible edits in this session and MCP process. Verify before commit. Commit releases rollback; it is not a Git commit.",
    parameters: {
      type: "object", additionalProperties: false, required: ["action"],
      properties: {
        action: { type: "string", enum: ACTIONS },
        change_id: { type: "string", description: "Required except for list." },
        check: { type: "string", enum: [...PROJECT_ACTIONS, "files"], description: "For verify: defaults to test. files checks only the edited bytes." },
      },
    },
    output: {
      schema: { type: "object" },
      render: (_args, value) => [{ type: "text", text: renderChange(value) }],
    },
    async execute({ action, change_id: id, check }, exec) {
      if (!ACTIONS.includes(action) || (action !== "verify" && check !== undefined)) {
        throw new Error("[XUANLING_CHANGE_ARGUMENTS] Choose an action; check is only valid with verify.");
      }
      const entries = entriesFor(exec);
      if (action === "list") return { changes: Array.from(entries.values(), describe) };
      const entry = entries.get(id);
      if (!entry) throw new Error("[XUANLING_UNKNOWN_CHANGE] No such ChangeSet in this session and process.");
      if (action === "status") return describe(entry);
      const retryRecovery = action === "rollback" && entry.state === "rollback_unconfirmed";
      if (entry.busy || (entry.state !== PENDING && !retryRecovery)) {
        throw new Error(`[XUANLING_CHANGE_STATE] ${id} is ${entry.busy ? "busy" : entry.state}.`);
      }
      entry.busy = true;
      try {
        if (action === "verify") return await verify(entry, check ?? "test", exec);
        return await settle(entry, action, exec);
      } finally {
        entry.busy = false;
      }
    },
  };
  return { tool, track };
}
