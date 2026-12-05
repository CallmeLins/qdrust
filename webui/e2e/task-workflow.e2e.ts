import { expect, test } from "./server";

test("import a HAR, run its task and inspect the result", async ({ page, serverUrl }) => {
  await page.addInitScript(() => localStorage.setItem("qdrust.locale", "en-US"));
  await page.goto(serverUrl);
  await page.getByRole("button", { name: "First time? Initialize admin" }).click();
  await page.getByLabel("Username").fill("browser-admin");
  await page.getByLabel("Password", { exact: true }).fill("e2e-local-account-password");
  await page.getByRole("button", { name: "Create admin" }).click();

  const templateName = "Browser HAR smoke";
  const taskName = "Browser task smoke";
  const target = new URL("/health", page.url()).href;
  const har = { log: { version: "1.2", creator: { name: "QD", version: "1" }, entries: [{
    checked: true,
    request: { method: "GET", url: target, headers: [], cookies: [] },
    success_asserts: [{ re: "200", from: "status" }],
  }] } };
  await page.getByRole("link", { name: "Templates", exact: true }).click();
  await page.getByRole("button", { name: "Import from file" }).click();
  await page.locator('.modal-har input[type="file"]').setInputFiles({
    name: "browser-smoke.har", mimeType: "application/json", buffer: Buffer.from(JSON.stringify(har)),
  });
  await expect(page.getByLabel("Template name")).toHaveValue("browser-smoke");
  await page.getByLabel("Template name").fill(templateName);
  await page.locator(".modal-har").getByRole("button", { name: "Save", exact: true }).click();
  const templateRow = page.getByRole("row").filter({ hasText: templateName });
  await templateRow.getByRole("button", { name: "New task" }).click();
  const taskForm = page.getByRole("dialog", { name: "New task" });
  await expect(taskForm.getByLabel("Task name")).toHaveValue(templateName);
  await taskForm.getByLabel("Task name").fill(taskName);
  await taskForm.getByRole("button", { name: "Create task", exact: true }).click();
  await expect(taskForm).toBeHidden();
  await page.getByRole("link", { name: "Tasks", exact: true }).click();

  const taskRow = page.getByRole("row").filter({ hasText: taskName });
  await taskRow.getByTitle("Run now", { exact: true }).click();
  const step = page.locator(".toast-steps li").filter({ hasText: target });
  await expect(step).toContainText("HTTP 200", { timeout: 15_000 });
  await expect(page.getByText("Run succeeded", { exact: true })).toBeVisible();
  await page.locator(".toast-stack").getByRole("button", { name: "View run history" }).click();
  await expect(page.getByRole("heading", { name: "Run history" })).toBeVisible();
  await expect(page.getByRole("row").filter({ hasText: "HTTP 200" })).toBeVisible();
});
