import { expect } from "@playwright/test";

import { browserCheck } from "./browser.mjs";

export { BROWSER_PATH, collectWasmCoverage } from "./browser.mjs";
export const verifyBrowser = browserCheck(import.meta.url);

export function boundaryCases(
  test,
  {
    title,
    cases,
    setupRoute,
    navigate,
    action = async () => {},
    createPage,
    closePage = false,
  },
) {
  for (const boundary of cases) {
    const run = async (page) => {
      try {
        await setupRoute(page, boundary);
        await navigate(page);
        await action(page);
        const alert = page.getByRole("alert");
        await expect(alert).toHaveText(boundary.expectedAlert);
        if (boundary.excludedText)
          await expect(alert).not.toContainText(boundary.excludedText);
      } finally {
        if (closePage) await page.context().close();
      }
    };
    if (createPage) {
      test(`${title} reports ${boundary.label}`, async ({ browser, page }) =>
        run(await createPage({ browser, page })),
      );
    } else {
      test(`${title} reports ${boundary.label}`, async ({ page }) => run(page));
    }
  }
}

export async function goto(page, url) {
  page.on("pageerror", (error) =>
    console.error(`browser error: ${error.stack || error.message || String(error)}`),
  );
  await page.goto(url, { waitUntil: "commit" });
  await page.waitForSelector("body[data-hydrated]");
}

export async function operatorPage(subject) {
  const page = "newPage" in subject ? await subject.newPage() : subject;
  await page.setExtraHTTPHeaders({
    authorization: `Basic ${Buffer.from("administrator:browser-admin-secret").toString("base64")}`,
  });
  return page;
}
