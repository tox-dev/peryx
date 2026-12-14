import { browserCheck } from "../../../peryx-web/tests/frontend/browser.mjs";

export { BROWSER_PATH, collectWasmCoverage } from "../../../peryx-web/tests/frontend/browser.mjs";
export const verifyBrowser = browserCheck(import.meta.url);

export const ADMIN_AUTH = `Basic ${Buffer.from("administrator:browser-admin-secret").toString("base64")}`;
const ERRORS = new WeakMap();

export async function goto(page, url) {
  browserErrors(page);
  await page.goto(url);
  await page.waitForSelector("body[data-hydrated]");
}

export function browserErrors(page) {
  if (ERRORS.has(page)) return ERRORS.get(page);
  const errors = [];
  page.on("console", (message) => {
    if (message.type() === "error") {
      errors.push(`console error: ${message.text()}`);
      console.error(errors.at(-1));
    }
  });
  page.on("pageerror", (error) => {
    errors.push(`browser error: ${error.stack ?? error.message}`);
    console.error(errors.at(-1));
  });
  ERRORS.set(page, errors);
  return errors;
}

export async function operatorPage(subject) {
  const page = "newPage" in subject ? await subject.newPage() : subject;
  await page.setExtraHTTPHeaders({ authorization: ADMIN_AUTH });
  return page;
}

export async function openUpload(page, repository, token, files) {
  await page.goto(`/upload?index=${encodeURIComponent(repository)}`);
  await page.locator("#repository").selectOption(`/${repository}/`);
  await page.locator("#token").fill(token);
  await page.locator("#artifact").setInputFiles(files);
}
