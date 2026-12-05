import { spawn } from "node:child_process";
import { once } from "node:events";
import { cp, mkdtemp, realpath, rm, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { test as base, expect } from "@playwright/test";

export const test = base.extend<{ serverUrl: string }>({
  serverUrl: async ({}, use) => {
    const root = fileURLToPath(new URL("../../", import.meta.url));
    const target = await realpath(process.env.CARGO_TARGET_DIR ?? join(root, "target"));
    const exe = join(target, "debug", process.platform === "win32" ? "qdrust-server.exe" : "qdrust-server");
    const cwd = await mkdtemp(join(target, "browser-e2e-"));
    try {
      await cp(join(root, "webui", "dist"), join(cwd, "webui", "dist"), { recursive: true });
      await writeFile(join(cwd, ".env"), "");
      const server = spawn(exe, [], {
        cwd,
        env: {
          ...(process.platform === "win32" ? { SystemRoot: process.env.SystemRoot } : {}),
          BIND: "127.0.0.1",
          PORT: "0",
          DATABASE_URL: "sqlite::memory:",
          DATABASE_MAX_CONNECTIONS: "1",
          QDRUST_LOCAL_LOGIN_ENABLED: "true",
          QDRUST_ALLOW_PRIVATE_NETWORK: "true",
          RUST_LOG: "qdrust_server=info",
          NO_COLOR: "1",
        },
        stdio: ["ignore", "pipe", "pipe"],
        windowsHide: true,
      });
      let logs = "";
      server.stdout.on("data", (data: Buffer) => { logs += data.toString(); });
      server.stderr.on("data", (data: Buffer) => { logs += data.toString(); });
      const closed = once(server, "close");
      void closed.catch(() => {});
      try {
        const address = await Promise.race([
          expect.poll(() => logs.match(/qdrust started.*?address=(127\.0\.0\.1:\d+)/)?.[1], {
            message: "qdrust did not start; build the server and WebUI before running E2E",
            timeout: 10_000,
          }).toBeTruthy().then(() => logs.match(/qdrust started.*?address=(127\.0\.0\.1:\d+)/)?.[1]),
          closed.then(() => { throw new Error(`qdrust exited before becoming ready:\n${logs}`); }),
        ]);
        await use(`http://${address}`);
      } finally {
        server.kill();
        await closed.catch(() => {});
      }
    } finally {
      const resolved = await realpath(cwd);
      if (dirname(resolved) === target) await rm(resolved, { recursive: true, force: true });
    }
  },
});

export { expect };
