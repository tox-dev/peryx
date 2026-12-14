import { expect, test } from "@playwright/test";
import { collectWasmCoverage, goto, verifyBrowser } from "../test-support.mjs";

collectWasmCoverage(test);

test("browse a scoped package and switch releases", async ({
  browser,
  page,
}) => {
  await verifyBrowser(browser);
  await goto(page, "/browse?index=team%2Fnpm");
  await page.getByRole("link", { name: "@team/widgets" }).click();
  await expect(page.locator(".install code")).toContainText(
    "npm install @team/widgets@1.0.0",
  );
  await expect(page.locator(".description strong")).toHaveText("buttons");
  await expect(page.getByText("^19.0.0")).toBeVisible();
  await page.getByRole("link", { name: "2.0.0-beta.1", exact: true }).click();
  await expect(page.locator(".install code")).toContainText(
    "@team/widgets@2.0.0-beta.1",
  );
  const tarball = page.getByRole("link", { name: "widgets-2.0.0-beta.1.tgz" });
  await expect(tarball).toHaveAttribute(
    "href",
    "/team/npm/@team/widgets/-/widgets-2.0.0-beta.1.tgz",
  );
  const response = await page.request.get(await tarball.getAttribute("href"));
  expect(await response.text()).toBe("2.0.0-beta.1");
  await page.locator(".breadcrumb").getByText("packages").click();
  await expect(page.getByRole("link", { name: "@team/widgets" })).toBeVisible();
});

test("render a cached package before hydration", async ({
  browser,
  baseURL,
}) => {
  const page = await browser.newPage({ baseURL, javaScriptEnabled: false });
  try {
    await page.goto("/browse?index=remote");
    await page.getByRole("link", { name: "colors" }).click();
    await expect(page.locator(".browse-badges")).toContainText("cached");
    await expect(page.locator(".browse-badges")).toContainText("metadata only");
    await expect(page.getByText("next", { exact: true })).toBeVisible();
    await expect(page.locator(".install code")).toHaveText(
      "npm install colors@2.0.0",
    );
  } finally {
    await page.close();
  }
});

test("open a hosted release directly", async ({ page }) => {
  await goto(page, "/browse?index=internal&package=%40team%2Fwidgets");
  await expect(page.locator(".browse-badges")).toContainText("hosted");
  await expect(page.locator(".browse-badges")).toContainText("local");
  await expect(
    page.getByRole("link", { name: "widgets-1.0.0.tgz" }),
  ).toHaveAttribute("href", "/internal/@team/widgets/-/widgets-1.0.0.tgz");
});
