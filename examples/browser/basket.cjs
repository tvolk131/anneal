const { test } = require("node:test");
const assert = require("node:assert/strict");
const { chromium } = require(process.env.ANNEAL_PLAYWRIGHT_CORE);

test("each click adds exactly one pear to an empty basket", async () => {
  const browser = await chromium.launch({ executablePath: process.env.ANNEAL_CHROMIUM });
  try {
    const page = await browser.newPage();
    await page.goto("http://127.0.0.1:8123/index.html");
    const basket = page.getByRole("status");
    const add = page.getByRole("button", { name: "Add a pear" });
    assert.equal(await basket.textContent(), "Your basket is empty.");
    await add.click();
    assert.equal(await basket.textContent(), "1 pear");
    await add.click();
    assert.equal(await basket.textContent(), "2 pears");
  } finally {
    await browser.close();
  }
});
