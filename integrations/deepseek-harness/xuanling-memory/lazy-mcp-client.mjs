const REQUIRED_SERVER_NAME = "xuanling";
const CATALOG_NAME = "mcp_catalog__xuanling";
const MAX_MATCHES = 8;

// Explicit membership prevents a new tool from joining an existing capability group by prefix.
const GROUPS = {
  coding: ["fs_glob", "fs_search", "fs_read_text", "fs_edit", "fs_edit_batch"],
  filesystem: [
    "fs_stat", "fs_list", "fs_read_text", "fs_read_bytes", "fs_search", "fs_glob", "fs_hash",
    "fs_mkdir", "fs_write_text", "fs_replace_text", "fs_patch", "fs_edit_preview", "fs_edit",
    "fs_edit_batch", "fs_copy", "fs_move", "fs_remove",
  ],
  project: ["project_detect", "project_command", "project_run"],
  changes: ["change_commit", "change_rollback"],
  memory: [
    "memory_candidate_create", "memory_candidate_replace", "memory_candidate_archive",
    "memory_candidate_get", "memory_candidate_list", "memory_review", "memory_get",
    "memory_search", "memory_feedback",
  ],
};

// Search hints never become tool identifiers. Only the bridge supplies definitions.
const SEARCH_ALIASES = new Map([
  ["fs_search", ["grep", "rg", "search", "搜索", "搜索代码", "内容检索"]],
  ["fs_glob", ["glob", "find files", "查找文件"]],
  ["fs_list", ["ls", "列目录"]],
  ["fs_read_text", ["read", "读取文件", "读文件"]],
  ["fs_write_text", ["write", "写文件", "写入文件"]],
  ["fs_edit", ["edit", "编辑", "修改文件"]],
  ["fs_edit_preview", ["preview", "预览", "编辑预览"]],
  ["fs_edit_batch", ["batch edit", "multi-file edit", "批量编辑", "批量修改", "多文件编辑"]],
  ["change_rollback", ["undo", "rollback", "撤销", "回滚"]],
  ["change_commit", ["commit", "确认变更"]],
  ["project_detect", ["detect project", "识别项目", "项目识别"]],
  ["project_command", ["项目命令"]],
  ["project_run", ["run project", "运行项目"]],
  ["memory_search", ["查找记忆", "搜索记忆", "检索记忆"]],
]);

function availableGroups(definitions) {
  return Object.keys(GROUPS).filter((key) => GROUPS[key].every((raw) => definitions.has(raw)));
}

function matchRank(entry, query) {
  if (!query) return 1;
  const name = entry.raw_name.toLowerCase();
  if (name === query) return 4;
  const aliases = SEARCH_ALIASES.get(entry.raw_name) ?? [];
  const words = name.replaceAll("_", " ");
  if (aliases.includes(query) || words === query) return 3;
  if (name.includes(query) || words.includes(query) || aliases.some((s) => s.includes(query))) return 2;
  return entry.description.toLowerCase().includes(query) ? 1 : 0;
}

function activationNames(args, groups, properties) {
  if (typeof args !== "object" || args === null || Array.isArray(args) || typeof args.query !== "string") {
    throw new Error("[XUANLING_CATALOG_INVALID_ARGUMENTS] query must be a string");
  }
  if (Object.keys(args).some((key) => !Object.hasOwn(properties, key))) {
    throw new Error("[XUANLING_CATALOG_INVALID_ARGUMENTS] unexpected catalog parameter");
  }
  const { activate, activate_many: many, activate_group: group, offset = 0 } = args;
  if (!Number.isSafeInteger(offset) || offset < 0) {
    throw new Error("[XUANLING_CATALOG_INVALID_ARGUMENTS] offset must be a non-negative integer");
  }
  if (activate !== undefined && typeof activate !== "string") {
    throw new Error("[XUANLING_CATALOG_INVALID_ARGUMENTS] activate must be a raw name");
  }
  if (many !== undefined && (!Array.isArray(many) || !many.length || many.some((n) => typeof n !== "string"))) {
    throw new Error("[XUANLING_CATALOG_INVALID_ARGUMENTS] activate_many must be a non-empty list of raw names");
  }
  if (group !== undefined && !groups.includes(group)) {
    throw new Error(`[XUANLING_CATALOG_UNKNOWN_GROUP] available groups: ${groups.join(", ") || "none"}`);
  }
  return new Set([
    ...(activate === undefined ? [] : [activate]),
    ...(many ?? []),
    ...(group === undefined ? [] : GROUPS[group]),
  ]);
}

export const name = "xuanling-lazy-mcp-client";
export const inject = ["tools"];

function bindMember(target, property) {
  const value = Reflect.get(target, property, target);
  return typeof value === "function" ? value.bind(target) : value;
}

function rawNameFromPublicName(serverName, publicName) {
  // The release contract proves every XuanLing raw name is already valid in
  // DSH's public-name space, so the official bridge performs no lossy rewrite.
  const prefix = `mcp__${serverName}__`;
  if (typeof publicName !== "string" || !publicName.startsWith(prefix)) {
    throw new Error(
      `[XUANLING_LAZY_NAME_MISMATCH] bridge registered ${JSON.stringify(publicName)} outside ${prefix}`,
    );
  }
  const rawName = publicName.slice(prefix.length);
  if (rawName.length === 0 || `${prefix}${rawName}` !== publicName) {
    throw new Error(
      `[XUANLING_LAZY_NAME_MISMATCH] bridge public name is not reversibly qualified: ${publicName}`,
    );
  }
  return rawName;
}

function createCatalogDefinition(state) {
  const properties = {
    query: { type: "string", description: "Search text; empty lists a catalog page." },
    offset: { type: "integer", minimum: 0, description: "Repeat the query with next_offset." },
    activate: { type: "string", description: "One exact, case-sensitive raw name." },
    activate_many: { type: "array", minItems: 1, items: { type: "string" }, description: "Exact raw names." },
    activate_group: {
      type: "string",
      description: `Capability group: ${availableGroups(state.definitions).join(", ") || "see available_groups"}.`,
    },
  };
  return {
    name: CATALOG_NAME,
    description: "Find XuanLing tools by name or intent (English/中文). Activate tools for subsequent turns.",
    parameters: {
      type: "object",
      properties,
      required: ["query"],
      additionalProperties: false,
    },
    output: {
      schema: {
        type: "object",
        properties: {
          query: { type: "string" },
          total_tools: { type: "integer" },
          matched_tools: { type: "integer" },
          matches: {
            type: "array",
            items: {
              type: "object",
              properties: {
                raw_name: { type: "string" },
                public_name: { type: "string" },
                description: { type: "string" },
                active: { type: "boolean" },
              },
              required: ["raw_name", "public_name", "description", "active"],
              additionalProperties: false,
            },
          },
          active_tools: { type: "array", items: { type: "string" } },
          available_groups: { type: "array", items: { type: "string" } },
          activated: { type: "string" },
          next_offset: { type: "integer" },
          truncated: { type: "boolean" },
        },
        required: ["query", "total_tools", "matched_tools", "matches", "active_tools", "available_groups", "truncated"],
        additionalProperties: false,
      },
      render(_arguments, value) {
        return [{ type: "text", text: JSON.stringify(value) }];
      },
    },
    async execute(args) {
      const groups = availableGroups(state.definitions);
      state.activate(activationNames(args, groups, properties));
      const { query, offset = 0, activate } = args;
      const normalizedQuery = query.trim().toLowerCase().replace(/\s+/gu, " ");
      const ranked = [];
      for (const [rawName, { definition }] of state.definitions) {
        const entry = {
          raw_name: rawName,
          public_name: definition.name,
          description: typeof definition.description === "string" ? definition.description : "",
          active: state.isActive(rawName),
        };
        const rank = matchRank(entry, normalizedQuery);
        if (rank) ranked.push({ entry, rank });
      }
      ranked.sort((a, b) => b.rank - a.rank || a.entry.raw_name.localeCompare(b.entry.raw_name, "en-US"));
      const end = offset + MAX_MATCHES;
      return {
        query,
        total_tools: state.definitions.size,
        matched_tools: ranked.length,
        matches: ranked.slice(offset, end).map(({ entry }) => entry),
        active_tools: state.activeRawNames(),
        available_groups: groups,
        ...(activate === undefined ? {} : { activated: activate }),
        truncated: ranked.length > end,
        ...(ranked.length > end ? { next_offset: end } : {}),
      };
    },
  };
}

export async function applyWithOfficialBridge(ctx, config, applyOfficialBridge) {
  if (config?.serverName !== REQUIRED_SERVER_NAME) {
    throw new Error(
      `[XUANLING_LAZY_INVALID_SERVER] expected serverName ${REQUIRED_SERVER_NAME}, got ${JSON.stringify(config?.serverName)}`,
    );
  }
  if (typeof applyOfficialBridge !== "function") {
    throw new Error("[XUANLING_LAZY_INVALID_BRIDGE] official bridge apply export is unavailable");
  }

  const definitions = new Map();
  const desiredActiveNames = new Set();
  const registeredActive = new Map();

  function registerActive(rawName, record) {
    const dispose = ctx.tools.register(record.definition);
    registeredActive.set(rawName, { record, dispose });
  }

  function captureDefinition(definition) {
    const rawName = rawNameFromPublicName(config.serverName, definition?.name);
    if (definitions.has(rawName)) {
      throw new Error(`[XUANLING_LAZY_DUPLICATE_TOOL] duplicate raw tool name: ${rawName}`);
    }
    const record = { definition };
    if (desiredActiveNames.has(rawName)) registerActive(rawName, record);
    definitions.set(rawName, record);

    let disposed = false;
    return () => {
      if (disposed) return;
      disposed = true;
      if (definitions.get(rawName) !== record) return;
      definitions.delete(rawName);
      const active = registeredActive.get(rawName);
      if (active?.record === record) {
        active.dispose();
        registeredActive.delete(rawName);
      }
    };
  }

  const projectedTools = new Proxy(ctx.tools, {
    get(target, property) {
      if (property === "register") return captureDefinition;
      return bindMember(target, property);
    },
  });
  const projectedContext = new Proxy(ctx, {
    get(target, property) {
      if (property === "tools") return projectedTools;
      return bindMember(target, property);
    },
  });

  // Calling apply directly bypasses the official plugin schema defaults.
  // Capture the full server listing privately; the catalog alone controls visibility.
  await applyOfficialBridge(projectedContext, {
    ...config,
    toolLoading: "eager",
    closeTimeoutMs: config.closeTimeoutMs ?? 5_000,
    failOnStartupError: true,
  });
  if (definitions.size === 0) {
    throw new Error("[XUANLING_LAZY_EMPTY_CATALOG] official bridge discovered no XuanLing tools");
  }

  const state = {
    definitions,
    activate(rawNames) {
      // Validate every requested identity before any registration becomes visible.
      for (const rawName of rawNames) {
        if (!definitions.has(rawName)) {
          throw new Error(`[XUANLING_CATALOG_UNKNOWN_TOOL] exact raw tool name not found: ${JSON.stringify(rawName)}`);
        }
      }
      const added = [];
      try {
        for (const rawName of rawNames) {
          if (registeredActive.has(rawName)) continue;
          registerActive(rawName, definitions.get(rawName));
          added.push(rawName);
        }
      } catch (error) {
        for (const rawName of added.reverse()) {
          registeredActive.get(rawName).dispose();
          registeredActive.delete(rawName);
        }
        throw error;
      }
      // Only a successful request survives a later official bridge re-sync.
      for (const rawName of added) desiredActiveNames.add(rawName);
    },
    isActive(rawName) {
      return registeredActive.has(rawName);
    },
    activeRawNames() {
      return [...registeredActive.keys()].sort((left, right) => left.localeCompare(right, "en-US"));
    },
  };

  ctx.effect(
    () => () => {
      desiredActiveNames.clear();
      for (const active of [...registeredActive.values()].reverse()) active.dispose();
      registeredActive.clear();
    },
    "xuanling.lazy-mcp-active-tools",
  );
  ctx.effect(
    () => ctx.tools.register(createCatalogDefinition(state)),
    "xuanling.lazy-mcp-catalog",
  );
}

export async function apply(ctx, config) {
  const bridge = await import("@deepseek-ai/dsh-mcp-client");
  return applyWithOfficialBridge(ctx, config, (scope, options) => bridge.apply(scope, bridge.Config(options)));
}
