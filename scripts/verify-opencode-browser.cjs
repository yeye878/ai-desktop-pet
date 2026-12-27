// Run with the development server and browser mock. No model endpoint is contacted.
const assert = require("node:assert/strict");
const { chromium } = require(process.env.PLAYWRIGHT_MODULE || "playwright-core");

(async () => {
  const browser = await chromium.launch({
    headless: true,
    executablePath: process.env.CHROME_PATH || "C:/Program Files/Google/Chrome/Application/chrome.exe",
  });
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 900 } });
    page.setDefaultTimeout(10000);
    const errors = [];
    page.on("pageerror", (error) => errors.push(error.message));
    page.on("console", msg => {
      if (msg.type() === "error" && msg.text().includes("Vue Global Error")) errors.push(msg.text());
    });
    await page.goto(process.env.ORCH_BASE_URL || "http://127.0.0.1:1443", {waitUntil:"domcontentloaded", timeout:45000});
    await page.locator(".sidebar-item-main").click();
    const nav = page.locator(".sidebar-subitem").filter({hasText: "OpenCode"});
    if (!await nav.isVisible()) await page.locator(".sidebar-item-caret").click();
    await nav.click();
    await page.locator(".dash-agent-model-trigger").click();
    const rows = page.locator(".dash-agent-model-row-id");
    await rows.filter({hasText:"studio/mock-code"}).click();
    await page.keyboard.press("Escape");
    await page.locator(".dash-agent-model-trigger").filter({hasText:"studio"}).waitFor();
    const input = page.locator(".dash-chat-input");
    await input.fill("OpenCode 独立窗口回归");
    await page.locator(".dash-chat-send-btn").click();
    await page.getByText(/「opencode」.*studio\/mock-code.*收到/).first().waitFor();
    await page.locator(".sidebar-item-main").click();
    await page.locator(".orch-mode-option").filter({hasText:"自由协同"}).click();
    await input.fill("@cc");
    await page.locator(".dash-mention-item").filter({hasText:"@claude"}).click();
    assert.match(await input.inputValue(), /^@claude\s/);
    await input.fill("@openc");
    await page.locator(".dash-mention-item").filter({hasText:"@opencode"}).click();
    assert.match(await input.inputValue(), /^@opencode\s/);
    await input.fill("");
    await page.locator("button.sidebar-item").filter({hasText:"智能体"}).click();
    await page.locator(".dash-agent-card").filter({hasText:"@opencode"}).waitFor();
    await page.locator('[title="进入系统设置"]').click();
    const option = page.locator(".sys-backend-card").filter({hasText:"OpenCode"});
    await option.click();
    await page.locator(".opencode-connection").getByText(/已检测到 OpenCode/).waitFor();
    assert.equal(await option.getAttribute("aria-checked"),"true");
    await page.locator(".opencode-connection").getByText("刷新状态").click();
    await page.locator(".opencode-connection").getByText(/opencode-workspace/).waitFor();
    assert.deepEqual(errors, []);
    console.log("OpenCode window, provider choice, chat, mention, workshop and settings passed.");
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
