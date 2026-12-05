# Operations & Release

> 返回 [README](../README.md)

运行期维护（SQLite 备份 / 恢复）与发布门禁清单。升级与回滚的完整操作步骤见 [部署 · 更新](deployment.md#更新)。

## 数据库备份与恢复

Run these commands while the server is stopped, or against a consistent SQLite snapshot:

```powershell
pwsh -File scripts/backup-db.ps1 -Database data/qdrust.db -Output backups/qdrust-$(Get-Date -Format yyyyMMdd-HHmmss).db
pwsh -File scripts/restore-db.ps1 -Backup backups/qdrust-20260818-120000.db -Database data/qdrust.db
```

After restore, start the server and verify `/ready`. The migration runner is forward-only, so rolling back only the image without restoring the database is not supported — take a backup before upgrading the image.

For a portable copy that does not depend on the SQLite file, the admin page has **Backup / Restore** (`GET /api/v1/admin/backup`, `POST /api/v1/admin/restore`). The export reads every table from one database snapshot. The importer checks the required table list and row structure before writing, then replaces all tables in one transaction. Tables added since the original backup format may be absent; they come back empty. This is a full-database replacement, not a merge. Restore during a maintenance window with other writers stopped, and keep the current database backup until the restore is verified.

Release tags matching `v*` publish `linux/amd64` and `linux/arm64` images to GHCR with provenance and SBOM attestations. CI rejects images with known fixed HIGH or CRITICAL vulnerabilities.

## 数据库迁移

Migrations live in `migrations/` (SQLite) and `migrations-mysql/` (MySQL), and sqlx records
a sha384 checksum of every file it applies in `_sqlx_migrations`. A file whose bytes change
after it has been applied makes that deployment refuse to start:

```
Error: migration 202609060001 was previously applied but has been modified
```

Nothing relaxes that check at runtime, so **a migration is frozen the moment a release tag
contains it**: change the schema with a new dated file, never by editing or deleting an
existing one. Comments are content too — a stale doc path in a migration header is not worth
breaking every upgrade, and a docs reshuffle that rewrites one in place is enough to do it
(202609060001 shipped in v0.1.10 through v0.1.12, so editing its header comment would have
broken all three).

For the same reason `.gitattributes` pins `*.sql` to `text eol=lf`: the working copy, a fresh
clone, and the Linux image build must hash identical bytes, and `core.autocrlf=true` would
otherwise materialise CRLF on Windows and give one migration two different checksums.

`python3 scripts/check-migrations.py` enforces this against the newest `v*` tag and runs in CI.
To repair a released migration that was edited by mistake, restore the bytes it shipped with
(`git checkout <tag> -- <path>`); rewriting the stored checksum instead only unblocks the one
machine that was patched and leaves every other deployment failing.

## 服务被杀之后：正在跑的任务怎么办

不需要人工干预。运行中的 run 会带一个租约（`runs.lease_owner` + `runs.lease_expires_at`，默认 5 分钟），进程死了租约就没人续期：

- **租约到期后自动回收**：调度器每 30 秒扫一次，把过期租约的 run 放回 `pending`（若此前请求过取消，则直接标为 `cancelled`），随后由任意一个 worker 重新领取并**重新执行**——这条 run 不会停在 `running` 状态上。
- **不需要重启才能恢复**：回收逻辑不依赖任何进程内状态，claim 本身也把「过期租约」当成可领取，所以同一个进程里的其它 worker 也会接走它。
- **旧 worker 不能覆盖新结果**：每次领取生成独立租约标识；重新领取会清掉旧尝试的步骤，只有当前持有者能写入新步骤和最终结果。
- **外部操作可能重复**：恢复会从头重跑，无法撤回已发出的 HTTP 请求。`retry_count=0` 只关闭失败后的定时重试，不会关闭过期租约恢复。下单等非幂等操作应使用目标 API 支持的幂等键，或不要用自动化任务执行。

## 发布检查清单

### 本地门禁

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace --all-targets`
- `python scripts/check-migrations.py`
- `npm --prefix webui ci`
- `npm --prefix webui run generate:api`
- `npm --prefix webui run lint`
- `npm --prefix webui run test`
- `npm --prefix webui run build`
- Build the Docker image and verify `/health`, `/ready`, and `/`.
- Back up the deployment database before replacing an existing image.

### 浏览器验收

Chromium 主流程已接入 CI：初始化管理员、导入 HAR、创建并执行任务、查看步骤和运行历史。可以在本地使用隔离的内存 SQLite 重跑：

```powershell
cargo build --locked --bin qdrust-server
npm --prefix webui run build
npm --prefix webui exec -- playwright install chromium
npm --prefix webui run test:e2e
```

其余人工检查：

- Initialize the first administrator and sign out/in.
- Import and edit a representative legacy QD HAR.
- Create a task, run it immediately, inspect steps, and cancel an active run.
- Publish and copy a public template.
- Create a plugin, Webhook channel, and notification action.
- Repeat the main workflow at desktop and mobile widths.
- Verify a second user cannot access the first user's resources.

### 发布门禁

- Bump the version with `python scripts/bump-version.py <x.y.z>` (updates the
  workspace version, the WebUI package, the OpenAPI document, and both
  lockfiles in one step) and commit before tagging.
- Push an immutable `vMAJOR.MINOR.PATCH` tag only after all gates pass.
- Confirm the GHCR manifest contains amd64 and arm64 images.
- Confirm provenance and SBOM attestations exist.
- Confirm Trivy reports no fixed HIGH or CRITICAL vulnerabilities.
- Install into an empty data volume, then exercise backup, upgrade, restore, and rollback.
