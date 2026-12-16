import test from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import {
  DEFAULT_REPO,
  DEFAULT_SPEC_PATH,
  GITHUB_ACTIONS_APP_ID,
  diffRuleset,
  formatManualInstructions,
  loadSpec,
  parseArgs,
  validateRulesetSpec,
} from "./apply-main-protection.mjs";

const SCRIPT_PATH = resolve(dirname(fileURLToPath(import.meta.url)), "apply-main-protection.mjs");

function cloneSpec() {
  return structuredClone(loadSpec(DEFAULT_SPEC_PATH));
}

test("default main-protection.json passes spec validation", () => {
  const spec = cloneSpec();
  const errors = validateRulesetSpec(spec);
  assert.deepEqual(errors, []);
  assert.deepEqual(spec.bypass_actors, []);
});

test("validateRulesetSpec rejects non-empty bypass_actors (no admin bypass allowed)", () => {
  const spec = cloneSpec();
  spec.bypass_actors = [{ actor_id: 5, actor_type: "RepositoryRole", bypass_mode: "always" }];
  const errors = validateRulesetSpec(spec);
  assert.ok(errors.some((e) => e.includes("bypass_actors")));
});

test("validateRulesetSpec rejects disabled strict status check policy or wrong app id", () => {
  const spec = cloneSpec();
  const statusRule = spec.rules.find((r) => r.type === "required_status_checks");
  statusRule.parameters.strict_required_status_checks_policy = false;
  statusRule.parameters.required_status_checks[0].integration_id = 99999;

  const errors = validateRulesetSpec(spec);
  assert.ok(errors.some((e) => e.includes("strict_required_status_checks_policy")));
  assert.ok(errors.some((e) => e.includes(String(GITHUB_ACTIONS_APP_ID))));
});

test("diffRuleset returns empty list when remote matches expected spec", () => {
  const expected = cloneSpec();
  const remote = {
    ...cloneSpec(),
    id: 42,
    source_type: "Repository",
    created_at: "2026-12-16T00:00:00Z",
  };
  assert.deepEqual(diffRuleset(expected, remote), []);
});

test("diffRuleset detects missing remote ruleset, added bypass actor, and missing check", () => {
  const expected = cloneSpec();
  assert.deepEqual(diffRuleset(expected, null), ["远端不存在同名 Ruleset"]);

  const drifted = cloneSpec();
  drifted.bypass_actors = [{ actor_id: 5, actor_type: "RepositoryRole", bypass_mode: "always" }];
  const statusRule = drifted.rules.find((r) => r.type === "required_status_checks");
  statusRule.parameters.required_status_checks = statusRule.parameters.required_status_checks.filter(
    (c) => c.context !== "Verify Docs Links",
  );
  const prRule = drifted.rules.find((r) => r.type === "pull_request");
  prRule.parameters.required_approving_review_count = 1;

  const diffs = diffRuleset(expected, drifted);
  assert.ok(diffs.some((d) => d.includes("bypass_actors")));
  assert.ok(diffs.some((d) => d.includes("required_status_checks 列表不一致")));
  assert.ok(diffs.some((d) => d.includes("required_approving_review_count")));
});

test("parseArgs validates modes and options", () => {
  const dryRun = parseArgs(["--dry-run"]);
  assert.equal(dryRun.mode, "dry-run");
  assert.equal(dryRun.repo, DEFAULT_REPO);

  const apply = parseArgs(["--apply", "--repo", "org/repo", "--skip-check-preflight"]);
  assert.equal(apply.mode, "apply");
  assert.equal(apply.repo, "org/repo");
  assert.equal(apply.skipCheckPreflight, true);

  assert.throws(() => parseArgs([]), /必须指定模式参数/);
  assert.throws(() => parseArgs(["--check", "--apply"]), /模式参数冲突/);
  assert.throws(() => parseArgs(["--check", "--repo", "invalid"]), /无效的 --repo 参数/);
});

test("formatManualInstructions includes repo and required check contexts", () => {
  const text = formatManualInstructions("flyingsprialrat/ratdesk", DEFAULT_SPEC_PATH);
  assert.ok(text.includes("flyingsprialrat/ratdesk"));
  assert.ok(text.includes("CI Required Gate"));
  assert.ok(text.includes("Verify Docs Links"));
  assert.ok(text.includes("Verify Agent Notes"));
});

test("CLI --dry-run exits 0 and prints validated JSON payload", () => {
  const res = spawnSync(process.execPath, [SCRIPT_PATH, "--dry-run"], {
    encoding: "utf8",
    timeout: 15000,
  });
  assert.equal(res.status, 0, res.stderr);
  assert.ok(res.stdout.includes("[PASS]"));
  assert.ok(res.stdout.includes('"CI Required Gate"'));
  assert.ok(res.stdout.includes('"bypass_actors": []'));
});
