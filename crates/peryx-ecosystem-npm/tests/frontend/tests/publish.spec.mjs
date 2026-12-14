import { execFile } from "node:child_process";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { promisify } from "node:util";

import { expect, test } from "@playwright/test";

import { collectWasmCoverage, goto } from "../test-support.mjs";

collectWasmCoverage(test);

test("follow a real npm release through a virtual registry", async ({
  page,
  baseURL,
}, info) => {
  const registry = new URL("/team/npm/", baseURL);
  const cwd = info.outputPath("publisher");
  await mkdir(cwd, { recursive: true });
  const config = info.outputPath("npmrc");
  await writeFile(
    config,
    `@team:registry=${registry.href}\n//${registry.host}${registry.pathname}:_authToken=\${NPM_TOKEN}\n`,
  );
  const npm = async (...args) => {
    const { stdout } = await promisify(execFile)(
      "npm",
      [
        ...args,
        "--registry",
        registry.href,
        "--userconfig",
        config,
        "--cache",
        info.outputPath(`${args[0]}-cache`),
        "--ignore-scripts",
        "--no-update-notifier",
        "--no-audit",
        "--no-fund",
        "--fetch-retries=0",
      ],
      { cwd, env: { ...process.env, NPM_TOKEN: "playwright-secret" } },
    );
    return stdout.trim();
  };
  const name = "@team/palette";
  await writeFile(
    join(cwd, "package.json"),
    JSON.stringify({ name, version: "1.0.0" }),
  );
  await writeFile(join(cwd, "README.md"), "Choose **colors**.");
  expect(await npm("whoami")).toBe("uploader");
  await npm("publish", "--tag", "beta");
  await npm("dist-tag", "add", `${name}@1.0.0`, "latest");
  expect(await npm("view", name, "version")).toBe("1.0.0");
  await npm("deprecate", `${name}@1.0.0`, "Upgrade to the new palette");
  await goto(page, "/browse?index=team%2Fnpm&package=%40team%2Fpalette");
  await expect(page.getByText("Upgrade to the new palette")).toBeVisible();
  await expect(page.getByText("beta, latest")).toBeVisible();
  await expect(page.locator(".description strong")).toHaveText("colors");
  const consumer = info.outputPath("consumer");
  await mkdir(consumer);
  await writeFile(join(consumer, "package.json"), "{}");
  await npm("install", "--prefix", consumer, name);
  const lock = JSON.parse(
    await readFile(join(consumer, "package-lock.json"), "utf8"),
  );
  expect(lock.packages[`node_modules/${name}`].resolved).toBe(
    `${registry.href}${name}/-/palette-1.0.0.tgz`,
  );
  await npm("ci", "--prefix", consumer);
  const installed = JSON.parse(
    await readFile(
      join(consumer, "node_modules", name, "package.json"),
      "utf8",
    ),
  );
  expect(installed.version).toBe("1.0.0");
  await npm("unpublish", name, "--force");
  await page.reload();
  await expect(
    page.getByText("Nothing matched this browse query."),
  ).toBeVisible();
});
