import { browserCheck } from "../../../peryx-web/tests/frontend/browser.mjs";

export { BROWSER_PATH, collectWasmCoverage, goto } from "../../../peryx-web/tests/frontend/browser.mjs";
export const verifyBrowser = browserCheck(import.meta.url);
