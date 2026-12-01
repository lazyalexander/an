const {chromium} = require(process.env.PLAYWRIGHT_CORE || "playwright-core");
const assert = require("node:assert/strict");

(async () => {
  const browser = await chromium.launch({channel: "chrome", headless: true});
  try {
    const page = await browser.newPage();
    await page.goto(process.argv[2]);
    const drafts = await page.locator("section pre").allTextContents();
    assert.equal(drafts.length, 2);
    assert.notEqual(drafts[0], drafts[1]);
    const [response] = await Promise.all([
      page.waitForResponse(r => r.request().method() === "POST"),
      page.getByRole("button", {name: "Select " + process.argv[3]}).click(),
    ]);
    assert.equal(response.status(), 200);
    await page.getByText("Selection recorded.", {exact: false}).waitFor();
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
