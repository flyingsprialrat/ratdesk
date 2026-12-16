#!/usr/bin/env node
// Note: 主干分支零绕过 Ruleset 门禁决策见 .agents/notes/implemented/process/2026-12-16-main-branch-protection-ruleset.md
//
// 声明式 GitHub Repository Ruleset 校验与部署工具（纯 Node.js 标准库，依赖本机 gh CLI）。
// 用法：
//   node .github/rulesets/apply-main-protection.mjs --dry-run
//   node .github/rulesets/apply-main-protection.mjs --check [--repo flyingsprialrat/ratdesk]
//   node .github/rulesets/apply-main-protection.mjs --apply [--repo flyingsprialrat/ratdesk] [--skip-check-preflight]

import { readFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const DEFAULT_REPO = "flyingsprialrat/ratdesk";
export const GITHUB_ACTIONS_APP_ID = 15368;
export const REQUIRED_CHECK_CONTEXTS = [
  "CI Required Gate",
  "Verify Docs Links",
  "Verify Agent Notes",
];

const SCRIPT_DIR = dirname(fileURLToPath(import.meta.url));
export const DEFAULT_SPEC_PATH = resolve(SCRIPT_DIR, "main-protection.json");

export function parseArgs(argv) {
  const opts = {
    mode: null,
    repo: DEFAULT_REPO,
    specPath: DEFAULT_SPEC_PATH,
    skipCheckPreflight: false,
    help: false,
  };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--dry-run" || arg === "--check" || arg === "--apply") {
      if (opts.mode && opts.mode !== arg.slice(2)) {
        throw new Error(`模式参数冲突：不能同时指定 --${opts.mode} 与 ${arg}`);
      }
      opts.mode = arg.slice(2);
    } else if (arg === "--repo") {
      const value = argv[++i];
      if (!value || !/^[^/\s]+\/[^/\s]+$/.test(value)) {
        throw new Error(`无效的 --repo 参数：${value ?? "(空)"}，应为 owner/repo`);
      }
      opts.repo = value;
    } else if (arg === "--spec") {
      const value = argv[++i];
      if (!value) {
        throw new Error("--spec 缺少文件路径参数");
      }
      opts.specPath = resolve(value);
    } else if (arg === "--skip-check-preflight") {
      opts.skipCheckPreflight = true;
    } else if (arg === "-h" || arg === "--help") {
      opts.help = true;
    } else {
      throw new Error(`未知参数：${arg}`);
    }
  }

  if (!opts.help && !opts.mode) {
    throw new Error("必须指定模式参数之一：--dry-run、--check 或 --apply");
  }
  return opts;
}

export function loadSpec(specPath = DEFAULT_SPEC_PATH) {
  const raw = readFileSync(specPath, "utf8");
  return JSON.parse(raw);
}

function findRule(rules, type) {
  if (!Array.isArray(rules)) {
    return null;
  }
  return rules.find((rule) => rule && rule.type === type) ?? null;
}

function normalizeChecks(checks) {
  if (!Array.isArray(checks)) {
    return [];
  }
  return checks
    .map((item) => ({
      context: String(item?.context ?? ""),
      integration_id: item?.integration_id ?? null,
    }))
    .sort((a, b) => a.context.localeCompare(b.context));
}

function normalizeStringList(list) {
  if (!Array.isArray(list)) {
    return [];
  }
  return [...list].map(String).sort();
}

export function validateRulesetSpec(spec) {
  const errors = [];

  if (!spec || typeof spec !== "object") {
    return ["Ruleset 规范必须是 JSON 对象"];
  }
  if (!spec.name || typeof spec.name !== "string") {
    errors.push("缺少有效的 name 字段");
  }
  if (spec.target !== "branch") {
    errors.push(`target 必须为 "branch"，当前为 ${JSON.stringify(spec.target)}`);
  }
  if (spec.enforcement !== "active") {
    errors.push(`enforcement 必须为 "active"，当前为 ${JSON.stringify(spec.enforcement)}`);
  }
  if (!Array.isArray(spec.bypass_actors) || spec.bypass_actors.length !== 0) {
    errors.push("bypass_actors 必须为空数组 []，确保包括管理员在内无人可绕过门禁");
  }

  const includes = spec.conditions?.ref_name?.include;
  if (!Array.isArray(includes) || !includes.includes("~DEFAULT_BRANCH")) {
    errors.push('conditions.ref_name.include 必须包含 "~DEFAULT_BRANCH"');
  }

  if (!findRule(spec.rules, "deletion")) {
    errors.push('rules 缺少 "deletion"（禁止删除主分支）');
  }
  if (!findRule(spec.rules, "non_fast_forward")) {
    errors.push('rules 缺少 "non_fast_forward"（禁止强推主分支）');
  }

  const prRule = findRule(spec.rules, "pull_request");
  if (!prRule) {
    errors.push('rules 缺少 "pull_request"（强制通过 PR 合并）');
  } else {
    const params = prRule.parameters ?? {};
    if (typeof params.required_approving_review_count !== "number" || params.required_approving_review_count < 0) {
      errors.push("pull_request.parameters.required_approving_review_count 必须是非负整数");
    }
    if (!Array.isArray(params.allowed_merge_methods) || params.allowed_merge_methods.length === 0) {
      errors.push("pull_request.parameters.allowed_merge_methods 必须至少包含一种合并方式");
    }
  }

  const statusRule = findRule(spec.rules, "required_status_checks");
  if (!statusRule) {
    errors.push('rules 缺少 "required_status_checks"（强制 CI 通过）');
  } else {
    const params = statusRule.parameters ?? {};
    if (params.strict_required_status_checks_policy !== true) {
      errors.push("required_status_checks.parameters.strict_required_status_checks_policy 必须为 true");
    }
    const checks = normalizeChecks(params.required_status_checks);
    for (const expectedContext of REQUIRED_CHECK_CONTEXTS) {
      const found = checks.find((c) => c.context === expectedContext);
      if (!found) {
        errors.push(`required_status_checks 缺少必需检查项：${expectedContext}`);
      } else if (found.integration_id !== GITHUB_ACTIONS_APP_ID) {
        errors.push(
          `检查项 "${expectedContext}" 的 integration_id 必须为 ${GITHUB_ACTIONS_APP_ID}（GitHub Actions），当前为 ${JSON.stringify(found.integration_id)}`,
        );
      }
    }
  }

  return errors;
}

export function diffRuleset(expected, actual) {
  const diffs = [];
  if (!actual || typeof actual !== "object") {
    return ["远端不存在同名 Ruleset"];
  }

  if (actual.name !== expected.name) {
    diffs.push(`name 不一致：期望 ${JSON.stringify(expected.name)}，实际 ${JSON.stringify(actual.name)}`);
  }
  if (actual.target !== expected.target) {
    diffs.push(`target 不一致：期望 ${JSON.stringify(expected.target)}，实际 ${JSON.stringify(actual.target)}`);
  }
  if (actual.enforcement !== expected.enforcement) {
    diffs.push(`enforcement 不一致：期望 ${JSON.stringify(expected.enforcement)}，实际 ${JSON.stringify(actual.enforcement)}`);
  }

  const actualBypass = Array.isArray(actual.bypass_actors) ? actual.bypass_actors : [];
  const expectedBypass = Array.isArray(expected.bypass_actors) ? expected.bypass_actors : [];
  if (actualBypass.length !== expectedBypass.length) {
    diffs.push(`bypass_actors 数量不一致：期望 ${expectedBypass.length}（零绕过），实际 ${actualBypass.length}`);
  }

  const expInclude = normalizeStringList(expected.conditions?.ref_name?.include);
  const actInclude = normalizeStringList(actual.conditions?.ref_name?.include);
  if (JSON.stringify(expInclude) !== JSON.stringify(actInclude)) {
    diffs.push(`conditions.ref_name.include 不一致：期望 ${JSON.stringify(expInclude)}，实际 ${JSON.stringify(actInclude)}`);
  }

  const expExclude = normalizeStringList(expected.conditions?.ref_name?.exclude);
  const actExclude = normalizeStringList(actual.conditions?.ref_name?.exclude);
  if (JSON.stringify(expExclude) !== JSON.stringify(actExclude)) {
    diffs.push(`conditions.ref_name.exclude 不一致：期望 ${JSON.stringify(expExclude)}，实际 ${JSON.stringify(actExclude)}`);
  }

  for (const simpleType of ["deletion", "non_fast_forward"]) {
    if (findRule(expected.rules, simpleType) && !findRule(actual.rules, simpleType)) {
      diffs.push(`远端缺少规则：${simpleType}`);
    }
  }

  const expPr = findRule(expected.rules, "pull_request");
  const actPr = findRule(actual.rules, "pull_request");
  if (!actPr) {
    diffs.push("远端缺少规则：pull_request");
  } else if (expPr) {
    const ep = expPr.parameters ?? {};
    const ap = actPr.parameters ?? {};
    for (const key of [
      "required_approving_review_count",
      "dismiss_stale_reviews_on_push",
      "require_code_owner_review",
      "require_last_push_approval",
      "required_review_thread_resolution",
    ]) {
      if (ap[key] !== ep[key]) {
        diffs.push(`pull_request.${key} 不一致：期望 ${JSON.stringify(ep[key])}，实际 ${JSON.stringify(ap[key])}`);
      }
    }
    const expMethods = normalizeStringList(ep.allowed_merge_methods);
    const actMethods = normalizeStringList(ap.allowed_merge_methods);
    if (JSON.stringify(expMethods) !== JSON.stringify(actMethods)) {
      diffs.push(`pull_request.allowed_merge_methods 不一致：期望 ${JSON.stringify(expMethods)}，实际 ${JSON.stringify(actMethods)}`);
    }
  }

  const expStatus = findRule(expected.rules, "required_status_checks");
  const actStatus = findRule(actual.rules, "required_status_checks");
  if (!actStatus) {
    diffs.push("远端缺少规则：required_status_checks");
  } else if (expStatus) {
    const ep = expStatus.parameters ?? {};
    const ap = actStatus.parameters ?? {};
    if (ap.strict_required_status_checks_policy !== ep.strict_required_status_checks_policy) {
      diffs.push(
        `required_status_checks.strict_required_status_checks_policy 不一致：期望 ${JSON.stringify(ep.strict_required_status_checks_policy)}，实际 ${JSON.stringify(ap.strict_required_status_checks_policy)}`,
      );
    }
    const expChecks = normalizeChecks(ep.required_status_checks);
    const actChecks = normalizeChecks(ap.required_status_checks);
    if (JSON.stringify(expChecks) !== JSON.stringify(actChecks)) {
      diffs.push(
        `required_status_checks 列表不一致：\n  期望：${JSON.stringify(expChecks)}\n  实际：${JSON.stringify(actChecks)}`,
      );
    }
  }

  return diffs;
}

export function formatManualInstructions(repo, specPath) {
  return [
    `管理员（ADMIN / Owner）一键应用命令：`,
    `  node .github/rulesets/apply-main-protection.mjs --apply --repo ${repo}`,
    "",
    `等价原生 gh api 创建命令：`,
    `  gh api --method POST -H "Accept: application/vnd.github+json" -H "X-GitHub-Api-Version: 2022-11-28" repos/${repo}/rulesets --input "${specPath}"`,
    "",
    `GitHub Web UI 等价路径：`,
    `  https://github.com/${repo}/settings/rules -> New ruleset -> New branch ruleset`,
    `  - Bypass list 保持为空（管理员同样受限）`,
    `  - Target branches: Include default branch`,
    `  - 勾选: Restrict deletions / Block force pushes / Require a pull request before merging (0 approvals) / Require status checks to pass (Require branches to be up to date = true)`,
    `  - 必填检查项（Source = GitHub Actions）: ${REQUIRED_CHECK_CONTEXTS.join(", ")}`,
  ].join("\n");
}

function runGh(args, options = {}) {
  const result = spawnSync("gh", args, {
    encoding: "utf8",
    input: options.input,
    timeout: 30000,
  });
  if (result.error) {
    throw new Error(`无法调用 gh CLI：${result.error.message}`);
  }
  return result;
}

function ghJson(args, options = {}) {
  const res = runGh(args, options);
  if (res.status !== 0) {
    const detail = (res.stderr || res.stdout || "").trim();
    throw new Error(`gh ${args.join(" ")} 执行失败（exit=${res.status}）：${detail}`);
  }
  const text = (res.stdout || "").trim();
  return text ? JSON.parse(text) : null;
}

function fetchRemoteRulesetByName(repo, name) {
  const list = ghJson([
    "api",
    "-H", "Accept: application/vnd.github+json",
    "-H", "X-GitHub-Api-Version: 2022-11-28",
    `repos/${repo}/rulesets`,
  ]);
  const summary = Array.isArray(list) ? list.find((item) => item && item.name === name) : null;
  if (!summary) {
    return null;
  }
  return ghJson([
    "api",
    "-H", "Accept: application/vnd.github+json",
    "-H", "X-GitHub-Api-Version: 2022-11-28",
    `repos/${repo}/rulesets/${summary.id}`,
  ]);
}

function checkGateContextExists(repo) {
  const repoInfo = ghJson(["repo", "view", repo, "--json", "defaultBranchRef"]);
  const defaultBranch = repoInfo?.defaultBranchRef?.name ?? "main";
  const runs = ghJson([
    "api",
    `repos/${repo}/commits/${encodeURIComponent(defaultBranch)}/check-runs`,
  ]);
  const names = new Set((runs?.check_runs ?? []).map((r) => r.name));
  return REQUIRED_CHECK_CONTEXTS.filter((ctx) => !names.has(ctx));
}

function printHelp() {
  console.log([
    "RatDesk main 分支 Ruleset 声明式核验与部署工具",
    "",
    "用法：",
    "  node .github/rulesets/apply-main-protection.mjs --dry-run [--spec <path>]",
    "  node .github/rulesets/apply-main-protection.mjs --check [--repo <owner/repo>] [--spec <path>]",
    "  node .github/rulesets/apply-main-protection.mjs --apply [--repo <owner/repo>] [--spec <path>] [--skip-check-preflight]",
    "",
    `默认目标仓库：${DEFAULT_REPO}`,
    `默认规范文件：${DEFAULT_SPEC_PATH}`,
  ].join("\n"));
}

function main() {
  let opts;
  try {
    opts = parseArgs(process.argv.slice(2));
  } catch (err) {
    console.error(`[ERROR] ${err.message}`);
    printHelp();
    process.exit(2);
  }

  if (opts.help) {
    printHelp();
    process.exit(0);
  }

  const spec = loadSpec(opts.specPath);
  const specErrors = validateRulesetSpec(spec);
  if (specErrors.length > 0) {
    console.error(`[FAIL] 本地 Ruleset 规范校验失败 (${opts.specPath}):`);
    for (const err of specErrors) {
      console.error(`  - ${err}`);
    }
    process.exit(1);
  }

  if (opts.mode === "dry-run") {
    console.log(`[PASS] 本地 Ruleset 规范校验通过：${opts.specPath}`);
    console.log("\n将提交给 GitHub Repository Rulesets API 的 Payload：");
    console.log(JSON.stringify(spec, null, 2));
    console.log(`\n${formatManualInstructions(opts.repo, opts.specPath)}`);
    process.exit(0);
  }

  if (opts.mode === "check") {
    const remote = fetchRemoteRulesetByName(opts.repo, spec.name);
    const diffs = diffRuleset(spec, remote);
    if (diffs.length > 0) {
      console.error(`[DRIFT] 目标仓库 ${opts.repo} 的 main 分支 Ruleset 未就绪或与规范存在漂移：`);
      for (const item of diffs) {
        console.error(`  - ${item}`);
      }
      console.error(`\n${formatManualInstructions(opts.repo, opts.specPath)}`);
      process.exit(1);
    }
    console.log(`[PASS] 目标仓库 ${opts.repo} 的 Ruleset "${spec.name}" (id=${remote.id}) 与规范完全一致（含零绕过与 3 项必填检查）。`);
    process.exit(0);
  }

  if (opts.mode === "apply") {
    const repoMeta = ghJson(["repo", "view", opts.repo, "--json", "nameWithOwner,viewerPermission"]);
    if (repoMeta?.viewerPermission !== "ADMIN") {
      console.error(
        `[BLOCKED] 当前 gh 登录账号对 ${opts.repo} 的权限为 ${repoMeta?.viewerPermission ?? "UNKNOWN"}，无法写入 Ruleset（需要 ADMIN 权限）。`,
      );
      console.error(`\n请由具备 ${opts.repo} ADMIN/Owner 权限的账号执行：\n`);
      console.error(formatManualInstructions(opts.repo, opts.specPath));
      process.exit(1);
    }

    if (!opts.skipCheckPreflight) {
      const missingOnDefault = checkGateContextExists(opts.repo);
      if (missingOnDefault.includes("CI Required Gate")) {
        console.error(
          `[BLOCKED] 默认分支最新提交尚未产出 "CI Required Gate" 检查。请先将包含 CI Required Gate 的阶段一 PR 合入 main 并等待 CI 运行完成后再执行 --apply（若确认无误可加 --skip-check-preflight 强制继续）。`,
        );
        process.exit(1);
      }
    }

    const existing = fetchRemoteRulesetByName(opts.repo, spec.name);
    const method = existing ? "PUT" : "POST";
    const endpoint = existing
      ? `repos/${opts.repo}/rulesets/${existing.id}`
      : `repos/${opts.repo}/rulesets`;

    const saved = ghJson(
      [
        "api",
        "--method", method,
        "-H", "Accept: application/vnd.github+json",
        "-H", "X-GitHub-Api-Version: 2022-11-28",
        endpoint,
        "--input", "-",
      ],
      { input: JSON.stringify(spec) },
    );

    const verified = fetchRemoteRulesetByName(opts.repo, spec.name);
    const diffs = diffRuleset(spec, verified);
    if (diffs.length > 0) {
      console.error(`[FAIL] Ruleset 已写入 (id=${saved?.id})，但回读核验发现差异：`);
      for (const item of diffs) {
        console.error(`  - ${item}`);
      }
      process.exit(1);
    }

    console.log(
      `[OK] 已通过 ${method} 应用 Ruleset "${verified.name}" (id=${verified.id}) 到 ${opts.repo}，并回读核验通过。`,
    );
    process.exit(0);
  }
}

const isDirectRun =
  process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectRun) {
  try {
    main();
  } catch (err) {
    console.error(`[ERROR] ${err instanceof Error ? err.message : String(err)}`);
    process.exit(1);
  }
}
