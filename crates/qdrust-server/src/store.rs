use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use chrono::{TimeZone, Utc};
use sqlx::{
    Acquire, Column, Executor, MySql, MySqlPool, Row, Sqlite, SqlitePool,
    mysql::{MySqlConnectOptions, MySqlPoolOptions, MySqlRow},
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow},
};

use crate::auth::{new_token, token_hash};
use crate::model::{
    AdminUserUpdate, ApiToken, AuthenticatedSession, BatchTaskOperation, CreateApiToken,
    CreateNotificationAction, CreateNotificationChannel, CreatePluginManifest, CreatePushRequest,
    CreateTask, CreateTemplate, CreateTemplateSubscription, DecidePushRequest, ExternalIdentity,
    ExternalIdentityClaim, ExternalLoginResolution, ImportQdHarTemplate, IssuedApiToken,
    IssuedSession, MetricsSnapshot, NotificationAction, NotificationChannel,
    NotificationDefaultTemplate, NotificationDelivery, NotificationDeliveryRecord, OidcLoginState,
    PluginManifest, PushRequest, Run, RunCalendarDay, RunStep, SetSiteSetting, SiteSetting, Task,
    Template, TemplateImport, TemplateSubscription, TotpChallenge, UpdateNotificationAction,
    UpdateNotificationChannel, UpdatePluginManifest, UpdateQdHarTemplate, UpdateTask,
    UpdateTemplate, UpdateTemplateSubscription, User, UserCredentials, UserTotp,
};
use qdrust_core::{
    plugin::NotepadSlot,
    qd_har::QdHar,
    template::{Step, TEMPLATE_SCHEMA_VERSION, TemplateDefinition},
};

static SQLITE_MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");
static MYSQL_MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations-mysql");

/// Sentinel `password_hash` written to externally-provisioned users (OIDC /
/// Header). It keeps the `users.password_hash` column NON-NULL so the local
/// credential path is untouched, yet any local password attempt against it
/// fails. `verify_password` returns false for hashes it cannot parse, so this
/// literal (an argon2-looking but unusable value) guarantees local login can
/// never succeed for a pure-external user. It is never used for real hashing.
const UNUSABLE_PASSWORD_HASH: &str =
    "$argon2id$v=19$m=0,t=0,p=0$unusable-sentinel$unusable-sentinel-external-user";

#[derive(Clone, Copy)]
pub struct RunCompletion<'a> {
    pub http_status: Option<u16>,
    pub error: Option<&'a str>,
    pub log: Option<&'a str>,
    pub failure_trace: Option<&'a str>,
}

pub const DELIVERY_RETRY_BACKOFF_SECS: [i64; 4] = [60, 300, 900, 3600];
pub const DELIVERY_RETRY_LEASE_SECS: i64 = 300;

/// Every table a backup carries, parents before children.
///
/// One list for both halves of a restore, because they used to be two and
/// drifted: the exporter wrote twelve tables and the importer cleared exactly
/// those twelve, so every table added since — notepads, api tokens, external
/// identities, the notification defaults — was neither saved nor, on restore,
/// cleared. A restore would then reinsert accounts over rows that still
/// pointed at the previous ones, which nothing repairs on MySQL because the
/// migrations there declare no foreign keys for it to cascade through.
///
/// The order is a topological sort of the foreign keys: `tasks.template_id` is
/// the one `ON DELETE RESTRICT` in the schema, so tasks load after templates
/// and are cleared before them. `import_data` walks this list forwards after
/// clearing it backwards, which is a valid clear order for any arrangement of
/// children. `backup_covers_every_table` in the tests fails when a migration
/// adds a table and forgets this list.
const BACKUP_TABLES: [&str; 23] = [
    "users",
    "sessions",
    "totp_login_challenges",
    "plugins",
    "api_tokens",
    "external_identities",
    "notepads",
    "notification_default_templates",
    "email_verification_tokens",
    "password_reset_tokens",
    "site_settings",
    "oidc_login_states",
    "templates",
    "tasks",
    "runs",
    "run_steps",
    "notification_deliveries",
    "notification_channels",
    "notification_actions",
    "template_subscriptions",
    "template_imports",
    "push_requests",
    "audit_logs",
];

const LEGACY_BACKUP_TABLES: [&str; 12] = [
    "users",
    "sessions",
    "templates",
    "tasks",
    "runs",
    "run_steps",
    "notification_channels",
    "notification_actions",
    "plugins",
    "site_settings",
    "template_subscriptions",
    "push_requests",
];

/// `INSERT INTO \`table\`(\`a\`,\`b\`) VALUES(?,?)` for a restore.
///
/// Identifiers are quoted because they come from the schema rather than from
/// this file, and two of them are MySQL reserved words: `runs.trigger` and
/// `site_settings.key`. Unquoted they make a restore a syntax error on MySQL
/// while SQLite parses them happily as column names, so no SQLite test can see
/// the difference — which is exactly why the quoting is built and asserted here
/// instead of being left to the integration path. Backticks are SQLite's
/// MySQL-compatibility spelling, so one statement serves both backends, as
/// `RUN_FIELDS` already does for `trigger`.
fn insert_statement(table: &str, columns: &[String]) -> String {
    let column_list = columns
        .iter()
        .map(|column| format!("`{column}`"))
        .collect::<Vec<_>>()
        .join(",");
    let placeholders = columns.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    format!("INSERT INTO `{table}`({column_list}) VALUES({placeholders})")
}

fn sqlite_options(url: &str) -> Result<SqliteConnectOptions> {
    Ok(SqliteConnectOptions::from_str(url)?
        .create_if_missing(true)
        .foreign_keys(true)
        // Several runs may now write at once (`SCHEDULER_WORKERS`). SQLite
        // serialises writers, so a write can find the database busy and has to
        // wait; the 5s default was chosen for the single-writer use this had
        // before, and the failure mode when it is exceeded is a *dropped* step
        // row (those writes are best-effort) rather than an error anyone sees —
        // silently missing steps in a run history are worse than a slower write.
        .busy_timeout(Duration::from_secs(15))
        .journal_mode(SqliteJournalMode::Wal))
}

fn mysql_options(url: &str) -> Result<MySqlConnectOptions> {
    Ok(MySqlConnectOptions::from_str(url)?)
}

/// The MySQL side of the two SQLite guards below: nothing to check, and nothing
/// to probe.
///
/// What those guards exist for is specific to a file-backed database. A process
/// that cannot write its own database file starts up, passes `/ready`, serves
/// reads, and rejects the first INSERT — because SQLite is content to open a
/// database read-only and only finds out at the write. MySQL says "Access
/// denied" when the connection is made, so that mistake cannot arrive silently.
fn no_preflight(_url: &str) -> Result<()> {
    Ok(())
}

async fn no_write_probe(_pool: &MySqlPool) -> Result<()> {
    Ok(())
}

fn sqlite_username_cmp() -> &'static str {
    "username = ? COLLATE NOCASE"
}

fn mysql_username_cmp() -> &'static str {
    "username = ?"
}

/// Filter for [`Store::search_runs_for_owner`] — the aggregated run log.
///
/// Every field is optional so the WebUI can start from "all runs, newest
/// first" and narrow down to "failed runs of this task".
#[derive(Debug, Clone)]
pub struct RunFilter {
    /// Restrict to one run status (`succeeded`, `failed`, `running`, ...).
    pub status: Option<String>,
    /// Restrict to one task.
    pub task_id: Option<i64>,
    /// Lower bound on `created_at`, inclusive. Used by the WebUI's calendar:
    /// clicking a day asks for that day's runs only.
    pub from: Option<i64>,
    /// Upper bound on `created_at`, exclusive.
    pub to: Option<i64>,
    /// Keyset pagination: return only runs older than this run id.
    pub before_id: Option<i64>,
    /// Upper bound on returned rows, clamped to `1..=500`.
    pub limit: i64,
}

impl Default for RunFilter {
    /// An unfiltered page. Not derived, because `limit: 0` would clamp to 1 and
    /// silently starve every caller that forgets to set it.
    fn default() -> Self {
        Self {
            status: None,
            task_id: None,
            from: None,
            to: None,
            before_id: None,
            limit: 100,
        }
    }
}

/// One notepad row as stored: the slot, its raw content, and when it last
/// changed. `content` is `Option` because `NULL` and `''` are different states
/// in this table (see the `202610080001_notepads` migration) and the template
/// side depends on the difference.
///
/// This is the row, not what the API renders: the notepad page wants a preview
/// and a size, both of which the API layer derives from `content`. Keeping the
/// raw value here leaves the query one plain `SELECT`, with no dialect-specific
/// substring or length function to keep in sync across SQLite and MySQL.
#[derive(Debug, Clone)]
pub struct NotepadRow {
    pub notepad_id: i64,
    pub content: Option<String>,
    pub updated_at: i64,
}

macro_rules! define_store {
    ($module:ident, $db:ty, $pool:ty, $pool_options:ty, $options_builder:path, $migrator:expr,
     $row:ty, $last_id_sql:expr, $username_cmp:path, $setting_upsert:expr, $notepad_upsert:expr,
     $notification_default_upsert:expr, $preflight:path, $write_probe:path) => {
        #[allow(clippy::all)]
        pub mod $module {
            use super::*;

            #[derive(Clone)]
            pub struct Store {
                pub(crate) pool: $pool,
            }

            impl Store {
                pub async fn connect(
                    url: &str,
                    min_connections: u32,
                    max_connections: u32,
                ) -> Result<Self> {
                    Self::connect_with_timeouts(
                        url,
                        min_connections,
                        max_connections,
                        Duration::from_secs(30),
                        Duration::from_secs(600),
                    )
                    .await
                }

                pub async fn connect_with_timeouts(
                    url: &str,
                    min_connections: u32,
                    max_connections: u32,
                    acquire_timeout: Duration,
                    idle_timeout: Duration,
                ) -> Result<Self> {
                    $preflight(url)?;
                    let options = $options_builder(url)?;
                    let pool = <$pool_options>::new()
                        .min_connections(min_connections)
                        .max_connections(max_connections)
                        .acquire_timeout(acquire_timeout)
                        .idle_timeout(idle_timeout)
                        .connect_with(options)
                        .await?;
                    // Before the migrator, because a database that cannot be
                    // written must not be reported as a migration problem: it
                    // has to be named as what it is, at the point where the
                    // operator can still fix the mount.
                    $write_probe(&pool).await?;
                    let store = Self { pool };
                    $migrator.run(&store.pool).await?;
                    Ok(store)
                }

                async fn last_insert_id(
                    &self,
                    conn: &mut <$db as sqlx::Database>::Connection,
                ) -> Result<i64> {
                    Ok(sqlx::query_scalar($last_id_sql).fetch_one(conn).await?)
                }

    pub async fn ready(&self) -> Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    pub async fn create_user(
        &self,
        username: &str,
        password_hash: &str,
        role: &str,
    ) -> Result<User> {
        validate_username(username)?;
        ensure!(
            password_hash.starts_with("$argon2id$"),
            "invalid password hash"
        );
        ensure!(matches!(role, "admin" | "user"), "invalid user role");
        let now = Utc::now().timestamp();
        let mut conn = self.pool.acquire().await?;
        sqlx::query(
            "INSERT INTO users(username, password_hash, role, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(username.trim())
        .bind(password_hash)
        .bind(role)
        .bind(now)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_user(id)
            .await?
            .context("created user disappeared")
    }

    pub async fn create_first_admin(
        &self,
        username: &str,
        password_hash: &str,
    ) -> Result<Option<User>> {
        validate_username(username)?;
        ensure!(
            password_hash.starts_with("$argon2id$"),
            "invalid password hash"
        );
        let mut transaction = self.pool.begin().await?;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&mut *transaction)
            .await?;
        if count != 0 {
            transaction.rollback().await?;
            return Ok(None);
        }
        let now = Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO users(username,password_hash,role,created_at,updated_at)
             VALUES (?,?,'admin',?,?)",
        )
        .bind(username.trim())
        .bind(password_hash)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await?;
        let id = self.last_insert_id(&mut *transaction).await?;
        transaction.commit().await?;
        self.get_user(id).await
    }

    pub async fn get_user(&self, id: i64) -> Result<Option<User>> {
        let row = sqlx::query(&format!("{USER_FIELDS} WHERE id = ?"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(user_from_row).transpose()
    }

    pub async fn credentials_by_username(&self, username: &str) -> Result<Option<UserCredentials>> {
        let row = sqlx::query(&format!(
            "SELECT id,username,password_hash,role,disabled,avatar_id,email,email_verified,session_version,created_at,updated_at FROM users WHERE {}",
            $username_cmp()
        ))
        .bind(username.trim())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(credentials_from_row).transpose()
    }

    // ---------------------------------------------------------------------
    // External identity login (OIDC / Header Auth). See docs/design/EXTERNAL_IDP_PLAN.md.
    // These are backend-agnostic; the macro generates the same impl for both
    // SQLite and MySQL. Security policy (no email auto-merge, conservative
    // role assignment) lives here so it is unit-testable.
    // ---------------------------------------------------------------------

    /// Look up an `external_identities` row by its (provider, issuer, subject)
    /// mapping key.
    pub async fn external_identity_for(
        &self,
        provider: &str,
        issuer: &str,
        subject: &str,
    ) -> Result<Option<ExternalIdentity>> {
        let row = sqlx::query(
            "SELECT id, user_id, provider, issuer, subject, email, created_at, last_login_at
             FROM external_identities
             WHERE provider = ? AND issuer = ? AND subject = ?",
        )
        .bind(provider.trim())
        .bind(issuer.trim())
        .bind(subject)
        .fetch_optional(&self.pool)
        .await?;
        row.map(external_identity_from_row).transpose()
    }

    /// Find an existing local user by email. Email is stored trimmed and
    /// lowercased by `set_user_email`, so lookups compare the same way.
    async fn user_id_by_email(&self, email: &str) -> Result<Option<i64>> {
        let normalized = email.trim().to_lowercase();
        if normalized.is_empty() {
            return Ok(None);
        }
        Ok(sqlx::query_scalar(
            "SELECT id FROM users WHERE email = ? LIMIT 1",
        )
        .bind(&normalized)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Map an external identity claim to a local user, provisioning a new
    /// `users` row when needed. Encapsulates the conflict policy from
    /// docs/design/EXTERNAL_IDP_PLAN.md §4.3.
    ///
    /// Returns an `ExternalLoginResolution`:
    /// - matched/provisioned user (caller then issues a session), or
    /// - `refusal` with a machine reason: `external_identity_conflict`
    ///   (subject not yet linked, but the claimed email already belongs to a
    ///   different local user -> refuse, never auto-merge), `user_disabled`,
    ///   or `provisioning_disabled`.
    pub async fn resolve_external_identity(
        &self,
        claim: &ExternalIdentityClaim,
        auto_create: bool,
        default_role: &str,
        admin_groups: &[&str],
    ) -> Result<ExternalLoginResolution> {
        ensure!(
            matches!(default_role, "admin" | "user"),
            "invalid default role"
        );

        // 1. Known mapping -> reuse the linked user.
        if let Some(identity) = self
            .external_identity_for(&claim.provider, &claim.issuer, &claim.subject)
            .await?
        {
            let user = match self.get_user(identity.user_id).await? {
                Some(u) => u,
                None => {
                    // Mapping points at a deleted user; treat as first login
                    // (the ON DELETE CASCADE should have removed the row, so
                    // this is defensive only).
                    return self
                        .provision_external_user(
                            claim,
                            auto_create,
                            default_role,
                            admin_groups,
                        )
                        .await;
                }
            };
            if user.disabled {
                return Ok(ExternalLoginResolution {
                    user: None,
                    created: false,
                    refusal: Some("user_disabled".into()),
                });
            }
            // Role is pinned at first login (the "group -> admin" mapping is
            // evaluated only when provisioning). Later changes to the IdP group
            // membership do NOT silently promote/demote an existing external
            // user — an admin must adjust the role explicitly. See
            // docs/design/EXTERNAL_IDP_PLAN.md Phase 2 item 3 ("默认首登写死").
            self.touch_external_identity(identity.id).await?;
            return Ok(ExternalLoginResolution {
                user: Some(user),
                created: false,
                refusal: None,
            });
        }

        // 2. Not yet linked. Refuse to attach an email that already belongs to
        //    another local account (account-takeover guard, docs/design/EXTERNAL_IDP_PLAN.md §4.3).
        if let Some(email) = claim.email.as_deref() {
            if self.user_id_by_email(email).await?.is_some() {
                return Ok(ExternalLoginResolution {
                    user: None,
                    created: false,
                    refusal: Some("external_identity_conflict".into()),
                });
            }
        }

        // 3. No conflict -> provision if allowed, else refuse.
        self.provision_external_user(claim, auto_create, default_role, admin_groups)
            .await
    }

    async fn provision_external_user(
        &self,
        claim: &ExternalIdentityClaim,
        auto_create: bool,
        default_role: &str,
        admin_groups: &[&str],
    ) -> Result<ExternalLoginResolution> {
        if !auto_create {
            return Ok(ExternalLoginResolution {
                user: None,
                created: false,
                refusal: Some("provisioning_disabled".into()),
            });
        }

        let role = if groups_overlap(&claim.groups, admin_groups) {
            "admin"
        } else {
            default_role
        };
        let username = self
            .unique_external_username(claim.username_hint.as_deref(), &claim.subject)
            .await?;
        let email = claim.email.as_deref().map(|e| e.trim().to_lowercase());

        let now = Utc::now().timestamp();
        // Create the user and link its external identity in one transaction so
        // a crash between the two cannot leave an orphan mapping.
        let mut conn = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO users(username, password_hash, role, email, email_verified, created_at, updated_at)
             VALUES (?, ?, ?, ?, 1, ?, ?)",
        )
        .bind(&username)
        .bind(UNUSABLE_PASSWORD_HASH)
        .bind(role)
        .bind(&email)
        .bind(now)
        .bind(now)
        .execute(&mut *conn)
        .await
        .map_err(|err| anyhow!("failed to provision external user: {err}"))?;
        let user_id = self.last_insert_id(&mut conn).await?;
        sqlx::query(
            "INSERT INTO external_identities(user_id, provider, issuer, subject, email, created_at, last_login_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(user_id)
        .bind(claim.provider.trim())
        .bind(claim.issuer.trim())
        .bind(&claim.subject)
        .bind(&email)
        .bind(now)
        .bind(now)
        .execute(&mut *conn)
        .await
        .map_err(|err| anyhow!("failed to link external identity: {err}"))?;
        conn.commit().await?;

        let user = self
            .get_user(user_id)
            .await?
            .context("provisioned user disappeared")?;
        Ok(ExternalLoginResolution {
            user: Some(user),
            created: true,
            refusal: None,
        })
    }

    /// Bump `last_login_at` on an existing external-identity row.
    async fn touch_external_identity(&self, id: i64) -> Result<()> {
        sqlx::query("UPDATE external_identities SET last_login_at=? WHERE id=?")
            .bind(Utc::now().timestamp())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Derive a unique, valid username for an externally-provisioned user.
    /// Prefers `username_hint` (the IdP `preferred_username`), else sanitizes
    /// the subject; appends a numeric suffix until it is free.
    async fn unique_external_username(
        &self,
        username_hint: Option<&str>,
        subject: &str,
    ) -> Result<String> {
        let sanitized: String = username_hint
            .or(Some(subject))
            .unwrap_or("user")
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect::<String>()
            .trim_matches(|c| c == '_' || c == '-')
            .to_string();
        let base = if sanitized.len() >= 3 {
            sanitized[..sanitized.len().min(48)].to_string()
        } else {
            format!("user_{}", if sanitized.is_empty() { "ext".to_string() } else { sanitized })
        };
        if self
            .username_exists(&base)
            .await?
        {
            for suffix in 2..10_000_i32 {
                let candidate = format!("{base}{suffix}");
                if !self.username_exists(&candidate).await? {
                    return Ok(candidate);
                }
            }
            anyhow::bail!("unable to allocate a unique external username");
        }
        Ok(base)
    }

    async fn username_exists(&self, username: &str) -> Result<bool> {
        let found: Option<i64> =
            sqlx::query_scalar(&format!("SELECT id FROM users WHERE {}", $username_cmp()))
                .bind(username)
                .fetch_optional(&self.pool)
                .await?;
        Ok(found.is_some())
    }

    // --- OIDC authorization-state storage (DB fallback; Redis preferred) ---

    /// Persist an OIDC authorization state so a browser callback can be
    /// matched on any replica/restart. State/nonce are stored hashed;
    /// the PKCE verifier is stored encrypted (never plaintext).
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_oidc_login_state(
        &self,
        state_hash: &str,
        nonce_hash: &str,
        pkce_verifier_encrypted: &str,
        redirect_uri: &str,
        expires_at: i64,
    ) -> Result<()> {
        let now = Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO oidc_login_states(state_hash, nonce_hash, pkce_verifier_encrypted, redirect_uri, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(state_hash)
        .bind(nonce_hash)
        .bind(pkce_verifier_encrypted)
        .bind(redirect_uri)
        .bind(now)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Fetch a still-valid OIDC state row, deleting it atomically so a state
    /// can only ever be redeemed once (single-use). Returns None if absent,
    /// expired, or already consumed.
    pub async fn take_oidc_login_state(&self, state_hash: &str) -> Result<Option<OidcLoginState>> {
        let mut transaction = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT state_hash, nonce_hash, pkce_verifier_encrypted, redirect_uri, created_at, expires_at
             FROM oidc_login_states WHERE state_hash = ?",
        )
        .bind(state_hash)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(row) = row else {
            transaction.rollback().await?;
            return Ok(None);
        };
        let state = oidc_login_state_from_row(row)?;
        // Consume regardless (expired or not) to keep the table from filling up
        // with dead single-use entries.
        sqlx::query("DELETE FROM oidc_login_states WHERE state_hash = ?")
            .bind(state_hash)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        if state.expires_at <= Utc::now().timestamp() {
            return Ok(None);
        }
        Ok(Some(state))
    }

    /// Remove expired OIDC state rows (maintenance; run on a schedule).
    pub async fn purge_expired_oidc_login_states(&self) -> Result<u64> {
        Ok(sqlx::query("DELETE FROM oidc_login_states WHERE expires_at <= ?")
            .bind(Utc::now().timestamp())
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    pub async fn create_session(&self, user_id: i64, ttl: Duration) -> Result<IssuedSession> {
        ensure!(!ttl.is_zero(), "session TTL must be positive");
        let credentials = self
            .credentials_by_id(user_id)
            .await?
            .context("user not found")?;
        ensure!(!credentials.user.disabled, "user is disabled");
        let session_token = new_token();
        let csrf_token = new_token();
        let now = Utc::now().timestamp();
        let ttl = i64::try_from(ttl.as_secs()).context("session TTL is too large")?;
        let expires_at = now.checked_add(ttl).context("session expiry overflow")?;
        sqlx::query(
            "INSERT INTO sessions(token_hash,user_id,csrf_token_hash,session_version,created_at,last_seen_at,expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(token_hash(&session_token))
        .bind(user_id)
        .bind(token_hash(&csrf_token))
        .bind(credentials.session_version)
        .bind(now)
        .bind(now)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(IssuedSession {
            session_token,
            csrf_token,
            expires_at,
        })
    }

    pub async fn authenticate_session(
        &self,
        session_token: &str,
    ) -> Result<Option<AuthenticatedSession>> {
        let row = sqlx::query(
            "SELECT u.id,u.username,u.role,u.disabled,u.avatar_id,u.email,u.email_verified,u.created_at,u.updated_at,
                    s.csrf_token_hash,s.expires_at
             FROM sessions s JOIN users u ON u.id=s.user_id
             WHERE s.token_hash=? AND s.expires_at>? AND s.session_version=u.session_version
                   AND u.disabled=0",
        )
        .bind(token_hash(session_token))
        .bind(Utc::now().timestamp())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(authenticated_session_from_row).transpose()
    }

    /// Mint a personal access token. The plaintext is returned once; only its
    /// hash is stored, so a database read cannot recover it.
    pub async fn create_api_token(
        &self,
        user_id: i64,
        input: CreateApiToken,
    ) -> Result<IssuedApiToken> {
        let name = input.name.trim();
        ensure!(!name.is_empty(), "token name is required");
        ensure!(name.chars().count() <= 128, "token name is too long");
        if let Some(days) = input.expires_in_days {
            ensure!(days > 0, "expires_in_days must be positive");
        }
        // `qd_` marks the string as a qdrust token, so it can be spotted in a
        // log or a config file rather than looking like any other hex blob.
        let token = format!("qd_{}", crate::auth::new_token());
        let now = Utc::now().timestamp();
        let expires_at = input.expires_in_days.map(|days| now + days * 86_400);
        let mut conn = self.pool.acquire().await?;
        sqlx::query(
            "INSERT INTO api_tokens(user_id,name,token_hash,created_at,expires_at) VALUES (?,?,?,?,?)",
        )
        .bind(user_id)
        .bind(name)
        .bind(crate::auth::token_hash(&token))
        .bind(now)
        .bind(expires_at)
        .execute(&mut *conn)
        .await?;
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        Ok(IssuedApiToken {
            token,
            api_token: ApiToken {
                id,
                name: name.to_owned(),
                created_at: now,
                last_used_at: None,
                expires_at,
            },
        })
    }

    pub async fn list_api_tokens(&self, user_id: i64) -> Result<Vec<ApiToken>> {
        let rows = sqlx::query(
            "SELECT id,name,created_at,last_used_at,expires_at FROM api_tokens WHERE user_id=? ORDER BY id DESC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(api_token_from_row).collect()
    }

    pub async fn delete_api_token(&self, id: i64, user_id: i64) -> Result<bool> {
        Ok(sqlx::query("DELETE FROM api_tokens WHERE id=? AND user_id=?")
            .bind(id)
            .bind(user_id)
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }

    /// Resolve a bearer token to the session-shaped identity the handlers use.
    /// A missing, expired or disabled-user token is `None`, exactly like a dead
    /// session. The last-use stamp is best-effort so authentication never fails
    /// because of it.
    pub async fn authenticate_api_token(
        &self,
        token: &str,
    ) -> Result<Option<AuthenticatedSession>> {
        let token_hash = crate::auth::token_hash(token);
        let row = sqlx::query(
            "SELECT u.id,u.username,u.role,u.disabled,u.avatar_id,u.email,u.email_verified,u.created_at,u.updated_at,
                    t.expires_at
             FROM api_tokens t JOIN users u ON u.id=t.user_id
             WHERE t.token_hash=? AND u.disabled=0",
        )
        .bind(&token_hash)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let expires_at: Option<i64> = row.try_get("expires_at")?;
        if expires_at.is_some_and(|at| at <= Utc::now().timestamp()) {
            return Ok(None);
        }
        let session = AuthenticatedSession {
            user: user_from_row(&row)?,
            // A bearer request carries no CSRF cookie, so this hash is never
            // compared; `require_csrf` skips bearer requests instead.
            csrf_token_hash: String::new(),
            expires_at: expires_at.unwrap_or(0),
        };
        let _ = sqlx::query("UPDATE api_tokens SET last_used_at=? WHERE token_hash=?")
            .bind(Utc::now().timestamp())
            .bind(&token_hash)
            .execute(&self.pool)
            .await;
        Ok(Some(session))
    }

    pub async fn revoke_session(&self, session_token: &str) -> Result<bool> {
        Ok(sqlx::query("DELETE FROM sessions WHERE token_hash=?")
            .bind(token_hash(session_token))
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }

    pub async fn revoke_all_sessions(&self, user_id: i64) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("UPDATE users SET session_version=session_version+1,updated_at=? WHERE id=?")
            .bind(Utc::now().timestamp())
            .bind(user_id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM sessions WHERE user_id=?")
            .bind(user_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn change_password(&self, user_id: i64, password_hash: &str) -> Result<bool> {
        ensure!(
            password_hash.starts_with("$argon2id$"),
            "invalid password hash"
        );
        let mut transaction = self.pool.begin().await?;
        let updated = sqlx::query(
            "UPDATE users SET password_hash=?,session_version=session_version+1,updated_at=? WHERE id=? AND disabled=0",
        )
        .bind(password_hash)
        .bind(Utc::now().timestamp())
        .bind(user_id)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
        if updated == 0 {
            transaction.rollback().await?;
            return Ok(false);
        }
        sqlx::query("DELETE FROM sessions WHERE user_id=?")
            .bind(user_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(true)
    }

    /// Change only the selected built-in avatar. Callers validate the id
    /// against [`BUILTIN_AVATAR_IDS`] before reaching this method.
    pub async fn change_avatar(&self, user_id: i64, avatar_id: &str) -> Result<Option<User>> {
        let updated = sqlx::query(
            "UPDATE users SET avatar_id=?,updated_at=? WHERE id=? AND disabled=0",
        )
        .bind(avatar_id)
        .bind(Utc::now().timestamp())
        .bind(user_id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if updated == 0 {
            return Ok(None);
        }
        self.get_user(user_id).await
    }

    pub async fn record_audit(
        &self,
        actor_user_id: Option<i64>,
        action: &str,
        resource_type: Option<&str>,
        resource_id: Option<i64>,
        request_id: Option<&str>,
        details: &serde_json::Value,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO audit_logs(actor_user_id,action,resource_type,resource_id,request_id,details,created_at)
             VALUES (?,?,?,?,?,?,?)",
        )
        .bind(actor_user_id)
        .bind(action)
        .bind(resource_type)
        .bind(resource_id)
        .bind(request_id)
        .bind(serde_json::to_string(details)?)
        .bind(Utc::now().timestamp())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn purge_expired_sessions(&self) -> Result<u64> {
        Ok(sqlx::query("DELETE FROM sessions WHERE expires_at<=?")
            .bind(Utc::now().timestamp())
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    async fn credentials_by_id(&self, id: i64) -> Result<Option<UserCredentials>> {
        let row = sqlx::query(
            "SELECT id,username,password_hash,role,disabled,avatar_id,email,email_verified,session_version,created_at,updated_at
             FROM users WHERE id=?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(credentials_from_row).transpose()
    }

    pub async fn create(&self, input: CreateTask) -> Result<Task> {
        self.create_with_owner(None, input).await
    }

    pub async fn create_for_owner(&self, owner_id: i64, input: CreateTask) -> Result<Task> {
        self.create_with_owner(Some(owner_id), input).await
    }

    /// Resolve the `(method, url)` pair stored on a task row.
    ///
    /// A task bound to a template never executes these fields — the scheduler
    /// replays the template instead — so the pair is mirrored from the
    /// template's first request. That is what lets the WebUI stop asking for a
    /// request it would only ignore, while the values stay meaningful in task
    /// listings and for API clients that still create plain tasks. An unbound
    /// task keeps the caller's request; `current` is the row's existing pair,
    /// used when an update omits both.
    ///
    /// The template is looked up through the caller's owner, and that lookup
    /// runs **before** the caller-supplied URL is considered. A bound task
    /// executes the template, so the URL is only the listing mirror: letting it
    /// short-circuit the lookup would let a task reference — and then run —
    /// another user's template by simply sending any URL alongside the id.
    async fn resolve_task_request(
        &self,
        owner_id: Option<i64>,
        template_id: Option<i64>,
        requested_method: Option<&str>,
        requested_url: Option<&str>,
        current: Option<(&str, &str)>,
    ) -> Result<(String, String)> {
        // Owner-scoped whenever the caller has an owner; the owner-less path is
        // the internal/test one and keeps the unscoped lookup. A foreign id is
        // reported as "not found" so the error cannot confirm it exists.
        let template = match template_id {
            Some(template_id) => Some(
                match owner_id {
                    Some(owner_id) => self.get_template_for_owner(template_id, owner_id).await?,
                    None => self.get_template(template_id).await?,
                }
                .with_context(|| format!("template {template_id} not found"))?,
            ),
            None => None,
        };
        if let Some(url) = requested_url.map(str::trim).filter(|url| !url.is_empty()) {
            return Ok((
                requested_method.unwrap_or("GET").to_uppercase(),
                url.to_owned(),
            ));
        }
        if let Some(template) = &template {
            if let Some(mirrored) = template_mirror_request(template) {
                return Ok(mirrored);
            }
        }
        match current {
            Some((method, url)) => Ok((
                requested_method.unwrap_or(method).to_uppercase(),
                url.to_owned(),
            )),
            None if template.is_some() => Err(anyhow!(
                "the bound template has no request to mirror, set the task URL explicitly"
            )),
            None => Err(anyhow!("task URL is required when no template is bound")),
        }
    }

    async fn create_with_owner(&self, owner_id: Option<i64>, input: CreateTask) -> Result<Task> {
        let template_id = input.template_id;
        let (method, url) = self
            .resolve_task_request(owner_id, template_id, input.method.as_deref(), Some(&input.url), None)
            .await?;
        // A bound task's URL is only a mirror of the template, so a URL that
        // would not parse on its own (e.g. an `api://util/...` step with
        // `{{var}}` in the query) must not block creation.
        validate(
            &input.name,
            &input.cron,
            template_id.is_none().then_some(url.as_str()),
            input.timezone.as_deref(),
        )?;
        let now = Utc::now().timestamp();
        let proxy = normalize_proxy(input.proxy)?;
        let mut conn = self.pool.acquire().await?;
        sqlx::query(
            "INSERT INTO tasks(name, cron, method, url, headers, body, disabled, created_at, updated_at, owner_id, template_id, grp, timeout_seconds, retry_count, retry_interval_seconds, priority, timezone, random_delay_max_seconds, variables, proxy)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(input.name)
        .bind(input.cron)
        .bind(method)
        .bind(url)
        .bind(serde_json::to_string(&input.headers)?)
        .bind(input.body)
        .bind(input.disabled)
        .bind(now)
        .bind(now)
        .bind(owner_id)
        .bind(input.template_id)
        .bind(input.grp.as_deref())
        .bind(input.timeout_seconds)
        .bind(input.retry_count)
        .bind(input.retry_interval_seconds)
        .bind(input.priority.unwrap_or(0))
        .bind(input.timezone.as_deref())
        .bind(input.random_delay_max_seconds.unwrap_or(0))
        .bind(input.variables.map(|v| v.to_string()))
        .bind(proxy)
        .execute(&mut *conn)
        .await?;
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get(id)
            .await?
            .context("created task disappeared")
    }

    pub async fn list(&self) -> Result<Vec<Task>> {
        // The scheduler tick scans this list to find due tasks; a defined order
        // makes the same set of due tasks fire in the same order every tick
        // instead of whatever the storage engine happens to hand back.
        let rows = sqlx::query(&format!("{TASK_FIELDS} ORDER BY id"))
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(task_from_row).collect()
    }

    pub async fn list_for_owner(&self, owner_id: i64) -> Result<Vec<Task>> {
        let rows = sqlx::query(&format!("{TASK_FIELDS} WHERE owner_id = ? ORDER BY id"))
            .bind(owner_id)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(task_from_row).collect()
    }

    pub async fn list_for_owner_with_group(
        &self,
        owner_id: i64,
        grp: Option<&str>,
    ) -> Result<Vec<Task>> {
        let mut statement = TASK_FIELDS.to_string();
        if grp.is_some() {
            statement.push_str(" WHERE owner_id=? AND grp=?");
        } else {
            statement.push_str(" WHERE owner_id=?");
        }
        // Newest first inside each group, so the task just added is the one at
        // the top — the order every other list here uses (runs, push requests,
        // templates). Ascending-by-id was the odd one out and read as "why is
        // my new task at the bottom" (issue #25).
        statement.push_str(" ORDER BY grp, id DESC");
        let mut query = sqlx::query(&statement).bind(owner_id);
        if let Some(grp) = grp {
            query = query.bind(grp);
        }
        let rows = query.fetch_all(&self.pool).await?;
        rows.into_iter().map(task_from_row).collect()
    }

    pub async fn get(&self, id: i64) -> Result<Option<Task>> {
        let row = sqlx::query(&format!("{TASK_FIELDS} WHERE id = ?"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(task_from_row).transpose()
    }

    pub async fn get_for_owner(&self, id: i64, owner_id: i64) -> Result<Option<Task>> {
        let row = sqlx::query(&format!("{TASK_FIELDS} WHERE id = ? AND owner_id = ?"))
            .bind(id)
            .bind(owner_id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(task_from_row).transpose()
    }

    pub async fn update(&self, id: i64, input: UpdateTask) -> Result<Option<Task>> {
        self.update_for_optional_owner(id, None, input).await
    }

    pub async fn update_for_owner(
        &self,
        id: i64,
        owner_id: i64,
        input: UpdateTask,
    ) -> Result<Option<Task>> {
        self.update_for_optional_owner(id, Some(owner_id), input)
            .await
    }

    async fn update_for_optional_owner(
        &self,
        id: i64,
        owner_id: Option<i64>,
        input: UpdateTask,
    ) -> Result<Option<Task>> {
        let current = match owner_id {
            Some(owner_id) => self.get_for_owner(id, owner_id).await?,
            None => self.get(id).await?,
        };
        let Some(current) = current else {
            return Ok(None);
        };
        let template_id = input.template_id.or(current.template_id);
        let (method, url) = self
            .resolve_task_request(
                owner_id,
                template_id,
                input.method.as_deref(),
                input.url.as_deref(),
                Some((current.method.as_str(), current.url.as_str())),
            )
            .await?;
        let name = input.name.unwrap_or(current.name);
        let cron = input.cron.unwrap_or(current.cron);
        validate(
            &name,
            &cron,
            template_id.is_none().then_some(url.as_str()),
            input.timezone.as_ref().and_then(|tz| tz.as_deref()),
        )?;
        let headers = input
            .headers
            .map(serde_json::Value::Object)
            .unwrap_or(current.headers);
        let grp = match input.grp {
            Some(grp) => grp,
            None => current.grp,
        };
        // Absent keeps the stored proxy, a present-but-blank address removes it:
        // the edit form always sends the field, so it has to be able to say
        // "none" — the same rule `timezone` follows.
        let proxy = match input.proxy {
            Some(proxy) => normalize_proxy(Some(proxy))?,
            None => current.proxy,
        };
        sqlx::query(
            "UPDATE tasks SET name=?, cron=?, method=?, url=?, headers=?, body=?, disabled=?, template_id=?, grp=?, timeout_seconds=?, retry_count=?, retry_interval_seconds=?, priority=?, timezone=?, random_delay_max_seconds=?, variables=?, proxy=?, updated_at=? WHERE id=?",
        )
        .bind(name)
        .bind(cron)
        .bind(method)
        .bind(url)
        .bind(serde_json::to_string(&headers)?)
        .bind(input.body.or(current.body))
        .bind(input.disabled.unwrap_or(current.disabled))
        .bind(template_id)
        .bind(grp.as_deref())
        .bind(merge_optional(input.timeout_seconds, current.timeout_seconds))
        .bind(merge_optional(input.retry_count, current.retry_count))
        .bind(merge_optional(input.retry_interval_seconds, current.retry_interval_seconds))
        .bind(merge_optional(input.priority, current.priority).unwrap_or(0))
        .bind(merge_optional(input.timezone, current.timezone).as_deref())
        .bind(merge_optional(input.random_delay_max_seconds, current.random_delay_max_seconds).unwrap_or(0))
        .bind(
            merge_optional(input.variables, current.variables)
                .map(|v| v.to_string()),
        )
        .bind(proxy)
        .bind(Utc::now().timestamp())
        .bind(id)
        .execute(&self.pool)
        .await?;
        self.get(id).await
    }

    /// Delete a task and everything hanging off it.
    ///
    /// SQLite would reach `runs`, `run_steps` and `notification_actions`
    /// through `ON DELETE CASCADE`; MySQL carries no foreign keys at all, so the
    /// same rows are named here, children first. `owner_id` narrows the lookup,
    /// which means a mismatched owner removes nothing rather than orphans the
    /// children of a task it then fails to delete.
    async fn delete_task_rows(&self, id: i64, owner_id: Option<i64>) -> Result<bool> {
        let mut transaction = self.pool.begin().await?;
        let existing: Option<i64> = match owner_id {
            Some(owner_id) => {
                sqlx::query_scalar("SELECT id FROM tasks WHERE id=? AND owner_id=?")
                    .bind(id)
                    .bind(owner_id)
                    .fetch_optional(&mut *transaction)
                    .await?
            }
            None => {
                sqlx::query_scalar("SELECT id FROM tasks WHERE id=?")
                    .bind(id)
                    .fetch_optional(&mut *transaction)
                    .await?
            }
        };
        let Some(id) = existing else {
            transaction.rollback().await?;
            return Ok(false);
        };
        sqlx::query("DELETE FROM notification_deliveries WHERE task_id=?")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM run_steps WHERE run_id IN (SELECT id FROM runs WHERE task_id=?)")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM runs WHERE task_id=?")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM notification_actions WHERE task_id=?")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        let deleted = sqlx::query("DELETE FROM tasks WHERE id=?")
            .bind(id)
            .execute(&mut *transaction)
            .await?
            .rows_affected()
            > 0;
        transaction.commit().await?;
        Ok(deleted)
    }

    pub async fn delete(&self, id: i64) -> Result<bool> {
        self.delete_task_rows(id, None).await
    }

    pub async fn delete_for_owner(&self, id: i64, owner_id: i64) -> Result<bool> {
        self.delete_task_rows(id, Some(owner_id)).await
    }

    pub async fn record_run(
        &self,
        id: i64,
        status: Option<u16>,
        error: Option<&str>,
    ) -> Result<()> {
        sqlx::query("UPDATE tasks SET last_run_at=?, last_status=?, last_error=? WHERE id=?")
            .bind(Utc::now().timestamp())
            .bind(status.map(i64::from))
            .bind(error)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn start_run(&self, task_id: i64) -> Result<Run> {
        let started_at = Utc::now().timestamp();
        let mut conn = self.pool.acquire().await?;
        sqlx::query(
            "INSERT INTO runs(task_id,status,started_at,created_at,attempt)
             VALUES (?,'running',?,?,1)",
        )
        .bind(task_id)
        .bind(started_at)
        .bind(started_at)
        .execute(&mut *conn)
        .await?;
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_run(id)
            .await?
            .context("created run disappeared")
    }

    pub async fn enqueue_run(&self, task_id: i64) -> Result<Option<Run>> {
        self.enqueue_run_with_trigger(task_id, "manual").await
    }

    /// NOTE: `trigger` is a reserved word in MySQL (8.0+), so every reference to
    /// that column is backtick-quoted. SQLite accepts backtick-quoted identifiers
    /// too, so the same SQL string works on both backends without a dialect
    /// branch. See also `RUN_FIELDS`.
    pub async fn enqueue_run_with_trigger(&self, task_id: i64, trigger: &str) -> Result<Option<Run>> {
        let now = Utc::now().timestamp();
        let mut conn = self.pool.acquire().await?;
        let result = sqlx::query(
            "INSERT INTO runs(task_id,status,created_at,attempt,`trigger`)
             SELECT ?, 'pending', ?, 0, ?
             WHERE NOT EXISTS (
                SELECT 1 FROM runs WHERE task_id=? AND status IN ('pending','leased','running')
             )",
        )
        .bind(task_id)
        .bind(now)
        .bind(trigger)
        .bind(task_id)
        .execute(&mut *conn)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_run(id).await
    }

    /// Enqueue a run that only becomes claimable after `delay_seconds` (QD-style
    /// random delay: the jitter is drawn once at enqueue time and stored in
    /// `run_after`). The one-active-run-per-task guard is preserved.
    pub async fn enqueue_delayed_run(&self, task_id: i64, delay_seconds: i64) -> Result<Option<Run>> {
        let now = Utc::now().timestamp();
        let run_after = now + delay_seconds.max(0);
        let mut conn = self.pool.acquire().await?;
        let result = sqlx::query(
            "INSERT INTO runs(task_id,status,created_at,run_after,attempt,`trigger`)
             SELECT ?, 'pending', ?, ?, 0, 'scheduled'
             WHERE NOT EXISTS (
                SELECT 1 FROM runs WHERE task_id=? AND status IN ('pending','leased','running')
             )",
        )
        .bind(task_id)
        .bind(now)
        .bind(run_after)
        .bind(task_id)
        .execute(&mut *conn)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_run(id).await
    }

    /// Schedule a delayed retry for a failed run. `retry_of` tracks the original
    /// run so the retry chain can be counted; `run_after` delays the claim.
    /// The one-active-run-per-task guard is preserved (skips if a new run is
    /// already active).
    pub async fn schedule_retry(&self, task_id: i64, retry_of: i64, delay_seconds: i64) -> Result<Option<Run>> {
        let now = Utc::now().timestamp();
        let run_after = now + delay_seconds.max(1);
        let mut conn = self.pool.acquire().await?;
        let result = sqlx::query(
            "INSERT INTO runs(task_id,status,created_at,run_after,retry_of,attempt,`trigger`)
             SELECT ?, 'pending', ?, ?, ?, 0, 'retry'
             WHERE NOT EXISTS (
                SELECT 1 FROM runs WHERE task_id=? AND status IN ('pending','leased','running')
             )",
        )
        .bind(task_id)
        .bind(now)
        .bind(run_after)
        .bind(retry_of)
        .bind(task_id)
        .execute(&mut *conn)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_run(id).await
    }

    /// Number of retries already scheduled for a retry chain (runs whose
    /// retry_of points at the original run).
    pub async fn count_retries(&self, original_run_id: i64) -> Result<i64> {
        let row = sqlx::query("SELECT COUNT(*) AS count FROM runs WHERE retry_of=?")
            .bind(original_run_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(row.try_get::<i64, _>("count")?)
    }

    pub async fn count_recent_failures(&self, task_id: i64) -> Result<i64> {
        let row = sqlx::query(
            "SELECT COUNT(*) AS count FROM runs WHERE task_id=? AND status='failed' AND created_at >= COALESCE((SELECT MAX(created_at) FROM runs WHERE task_id=? AND status='succeeded'), 0)",
        )
        .bind(task_id)
        .bind(task_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get::<i64, _>("count")?)
    }

    pub async fn claim_run(&self, worker: &str, lease_seconds: i64) -> Result<Option<Run>> {
        self.claim_run_limited(worker, lease_seconds, 0).await
    }

    /// Claim the next run, skipping accounts that already have `max_per_owner`
    /// runs in flight. `0` means no per-account limit.
    ///
    /// The limit is applied here rather than by the caller because the caller
    /// cannot see what it needs to count: it knows the run it is holding, not the
    /// three another worker is holding. Putting it in the query makes the claim
    /// atomic with the decision — a run cannot slip past the cap between a check
    /// and an update.
    pub async fn claim_run_limited(
        &self,
        worker: &str,
        lease_seconds: i64,
        max_per_owner: u32,
    ) -> Result<Option<Run>> {
        let now = Utc::now().timestamp();
        let expires = now + lease_seconds.max(1);
        let mut tx = self.pool.begin().await?;
        // Claim pending runs (or expired leases). Delayed retry runs (run_after)
        // become claimable once their delay elapses; higher task priority claims
        // first. The subquery counts what the *candidate run's* account is
        // already running, which is why the cap belongs in here: it is the only
        // place that sees every worker's leases.
        let row = sqlx::query(
            "SELECT r.id FROM runs r LEFT JOIN tasks t ON t.id=r.task_id \
             WHERE r.cancel_requested=0 AND (r.status='pending' OR (r.status IN ('leased','running') AND r.lease_expires_at<=?)) \
             AND (r.run_after IS NULL OR r.run_after<=?) \
             AND (?<=0 OR (SELECT COUNT(*) FROM runs busy JOIN tasks busy_task ON busy_task.id=busy.task_id \
                           WHERE busy_task.owner_id=t.owner_id AND busy.status IN ('leased','running') AND busy.lease_expires_at>?)<?) \
             ORDER BY COALESCE(t.priority,0) DESC, r.created_at, r.id LIMIT 1",
        )
        .bind(now)
        .bind(now)
        .bind(i64::from(max_per_owner))
        .bind(now)
        .bind(i64::from(max_per_owner))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(None);
        };
        let id: i64 = row.try_get("id")?;
        let updated = sqlx::query("UPDATE runs SET status='leased',lease_owner=?,lease_expires_at=?,attempt=attempt+1 WHERE id=? AND cancel_requested=0 AND (status='pending' OR (status IN ('leased','running') AND lease_expires_at<=?))")
            .bind(worker).bind(expires).bind(id).bind(now).execute(&mut *tx).await?;
        if updated.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(None);
        }
        sqlx::query("DELETE FROM run_steps WHERE run_id=?").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        self.get_run(id).await
    }

    pub async fn start_leased_run(&self, run_id: i64, worker: &str) -> Result<bool> {
        let now = Utc::now().timestamp();
        Ok(sqlx::query("UPDATE runs SET status='running',started_at=? WHERE id=? AND status='leased' AND lease_owner=? AND lease_expires_at>? AND cancel_requested=0")
            .bind(now).bind(run_id).bind(worker).bind(now).execute(&self.pool).await?.rows_affected() > 0)
    }

    pub async fn renew_run(&self, run_id: i64, worker: &str, lease_seconds: i64) -> Result<bool> {
        let now = Utc::now().timestamp();
        Ok(sqlx::query("UPDATE runs SET lease_expires_at=? WHERE id=? AND status IN ('leased','running') AND lease_owner=? AND lease_expires_at>? AND cancel_requested=0")
            .bind(now + lease_seconds.max(1)).bind(run_id).bind(worker).bind(now).execute(&self.pool).await?.rows_affected() > 0)
    }

    pub async fn cancel_run(&self, run_id: i64) -> Result<bool> {
        let now = Utc::now().timestamp();
        let result = sqlx::query("UPDATE runs SET status=CASE WHEN status='pending' THEN 'cancelled' ELSE status END,cancel_requested=1,finished_at=CASE WHEN status='pending' THEN ? ELSE finished_at END WHERE id=? AND status IN ('pending','leased','running')")
            .bind(now).bind(run_id).execute(&self.pool).await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn recover_expired_runs(&self) -> Result<u64> {
        let now = Utc::now().timestamp();
        Ok(sqlx::query("UPDATE runs SET status=CASE WHEN cancel_requested=1 THEN 'cancelled' ELSE 'pending' END,lease_owner=NULL,lease_expires_at=NULL,finished_at=CASE WHEN cancel_requested=1 THEN ? ELSE finished_at END WHERE status IN ('leased','running') AND lease_expires_at<=?")
            .bind(now).bind(now).execute(&self.pool).await?.rows_affected())
    }

    pub async fn finish_run(
        &self,
        run_id: i64,
        http_status: Option<u16>,
        error: Option<&str>,
    ) -> Result<()> {
        let status = if error.is_some() {
            "failed"
        } else {
            "succeeded"
        };
        sqlx::query(
            "UPDATE runs SET status=CASE WHEN cancel_requested=1 THEN 'cancelled' ELSE ? END, http_status=?, error=?, finished_at=?, lease_owner=NULL, lease_expires_at=NULL WHERE id=? AND status IN ('running','leased')",
        )
        .bind(status)
        .bind(http_status.map(i64::from))
        // Error text routinely quotes the failing URL; mask it on the way in so
        // the row, the aggregate log and any backup of them stay clean.
        .bind(error.map(crate::redact::redact))
        .bind(Utc::now().timestamp())
        .bind(run_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn finish_leased_run(
        &self,
        run_id: i64,
        worker: &str,
        completion: RunCompletion<'_>,
    ) -> Result<Option<String>> {
        let now = Utc::now().timestamp();
        let status = if completion.error.is_some() { "failed" } else { "succeeded" };
        let error = completion.error.map(crate::redact::redact);
        let log = completion.log.map(crate::redact::redact);
        let trace = completion.failure_trace.map(crate::redact::redact);
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query(
            "UPDATE runs SET status=CASE WHEN cancel_requested=1 THEN 'cancelled' ELSE ? END,
             http_status=CASE WHEN cancel_requested=1 THEN NULL ELSE ? END,
             error=CASE WHEN cancel_requested=1 THEN NULL ELSE ? END,
             log=CASE WHEN cancel_requested=1 THEN NULL ELSE ? END,
             failure_trace=CASE WHEN cancel_requested=1 THEN NULL ELSE ? END,
             finished_at=?, lease_owner=NULL, lease_expires_at=NULL
             WHERE id=? AND status='running' AND lease_owner=? AND lease_expires_at>?",
        )
        .bind(status)
        .bind(completion.http_status.map(i64::from))
        .bind(&error)
        .bind(&log)
        .bind(&trace)
        .bind(now)
        .bind(run_id)
        .bind(worker)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if changed.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(None);
        }
        let (task_id, status): (i64, String) =
            sqlx::query_as("SELECT task_id,status FROM runs WHERE id=?")
                .bind(run_id)
                .fetch_one(&mut *tx)
                .await?;
        if status != "cancelled" {
            sqlx::query("UPDATE tasks SET last_run_at=?,last_status=?,last_error=? WHERE id=?")
                .bind(now)
                .bind(completion.http_status.map(i64::from))
                .bind(&error)
                .bind(task_id)
                .execute(&mut *tx)
                .await?;
            if trace.is_some() {
                sqlx::query("UPDATE runs SET failure_trace=NULL WHERE task_id=? AND id<>? AND failure_trace IS NOT NULL")
                    .bind(task_id)
                    .bind(run_id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(Some(status))
    }

    /// Persist the QD-style log line (the final __log__ value) for a run.
    pub async fn record_run_log(&self, run_id: i64, log: &str) -> Result<()> {
        // The log line is template-written text and may embed the request URL.
        sqlx::query("UPDATE runs SET log=? WHERE id=?")
            .bind(crate::redact::redact(log))
            .bind(run_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Store the full failure trace only on this task's newest failed run.
    /// Older full traces are cleared in the same transaction; their short
    /// `error` text remains, so the aggregate log keeps one row per failure
    /// without accumulating large diagnostic blobs.
    pub async fn record_latest_failed_run_trace(
        &self,
        task_id: i64,
        run_id: i64,
        trace: &str,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE runs SET failure_trace=NULL WHERE task_id=? AND id<>?",
        )
        .bind(task_id)
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE runs SET failure_trace=? WHERE id=? AND task_id=?")
            .bind(crate::redact::redact(trace))
            .bind(run_id)
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Delete a single run and its steps.
    ///
    /// `run_steps.run_id` is `ON DELETE CASCADE` in SQLite but there are no
    /// foreign keys on MySQL, so the steps are deleted first by hand.
    pub async fn delete_run(&self, run_id: i64) -> Result<bool> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("DELETE FROM notification_deliveries WHERE run_id=?")
            .bind(run_id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM run_steps WHERE run_id=?")
            .bind(run_id)
            .execute(&mut *transaction)
            .await?;
        let deleted = sqlx::query("DELETE FROM runs WHERE id=?")
            .bind(run_id)
            .execute(&mut *transaction)
            .await?
            .rows_affected()
            > 0;
        transaction.commit().await?;
        Ok(deleted)
    }

    /// Clear the run history of every task owned by `owner_id`; returns the
    /// number of deleted runs. Steps go first: MySQL has no cascade to rely on.
    pub async fn delete_runs_for_owner(&self, owner_id: i64) -> Result<u64> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "DELETE FROM notification_deliveries WHERE run_id IN (SELECT r.id FROM runs r JOIN tasks t ON t.id=r.task_id WHERE t.owner_id=?)",
        )
        .bind(owner_id)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "DELETE FROM run_steps WHERE run_id IN (SELECT r.id FROM runs r JOIN tasks t ON t.id=r.task_id WHERE t.owner_id=?)",
        )
        .bind(owner_id)
        .execute(&mut *transaction)
        .await?;
        let deleted = sqlx::query(
            "DELETE FROM runs WHERE task_id IN (SELECT id FROM tasks WHERE owner_id=?)",
        )
        .bind(owner_id)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
        transaction.commit().await?;
        Ok(deleted)
    }

    /// Clear the whole run history (admin).
    pub async fn delete_all_runs(&self) -> Result<u64> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("DELETE FROM notification_deliveries")
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM run_steps")
            .execute(&mut *transaction)
            .await?;
        let deleted = sqlx::query("DELETE FROM runs")
            .execute(&mut *transaction)
            .await?
            .rows_affected();
        transaction.commit().await?;
        Ok(deleted)
    }

    /// Clear the run history of a single task (ownership is checked at the
    /// API layer); returns the number of deleted runs.
    pub async fn delete_runs_for_task(&self, task_id: i64) -> Result<u64> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("DELETE FROM notification_deliveries WHERE task_id=?")
            .bind(task_id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM run_steps WHERE run_id IN (SELECT id FROM runs WHERE task_id=?)")
            .bind(task_id)
            .execute(&mut *transaction)
            .await?;
        let deleted = sqlx::query("DELETE FROM runs WHERE task_id=?")
            .bind(task_id)
            .execute(&mut *transaction)
            .await?
            .rows_affected();
        transaction.commit().await?;
        Ok(deleted)
    }

    pub async fn record_run_step(&self, step: &RunStep) -> Result<()> {
        // Persisted, then shown in the UI and shipped in a backup: the one copy
        // that must not carry the template's own credentials. See `redact`.
        let error = step.error.as_deref().map(crate::redact::redact);
        sqlx::query(
            "INSERT INTO run_steps(run_id,step_index,name,status,http_status,body_size,error,started_at,finished_at)
             VALUES (?,?,?,?,?,?,?,?,?)",
        )
        .bind(step.run_id)
        .bind(step.step_index)
        .bind(&step.name)
        .bind(&step.status)
        .bind(step.http_status)
        .bind(step.body_size)
        .bind(error.as_deref())
        .bind(step.started_at)
        .bind(step.finished_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn record_leased_run_step(&self, step: &RunStep, worker: &str) -> Result<bool> {
        let error = step.error.as_deref().map(crate::redact::redact);
        let mut tx = self.pool.begin().await?;
        let active = sqlx::query("UPDATE runs SET lease_owner=lease_owner WHERE id=? AND status='running' AND lease_owner=? AND lease_expires_at>?")
            .bind(step.run_id).bind(worker).bind(Utc::now().timestamp()).execute(&mut *tx).await?;
        if active.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO run_steps(run_id,step_index,name,status,http_status,body_size,error,started_at,finished_at)
             VALUES (?,?,?,?,?,?,?,?,?)",
        )
        .bind(step.run_id).bind(step.step_index).bind(&step.name).bind(&step.status)
        .bind(step.http_status).bind(step.body_size).bind(error.as_deref())
        .bind(step.started_at).bind(step.finished_at).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn list_run_steps(&self, run_id: i64) -> Result<Vec<RunStep>> {
        let rows = sqlx::query(
            "SELECT id,run_id,step_index,name,status,http_status,body_size,error,started_at,finished_at
             FROM run_steps WHERE run_id=? ORDER BY step_index",
        )
        .bind(run_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(run_step_from_row).collect()
    }

    pub async fn list_run_steps_for_owner(
        &self,
        run_id: i64,
        owner_id: i64,
    ) -> Result<Option<Vec<RunStep>>> {
        let owns_run: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM runs r JOIN tasks t ON t.id=r.task_id
                           WHERE r.id=? AND t.owner_id=?)",
        )
        .bind(run_id)
        .bind(owner_id)
        .fetch_one(&self.pool)
        .await?;
        if !owns_run {
            return Ok(None);
        }
        Ok(Some(self.list_run_steps(run_id).await?))
    }

    pub async fn get_run(&self, id: i64) -> Result<Option<Run>> {
        let row = sqlx::query(&format!("{RUN_FIELDS} WHERE id = ?"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(run_from_row).transpose()
    }

    pub async fn list_task_runs(&self, task_id: i64) -> Result<Vec<Run>> {
        let rows = sqlx::query(&format!(
            "{RUN_FIELDS} WHERE task_id = ? ORDER BY created_at DESC, id DESC"
        ))
        .bind(task_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(run_from_row).collect()
    }

    pub async fn list_task_runs_for_owner(
        &self,
        task_id: i64,
        owner_id: i64,
    ) -> Result<Option<Vec<Run>>> {
        if self.get_for_owner(task_id, owner_id).await?.is_none() {
            return Ok(None);
        }
        Ok(Some(self.list_task_runs(task_id).await?))
    }

    /// The newest failed run of a task that still carries a full trace.
    /// Returns `None` both when the task has no owner match and when every
    /// failure trace has aged out or been cleared.
    pub async fn latest_failed_run_trace_for_owner(
        &self,
        task_id: i64,
        owner_id: i64,
    ) -> Result<Option<Run>> {
        if self.get_for_owner(task_id, owner_id).await?.is_none() {
            return Ok(None);
        }
        let row = sqlx::query(&format!(
            "{RUN_FIELDS_WITH_TRACE} WHERE task_id=? AND status='failed' \
             AND failure_trace IS NOT NULL \
             ORDER BY id DESC LIMIT 1"
        ))
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(run_from_row).transpose()
    }

    /// Runs across every task the owner has, newest first, for the aggregated
    /// log view. Fetches one row past the limit so the caller can report
    /// "there is more" without a second COUNT query.
    pub async fn search_runs_for_owner(
        &self,
        owner_id: i64,
        filter: &RunFilter,
    ) -> Result<Vec<Run>> {
        let mut sql = String::from(RUN_FIELDS_QUALIFIED);
        sql.push_str(" WHERE t.owner_id=?");
        if filter.status.is_some() {
            sql.push_str(" AND r.status=?");
        }
        if filter.task_id.is_some() {
            sql.push_str(" AND r.task_id=?");
        }
        if filter.from.is_some() {
            sql.push_str(" AND r.created_at>=?");
        }
        if filter.to.is_some() {
            sql.push_str(" AND r.created_at<?");
        }
        if filter.before_id.is_some() {
            sql.push_str(" AND r.id<?");
        }
        sql.push_str(" ORDER BY r.id DESC LIMIT ?");

        let mut query = sqlx::query(&sql).bind(owner_id);
        if let Some(status) = filter.status.as_deref() {
            query = query.bind(status);
        }
        if let Some(task_id) = filter.task_id {
            query = query.bind(task_id);
        }
        if let Some(from) = filter.from {
            query = query.bind(from);
        }
        if let Some(to) = filter.to {
            query = query.bind(to);
        }
        if let Some(before_id) = filter.before_id {
            query = query.bind(before_id);
        }
        let limit = filter.limit.clamp(1, 500);
        let rows = query.bind(limit + 1).fetch_all(&self.pool).await?;
        rows.into_iter().map(run_from_row).collect()
    }

    /// Per-day run counts for the contribution-style calendar.
    ///
    /// The bucketing happens here rather than in SQL: `date(...,'unixepoch')`
    /// is SQLite-only and `FROM_UNIXTIME` is MySQL-only, and one statement has
    /// to serve both backends. A year of runs is two narrow columns over an
    /// indexed range, so the round trip dominates anyway.
    ///
    /// `tz` is the reader's zone, not the task's: a check-in at 00:30 in UTC+8
    /// belongs to their Tuesday, not to UTC's Monday. Tasks may each carry their
    /// own zone, but this calendar is a single grid and has to pick one.
    ///
    /// Every run counts towards `total`, including queued ones — the number is
    /// "how many attempts were recorded that day". Only `failed` is called out
    /// separately, because that is what the grid paints red.
    pub async fn run_calendar_for_owner(
        &self,
        owner_id: i64,
        from: i64,
        to: i64,
        tz: chrono_tz::Tz,
    ) -> Result<Vec<RunCalendarDay>> {
        let rows = sqlx::query(
            "SELECT r.created_at AS created_at, r.status AS status
             FROM runs r JOIN tasks t ON t.id=r.task_id
             WHERE t.owner_id=? AND r.created_at>=? AND r.created_at<?",
        )
        .bind(owner_id)
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?;

        let mut days: BTreeMap<chrono::NaiveDate, (i64, i64)> = BTreeMap::new();
        for row in rows {
            let created_at: i64 = row.try_get("created_at")?;
            let status: String = row.try_get("status")?;
            let Some(local) = tz.timestamp_opt(created_at, 0).single() else {
                continue;
            };
            let entry = days.entry(local.date_naive()).or_insert((0, 0));
            entry.0 += 1;
            if status == "failed" {
                entry.1 += 1;
            }
        }

        Ok(days
            .into_iter()
            .map(|(date, (total, failed))| RunCalendarDay {
                date: date.format("%Y-%m-%d").to_string(),
                total,
                failed,
            })
            .collect())
    }

    pub async fn create_notification_channel(
        &self,
        owner_id: i64,
        input: CreateNotificationChannel,
    ) -> Result<NotificationChannel> {
        validate_notification(&input.name, &input.kind, &input.config)?;
        let now = Utc::now().timestamp();
        let mut conn = self.pool.acquire().await?;
        sqlx::query("INSERT INTO notification_channels(owner_id,name,kind,config,enabled,created_at,updated_at) VALUES (?,?,?,?,?,?,?)")
            .bind(owner_id).bind(input.name.trim()).bind(input.kind).bind(serde_json::to_string(&input.config)?).bind(input.enabled).bind(now).bind(now).execute(&mut *conn).await?;
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_notification_channel(id, owner_id)
            .await?
            .context("created notification channel disappeared")
    }

    pub async fn list_notification_channels(
        &self,
        owner_id: i64,
    ) -> Result<Vec<NotificationChannel>> {
        let rows = sqlx::query("SELECT id,name,kind,config,enabled,created_at,updated_at FROM notification_channels WHERE owner_id=? ORDER BY id")
            .bind(owner_id).fetch_all(&self.pool).await?;
        rows.into_iter().map(notification_from_row).collect()
    }

    pub async fn get_notification_channel(
        &self,
        id: i64,
        owner_id: i64,
    ) -> Result<Option<NotificationChannel>> {
        let row = sqlx::query("SELECT id,name,kind,config,enabled,created_at,updated_at FROM notification_channels WHERE id=? AND owner_id=?")
            .bind(id).bind(owner_id).fetch_optional(&self.pool).await?;
        row.map(notification_from_row).transpose()
    }

    pub async fn update_notification_channel(
        &self,
        id: i64,
        owner_id: i64,
        input: UpdateNotificationChannel,
    ) -> Result<Option<NotificationChannel>> {
        let Some(current) = self.get_notification_channel(id, owner_id).await? else {
            return Ok(None);
        };
        let name = input.name.unwrap_or(current.name);
        let config = input.config.unwrap_or(current.config);
        validate_notification(&name, &current.kind, &config)?;
        sqlx::query("UPDATE notification_channels SET name=?,config=?,enabled=?,updated_at=? WHERE id=? AND owner_id=?")
            .bind(name.trim()).bind(serde_json::to_string(&config)?).bind(input.enabled.unwrap_or(current.enabled)).bind(Utc::now().timestamp()).bind(id).bind(owner_id).execute(&self.pool).await?;
        self.get_notification_channel(id, owner_id).await
    }

    pub async fn delete_notification_channel(&self, id: i64, owner_id: i64) -> Result<bool> {
        let mut transaction = self.pool.begin().await?;
        let owned: Option<i64> =
            sqlx::query_scalar("SELECT id FROM notification_channels WHERE id=? AND owner_id=?")
                .bind(id)
                .bind(owner_id)
                .fetch_optional(&mut *transaction)
                .await?;
        if owned.is_none() {
            transaction.rollback().await?;
            return Ok(false);
        }
        // `notification_actions.channel_id` cascades on SQLite only; MySQL has
        // no foreign keys, so the bindings are removed before the channel.
        sqlx::query("DELETE FROM notification_actions WHERE channel_id=?")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        let deleted = sqlx::query("DELETE FROM notification_channels WHERE id=? AND owner_id=?")
            .bind(id)
            .bind(owner_id)
            .execute(&mut *transaction)
            .await?
            .rows_affected()
            > 0;
        transaction.commit().await?;
        Ok(deleted)
    }

    pub async fn create_notification_action(
        &self,
        task_id: i64,
        owner_id: i64,
        input: CreateNotificationAction,
    ) -> Result<Option<NotificationAction>> {
        ensure!(
            matches!(input.event.as_str(), "success" | "failure" | "always"),
            "invalid notification event"
        );
        ensure!(input.failure_threshold > 0, "failure threshold must be positive");
        let owns: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tasks t JOIN notification_channels c ON c.owner_id=t.owner_id WHERE t.id=? AND t.owner_id=? AND c.id=?)")
            .bind(task_id).bind(owner_id).bind(input.channel_id).fetch_one(&self.pool).await?;
        if !owns {
            return Ok(None);
        }
        let mut conn = self.pool.acquire().await?;
        sqlx::query("INSERT INTO notification_actions(task_id,channel_id,event,failure_threshold,automatic_only,title_template,body_template,created_at) VALUES (?,?,?,?,?,?,?,?)")
            .bind(task_id).bind(input.channel_id).bind(input.event).bind(input.failure_threshold).bind(input.automatic_only).bind(input.title_template).bind(input.body_template).bind(Utc::now().timestamp()).execute(&mut *conn).await?;
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_notification_action(id, owner_id)
            .await
    }

    pub async fn create_notification_actions_for_tasks(&self, owner_id: i64, task_ids: &[i64], input: CreateNotificationAction) -> Result<usize> {
        let mut created = 0;
        for task_id in task_ids {
            if self.create_notification_action(*task_id, owner_id, input.clone()).await?.is_some() { created += 1; }
        }
        Ok(created)
    }

    pub async fn list_notification_actions(
        &self,
        task_id: i64,
        owner_id: i64,
    ) -> Result<Option<Vec<NotificationAction>>> {
        if self.get_for_owner(task_id, owner_id).await?.is_none() {
            return Ok(None);
        }
        let rows = sqlx::query("SELECT a.id,a.task_id,a.channel_id,a.event,a.failure_threshold,a.automatic_only,a.title_template,a.body_template,a.created_at FROM notification_actions a WHERE a.task_id=? ORDER BY a.id")
            .bind(task_id).fetch_all(&self.pool).await?;
        Ok(Some(
            rows.into_iter()
                .map(notification_action_from_row)
                .collect::<Result<Vec<_>>>()?,
        ))
    }

    /// Every binding one account owns, across all of its tasks. The notify page
    /// lists them as a whole, so it must not depend on which tasks the create
    /// form happens to have ticked — a rule you just saved is exactly the one
    /// you want to see, and it would otherwise be invisible.
    pub async fn list_all_notification_actions(
        &self,
        owner_id: i64,
    ) -> Result<Vec<NotificationAction>> {
        let rows = sqlx::query("SELECT a.id,a.task_id,a.channel_id,a.event,a.failure_threshold,a.automatic_only,a.title_template,a.body_template,a.created_at FROM notification_actions a JOIN tasks t ON t.id=a.task_id WHERE t.owner_id=? ORDER BY t.name,a.id")
            .bind(owner_id)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(notification_action_from_row).collect()
    }

    pub async fn delete_notification_action(&self, id: i64, owner_id: i64) -> Result<bool> {
        Ok(sqlx::query("DELETE FROM notification_actions WHERE id=? AND task_id IN (SELECT id FROM tasks WHERE owner_id=?)")
            .bind(id).bind(owner_id).execute(&self.pool).await?.rows_affected() > 0)
    }

    /// Remove every binding of one task — what the task list's bell toggle means
    /// by "turn notifications off". Owner-scoped through the task, like the
    /// single-row delete above.
    pub async fn delete_notification_actions_for_task(
        &self,
        task_id: i64,
        owner_id: i64,
    ) -> Result<u64> {
        Ok(sqlx::query(
            "DELETE FROM notification_actions WHERE task_id=? AND task_id IN (SELECT id FROM tasks WHERE owner_id=?)",
        )
        .bind(task_id)
        .bind(owner_id)
        .execute(&self.pool)
        .await?
        .rows_affected())
    }

    /// Update one task↔channel binding in place; an absent field keeps its
    /// stored value. Rebinding to another channel re-checks ownership, since
    /// the id in the body is as untrusted as the one in the path.
    pub async fn update_notification_action(
        &self,
        id: i64,
        owner_id: i64,
        input: UpdateNotificationAction,
    ) -> Result<Option<NotificationAction>> {
        // Validate the payload before resolving ownership, like
        // `create_notification_action` does: a malformed body is malformed
        // whoever the caller is, and stored values were validated on the way in.
        if let Some(event) = input.event.as_deref() {
            ensure!(
                matches!(event, "success" | "failure" | "always"),
                "invalid notification event"
            );
        }
        if let Some(failure_threshold) = input.failure_threshold {
            ensure!(
                failure_threshold > 0,
                "failure threshold must be positive"
            );
        }
        let Some(current) = self.get_notification_action(id, owner_id).await? else {
            return Ok(None);
        };
        let event = input.event.unwrap_or(current.event);
        let failure_threshold = input
            .failure_threshold
            .unwrap_or(current.failure_threshold);
        let channel_id = input.channel_id.unwrap_or(current.channel_id);
        if channel_id != current.channel_id {
            let owned: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM notification_channels WHERE id=? AND owner_id=?)",
            )
            .bind(channel_id)
            .bind(owner_id)
            .fetch_one(&self.pool)
            .await?;
            if !owned {
                return Ok(None);
            }
        }
        let title_template = match input.title_template {
            Some(value) => blank_to_none(value),
            None => current.title_template,
        };
        let body_template = match input.body_template {
            Some(value) => blank_to_none(value),
            None => current.body_template,
        };
        sqlx::query("UPDATE notification_actions SET channel_id=?,event=?,failure_threshold=?,automatic_only=?,title_template=?,body_template=? WHERE id=? AND task_id IN (SELECT id FROM tasks WHERE owner_id=?)")
            .bind(channel_id).bind(event).bind(failure_threshold).bind(input.automatic_only.unwrap_or(current.automatic_only)).bind(title_template).bind(body_template).bind(id).bind(owner_id).execute(&self.pool).await?;
        self.get_notification_action(id, owner_id).await
    }

    pub async fn notification_channels_for_event(
        &self,
        task_id: i64,
        event: &str,
    ) -> Result<Vec<NotificationDelivery>> {
        ensure!(
            matches!(event, "success" | "failure"),
            "invalid notification event"
        );
        let rows = sqlx::query("SELECT c.id AS channel_id,c.name AS channel_name,c.kind AS channel_kind,c.config AS channel_config,c.enabled AS channel_enabled,c.created_at AS channel_created_at,c.updated_at AS channel_updated_at,a.id AS action_id,a.task_id AS action_task_id,a.channel_id AS action_channel_id,a.event AS action_event,a.failure_threshold,a.automatic_only,a.title_template,a.body_template,a.created_at AS action_created_at FROM notification_channels c JOIN notification_actions a ON a.channel_id=c.id WHERE a.task_id=? AND c.enabled=1 AND a.event IN (?, 'always') ORDER BY a.id")
            .bind(task_id).bind(event).fetch_all(&self.pool).await?;
        rows.into_iter().map(notification_delivery_from_row).collect()
    }

    /// Append one delivery attempt to the ledger; returns the new row's id.
    ///
    /// Recorded for both outcomes. `channel_kind` is copied in because the id
    /// columns are deliberately not foreign keys — deleting a channel must not
    /// erase the evidence that it failed to deliver.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_notification_delivery(
        &self,
        run_id: i64,
        task_id: i64,
        action_id: Option<i64>,
        channel_id: Option<i64>,
        channel_kind: &str,
        event: &str,
        attempt: i64,
        status: &str,
        http_status: Option<u16>,
        error: Option<&str>,
    ) -> Result<i64> {
        let mut conn = self.pool.acquire().await?;
        sqlx::query(
            "INSERT INTO notification_deliveries(run_id,task_id,action_id,channel_id,channel_kind,event,attempt,status,http_status,error,created_at)
             VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(run_id)
        .bind(task_id)
        .bind(action_id)
        .bind(channel_id)
        .bind(channel_kind)
        .bind(event)
        .bind(attempt)
        .bind(status)
        .bind(http_status.map(i64::from))
        // A delivery error is usually a transport error, and a transport error
        // quotes the URL it failed on — for a webhook or a Telegram channel that
        // URL carries the channel's own credential in the query string. Same
        // treatment as every other write that can quote a request: mask on the
        // way in, so the ledger, the API response and any backup are all clean.
        .bind(error.map(crate::redact::redact))
        .bind(Utc::now().timestamp())
        .execute(&mut *conn)
        .await?;
        self.last_insert_id(&mut conn).await
    }

    pub async fn list_notification_deliveries_for_run(
        &self,
        run_id: i64,
    ) -> Result<Vec<NotificationDeliveryRecord>> {
        let rows = sqlx::query(&format!(
            "{NOTIFICATION_DELIVERY_FIELDS} WHERE run_id=? ORDER BY id"
        ))
        .bind(run_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(notification_delivery_record_from_row)
            .collect()
    }

    /// Deliveries of one run, but only when that run belongs to `owner_id`.
    /// `None` means "no such run for this account", which the API turns into a
    /// 404 rather than an empty list (an empty list would confirm the run
    /// exists).
    pub async fn list_notification_deliveries_for_run_owner(
        &self,
        run_id: i64,
        owner_id: i64,
    ) -> Result<Option<Vec<NotificationDeliveryRecord>>> {
        let owns: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM runs r JOIN tasks t ON t.id=r.task_id
                           WHERE r.id=? AND t.owner_id=?)",
        )
        .bind(run_id)
        .bind(owner_id)
        .fetch_one(&self.pool)
        .await?;
        if !owns {
            return Ok(None);
        }
        self.list_notification_deliveries_for_run(run_id)
            .await
            .map(Some)
    }

    pub async fn get_notification_delivery(
        &self,
        id: i64,
    ) -> Result<Option<NotificationDeliveryRecord>> {
        let row = sqlx::query(&format!("{NOTIFICATION_DELIVERY_FIELDS} WHERE id=?"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(notification_delivery_record_from_row).transpose()
    }

    /// Failed deliveries that are still worth another attempt.
    ///
    /// One row per (run, action, channel, event): the newest attempt of each,
    /// and only while that attempt failed and the count is below
    /// `max_attempts`. Whether enough time has passed is the caller's call —
    /// the backoff schedule lives with the sweep, not in SQL — but the
    /// `created_at` of the newest attempt is what it needs to decide.
    pub async fn list_retryable_deliveries(
        &self,
        max_attempts: i64,
        now: i64,
    ) -> Result<Vec<NotificationDeliveryRecord>> {
        // The shared field list has no alias, and the NOT EXISTS below has to
        // name the outer row. Aliasing it here keeps one column list rather
        // than a second copy that would drift the moment a column is added.
        let fields = NOTIFICATION_DELIVERY_FIELDS.replacen(
            "FROM notification_deliveries",
            "FROM notification_deliveries d",
            1,
        );
        let [first, second, third, later] = DELIVERY_RETRY_BACKOFF_SECS;
        let due = format!("d.created_at + CASE d.attempt WHEN 1 THEN {first} WHEN 2 THEN {second} WHEN 3 THEN {third} ELSE {later} END");
        let rows = sqlx::query(&format!(
            "{fields} WHERE d.status='failed' AND d.attempt<?
               AND d.action_id IS NOT NULL AND d.channel_id IS NOT NULL
               AND (d.retry_claim_until IS NULL OR d.retry_claim_until<=?)
               AND {due}<=?
               AND NOT EXISTS (
                 SELECT 1 FROM notification_deliveries later
                 WHERE later.run_id=d.run_id AND later.action_id=d.action_id
                   AND later.channel_id=d.channel_id AND later.event=d.event
                   AND (later.attempt>d.attempt OR (later.attempt=d.attempt AND later.id>d.id)))
             ORDER BY {due},d.id LIMIT 200"
        ))
        .bind(max_attempts)
        .bind(now)
        .bind(now)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(notification_delivery_record_from_row)
            .collect()
    }

    pub async fn claim_delivery_retry(&self, delivery: &NotificationDeliveryRecord, token: &str) -> Result<bool> {
        let (Some(action_id), Some(channel_id)) = (delivery.action_id, delivery.channel_id) else {
            return Ok(false);
        };
        let now = Utc::now().timestamp();
        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query(
            "UPDATE notification_deliveries SET retry_claim_token=?,retry_claim_until=?
             WHERE id=? AND (retry_claim_until IS NULL OR retry_claim_until<=?)",
        ).bind(token).bind(now + DELIVERY_RETRY_LEASE_SECS).bind(delivery.id).bind(now)
            .execute(&mut *tx).await?.rows_affected() != 0;
        if !claimed {
            tx.rollback().await?;
            return Ok(false);
        }
        let latest: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM notification_deliveries WHERE run_id=? AND action_id=? AND channel_id=? AND event=?
             ORDER BY attempt DESC,id DESC LIMIT 1",
        ).bind(delivery.run_id).bind(action_id).bind(channel_id).bind(&delivery.event)
            .fetch_optional(&mut *tx).await?;
        if latest != Some(delivery.id) {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    pub async fn finish_delivery_retry(&self, delivery: &NotificationDeliveryRecord, token: &str, error: Option<&str>) -> Result<bool> {
        let status = if error.is_some() { "failed" } else { "succeeded" };
        let now = Utc::now().timestamp();
        let mut tx = self.pool.begin().await?;
        let claimed = sqlx::query(
            "UPDATE notification_deliveries SET retry_claim_token=NULL,retry_claim_until=NULL
             WHERE id=? AND retry_claim_token=? AND retry_claim_until>?",
        ).bind(delivery.id).bind(token).bind(now).execute(&mut *tx).await?.rows_affected() != 0;
        if !claimed {
            tx.rollback().await?;
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO notification_deliveries(run_id,task_id,action_id,channel_id,channel_kind,event,attempt,status,error,created_at)
             VALUES (?,?,?,?,?,?,?,?,?,?)",
        ).bind(delivery.run_id).bind(delivery.task_id).bind(delivery.action_id).bind(delivery.channel_id)
            .bind(&delivery.channel_kind).bind(&delivery.event).bind(delivery.attempt + 1).bind(status)
            .bind(error.map(crate::redact::redact)).bind(now).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Attempts already recorded for this exact (run, action, channel, event)
    /// pair. Retry uses it to number the next attempt instead of restarting at 1.
    pub async fn count_notification_attempts(
        &self,
        run_id: i64,
        action_id: i64,
        channel_id: i64,
        event: &str,
    ) -> Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT COUNT(*) FROM notification_deliveries
             WHERE run_id=? AND action_id=? AND channel_id=? AND event=?",
        )
        .bind(run_id)
        .bind(action_id)
        .bind(channel_id)
        .bind(event)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn create_plugin(
        &self,
        owner_id: i64,
        input: CreatePluginManifest,
    ) -> Result<PluginManifest> {
        validate_plugin(&input.name, &input.command, &input.config)?;
        let now = Utc::now().timestamp();
        let mut conn = self.pool.acquire().await?;
        sqlx::query("INSERT INTO plugins(owner_id,name,command,config,enabled,created_at,updated_at) VALUES(?,?,?,?,?,?,?)").bind(owner_id).bind(input.name.trim()).bind(input.command).bind(serde_json::to_string(&input.config)?).bind(input.enabled).bind(now).bind(now).execute(&mut *conn).await?;
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_plugin(id, owner_id)
            .await?
            .context("created plugin disappeared")
    }
    pub async fn list_plugins(&self, owner_id: i64) -> Result<Vec<PluginManifest>> {
        let rows=sqlx::query("SELECT id,name,command,config,enabled,created_at,updated_at FROM plugins WHERE owner_id=? ORDER BY id").bind(owner_id).fetch_all(&self.pool).await?;
        rows.into_iter().map(plugin_from_row).collect()
    }
    /// Enabled plugins owned by `owner_id`. The scheduler wires these into the
    /// executor so a template can call `api://plugin-<id>/<action>`; disabled
    /// plugins stay invisible to task runs.
    pub async fn list_enabled_plugins(&self, owner_id: i64) -> Result<Vec<PluginManifest>> {
        let rows=sqlx::query("SELECT id,name,command,config,enabled,created_at,updated_at FROM plugins WHERE owner_id=? AND enabled=1 ORDER BY id").bind(owner_id).fetch_all(&self.pool).await?;
        rows.into_iter().map(plugin_from_row).collect()
    }
    /// Owner of a task. Tasks created before multi-user support have a NULL
    /// owner, in which case plugin loading is skipped.
    pub async fn task_owner_id(&self, task_id: i64) -> Result<Option<i64>> {
        // Decode as Option<i64>: the column is nullable and the SQLite driver
        // reads a NULL integer as 0 when decoded straight into i64.
        Ok(
            sqlx::query_scalar::<_, Option<i64>>("SELECT owner_id FROM tasks WHERE id=?")
                .bind(task_id)
                .fetch_optional(&self.pool)
                .await?
                .flatten(),
        )
    }
    pub async fn get_plugin(&self, id: i64, owner_id: i64) -> Result<Option<PluginManifest>> {
        let row=sqlx::query("SELECT id,name,command,config,enabled,created_at,updated_at FROM plugins WHERE id=? AND owner_id=?").bind(id).bind(owner_id).fetch_optional(&self.pool).await?;
        row.map(plugin_from_row).transpose()
    }
    pub async fn update_plugin(
        &self,
        id: i64,
        owner_id: i64,
        input: UpdatePluginManifest,
    ) -> Result<Option<PluginManifest>> {
        let Some(current) = self.get_plugin(id, owner_id).await? else {
            return Ok(None);
        };
        let name = input.name.unwrap_or(current.name);
        let command = input.command.unwrap_or(current.command);
        let config = input.config.unwrap_or(current.config);
        validate_plugin(&name, &command, &config)?;
        sqlx::query("UPDATE plugins SET name=?,command=?,config=?,enabled=?,updated_at=? WHERE id=? AND owner_id=?").bind(name.trim()).bind(command).bind(serde_json::to_string(&config)?).bind(input.enabled.unwrap_or(current.enabled)).bind(Utc::now().timestamp()).bind(id).bind(owner_id).execute(&self.pool).await?;
        self.get_plugin(id, owner_id).await
    }
    pub async fn delete_plugin(&self, id: i64, owner_id: i64) -> Result<bool> {
        Ok(sqlx::query("DELETE FROM plugins WHERE id=? AND owner_id=?")
            .bind(id)
            .bind(owner_id)
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }

    /// One binding, scoped to its owner.
    ///
    /// The notify page edits by id and the preview endpoint renders by id, and
    /// neither has the task in hand, so this joins `tasks` rather than trusting
    /// the caller to have checked ownership first.
    pub async fn get_notification_action(
        &self,
        id: i64,
        owner_id: i64,
    ) -> Result<Option<NotificationAction>> {
        let row = sqlx::query("SELECT a.id,a.task_id,a.channel_id,a.event,a.failure_threshold,a.automatic_only,a.title_template,a.body_template,a.created_at FROM notification_actions a JOIN tasks t ON t.id=a.task_id WHERE a.id=? AND t.owner_id=?")
            .bind(id).bind(owner_id).fetch_optional(&self.pool).await?;
        row.map(notification_action_from_row).transpose()
    }

    pub async fn create_template(&self, input: CreateTemplate) -> Result<Template> {
        self.create_template_with_owner(None, input).await
    }

    pub async fn create_template_for_owner(
        &self,
        owner_id: i64,
        input: CreateTemplate,
    ) -> Result<Template> {
        self.create_template_with_owner(Some(owner_id), input).await
    }

    async fn create_template_with_owner(
        &self,
        owner_id: Option<i64>,
        input: CreateTemplate,
    ) -> Result<Template> {
        validate_template_name(&input.name)?;
        input.definition.validate()?;
        let now = Utc::now().timestamp();
        let mut conn = self.pool.acquire().await?;
        sqlx::query(
            "INSERT INTO templates(name, description, schema_version, definition, created_at, updated_at, owner_id, grp)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(input.name)
        .bind(input.description)
        .bind(i64::from(TEMPLATE_SCHEMA_VERSION))
        .bind(serde_json::to_string(&input.definition)?)
        .bind(now)
        .bind(now)
        .bind(owner_id)
        .bind(input.grp.as_deref())
        .execute(&mut *conn)
        .await?;
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_template(id)
            .await?
            .context("created template disappeared")
    }

    pub async fn import_qd_har(&self, input: ImportQdHarTemplate) -> Result<Template> {
        self.import_qd_har_with_owner(None, input).await
    }

    pub async fn import_qd_har_for_owner(
        &self,
        owner_id: i64,
        input: ImportQdHarTemplate,
    ) -> Result<Template> {
        self.import_qd_har_with_owner(Some(owner_id), input).await
    }

    async fn import_qd_har_with_owner(
        &self,
        owner_id: Option<i64>,
        input: ImportQdHarTemplate,
    ) -> Result<Template> {
        validate_template_name(&input.name)?;
        QdHar::parse_qd(input.har.clone())?;
        let now = Utc::now().timestamp();
        let mut conn = self.pool.acquire().await?;
        sqlx::query(
            "INSERT INTO templates(name, description, schema_version, definition, source_format, source, created_at, updated_at, owner_id)
             VALUES (?, ?, 1, '{}', 'qd_har', ?, ?, ?, ?)",
        )
        .bind(input.name)
        .bind(input.description)
        .bind(serde_json::to_string(&input.har)?)
        .bind(now)
        .bind(now)
        .bind(owner_id)
        .execute(&mut *conn)
        .await?;
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_template(id)
            .await?
            .context("imported template disappeared")
    }

    pub async fn update_qd_har_for_owner(
        &self,
        id: i64,
        owner_id: i64,
        input: UpdateQdHarTemplate,
    ) -> Result<Option<Template>> {
        validate_template_name(&input.name)?;
        QdHar::parse_qd(input.har.clone())?;
        let changed=sqlx::query("UPDATE templates SET name=?,description=?,source=?,updated_at=? WHERE id=? AND owner_id=? AND source_format='qd_har'").bind(input.name).bind(input.description).bind(serde_json::to_string(&input.har)?).bind(Utc::now().timestamp()).bind(id).bind(owner_id).execute(&self.pool).await?.rows_affected();
        if changed == 0 {
            return Ok(None);
        }
        self.get_template_for_owner(id, owner_id).await
    }

    pub async fn list_templates(&self) -> Result<Vec<Template>> {
        let rows = sqlx::query(TEMPLATE_FIELDS).fetch_all(&self.pool).await?;
        rows.into_iter().map(template_from_row).collect()
    }

    pub async fn list_templates_for_owner(&self, owner_id: i64) -> Result<Vec<Template>> {
        let rows = sqlx::query(&format!("{TEMPLATE_FIELDS} WHERE owner_id = ?"))
            .bind(owner_id)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(template_from_row).collect()
    }

    pub async fn get_template(&self, id: i64) -> Result<Option<Template>> {
        let row = sqlx::query(&format!("{TEMPLATE_FIELDS} WHERE id = ?"))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(template_from_row).transpose()
    }

    pub async fn get_template_for_owner(&self, id: i64, owner_id: i64) -> Result<Option<Template>> {
        let row = sqlx::query(&format!("{TEMPLATE_FIELDS} WHERE id = ? AND owner_id = ?"))
            .bind(id)
            .bind(owner_id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(template_from_row).transpose()
    }

    pub async fn update_template(
        &self,
        id: i64,
        input: UpdateTemplate,
    ) -> Result<Option<Template>> {
        self.update_template_with_owner(id, None, input).await
    }

    async fn update_template_with_owner(
        &self,
        id: i64,
        owner_id: Option<i64>,
        input: UpdateTemplate,
    ) -> Result<Option<Template>> {
        let current = match owner_id {
            Some(owner_id) => self.get_template_for_owner(id, owner_id).await?,
            None => self.get_template(id).await?,
        };
        let Some(current) = current else {
            return Ok(None);
        };
        let name = input.name.unwrap_or(current.name);
        validate_template_name(&name)?;
        ensure!(
            current.source_format == "native_v1",
            "QD HAR templates must be edited through the HAR API"
        );
        let definition = input
            .definition
            .or(current.definition)
            .context("native template definition is missing")?;
        definition.validate()?;
        let owner_clause = if owner_id.is_some() {
            " AND owner_id=?"
        } else {
            ""
        };
        let grp = match input.grp {
            Some(grp) => grp,
            None => current.grp,
        };
        let statement = format!(
            "UPDATE templates SET name=?, description=?, schema_version=?, definition=?, grp=?, updated_at=? WHERE id=?{owner_clause}"
        );
        let mut query = sqlx::query(&statement)
            .bind(name)
            .bind(input.description.or(current.description))
            .bind(i64::from(TEMPLATE_SCHEMA_VERSION))
            .bind(serde_json::to_string(&definition)?)
            .bind(grp.as_deref())
            .bind(Utc::now().timestamp())
            .bind(id);
        if let Some(owner_id) = owner_id {
            query = query.bind(owner_id);
        }
        let result = query.execute(&self.pool).await?;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        match owner_id {
            Some(owner_id) => self.get_template_for_owner(id, owner_id).await,
            None => self.get_template(id).await,
        }
    }

    pub async fn update_template_for_owner(
        &self,
        id: i64,
        owner_id: i64,
        input: UpdateTemplate,
    ) -> Result<Option<Template>> {
        self.update_template_with_owner(id, Some(owner_id), input)
            .await
    }

    pub async fn delete_template(&self, id: i64) -> Result<bool> {
        self.delete_template_rows(id, None).await
    }

    pub async fn delete_template_for_owner(&self, id: i64, owner_id: i64) -> Result<bool> {
        self.delete_template_rows(id, Some(owner_id)).await
    }

    /// Delete a template and the rows that point at it.
    ///
    /// `tasks.template_id` is `ON DELETE RESTRICT` and is checked by the API
    /// layer before we get here; the remaining dependants (`template_imports`,
    /// `push_requests`) cascade on SQLite only, so they are removed explicitly
    /// for MySQL.
    async fn delete_template_rows(&self, id: i64, owner_id: Option<i64>) -> Result<bool> {
        let mut transaction = self.pool.begin().await?;
        let existing: Option<i64> = match owner_id {
            Some(owner_id) => {
                sqlx::query_scalar("SELECT id FROM templates WHERE id=? AND owner_id=?")
                    .bind(id)
                    .bind(owner_id)
                    .fetch_optional(&mut *transaction)
                    .await?
            }
            None => {
                sqlx::query_scalar("SELECT id FROM templates WHERE id=?")
                    .bind(id)
                    .fetch_optional(&mut *transaction)
                    .await?
            }
        };
        let Some(id) = existing else {
            transaction.rollback().await?;
            return Ok(false);
        };
        sqlx::query("DELETE FROM template_imports WHERE template_id=?")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM push_requests WHERE template_id=?")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        let deleted = sqlx::query("DELETE FROM templates WHERE id=?")
            .bind(id)
            .execute(&mut *transaction)
            .await?
            .rows_affected()
            > 0;
        transaction.commit().await?;
        Ok(deleted)
    }

    /// How many tasks are bound to a template.
    ///
    /// `tasks.template_id` is declared `ON DELETE RESTRICT`, so this counts
    /// exactly what the database would refuse a delete over -- which is why the
    /// count is taken across *every* owner rather than scoped to one. A
    /// per-owner count could report 0 for a template the delete still has to
    /// refuse (a binding created before `fix(server)!` scoped bindings to the
    /// task owner), and then the caller would have no idea why it failed.
    pub async fn count_tasks_for_template(&self, template_id: i64) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT COUNT(*) FROM tasks WHERE template_id=?")
                .bind(template_id)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    pub async fn set_template_published(
        &self,
        id: i64,
        owner_id: i64,
        published: bool,
    ) -> Result<bool> {
        Ok(
            sqlx::query("UPDATE templates SET published=?,updated_at=? WHERE id=? AND owner_id=?")
                .bind(published)
                .bind(Utc::now().timestamp())
                .bind(id)
                .bind(owner_id)
                .execute(&self.pool)
                .await?
                .rows_affected()
                > 0,
        )
    }

    pub async fn list_public_templates(&self) -> Result<Vec<Template>> {
        let rows = sqlx::query(&format!(
            "{TEMPLATE_FIELDS} WHERE published=1 ORDER BY updated_at DESC,id DESC"
        ))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(template_from_row).collect()
    }

    pub async fn copy_public_template(&self, id: i64, owner_id: i64) -> Result<Option<Template>> {
        let row=sqlx::query("SELECT name,description,schema_version,source_format,definition,source FROM templates WHERE id=? AND published=1").bind(id).fetch_optional(&self.pool).await?;
        let Some(row) = row else { return Ok(None) };
        let now = Utc::now().timestamp();
        let mut conn = self.pool.acquire().await?;
        sqlx::query("INSERT INTO templates(name,description,schema_version,source_format,definition,source,created_at,updated_at,owner_id,published) VALUES(?,?,?,?,?,?,?,?,?,0)").bind(format!("{} (copy)",row.try_get::<String,_>("name")?)).bind(row.try_get::<Option<String>,_>("description")?).bind(row.try_get::<i64,_>("schema_version")?).bind(row.try_get::<String,_>("source_format")?).bind(row.try_get::<String,_>("definition")?).bind(row.try_get::<Option<String>,_>("source")?).bind(now).bind(now).bind(owner_id).execute(&mut *conn).await?;
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_template_for_owner(id, owner_id)
            .await
    }

    // ---- Task grouping & batch operations ----

    pub async fn list_groups_for_owner(&self, owner_id: i64) -> Result<Vec<String>> {
        let rows = sqlx::query(
            "SELECT DISTINCT grp FROM tasks WHERE owner_id=? AND grp IS NOT NULL AND grp<>'' ORDER BY grp",
        )
        .bind(owner_id)
        .fetch_all(&self.pool)
        .await?;
        let mut groups = Vec::new();
        for row in rows {
            groups.push(row.try_get::<String, _>("grp")?);
        }
        Ok(groups)
    }

    /// Apply a batch operation to many owned tasks at once.
    pub async fn batch_operations_for_owner(
        &self,
        owner_id: i64,
        input: &BatchTaskOperation,
    ) -> Result<usize> {
        if input.ids.is_empty() {
            return Ok(0);
        }
        let ids = input
            .ids
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let updated = match input.action.as_str() {
            "enable" => sqlx::query(&format!(
                "UPDATE tasks SET disabled=0,updated_at=? WHERE owner_id=? AND id IN ({ids})"
            ))
            .bind(Utc::now().timestamp())
            .bind(owner_id)
            .execute(&self.pool)
            .await?
            .rows_affected(),
            "disable" => sqlx::query(&format!(
                "UPDATE tasks SET disabled=1,updated_at=? WHERE owner_id=? AND id IN ({ids})"
            ))
            .bind(Utc::now().timestamp())
            .bind(owner_id)
            .execute(&self.pool)
            .await?
            .rows_affected(),
            // Same child-first sweep as `delete_task_rows`, in one statement per
            // table: MySQL has no foreign keys to cascade for us.
            "delete" => {
                let mut transaction = self.pool.begin().await?;
                sqlx::query(&format!(
                    "DELETE FROM notification_deliveries WHERE task_id IN (SELECT id FROM tasks WHERE owner_id=? AND id IN ({ids}))"
                ))
                .bind(owner_id)
                .execute(&mut *transaction)
                .await?;
                sqlx::query(&format!(
                    "DELETE FROM run_steps WHERE run_id IN (SELECT id FROM runs WHERE task_id IN (SELECT id FROM tasks WHERE owner_id=? AND id IN ({ids})))"
                ))
                .bind(owner_id)
                .execute(&mut *transaction)
                .await?;
                sqlx::query(&format!(
                    "DELETE FROM runs WHERE task_id IN (SELECT id FROM tasks WHERE owner_id=? AND id IN ({ids}))"
                ))
                .bind(owner_id)
                .execute(&mut *transaction)
                .await?;
                sqlx::query(&format!(
                    "DELETE FROM notification_actions WHERE task_id IN (SELECT id FROM tasks WHERE owner_id=? AND id IN ({ids}))"
                ))
                .bind(owner_id)
                .execute(&mut *transaction)
                .await?;
                let deleted = sqlx::query(&format!(
                    "DELETE FROM tasks WHERE owner_id=? AND id IN ({ids})"
                ))
                .bind(owner_id)
                .execute(&mut *transaction)
                .await?
                .rows_affected();
                transaction.commit().await?;
                deleted
            }
            "run" => {
                // Enqueue a run for each task; count the ones that were enqueued.
                let mut count = 0_usize;
                for id in &input.ids {
                    if self.get_for_owner(*id, owner_id).await?.is_some()
                        && self.enqueue_run(*id).await?.is_some()
                    {
                        count += 1;
                    }
                }
                return Ok(count);
            }
            action => anyhow::bail!("unsupported batch action: {action}"),
        };
        Ok(usize::try_from(updated).unwrap_or(usize::MAX))
    }

    // ---- Template search / pagination ----

    pub async fn search_templates_for_owner(
        &self,
        owner_id: i64,
        query: Option<&str>,
        grp: Option<&str>,
        cursor: Option<i64>,
        limit: i64,
    ) -> Result<Vec<Template>> {
        let limit = limit.clamp(1, 200);
        let like = query
            .map(|q| format!("%{}%", q.trim()))
            .filter(|q| !q.is_empty());
        let mut statement = format!(
            "{TEMPLATE_FIELDS} WHERE owner_id=? {}",
            match (like.is_some(), grp.is_some()) {
                (true, true) => "AND name LIKE ? AND grp=?",
                (true, false) => "AND name LIKE ?",
                (false, true) => "AND grp=?",
                (false, false) => "",
            }
        );
        if cursor.is_some() {
            statement.push_str(" AND id<?");
        }
        // Newest first, and the cursor walks *down* the ids. Two things depend
        // on that direction. The list is the one the WebUI shows (it sorts by
        // updated_at) and the one the create-task dropdown reads, so `id DESC`
        // is the "what I just added is at the top" order used everywhere else.
        // It also decides which rows survive the `limit`: ascending ids handed
        // back the *oldest* 200 templates, so on a library past that size every
        // later import was invisible in the UI and unfindable by its search,
        // which filters the array it was given.
        statement.push_str(" ORDER BY id DESC LIMIT ?");
        let mut query_builder = sqlx::query(&statement).bind(owner_id);
        if let Some(like) = like {
            query_builder = query_builder.bind(like);
        }
        if let Some(grp) = grp {
            query_builder = query_builder.bind(grp);
        }
        if let Some(cursor) = cursor {
            query_builder = query_builder.bind(cursor);
        }
        query_builder = query_builder.bind(limit + 1);
        let rows = query_builder.fetch_all(&self.pool).await?;
        rows.into_iter().map(template_from_row).collect()
    }

    // ---- Admin: user management ----

    pub async fn list_users(&self) -> Result<Vec<User>> {
        let rows = sqlx::query(&format!("{USER_FIELDS} ORDER BY id"))
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(|r| user_from_row(&r)).collect()
    }

    pub async fn update_user(&self, id: i64, input: &AdminUserUpdate) -> Result<Option<User>> {
        let Some(current) = self.get_user(id).await? else {
            return Ok(None);
        };
        let role = input.role.clone().unwrap_or(current.role);
        let disabled = input.disabled.unwrap_or(current.disabled);
        ensure!(
            matches!(role.as_str(), "admin" | "user"),
            "invalid user role"
        );
        sqlx::query("UPDATE users SET role=?, disabled=?, updated_at=? WHERE id=?")
            .bind(role)
            .bind(disabled)
            .bind(Utc::now().timestamp())
            .bind(id)
            .execute(&self.pool)
            .await?;
        self.get_user(id).await
    }

    /// Delete a user and everything they own. Most foreign keys cascade, but
    /// rows are removed explicitly in dependency order (mirroring restore) so
    /// behaviour is identical on SQLite and MySQL regardless of cascade config
    /// and so `tasks.template_id ON DELETE RESTRICT` never blocks template
    /// removal. Audit logs are kept (actor_user_id is SET NULL).
    pub async fn delete_user(&self, id: i64) -> Result<bool> {
        if self.get_user(id).await?.is_none() {
            return Ok(false);
        }
        let mut tx = self.pool.begin().await?;
        // Written out table by table rather than left to the schema. SQLite
        // would reach most of these through `ON DELETE CASCADE`, but MySQL
        // carries no foreign keys at all -- the inline `REFERENCES` in its first
        // migration is parsed and ignored, and the files after it declare none --
        // so what cascades on one backend is left behind on the other.
        //
        // Children come before parents, so the order holds with keys enforced
        // too: a row whose parent is deleted in the same transaction would
        // otherwise be refused.
        sqlx::query("DELETE FROM totp_login_challenges WHERE user_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "DELETE FROM notification_actions WHERE channel_id IN (SELECT id FROM notification_channels WHERE owner_id=?) OR task_id IN (SELECT id FROM tasks WHERE owner_id=?)",
        )
        .bind(id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM notification_channels WHERE owner_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // An import hangs off a subscription and also points at a template the
        // account may own, so it goes before either parent.
        sqlx::query(
            "DELETE FROM template_imports WHERE subscription_id IN (SELECT id FROM template_subscriptions WHERE owner_id=?) OR template_id IN (SELECT id FROM templates WHERE owner_id=?)",
        )
        .bind(id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM template_subscriptions WHERE owner_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // Owned by the requester, but also deleted when the template it asks
        // about is -- which may be the account's, asked about by someone else.
        sqlx::query(
            "DELETE FROM push_requests WHERE owner_id=? OR reviewed_by=? OR template_id IN (SELECT id FROM templates WHERE owner_id=?)",
        )
        .bind(id)
        .bind(id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM notification_deliveries WHERE run_id IN (SELECT r.id FROM runs r JOIN tasks t ON t.id=r.task_id WHERE t.owner_id=?)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM run_steps WHERE run_id IN (SELECT r.id FROM runs r JOIN tasks t ON t.id=r.task_id WHERE t.owner_id=?)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM runs WHERE task_id IN (SELECT id FROM tasks WHERE owner_id=?)")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM tasks WHERE owner_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM templates WHERE owner_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM plugins WHERE owner_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // Held only by the account, with nothing pointing back at them.
        sqlx::query("DELETE FROM notepads WHERE owner_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM api_tokens WHERE user_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM external_identities WHERE user_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM notification_default_templates WHERE owner_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // The one row that outlives the account: the audit entry is kept and its
        // actor forgotten, which is what the column's `ON DELETE SET NULL` asks
        // for. SQLite does that by itself; MySQL would leave the id behind.
        sqlx::query("UPDATE audit_logs SET actor_user_id=NULL WHERE actor_user_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM sessions WHERE user_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM password_reset_tokens WHERE user_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM email_verification_tokens WHERE user_id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let deleted = sqlx::query("DELETE FROM users WHERE id=?")
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(deleted > 0)
    }

    // ---- Site settings ----

    pub async fn get_setting(&self, key: &str) -> Result<Option<SiteSetting>> {
        let row = sqlx::query("SELECT `key`,value,updated_at FROM site_settings WHERE `key`=?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        row.map(setting_from_row).transpose()
    }

    pub async fn set_setting(&self, key: &str, input: &SetSiteSetting) -> Result<SiteSetting> {
        sqlx::query(
            &format!(
                "INSERT INTO site_settings(`key`,value,updated_at) VALUES(?,?,?) {}",
                $setting_upsert
            )
        )
        .bind(key)
        .bind(serde_json::to_string(&input.value)?)
        .bind(Utc::now().timestamp())
        .execute(&self.pool)
        .await?;
        self.get_setting(key).await?.context("setting disappeared")
    }

    pub async fn list_settings(&self) -> Result<Vec<SiteSetting>> {
        let rows = sqlx::query("SELECT `key`,value,updated_at FROM site_settings ORDER BY `key`")
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(setting_from_row).collect()
    }

    // ---- Notepads ----
    //
    // QD's `notepad` table, behind `api://util/toolbox/notepad`: the only place a
    // template can keep state across runs. `owner_id` is the account the run
    // belongs to — the plugin never reads the account from the URL.

    /// One slot. `NotepadSlot::Missing` means no row at all, which QD treats as
    /// "slot 1: create it, anything else: refuse" — so this has to stay distinct
    /// from a row holding an empty string.
    pub async fn notepad_slot(&self, owner_id: i64, notepad_id: i64) -> Result<NotepadSlot> {
        let row = sqlx::query("SELECT content FROM notepads WHERE owner_id=? AND notepad_id=?")
            .bind(owner_id)
            .bind(notepad_id)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            None => Ok(NotepadSlot::Missing),
            Some(row) => Ok(NotepadSlot::Stored(row.try_get("content")?)),
        }
    }

    /// Create or overwrite one slot. `None` writes QD's NULL content, which is
    /// what a slot QD created for a template holds until something writes to it.
    pub async fn notepad_write(
        &self,
        owner_id: i64,
        notepad_id: i64,
        content: Option<&str>,
    ) -> Result<()> {
        sqlx::query(&format!(
            "INSERT INTO notepads(owner_id,notepad_id,content,updated_at) VALUES(?,?,?,?) {}",
            $notepad_upsert
        ))
        .bind(owner_id)
        .bind(notepad_id)
        .bind(content)
        .bind(Utc::now().timestamp())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn notepad_slots(&self, owner_id: i64) -> Result<Vec<i64>> {
        let rows =
            sqlx::query("SELECT notepad_id FROM notepads WHERE owner_id=? ORDER BY notepad_id")
                .bind(owner_id)
                .fetch_all(&self.pool)
                .await?;
        rows.into_iter()
            .map(|row| row.try_get::<i64, _>("notepad_id").map_err(Into::into))
            .collect()
    }

    /// Every slot of one account, in slot order, with its content.
    ///
    /// The notepad page needs a preview and a size per slot. Doing the
    /// truncation here would mean a dialect-specific `substr`/`length` pair, and
    /// the row count is capped by `NOTEPAD_LIMIT` anyway, so the content comes
    /// back raw and the API layer decides what to show.
    pub async fn notepad_rows(&self, owner_id: i64) -> Result<Vec<NotepadRow>> {
        let rows = sqlx::query(
            "SELECT notepad_id,content,updated_at FROM notepads WHERE owner_id=? ORDER BY notepad_id",
        )
        .bind(owner_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| -> Result<NotepadRow> {
                Ok(NotepadRow {
                    notepad_id: row.try_get::<i64, _>("notepad_id")?,
                    content: row.try_get::<Option<String>, _>("content")?,
                    updated_at: row.try_get::<i64, _>("updated_at")?,
                })
            })
            .collect()
    }

    /// Delete one slot, reporting whether a row was actually removed.
    ///
    /// The template-facing `f=delete` ignores that flag: QD answers success for
    /// a slot that was never there, and a template reads the response body
    /// rather than a status code, so the port has to keep doing the same. The
    /// notepad page, on the other hand, wants the 404.
    pub async fn notepad_remove(&self, owner_id: i64, notepad_id: i64) -> Result<bool> {
        let result = sqlx::query("DELETE FROM notepads WHERE owner_id=? AND notepad_id=?")
            .bind(owner_id)
            .bind(notepad_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    // ---- Default notification templates (issue #45) ----

    /// The owner's default templates, one row per event it has written.
    ///
    /// A row whose templates were both cleared comes back as such, with two
    /// NULLs. It is deliberately not filtered out here: the row is what the
    /// editor round-trips (so a cleared setting doesn't look like one that was
    /// never touched), and every reader treats NULL as "unset" and falls
    /// through to the next template in the chain anyway.
    pub async fn notification_defaults(
        &self,
        owner_id: i64,
    ) -> Result<Vec<NotificationDefaultTemplate>> {
        let rows = sqlx::query("SELECT event,title_template,body_template FROM notification_default_templates WHERE owner_id=? ORDER BY event")
            .bind(owner_id)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter()
            .map(notification_default_from_row)
            .collect()
    }

    /// Write one event's defaults, replacing whatever was there.
    ///
    /// A blank template is stored as NULL: "cleared" and "never set" have to be
    /// the same state, or the fallback would deliver a message with an empty
    /// title instead of the built-in one.
    pub async fn set_notification_default(
        &self,
        owner_id: i64,
        event: &str,
        title_template: Option<String>,
        body_template: Option<String>,
    ) -> Result<NotificationDefaultTemplate> {
        ensure!(
            matches!(event, "success" | "failure"),
            "invalid notification event"
        );
        let title_template = title_template.and_then(blank_to_none);
        let body_template = body_template.and_then(blank_to_none);
        sqlx::query(&format!(
            "INSERT INTO notification_default_templates(owner_id,event,title_template,body_template,updated_at) VALUES(?,?,?,?,?) {}",
            $notification_default_upsert
        ))
        .bind(owner_id)
        .bind(event)
        .bind(title_template.as_deref())
        .bind(body_template.as_deref())
        .bind(Utc::now().timestamp())
        .execute(&self.pool)
        .await?;
        Ok(NotificationDefaultTemplate {
            event: event.to_string(),
            title_template,
            body_template,
        })
    }

    // ---- Password reset ----

    pub async fn create_password_reset_token(
        &self,
        user_id: i64,
        ttl_seconds: i64,
    ) -> Result<(String, i64)> {
        let token = new_token();
        let now = Utc::now().timestamp();
        let expires_at = now + ttl_seconds.max(60);
        sqlx::query(
            "INSERT INTO password_reset_tokens(token_hash,user_id,created_at,expires_at) VALUES(?,?,?,?)",
        )
        .bind(token_hash(&token))
        .bind(user_id)
        .bind(now)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok((token, expires_at))
    }

    /// Redeem a reset token; on success returns the user id and revokes the token.
    pub async fn consume_password_reset_token(
        &self,
        token: &str,
        new_password_hash: &str,
    ) -> Result<Option<i64>> {
        let now = Utc::now().timestamp();
        let row = sqlx::query(
            "SELECT user_id FROM password_reset_tokens WHERE token_hash=? AND expires_at>?",
        )
        .bind(token_hash(token))
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let user_id: i64 = row.try_get("user_id")?;
        self.change_password(user_id, new_password_hash).await?;
        sqlx::query("DELETE FROM password_reset_tokens WHERE token_hash=?")
            .bind(token_hash(token))
            .execute(&self.pool)
            .await?;
        Ok(Some(user_id))
    }

    pub async fn purge_expired_reset_tokens(&self) -> Result<u64> {
        Ok(
            sqlx::query("DELETE FROM password_reset_tokens WHERE expires_at<=?")
                .bind(Utc::now().timestamp())
                .execute(&self.pool)
                .await?
                .rows_affected(),
        )
    }

    // ---- Log retention ----

    /// Delete runs (and their steps and delivery rows) finished before the given
    /// timestamp; returns how many runs were removed.
    ///
    /// Deleted in bounded batches rather than one statement. Retention exists
    /// precisely because there is a backlog, and a single unbounded DELETE over
    /// a year of history holds one write transaction — and, on MySQL, a row lock
    /// on everything it touches — for as long as the sweep takes. Short commits
    /// keep the hourly maintenance from stalling the scheduler and the
    /// dispatcher behind it.
    pub async fn prune_run_logs(&self, before: i64) -> Result<u64> {
        // Small enough that one batch is a blink even on a slow disk, large
        // enough that a year of history is a handful of round trips.
        const BATCH: usize = 500;
        let mut total = 0u64;
        loop {
            let ids: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM runs WHERE finished_at IS NOT NULL AND finished_at<? ORDER BY id LIMIT ?",
            )
            .bind(before)
            .bind(BATCH as i64)
            .fetch_all(&self.pool)
            .await?;
            let batch_len = ids.len();
            if batch_len == 0 {
                break;
            }
            let placeholders = vec!["?"; batch_len].join(",");
            let mut transaction = self.pool.begin().await?;
            // Children first: MySQL carries no foreign keys here (see the
            // module-level note on the migrations), so nothing cascades.
            for statement in [
                format!("DELETE FROM notification_deliveries WHERE run_id IN ({placeholders})"),
                format!("DELETE FROM run_steps WHERE run_id IN ({placeholders})"),
                format!("DELETE FROM runs WHERE id IN ({placeholders})"),
            ] {
                let mut query = sqlx::query(&statement);
                for id in &ids {
                    query = query.bind(id);
                }
                query.execute(&mut *transaction).await?;
            }
            transaction.commit().await?;
            total += batch_len as u64;
            if batch_len < BATCH {
                break;
            }
        }
        Ok(total)
    }

    pub async fn count_old_runs(&self, before: i64) -> Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT COUNT(*) FROM runs WHERE finished_at IS NOT NULL AND finished_at<?",
        )
        .bind(before)
        .fetch_one(&self.pool)
        .await?)
    }

    /// One read of everything `/metrics` reports.
    ///
    /// Aggregate queries rather than counters held in memory: a counter is lost
    /// on restart and drifts from the table it is supposed to describe, and
    /// these tables are small enough that grouping them costs about as much as
    /// scraping them.
    pub async fn metrics_snapshot(&self) -> Result<MetricsSnapshot> {
        // Every status the schema allows. Listed here rather than derived from
        // the rows, so a status that currently has no runs still gets a series
        // at zero -- a disappearing series breaks rate() and alerting rules.
        const RUN_STATUSES: [&str; 6] = [
            "pending", "leased", "running", "succeeded", "failed", "cancelled",
        ];
        let mut runs_by_status = RUN_STATUSES
            .iter()
            .map(|status| ((*status).to_string(), 0i64))
            .collect::<Vec<_>>();
        let counted: Vec<(String, i64)> =
            sqlx::query_as("SELECT status, COUNT(*) FROM runs GROUP BY status")
                .fetch_all(&self.pool)
                .await?;
        for (status, count) in counted {
            match runs_by_status.iter_mut().find(|(name, _)| *name == status) {
                Some(slot) => slot.1 = count,
                // A status this build does not know about (an older schema
                // restored from a backup) is still reported, not dropped.
                None => runs_by_status.push((status, count)),
            }
        }

        let (active_runs, oldest_pending): (i64, Option<i64>) = sqlx::query_as(
            "SELECT COUNT(*), MIN(created_at) FROM runs WHERE status IN ('pending','leased','running')",
        )
        .fetch_one(&self.pool)
        .await?;
        let now = Utc::now().timestamp();
        let oldest_pending_age_seconds = oldest_pending.map_or(0, |started| (now - started).max(0));

        let mut tasks_enabled = 0i64;
        let mut tasks_disabled = 0i64;
        let counted: Vec<(i64, i64)> =
            sqlx::query_as("SELECT disabled, COUNT(*) FROM tasks GROUP BY disabled")
                .fetch_all(&self.pool)
                .await?;
        for (disabled, count) in counted {
            if disabled == 0 {
                tasks_enabled += count;
            } else {
                tasks_disabled += count;
            }
        }

        let mut deliveries_by_status = vec![("succeeded".to_string(), 0i64), ("failed".to_string(), 0)];
        let counted: Vec<(String, i64)> =
            sqlx::query_as("SELECT status, COUNT(*) FROM notification_deliveries GROUP BY status")
                .fetch_all(&self.pool)
                .await?;
        for (status, count) in counted {
            match deliveries_by_status
                .iter_mut()
                .find(|(name, _)| *name == status)
            {
                Some(slot) => slot.1 = count,
                None => deliveries_by_status.push((status, count)),
            }
        }

        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&self.pool)
            .await?;

        Ok(MetricsSnapshot {
            runs_by_status,
            active_runs,
            oldest_pending_age_seconds,
            tasks_enabled,
            tasks_disabled,
            deliveries_by_status,
            users,
        })
    }

    // ---- Two-factor authentication (TOTP) ----

    /// The stored secret and whether the user has confirmed it.
    ///
    /// The only read path for `users.totp_secret`, which is why it returns a
    /// purpose-built value rather than widening `usersFromRow`: nothing that
    /// serialises a `User` can then include the secret by accident.
    pub async fn user_totp(&self, user_id: i64) -> Result<Option<UserTotp>> {
        let row: Option<(Option<String>, bool)> =
            sqlx::query_as("SELECT totp_secret, totp_enabled FROM users WHERE id=?")
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(secret, enabled)| UserTotp { secret, enabled }))
    }

    /// Stage a secret without enabling the factor.
    ///
    /// Overwrites any previous unconfirmed secret, so a user who loses the QR
    /// code before confirming can simply start the setup again.
    pub async fn set_user_totp_secret(&self, user_id: i64, secret: &str) -> Result<bool> {
        Ok(sqlx::query("UPDATE users SET totp_secret=?, updated_at=? WHERE id=?")
            .bind(secret)
            .bind(Utc::now().timestamp())
            .bind(user_id)
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }

    /// Turn the factor on, after the caller proved a code from the user's app.
    pub async fn enable_user_totp(&self, user_id: i64) -> Result<bool> {
        let now = Utc::now().timestamp();
        Ok(sqlx::query(
            "UPDATE users SET totp_enabled=1, totp_confirmed_at=?, updated_at=? WHERE id=? AND totp_secret IS NOT NULL",
        )
        .bind(now)
        .bind(now)
        .bind(user_id)
        .execute(&self.pool)
        .await?
        .rows_affected()
            > 0)
    }

    /// Turn the factor off and forget the secret, so re-enrolling produces a
    /// new key rather than silently reusing the old one.
    pub async fn disable_user_totp(&self, user_id: i64) -> Result<bool> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("DELETE FROM totp_login_challenges WHERE user_id=?")
            .bind(user_id)
            .execute(&mut *transaction)
            .await?;
        let changed = sqlx::query(
            "UPDATE users SET totp_secret=NULL, totp_enabled=0, totp_confirmed_at=NULL, updated_at=? WHERE id=?",
        )
        .bind(Utc::now().timestamp())
        .bind(user_id)
        .execute(&mut *transaction)
        .await?
        .rows_affected()
            > 0;
        transaction.commit().await?;
        Ok(changed)
    }

    /// Remember a half-authenticated login.
    pub async fn create_totp_challenge(
        &self,
        user_id: i64,
        token_hash: &str,
        expires_at: i64,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO totp_login_challenges(user_id,token_hash,attempts,created_at,expires_at) VALUES (?,?,0,?,?)",
        )
        .bind(user_id)
        .bind(token_hash)
        .bind(Utc::now().timestamp())
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn totp_challenge_by_hash(&self, token_hash: &str) -> Result<Option<TotpChallenge>> {
        let row: Option<(i64, i64, i64, i64)> = sqlx::query_as(
            "SELECT id,user_id,attempts,expires_at FROM totp_login_challenges WHERE token_hash=?",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(id, user_id, attempts, expires_at)| TotpChallenge {
            id,
            user_id,
            attempts,
            expires_at,
        }))
    }

    /// Count one wrong code; returns the new attempt total.
    pub async fn record_totp_attempt(&self, challenge_id: i64) -> Result<i64> {
        sqlx::query("UPDATE totp_login_challenges SET attempts=attempts+1 WHERE id=?")
            .bind(challenge_id)
            .execute(&self.pool)
            .await?;
        Ok(sqlx::query_scalar("SELECT attempts FROM totp_login_challenges WHERE id=?")
            .bind(challenge_id)
            .fetch_optional(&self.pool)
            .await?
            .unwrap_or(0))
    }

    pub async fn delete_totp_challenge(&self, challenge_id: i64) -> Result<bool> {
        Ok(sqlx::query("DELETE FROM totp_login_challenges WHERE id=?")
            .bind(challenge_id)
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }

    pub async fn delete_totp_challenges_for_user(&self, user_id: i64) -> Result<u64> {
        Ok(
            sqlx::query("DELETE FROM totp_login_challenges WHERE user_id=?")
                .bind(user_id)
                .execute(&self.pool)
                .await?
                .rows_affected(),
        )
    }

    /// Drop challenges whose window closed; a login that was abandoned halfway
    /// must not leave a usable row behind indefinitely.
    pub async fn purge_expired_totp_challenges(&self, before: i64) -> Result<u64> {
        Ok(
            sqlx::query("DELETE FROM totp_login_challenges WHERE expires_at<?")
                .bind(before)
                .execute(&self.pool)
                .await?
                .rows_affected(),
        )
    }

    // ---- Email verification (MustVerifyEmail) ----

    pub async fn set_user_email(&self, user_id: i64, email: &str) -> Result<bool> {
        let email = email.trim().to_lowercase();
        ensure!(email.contains('@') && email.len() <= 255, "invalid email address");
        Ok(
            sqlx::query("UPDATE users SET email=?,email_verified=0,updated_at=? WHERE id=?")
                .bind(&email)
                .bind(Utc::now().timestamp())
                .bind(user_id)
                .execute(&self.pool)
                .await?
                .rows_affected()
                > 0,
        )
    }

    pub async fn create_email_verification_token(
        &self,
        user_id: i64,
        ttl_seconds: i64,
    ) -> Result<(String, i64)> {
        let token = new_token();
        let now = Utc::now().timestamp();
        let expires_at = now
            .checked_add(ttl_seconds.max(60))
            .context("verification token expiry overflow")?;
        sqlx::query("DELETE FROM email_verification_tokens WHERE user_id=?")
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        sqlx::query(
            "INSERT INTO email_verification_tokens(token_hash,user_id,created_at,expires_at) VALUES(?,?,?,?)",
        )
        .bind(token_hash(&token))
        .bind(user_id)
        .bind(now)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok((token, expires_at))
    }

    pub async fn consume_email_verification_token(&self, token: &str) -> Result<Option<i64>> {
        let now = Utc::now().timestamp();
        let row = sqlx::query(
            "SELECT user_id FROM email_verification_tokens WHERE token_hash=? AND expires_at>?",
        )
        .bind(token_hash(token))
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let user_id: i64 = row.try_get("user_id")?;
        sqlx::query("UPDATE users SET email_verified=1,updated_at=? WHERE id=?")
            .bind(now)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM email_verification_tokens WHERE token_hash=?")
            .bind(token_hash(token))
            .execute(&self.pool)
            .await?;
        Ok(Some(user_id))
    }

    pub async fn purge_expired_email_tokens(&self) -> Result<u64> {
        Ok(
            sqlx::query("DELETE FROM email_verification_tokens WHERE expires_at<=?")
                .bind(Utc::now().timestamp())
                .execute(&self.pool)
                .await?
                .rows_affected(),
        )
    }

    // ---- CSRF rotation ----

    pub async fn rotate_csrf(&self, session_token: &str, new_csrf_hash: &str) -> Result<bool> {
        Ok(
            sqlx::query("UPDATE sessions SET csrf_token_hash=? WHERE token_hash=?")
                .bind(new_csrf_hash)
                .bind(token_hash(session_token))
                .execute(&self.pool)
                .await?
                .rows_affected()
                > 0,
        )
    }

    // ---- Template subscriptions ----

    pub async fn create_subscription(
        &self,
        owner_id: i64,
        input: CreateTemplateSubscription,
    ) -> Result<TemplateSubscription> {
        let name = input.name.trim().to_string();
        let url = input.url.trim().to_string();
        ensure!(!name.is_empty() && name.len() <= 255, "invalid subscription name");
        ensure!(
            url.starts_with("https://") || url.starts_with("http://"),
            "subscription URL must be http(s)"
        );
        let proxy = normalize_proxy(input.proxy)?;
        let now = Utc::now().timestamp();
        let mut conn = self.pool.acquire().await?;
        sqlx::query(
            "INSERT INTO template_subscriptions(owner_id,name,url,proxy,enabled,created_at,updated_at) VALUES(?,?,?,?,1,?,?)",
        )
        .bind(owner_id)
        .bind(&name)
        .bind(&url)
        .bind(&proxy)
        .bind(now)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_subscription(id, owner_id)
            .await?
            .context("created subscription disappeared")
    }

    pub async fn list_subscriptions(&self, owner_id: i64) -> Result<Vec<TemplateSubscription>> {
        let rows = sqlx::query(&format!("{SUBSCRIPTION_FIELDS} WHERE owner_id=? ORDER BY id"))
            .bind(owner_id)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(subscription_from_row).collect()
    }

    pub async fn get_subscription(
        &self,
        id: i64,
        owner_id: i64,
    ) -> Result<Option<TemplateSubscription>> {
        let row = sqlx::query(&format!("{SUBSCRIPTION_FIELDS} WHERE id=? AND owner_id=?"))
            .bind(id)
            .bind(owner_id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(subscription_from_row).transpose()
    }

    pub async fn update_subscription(
        &self,
        id: i64,
        owner_id: i64,
        input: UpdateTemplateSubscription,
    ) -> Result<Option<TemplateSubscription>> {
        let Some(current) = self.get_subscription(id, owner_id).await? else {
            return Ok(None);
        };
        let name = input.name.unwrap_or(current.name);
        let url = input.url.unwrap_or(current.url);
        ensure!(!name.trim().is_empty() && name.len() <= 255, "invalid subscription name");
        ensure!(
            url.starts_with("https://") || url.starts_with("http://"),
            "subscription URL must be http(s)"
        );
        let enabled = input.enabled.unwrap_or(current.enabled);
        let proxy = match input.proxy {
            Some(proxy) => normalize_proxy(Some(proxy))?,
            None => current.proxy,
        };
        sqlx::query(
            "UPDATE template_subscriptions SET name=?,url=?,proxy=?,enabled=?,updated_at=? WHERE id=? AND owner_id=?",
        )
        .bind(name.trim())
        .bind(url.trim())
        .bind(&proxy)
        .bind(enabled)
        .bind(Utc::now().timestamp())
        .bind(id)
        .bind(owner_id)
        .execute(&self.pool)
        .await?;
        self.get_subscription(id, owner_id).await
    }

    pub async fn delete_subscription(&self, id: i64, owner_id: i64) -> Result<bool> {
        let mut transaction = self.pool.begin().await?;
        let owned: Option<i64> =
            sqlx::query_scalar("SELECT id FROM template_subscriptions WHERE id=? AND owner_id=?")
                .bind(id)
                .bind(owner_id)
                .fetch_optional(&mut *transaction)
                .await?;
        if owned.is_none() {
            transaction.rollback().await?;
            return Ok(false);
        }
        // `template_imports.subscription_id` cascades on SQLite only.
        sqlx::query("DELETE FROM template_imports WHERE subscription_id=?")
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        let deleted = sqlx::query("DELETE FROM template_subscriptions WHERE id=? AND owner_id=?")
            .bind(id)
            .bind(owner_id)
            .execute(&mut *transaction)
            .await?
            .rows_affected()
            > 0;
        transaction.commit().await?;
        Ok(deleted)
    }

    // ---- Template library imports (provenance for subscription sources) ----

    /// Every entry of a subscription that has been imported locally, so the
    /// library browser can mark entries installed and detect upstream updates.
    pub async fn list_template_imports(&self, subscription_id: i64) -> Result<Vec<TemplateImport>> {
        let rows = sqlx::query(
            "SELECT subscription_id,template_id,entry_name,entry_version FROM template_imports WHERE subscription_id=? ORDER BY entry_name",
        )
        .bind(subscription_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(template_import_from_row).collect()
    }

    /// Link an imported template to the source entry it came from, refreshing
    /// the recorded version on re-import. Split into an update/insert pair
    /// because the two backends spell upserts differently; `(subscription_id,
    /// entry_name)` is unique, so a lost race surfaces as an error rather than
    /// a duplicate row.
    pub async fn record_template_import(
        &self,
        subscription_id: i64,
        template_id: i64,
        entry_name: &str,
        entry_version: Option<&str>,
        source_url: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().timestamp();
        let changed = sqlx::query(
            "UPDATE template_imports SET template_id=?,entry_version=?,source_url=?,updated_at=? WHERE subscription_id=? AND entry_name=?",
        )
        .bind(template_id)
        .bind(entry_version)
        .bind(source_url)
        .bind(now)
        .bind(subscription_id)
        .bind(entry_name)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if changed == 0 {
            sqlx::query(
                "INSERT INTO template_imports(subscription_id,template_id,entry_name,entry_version,source_url,imported_at,updated_at) VALUES(?,?,?,?,?,?,?)",
            )
            .bind(subscription_id)
            .bind(template_id)
            .bind(entry_name)
            .bind(entry_version)
            .bind(source_url)
            .bind(now)
            .bind(now)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    // ---- Push requests (template publication approval) ----

    pub async fn create_push_request(
        &self,
        owner_id: i64,
        input: CreatePushRequest,
    ) -> Result<Option<PushRequest>> {
        if self.get_template_for_owner(input.template_id, owner_id).await?.is_none() {
            return Ok(None);
        }
        let already_public: bool = sqlx::query_scalar(
            "SELECT published FROM templates WHERE id=? AND owner_id=?",
        )
        .bind(input.template_id)
        .bind(owner_id)
        .fetch_one(&self.pool)
        .await?;
        if already_public {
            return Ok(None);
        }
        ensure!(
            input.note.as_deref().map(str::trim).map_or(true, |n| !n.is_empty()),
            "push request note cannot be empty"
        );
        let now = Utc::now().timestamp();
        let mut conn = self.pool.acquire().await?;
        sqlx::query(
            "INSERT INTO push_requests(owner_id,template_id,status,note,created_at) VALUES(?,?,'pending',?,?)",
        )
        .bind(owner_id)
        .bind(input.template_id)
        .bind(input.note.as_deref().map(str::trim))
        .bind(now)
        .execute(&mut *conn)
        .await?;
        let id = self.last_insert_id(&mut conn).await?;
        drop(conn);
        self.get_push_request(id).await?.context("push request disappeared").map(Some)
    }

    pub async fn get_push_request(&self, id: i64) -> Result<Option<PushRequest>> {
        let row = sqlx::query(
            "SELECT id,owner_id,template_id,status,note,reviewed_by,reviewed_at,created_at FROM push_requests WHERE id=?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(push_request_from_row).transpose()
    }

    pub async fn list_push_requests_for_owner(&self, owner_id: i64) -> Result<Vec<PushRequest>> {
        let rows = sqlx::query(
            "SELECT id,owner_id,template_id,status,note,reviewed_by,reviewed_at,created_at FROM push_requests WHERE owner_id=? ORDER BY created_at DESC,id DESC",
        )
        .bind(owner_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(push_request_from_row).collect()
    }

    pub async fn list_push_requests(
        &self,
        status: Option<&str>,
    ) -> Result<Vec<PushRequest>> {
        let rows = match status {
            Some(status) => {
                sqlx::query(
                    "SELECT id,owner_id,template_id,status,note,reviewed_by,reviewed_at,created_at FROM push_requests WHERE status=? ORDER BY created_at DESC,id DESC",
                )
                .bind(status)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "SELECT id,owner_id,template_id,status,note,reviewed_by,reviewed_at,created_at FROM push_requests ORDER BY created_at DESC,id DESC",
                )
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.into_iter().map(push_request_from_row).collect()
    }

    pub async fn decide_push_request(
        &self,
        id: i64,
        reviewer_id: i64,
        input: &DecidePushRequest,
    ) -> Result<Option<PushRequest>> {
        let Some(request) = self.get_push_request(id).await? else {
            return Ok(None);
        };
        if request.status != "pending" {
            return Ok(None);
        }
        let now = Utc::now().timestamp();
        let status = if input.approve { "approved" } else { "rejected" };
        sqlx::query(
            "UPDATE push_requests SET status=?,note=COALESCE(?,note),reviewed_by=?,reviewed_at=? WHERE id=?",
        )
        .bind(status)
        .bind(input.note.as_deref())
        .bind(reviewer_id)
        .bind(now)
        .bind(id)
        .execute(&self.pool)
        .await?;
        if input.approve {
            let _ = self
                .set_template_published(request.template_id, request.owner_id, true)
                .await;
        }
        self.get_push_request(id).await
    }

    /// Find an existing QD HAR template by owner and display name so a
    /// subscription re-sync can update it in place instead of duplicating it.
    pub async fn find_template_by_name(
        &self,
        owner_id: i64,
        name: &str,
    ) -> Result<Option<i64>> {
        Ok(sqlx::query_scalar(
            "SELECT id FROM templates WHERE owner_id=? AND name=? AND source_format='qd_har' ORDER BY id LIMIT 1",
        )
        .bind(owner_id)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?)
    }

    // ---- Backup & restore ----

    pub async fn export_data(&self) -> Result<serde_json::Value> {
        use serde_json::{Map, Value as JsonValue};
        let mut out = Map::new();
        // Metadata so restores can be validated before the destructive import.
        out.insert("schema_version".to_string(), JsonValue::from(1));
        out.insert(
            "exported_at".to_string(),
            JsonValue::from(Utc::now().timestamp()),
        );
        let mut conn = self.pool.acquire().await?;
        if stringify!($db) == "MySql" {
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .execute(&mut *conn).await?;
        }
        let mut snapshot = conn.begin().await?;
        for table in BACKUP_TABLES {
            let rows: Vec<JsonValue> = sqlx::query(&format!("SELECT * FROM `{table}`"))
                .fetch_all(&mut *snapshot)
                .await?
                .into_iter()
                .map(|row| {
                    let mut m = Map::new();
                    for column in row.columns() {
                        let name = column.name().to_string();
                        let value =
                            if let Ok(v) = row.try_get::<Option<i64>, _>(name.as_str()) {
                                v.map(JsonValue::from).unwrap_or(JsonValue::Null)
                            } else if let Ok(v) = row.try_get::<Option<f64>, _>(name.as_str()) {
                                v.map(JsonValue::from).unwrap_or(JsonValue::Null)
                            } else if let Ok(v) = row.try_get::<Option<String>, _>(name.as_str()) {
                                v.map(JsonValue::String).unwrap_or(JsonValue::Null)
                            } else if let Ok(v) = row.try_get::<Option<Vec<u8>>, _>(name.as_str()) {
                                v.map(|b| JsonValue::String(String::from_utf8_lossy(&b).into_owned()))
                                    .unwrap_or(JsonValue::Null)
                            } else {
                                JsonValue::Null
                            };
                        m.insert(name, value);
                    }
                    Ok::<_, anyhow::Error>(JsonValue::Object(m))
                })
                .collect::<Result<Vec<_>>>()?;
            out.insert(table.to_string(), JsonValue::Array(rows));
        }
        snapshot.commit().await?;
        Ok(JsonValue::Object(out))
    }

    pub async fn import_data(&self, backup: &serde_json::Value) -> Result<()> {
        use serde_json::Value as JsonValue;
        let Some(object) = backup.as_object() else {
            anyhow::bail!("backup must be a JSON object of tables");
        };
        // Destructive full-table import: refuse anything that was not produced
        // by a matching exporter so a wrong payload cannot wipe the database.
        let version = object
            .get("schema_version")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        ensure!(
            version == 1,
            "unsupported backup schema_version {version} (expected 1)"
        );
        for table in LEGACY_BACKUP_TABLES {
            ensure!(object.contains_key(table), "missing required backup table {table}");
        }
        let mut inserts = Vec::new();
        for (table, value) in object {
            if matches!(table.as_str(), "schema_version" | "exported_at") {
                continue;
            }
            ensure!(BACKUP_TABLES.contains(&table.as_str()), "unknown backup table {table}");
            let rows = value.as_array().with_context(|| format!("backup table {table} must be an array"))?;
            let Some(first) = rows.first() else { continue; };
            let first = first.as_object().with_context(|| format!("invalid first row in backup table {table}"))?;
            ensure!(!first.is_empty(), "empty row in backup table {table}");
            let schema = self.pool.describe(&format!("SELECT * FROM `{table}` WHERE 1=0")).await?;
            let columns: Vec<_> = first.keys().cloned().collect();
            for column in &columns {
                ensure!(schema.columns().iter().any(|valid| valid.name() == column),
                    "unknown column {column} in backup table {table}");
            }
            for (index, row) in rows.iter().enumerate() {
                let row = row.as_object().with_context(|| format!("invalid row {index} in backup table {table}"))?;
                ensure!(row.len() == columns.len() && columns.iter().all(|column| row.contains_key(column)),
                    "inconsistent columns in row {index} of backup table {table}");
                ensure!(row.values().all(|value| !value.is_array() && !value.is_object() && (!value.is_u64() || value.is_i64())),
                    "invalid value in row {index} of backup table {table}");
            }
            inserts.push((table.as_str(), columns, rows));
        }
        let mut tx = self.pool.begin().await?;
        // Backwards through the load order, so a child table is always cleared
        // before the parent it points at. Every table is cleared, not only the
        // ones this backup happens to carry: rows left in a table the file does
        // not mention would keep pointing at accounts this import is about to
        // replace.
        for table in BACKUP_TABLES.iter().rev() {
            sqlx::query(&format!("DELETE FROM `{table}`"))
                .execute(&mut *tx)
                .await?;
        }
        // Load in dependency order regardless of the JSON key order. A backup
        // written before a table existed simply has no rows for it, so the
        // format needs no version bump for the tables added since.
        for table in BACKUP_TABLES {
            let Some((_, columns, rows)) = inserts.iter().find(|(name, _, _)| *name == table) else {
                continue;
            };
            let sql = insert_statement(table, columns);
            for row in *rows {
                let mut query = sqlx::query::<$db>(&sql);
                for column in columns {
                    let value = row[column].clone();
                    query = match value {
                        JsonValue::Null => query.bind(Option::<i64>::None),
                        JsonValue::Number(n) => {
                            if let Some(i) = n.as_i64() {
                                query.bind(i)
                            } else if let Some(f) = n.as_f64() {
                                query.bind(f)
                            } else {
                                query.bind(Option::<i64>::None)
                            }
                        }
                        JsonValue::String(s) => query.bind(s),
                        JsonValue::Bool(b) => query.bind(b),
                        other => query.bind(other.to_string()),
                    };
                }
                query.execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
            }

fn setting_from_row(row: $row) -> Result<SiteSetting> {
    Ok(SiteSetting {
        key: row.try_get("key")?,
        value: serde_json::from_str(&row.try_get::<String, _>("value")?)?,
        updated_at: row.try_get("updated_at")?,
    })
}

const TASK_FIELDS: &str = "SELECT id,name,cron,method,url,headers,body,disabled,created_at,updated_at,last_run_at,last_status,last_error,template_id,grp,timeout_seconds,retry_count,retry_interval_seconds,priority,timezone,random_delay_max_seconds,variables,proxy,(SELECT COUNT(*) FROM notification_actions WHERE notification_actions.task_id = tasks.id) AS notification_action_count FROM tasks";
const TEMPLATE_FIELDS: &str = "SELECT id,name,description,schema_version,definition,source_format,source,created_at,updated_at,grp,(SELECT COUNT(*) FROM tasks WHERE tasks.template_id = templates.id) AS task_count FROM templates";
const SUBSCRIPTION_FIELDS: &str = "SELECT id,owner_id,name,url,proxy,enabled,created_at,updated_at FROM template_subscriptions";
// `trigger` is a MySQL reserved word, hence the backticks (SQLite tolerates
// them as well). Every other reference to this column in the file must be
// quoted the same way or MySQL deployments fail with a 1064 syntax error.
const RUN_FIELDS: &str = "SELECT id,task_id,status,http_status,error,log,NULL AS failure_trace,started_at,finished_at,created_at,lease_owner,lease_expires_at,attempt,cancel_requested,run_after,retry_of,`trigger` FROM runs";

const NOTIFICATION_DELIVERY_FIELDS: &str = "SELECT id,run_id,task_id,action_id,channel_id,channel_kind,event,attempt,status,http_status,error,created_at FROM notification_deliveries";
/// The same shape as [`RUN_FIELDS`], plus the diagnostic blob. Only the
/// dedicated failure-trace query selects it; list and aggregate reads keep it
/// out of memory and off the wire.
const RUN_FIELDS_WITH_TRACE: &str = "SELECT id,task_id,status,http_status,error,log,failure_trace,started_at,finished_at,created_at,lease_owner,lease_expires_at,attempt,cancel_requested,run_after,retry_of,`trigger` FROM runs";
/// `RUN_FIELDS` with every column qualified by the `r` alias, for the queries
/// that join `tasks` (a bare `id` is ambiguous against `tasks.id`).
const RUN_FIELDS_QUALIFIED: &str = "SELECT r.id,r.task_id,r.status,r.http_status,r.error,r.log,NULL AS failure_trace,r.started_at,r.finished_at,r.created_at,r.lease_owner,r.lease_expires_at,r.attempt,r.cancel_requested,r.run_after,r.retry_of,r.`trigger` FROM runs r JOIN tasks t ON t.id=r.task_id";
const USER_FIELDS: &str = "SELECT id,username,role,disabled,avatar_id,email,email_verified,created_at,updated_at FROM users";

fn user_from_row(row: &$row) -> Result<User> {
    Ok(User {
        id: row.try_get("id")?,
        username: row.try_get("username")?,
        role: row.try_get("role")?,
        disabled: row.try_get("disabled")?,
        avatar_id: row.try_get("avatar_id")?,
        email: row.try_get("email")?,
        email_verified: row.try_get("email_verified")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn credentials_from_row(row: &$row) -> Result<UserCredentials> {
    Ok(UserCredentials {
        user: user_from_row(row)?,
        password_hash: row.try_get("password_hash")?,
        session_version: row.try_get("session_version")?,
    })
}

fn authenticated_session_from_row(row: &$row) -> Result<AuthenticatedSession> {
    Ok(AuthenticatedSession {
        user: user_from_row(row)?,
        csrf_token_hash: row.try_get("csrf_token_hash")?,
        expires_at: row.try_get("expires_at")?,
    })
}

fn api_token_from_row(row: $row) -> Result<ApiToken> {
    Ok(ApiToken {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        created_at: row.try_get("created_at")?,
        last_used_at: row.try_get("last_used_at")?,
        expires_at: row.try_get("expires_at")?,
    })
}

fn external_identity_from_row(row: $row) -> Result<ExternalIdentity> {
    Ok(ExternalIdentity {
        id: row.try_get("id")?,
        user_id: row.try_get("user_id")?,
        provider: row.try_get("provider")?,
        issuer: row.try_get("issuer")?,
        subject: row.try_get("subject")?,
        email: row.try_get("email")?,
        created_at: row.try_get("created_at")?,
        last_login_at: row.try_get("last_login_at")?,
    })
}

fn oidc_login_state_from_row(row: $row) -> Result<OidcLoginState> {
    Ok(OidcLoginState {
        state_hash: row.try_get("state_hash")?,
        nonce_hash: row.try_get("nonce_hash")?,
        pkce_verifier_encrypted: row.try_get("pkce_verifier_encrypted")?,
        redirect_uri: row.try_get("redirect_uri")?,
        created_at: row.try_get("created_at")?,
        expires_at: row.try_get("expires_at")?,
    })
}

/// True when any of `claim_groups` appears in `admin_groups` (both compared
/// case-sensitively after trimming). Empty `admin_groups` never grants admin.
fn groups_overlap(claim_groups: &[String], admin_groups: &[&str]) -> bool {
    admin_groups.iter().any(|wanted| {
        let wanted = wanted.trim();
        !wanted.is_empty() && claim_groups.iter().any(|g| g.trim() == wanted)
    })
}

fn task_from_row(row: $row) -> Result<Task> {
    let headers: String = row.try_get("headers")?;
    let variables: Option<String> = row.try_get("variables")?;
    Ok(Task {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        cron: row.try_get("cron")?,
        method: row.try_get("method")?,
        url: row.try_get("url")?,
        headers: serde_json::from_str(&headers).context("invalid task headers in database")?,
        body: row.try_get("body")?,
        disabled: row.try_get("disabled")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        last_run_at: row.try_get("last_run_at")?,
        last_status: row.try_get("last_status")?,
        last_error: row.try_get("last_error")?,
        template_id: row.try_get("template_id")?,
        grp: row.try_get("grp")?,
        timeout_seconds: row.try_get("timeout_seconds")?,
        retry_count: row.try_get("retry_count")?,
        retry_interval_seconds: row.try_get("retry_interval_seconds")?,
        priority: row.try_get("priority")?,
        timezone: row.try_get("timezone")?,
        random_delay_max_seconds: row.try_get("random_delay_max_seconds")?,
        proxy: row.try_get("proxy")?,
        notification_action_count: row.try_get("notification_action_count")?,
        variables: variables
            .map(|v| serde_json::from_str(&v).context("invalid task variables in database"))
            .transpose()?,
    })
}

fn run_step_from_row(row: $row) -> Result<RunStep> {
    Ok(RunStep {
        id: row.try_get("id")?,
        run_id: row.try_get("run_id")?,
        step_index: row.try_get("step_index")?,
        name: row.try_get("name")?,
        status: row.try_get("status")?,
        http_status: row.try_get("http_status")?,
        body_size: row.try_get("body_size")?,
        error: row.try_get("error")?,
        started_at: row.try_get("started_at")?,
        finished_at: row.try_get("finished_at")?,
    })
}

fn notification_delivery_record_from_row(row: $row) -> Result<NotificationDeliveryRecord> {
    Ok(NotificationDeliveryRecord {
        id: row.try_get("id")?,
        run_id: row.try_get("run_id")?,
        task_id: row.try_get("task_id")?,
        action_id: row.try_get("action_id")?,
        channel_id: row.try_get("channel_id")?,
        channel_kind: row.try_get("channel_kind")?,
        event: row.try_get("event")?,
        attempt: row.try_get("attempt")?,
        status: row.try_get("status")?,
        http_status: row.try_get("http_status")?,
        error: row.try_get("error")?,
        created_at: row.try_get("created_at")?,
    })
}

/// Render a native template's declared variable value as the text the new-task
/// form shows. A string keeps its text; other JSON scalars use their JSON form,
/// which is what a `{{var}}` read would render anyway.
fn default_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn template_from_row(row: $row) -> Result<Template> {
    let definition: String = row.try_get("definition")?;
    let source_format: String = row.try_get("source_format")?;
    let source: Option<String> = row.try_get("source")?;
    let (definition, qd_har) = match source_format.as_str() {
        "qd_har" => (
            None,
            Some(serde_json::from_str::<serde_json::Value>(
                source.as_deref().context("QD HAR source is missing")?,
            )?),
        ),
        "native_v1" => (
            Some(
                serde_json::from_str::<TemplateDefinition>(&definition)
                    .context("invalid template definition in database")?,
            ),
            None,
        ),
        value => return Err(anyhow!("unsupported template source format: {value}")),
    };
    // The variable list is derived, not stored: QD computes it when a template
    // is saved, but doing it on read keeps existing rows correct after fixes to
    // the extractor (see QdHar::variables).
    let variables = match (&definition, &qd_har) {
        (_, Some(har)) => QdHar::parse_qd(har.clone())
            .map(|har| har.variables())
            .unwrap_or_default(),
        (Some(definition), None) => definition.variables.keys().cloned().collect(),
        (None, None) => Vec::new(),
    };
    // QD computes this from the parsed AST when the template is saved
    // (`HARSave.post`'s `init_env`); native templates already carry it in their
    // declared `variables` map. Derived on read like `variables` so a fix to the
    // extractor applies to rows already in the database.
    let variable_defaults = match (&definition, &qd_har) {
        (_, Some(har)) => QdHar::parse_qd(har.clone())
            .map(|har| har.defaults())
            .unwrap_or_default(),
        (Some(definition), None) => definition
            .variables
            .iter()
            .map(|(name, value)| (name.clone(), default_text(value)))
            .collect(),
        (None, None) => BTreeMap::new(),
    };
    Ok(Template {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        schema_version: row.try_get("schema_version")?,
        source_format,
        definition,
        qd_har,
        variables,
        variable_defaults,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        task_count: row.try_get("task_count")?,
        grp: row.try_get("grp")?,
    })
}

fn run_from_row(row: $row) -> Result<Run> {
    Ok(Run {
        id: row.try_get("id")?,
        task_id: row.try_get("task_id")?,
        status: row.try_get("status")?,
        http_status: row.try_get("http_status")?,
        error: row.try_get("error")?,
        log: row.try_get("log")?,
        failure_trace: row.try_get("failure_trace")?,
        started_at: row.try_get("started_at")?,
        finished_at: row.try_get("finished_at")?,
        created_at: row.try_get("created_at")?,
        lease_owner: row.try_get("lease_owner")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        attempt: row.try_get("attempt")?,
        cancel_requested: row.try_get("cancel_requested")?,
        run_after: row.try_get("run_after")?,
        retry_of: row.try_get("retry_of")?,
        trigger: row.try_get("trigger")?,
    })
}

fn notification_from_row(row: $row) -> Result<NotificationChannel> {
    Ok(NotificationChannel {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        kind: row.try_get("kind")?,
        config: serde_json::from_str(&row.try_get::<String, _>("config")?)?,
        enabled: row.try_get("enabled")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn template_import_from_row(row: $row) -> Result<TemplateImport> {
    Ok(TemplateImport {
        subscription_id: row.try_get("subscription_id")?,
        template_id: row.try_get("template_id")?,
        entry_name: row.try_get("entry_name")?,
        entry_version: row.try_get("entry_version")?,
    })
}

fn notification_action_from_row(row: $row) -> Result<NotificationAction> {
    Ok(NotificationAction {
        id: row.try_get("id")?,
        task_id: row.try_get("task_id")?,
        channel_id: row.try_get("channel_id")?,
        event: row.try_get("event")?,
        failure_threshold: row.try_get("failure_threshold")?,
        automatic_only: row.try_get("automatic_only")?,
        title_template: row.try_get("title_template")?,
        body_template: row.try_get("body_template")?,
        created_at: row.try_get("created_at")?,
    })
}

fn notification_default_from_row(row: $row) -> Result<NotificationDefaultTemplate> {
    Ok(NotificationDefaultTemplate {
        event: row.try_get("event")?,
        title_template: row.try_get("title_template")?,
        body_template: row.try_get("body_template")?,
    })
}

fn notification_delivery_from_row(row: $row) -> Result<NotificationDelivery> {
    Ok(NotificationDelivery {
        channel: NotificationChannel {
            id: row.try_get("channel_id")?,
            name: row.try_get("channel_name")?,
            kind: row.try_get("channel_kind")?,
            config: serde_json::from_str(&row.try_get::<String, _>("channel_config")?)?,
            enabled: row.try_get("channel_enabled")?,
            created_at: row.try_get("channel_created_at")?,
            updated_at: row.try_get("channel_updated_at")?,
        },
        action: NotificationAction {
            id: row.try_get("action_id")?,
            task_id: row.try_get("action_task_id")?,
            channel_id: row.try_get("action_channel_id")?,
            event: row.try_get("action_event")?,
            failure_threshold: row.try_get("failure_threshold")?,
            automatic_only: row.try_get("automatic_only")?,
            title_template: row.try_get("title_template")?,
            body_template: row.try_get("body_template")?,
            created_at: row.try_get("action_created_at")?,
        },
    })
}

fn plugin_from_row(row: $row) -> Result<PluginManifest> {
    Ok(PluginManifest {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        command: row.try_get("command")?,
        config: serde_json::from_str(&row.try_get::<String, _>("config")?)?,
        enabled: row.try_get("enabled")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn subscription_from_row(row: $row) -> Result<TemplateSubscription> {
    Ok(TemplateSubscription {
        id: row.try_get("id")?,
        owner_id: row.try_get("owner_id")?,
        name: row.try_get("name")?,
        url: row.try_get("url")?,
        proxy: row.try_get("proxy")?,
        enabled: row.try_get("enabled")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn push_request_from_row(row: $row) -> Result<PushRequest> {
    Ok(PushRequest {
        id: row.try_get("id")?,
        owner_id: row.try_get("owner_id")?,
        template_id: row.try_get("template_id")?,
        status: row.try_get("status")?,
        note: row.try_get("note")?,
        reviewed_by: row.try_get("reviewed_by")?,
        reviewed_at: row.try_get("reviewed_at")?,
        created_at: row.try_get("created_at")?,
    })
}
            }
        }
    }
define_store!(
    sqlite_store,
    Sqlite,
    SqlitePool,
    SqlitePoolOptions,
    sqlite_options,
    &SQLITE_MIGRATOR,
    SqliteRow,
    "SELECT last_insert_rowid()",
    sqlite_username_cmp,
    "ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
    "ON CONFLICT(owner_id,notepad_id) DO UPDATE SET content=excluded.content, updated_at=excluded.updated_at",
    "ON CONFLICT(owner_id,event) DO UPDATE SET title_template=excluded.title_template, body_template=excluded.body_template, updated_at=excluded.updated_at",
    sqlite_preflight,
    sqlite_write_probe
);

define_store!(
    mysql_store,
    MySql,
    MySqlPool,
    MySqlPoolOptions,
    mysql_options,
    &MYSQL_MIGRATOR,
    MySqlRow,
    "SELECT CAST(LAST_INSERT_ID() AS SIGNED)",
    mysql_username_cmp,
    "ON DUPLICATE KEY UPDATE value=VALUES(value), updated_at=VALUES(updated_at)",
    "ON DUPLICATE KEY UPDATE content=VALUES(content), updated_at=VALUES(updated_at)",
    "ON DUPLICATE KEY UPDATE title_template=VALUES(title_template), body_template=VALUES(body_template), updated_at=VALUES(updated_at)",
    no_preflight,
    no_write_probe
);
macro_rules! delegate {
    ($(pub async fn $name:ident($($arg:ident: $ty:ty),*) -> $ret:ty { $($call:ident),* };)*) => {
        $(
            // The signature is the wrapped method's, copied mechanically; a
            // method with many arguments is judged where it is written, not here.
            #[allow(clippy::too_many_arguments)]
            pub async fn $name(&self, $($arg: $ty),*) -> $ret {
                match self {
                    Store::Sqlite(s) => s.$name($($call),*).await,
                    Store::MySql(s) => s.$name($($call),*).await,
                }
            }
        )*
    };
}

impl Store {
    #[cfg(test)]
    pub(crate) fn sqlite_pool(&self) -> &SqlitePool {
        match self {
            Store::Sqlite(s) => &s.pool,
            Store::MySql(_) => panic!("mysql not available in tests"),
        }
    }
}

/// Runtime database backend. The API and scheduler layers work with this enum
/// so SQLite and MySQL deployments share one binary and one code path.
#[derive(Clone)]
pub enum Store {
    Sqlite(sqlite_store::Store),
    MySql(mysql_store::Store),
}

impl Store {
    pub async fn connect(url: &str, min_connections: u32, max_connections: u32) -> Result<Self> {
        Self::connect_with_timeouts(
            url,
            min_connections,
            max_connections,
            Duration::from_secs(30),
            Duration::from_secs(600),
        )
        .await
    }

    pub async fn connect_with_timeouts(
        url: &str,
        min_connections: u32,
        max_connections: u32,
        acquire_timeout: Duration,
        idle_timeout: Duration,
    ) -> Result<Self> {
        if url.starts_with("mysql://") || url.starts_with("mysql+") {
            Ok(Self::MySql(
                mysql_store::Store::connect_with_timeouts(
                    url,
                    min_connections,
                    max_connections,
                    acquire_timeout,
                    idle_timeout,
                )
                .await?,
            ))
        } else {
            Ok(Self::Sqlite(
                sqlite_store::Store::connect_with_timeouts(
                    url,
                    min_connections,
                    max_connections,
                    acquire_timeout,
                    idle_timeout,
                )
                .await?,
            ))
        }
    }

    delegate! {
        pub async fn ready() -> Result<()> {  };
        pub async fn create_user(username: &str, password_hash: &str, role: &str) -> Result<User> { username, password_hash, role };
        pub async fn create_first_admin(username: &str, password_hash: &str) -> Result<Option<User>> { username, password_hash };
        pub async fn get_user(id: i64) -> Result<Option<User>> { id };
        pub async fn credentials_by_username(username: &str) -> Result<Option<UserCredentials>> { username };
        pub async fn external_identity_for(provider: &str, issuer: &str, subject: &str) -> Result<Option<ExternalIdentity>> { provider, issuer, subject };
        pub async fn resolve_external_identity(claim: &ExternalIdentityClaim, auto_create: bool, default_role: &str, admin_groups: &[&str]) -> Result<ExternalLoginResolution> { claim, auto_create, default_role, admin_groups };
        pub async fn insert_oidc_login_state(state_hash: &str, nonce_hash: &str, pkce_verifier_encrypted: &str, redirect_uri: &str, expires_at: i64) -> Result<()> { state_hash, nonce_hash, pkce_verifier_encrypted, redirect_uri, expires_at };
        pub async fn take_oidc_login_state(state_hash: &str) -> Result<Option<OidcLoginState>> { state_hash };
        pub async fn purge_expired_oidc_login_states() -> Result<u64> {  };
        pub async fn create_session(user_id: i64, ttl: Duration) -> Result<IssuedSession> { user_id, ttl };
        pub async fn authenticate_session(session_token: &str) -> Result<Option<AuthenticatedSession>> { session_token };
        pub async fn create_api_token(user_id: i64, input: CreateApiToken) -> Result<IssuedApiToken> { user_id, input };
        pub async fn list_api_tokens(user_id: i64) -> Result<Vec<ApiToken>> { user_id };
        pub async fn delete_api_token(id: i64, user_id: i64) -> Result<bool> { id, user_id };
        pub async fn authenticate_api_token(token: &str) -> Result<Option<AuthenticatedSession>> { token };
        pub async fn revoke_session(session_token: &str) -> Result<bool> { session_token };
        pub async fn revoke_all_sessions(user_id: i64) -> Result<()> { user_id };
        pub async fn change_password(user_id: i64, password_hash: &str) -> Result<bool> { user_id, password_hash };
        pub async fn change_avatar(user_id: i64, avatar_id: &str) -> Result<Option<User>> { user_id, avatar_id };
        pub async fn record_audit(actor_user_id: Option<i64>, action: &str, resource_type: Option<&str>, resource_id: Option<i64>, request_id: Option<&str>, details: &serde_json::Value) -> Result<()> { actor_user_id, action, resource_type, resource_id, request_id, details };
        pub async fn purge_expired_sessions() -> Result<u64> {  };
        pub async fn create(input: CreateTask) -> Result<Task> { input };
        pub async fn create_for_owner(owner_id: i64, input: CreateTask) -> Result<Task> { owner_id, input };
        pub async fn list() -> Result<Vec<Task>> {  };
        pub async fn list_for_owner(owner_id: i64) -> Result<Vec<Task>> { owner_id };
        pub async fn list_for_owner_with_group(owner_id: i64, grp: Option<&str>) -> Result<Vec<Task>> { owner_id, grp };
        pub async fn get(id: i64) -> Result<Option<Task>> { id };
        pub async fn get_for_owner(id: i64, owner_id: i64) -> Result<Option<Task>> { id, owner_id };
        pub async fn update(id: i64, input: UpdateTask) -> Result<Option<Task>> { id, input };
        pub async fn update_for_owner(id: i64, owner_id: i64, input: UpdateTask) -> Result<Option<Task>> { id, owner_id, input };
        pub async fn delete(id: i64) -> Result<bool> { id };
        pub async fn delete_for_owner(id: i64, owner_id: i64) -> Result<bool> { id, owner_id };
        pub async fn record_run(id: i64, status: Option<u16>, error: Option<&str>) -> Result<()> { id, status, error };
        pub async fn start_run(task_id: i64) -> Result<Run> { task_id };
        pub async fn enqueue_run(task_id: i64) -> Result<Option<Run>> { task_id };
        pub async fn enqueue_run_with_trigger(task_id: i64, trigger: &str) -> Result<Option<Run>> { task_id, trigger };
        pub async fn enqueue_delayed_run(task_id: i64, delay_seconds: i64) -> Result<Option<Run>> { task_id, delay_seconds };
        pub async fn schedule_retry(task_id: i64, retry_of: i64, delay_seconds: i64) -> Result<Option<Run>> { task_id, retry_of, delay_seconds };
        pub async fn count_retries(original_run_id: i64) -> Result<i64> { original_run_id };
        pub async fn count_recent_failures(task_id: i64) -> Result<i64> { task_id };
        pub async fn claim_run(worker: &str, lease_seconds: i64) -> Result<Option<Run>> { worker, lease_seconds };
        pub async fn claim_run_limited(worker: &str, lease_seconds: i64, max_per_owner: u32) -> Result<Option<Run>> { worker, lease_seconds, max_per_owner };
        pub async fn start_leased_run(run_id: i64, worker: &str) -> Result<bool> { run_id, worker };
        pub async fn renew_run(run_id: i64, worker: &str, lease_seconds: i64) -> Result<bool> { run_id, worker, lease_seconds };
        pub async fn cancel_run(run_id: i64) -> Result<bool> { run_id };
        pub async fn recover_expired_runs() -> Result<u64> {  };
        pub async fn finish_run(run_id: i64, http_status: Option<u16>, error: Option<&str>) -> Result<()> { run_id, http_status, error };
        pub async fn finish_leased_run(run_id: i64, worker: &str, completion: RunCompletion<'_>) -> Result<Option<String>> { run_id, worker, completion };
        pub async fn record_run_log(run_id: i64, log: &str) -> Result<()> { run_id, log };
        pub async fn record_latest_failed_run_trace(task_id: i64, run_id: i64, trace: &str) -> Result<()> { task_id, run_id, trace };
        pub async fn delete_run(run_id: i64) -> Result<bool> { run_id };
        pub async fn delete_runs_for_owner(owner_id: i64) -> Result<u64> { owner_id };
        pub async fn delete_all_runs() -> Result<u64> {  };
        pub async fn delete_runs_for_task(task_id: i64) -> Result<u64> { task_id };
        pub async fn record_run_step(step: &RunStep) -> Result<()> { step };
        pub async fn record_leased_run_step(step: &RunStep, worker: &str) -> Result<bool> { step, worker };
        pub async fn list_run_steps(run_id: i64) -> Result<Vec<RunStep>> { run_id };
        pub async fn list_run_steps_for_owner(run_id: i64, owner_id: i64) -> Result<Option<Vec<RunStep>>> { run_id, owner_id };
        pub async fn get_run(id: i64) -> Result<Option<Run>> { id };
        pub async fn list_task_runs(task_id: i64) -> Result<Vec<Run>> { task_id };
        pub async fn list_task_runs_for_owner(task_id: i64, owner_id: i64) -> Result<Option<Vec<Run>>> { task_id, owner_id };
        pub async fn latest_failed_run_trace_for_owner(task_id: i64, owner_id: i64) -> Result<Option<Run>> { task_id, owner_id };
        pub async fn search_runs_for_owner(owner_id: i64, filter: &RunFilter) -> Result<Vec<Run>> { owner_id, filter };
        pub async fn run_calendar_for_owner(owner_id: i64, from: i64, to: i64, tz: chrono_tz::Tz) -> Result<Vec<RunCalendarDay>> { owner_id, from, to, tz };
        pub async fn create_notification_channel(owner_id: i64, input: CreateNotificationChannel) -> Result<NotificationChannel> { owner_id, input };
        pub async fn list_notification_channels(owner_id: i64) -> Result<Vec<NotificationChannel>> { owner_id };
        pub async fn get_notification_channel(id: i64, owner_id: i64) -> Result<Option<NotificationChannel>> { id, owner_id };
        pub async fn update_notification_channel(id: i64, owner_id: i64, input: UpdateNotificationChannel) -> Result<Option<NotificationChannel>> { id, owner_id, input };
        pub async fn delete_notification_channel(id: i64, owner_id: i64) -> Result<bool> { id, owner_id };
        pub async fn create_notification_action(task_id: i64, owner_id: i64, input: CreateNotificationAction) -> Result<Option<NotificationAction>> { task_id, owner_id, input };
        pub async fn create_notification_actions_for_tasks(owner_id: i64, task_ids: &[i64], input: CreateNotificationAction) -> Result<usize> { owner_id, task_ids, input };
        pub async fn list_notification_actions(task_id: i64, owner_id: i64) -> Result<Option<Vec<NotificationAction>>> { task_id, owner_id };
        pub async fn list_all_notification_actions(owner_id: i64) -> Result<Vec<NotificationAction>> { owner_id };
        pub async fn delete_notification_action(id: i64, owner_id: i64) -> Result<bool> { id, owner_id };
        pub async fn delete_notification_actions_for_task(task_id: i64, owner_id: i64) -> Result<u64> { task_id, owner_id };
        pub async fn update_notification_action(id: i64, owner_id: i64, input: UpdateNotificationAction) -> Result<Option<NotificationAction>> { id, owner_id, input };
        pub async fn get_notification_action(id: i64, owner_id: i64) -> Result<Option<NotificationAction>> { id, owner_id };
        pub async fn notification_defaults(owner_id: i64) -> Result<Vec<NotificationDefaultTemplate>> { owner_id };
        pub async fn set_notification_default(owner_id: i64, event: &str, title_template: Option<String>, body_template: Option<String>) -> Result<NotificationDefaultTemplate> { owner_id, event, title_template, body_template };
        pub async fn notification_channels_for_event(task_id: i64, event: &str) -> Result<Vec<NotificationDelivery>> { task_id, event };
        pub async fn record_notification_delivery(run_id: i64, task_id: i64, action_id: Option<i64>, channel_id: Option<i64>, channel_kind: &str, event: &str, attempt: i64, status: &str, http_status: Option<u16>, error: Option<&str>) -> Result<i64> { run_id, task_id, action_id, channel_id, channel_kind, event, attempt, status, http_status, error };
        pub async fn list_notification_deliveries_for_run(run_id: i64) -> Result<Vec<NotificationDeliveryRecord>> { run_id };
        pub async fn list_notification_deliveries_for_run_owner(run_id: i64, owner_id: i64) -> Result<Option<Vec<NotificationDeliveryRecord>>> { run_id, owner_id };
        pub async fn get_notification_delivery(id: i64) -> Result<Option<NotificationDeliveryRecord>> { id };
        pub async fn list_retryable_deliveries(max_attempts: i64, now: i64) -> Result<Vec<NotificationDeliveryRecord>> { max_attempts, now };
        pub async fn claim_delivery_retry(delivery: &NotificationDeliveryRecord, token: &str) -> Result<bool> { delivery, token };
        pub async fn finish_delivery_retry(delivery: &NotificationDeliveryRecord, token: &str, error: Option<&str>) -> Result<bool> { delivery, token, error };
        pub async fn count_notification_attempts(run_id: i64, action_id: i64, channel_id: i64, event: &str) -> Result<i64> { run_id, action_id, channel_id, event };
        pub async fn create_plugin(owner_id: i64, input: CreatePluginManifest) -> Result<PluginManifest> { owner_id, input };
        pub async fn list_plugins(owner_id: i64) -> Result<Vec<PluginManifest>> { owner_id };
        pub async fn list_enabled_plugins(owner_id: i64) -> Result<Vec<PluginManifest>> { owner_id };
        pub async fn task_owner_id(task_id: i64) -> Result<Option<i64>> { task_id };
        pub async fn get_plugin(id: i64, owner_id: i64) -> Result<Option<PluginManifest>> { id, owner_id };
        pub async fn update_plugin(id: i64, owner_id: i64, input: UpdatePluginManifest) -> Result<Option<PluginManifest>> { id, owner_id, input };
        pub async fn delete_plugin(id: i64, owner_id: i64) -> Result<bool> { id, owner_id };
        pub async fn create_template(input: CreateTemplate) -> Result<Template> { input };
        pub async fn create_template_for_owner(owner_id: i64, input: CreateTemplate) -> Result<Template> { owner_id, input };
        pub async fn import_qd_har(input: ImportQdHarTemplate) -> Result<Template> { input };
        pub async fn import_qd_har_for_owner(owner_id: i64, input: ImportQdHarTemplate) -> Result<Template> { owner_id, input };
        pub async fn update_qd_har_for_owner(id: i64, owner_id: i64, input: UpdateQdHarTemplate) -> Result<Option<Template>> { id, owner_id, input };
        pub async fn list_templates() -> Result<Vec<Template>> {  };
        pub async fn list_templates_for_owner(owner_id: i64) -> Result<Vec<Template>> { owner_id };
        pub async fn get_template(id: i64) -> Result<Option<Template>> { id };
        pub async fn get_template_for_owner(id: i64, owner_id: i64) -> Result<Option<Template>> { id, owner_id };
        pub async fn update_template(id: i64, input: UpdateTemplate) -> Result<Option<Template>> { id, input };
        pub async fn update_template_for_owner(id: i64, owner_id: i64, input: UpdateTemplate) -> Result<Option<Template>> { id, owner_id, input };
        pub async fn delete_template(id: i64) -> Result<bool> { id };
        pub async fn delete_template_for_owner(id: i64, owner_id: i64) -> Result<bool> { id, owner_id };
        pub async fn count_tasks_for_template(template_id: i64) -> Result<i64> { template_id };
        pub async fn set_template_published(id: i64, owner_id: i64, published: bool) -> Result<bool> { id, owner_id, published };
        pub async fn list_public_templates() -> Result<Vec<Template>> {  };
        pub async fn copy_public_template(id: i64, owner_id: i64) -> Result<Option<Template>> { id, owner_id };
        pub async fn list_groups_for_owner(owner_id: i64) -> Result<Vec<String>> { owner_id };
        pub async fn batch_operations_for_owner(owner_id: i64, input: &BatchTaskOperation) -> Result<usize> { owner_id, input };
        pub async fn search_templates_for_owner(owner_id: i64, query: Option<&str>, grp: Option<&str>, cursor: Option<i64>, limit: i64) -> Result<Vec<Template>> { owner_id, query, grp, cursor, limit };
        pub async fn list_users() -> Result<Vec<User>> {  };
        pub async fn update_user(id: i64, input: &AdminUserUpdate) -> Result<Option<User>> { id, input };
        pub async fn delete_user(id: i64) -> Result<bool> { id };
        pub async fn get_setting(key: &str) -> Result<Option<SiteSetting>> { key };
        pub async fn set_setting(key: &str, input: &SetSiteSetting) -> Result<SiteSetting> { key, input };
        pub async fn list_settings() -> Result<Vec<SiteSetting>> {  };
        pub async fn notepad_slot(owner_id: i64, notepad_id: i64) -> Result<NotepadSlot> { owner_id, notepad_id };
        pub async fn notepad_write(owner_id: i64, notepad_id: i64, content: Option<&str>) -> Result<()> { owner_id, notepad_id, content };
        pub async fn notepad_slots(owner_id: i64) -> Result<Vec<i64>> { owner_id };
        pub async fn notepad_rows(owner_id: i64) -> Result<Vec<NotepadRow>> { owner_id };
        pub async fn notepad_remove(owner_id: i64, notepad_id: i64) -> Result<bool> { owner_id, notepad_id };
        pub async fn create_password_reset_token(user_id: i64, ttl_seconds: i64) -> Result<(String, i64)> { user_id, ttl_seconds };
        pub async fn consume_password_reset_token(token: &str, new_password_hash: &str) -> Result<Option<i64>> { token, new_password_hash };
        pub async fn purge_expired_reset_tokens() -> Result<u64> {  };
        pub async fn prune_run_logs(before: i64) -> Result<u64> { before };
        pub async fn count_old_runs(before: i64) -> Result<i64> { before };
        pub async fn metrics_snapshot() -> Result<MetricsSnapshot> {  };
        pub async fn user_totp(user_id: i64) -> Result<Option<UserTotp>> { user_id };
        pub async fn set_user_totp_secret(user_id: i64, secret: &str) -> Result<bool> { user_id, secret };
        pub async fn enable_user_totp(user_id: i64) -> Result<bool> { user_id };
        pub async fn disable_user_totp(user_id: i64) -> Result<bool> { user_id };
        pub async fn create_totp_challenge(user_id: i64, token_hash: &str, expires_at: i64) -> Result<()> { user_id, token_hash, expires_at };
        pub async fn totp_challenge_by_hash(token_hash: &str) -> Result<Option<TotpChallenge>> { token_hash };
        pub async fn record_totp_attempt(challenge_id: i64) -> Result<i64> { challenge_id };
        pub async fn delete_totp_challenge(challenge_id: i64) -> Result<bool> { challenge_id };
        pub async fn delete_totp_challenges_for_user(user_id: i64) -> Result<u64> { user_id };
        pub async fn purge_expired_totp_challenges(before: i64) -> Result<u64> { before };
        pub async fn set_user_email(user_id: i64, email: &str) -> Result<bool> { user_id, email };
        pub async fn create_email_verification_token(user_id: i64, ttl_seconds: i64) -> Result<(String, i64)> { user_id, ttl_seconds };
        pub async fn consume_email_verification_token(token: &str) -> Result<Option<i64>> { token };
        pub async fn purge_expired_email_tokens() -> Result<u64> {  };
        pub async fn rotate_csrf(session_token: &str, new_csrf_hash: &str) -> Result<bool> { session_token, new_csrf_hash };
        pub async fn create_subscription(owner_id: i64, input: CreateTemplateSubscription) -> Result<TemplateSubscription> { owner_id, input };
        pub async fn list_subscriptions(owner_id: i64) -> Result<Vec<TemplateSubscription>> { owner_id };
        pub async fn get_subscription(id: i64, owner_id: i64) -> Result<Option<TemplateSubscription>> { id, owner_id };
        pub async fn update_subscription(id: i64, owner_id: i64, input: UpdateTemplateSubscription) -> Result<Option<TemplateSubscription>> { id, owner_id, input };
        pub async fn delete_subscription(id: i64, owner_id: i64) -> Result<bool> { id, owner_id };
        pub async fn list_template_imports(subscription_id: i64) -> Result<Vec<TemplateImport>> { subscription_id };
        pub async fn record_template_import(subscription_id: i64, template_id: i64, entry_name: &str, entry_version: Option<&str>, source_url: Option<&str>) -> Result<()> { subscription_id, template_id, entry_name, entry_version, source_url };
        pub async fn create_push_request(owner_id: i64, input: CreatePushRequest) -> Result<Option<PushRequest>> { owner_id, input };
        pub async fn get_push_request(id: i64) -> Result<Option<PushRequest>> { id };
        pub async fn list_push_requests_for_owner(owner_id: i64) -> Result<Vec<PushRequest>> { owner_id };
        pub async fn list_push_requests(status: Option<&str>) -> Result<Vec<PushRequest>> { status };
        pub async fn decide_push_request(id: i64, reviewer_id: i64, input: &DecidePushRequest) -> Result<Option<PushRequest>> { id, reviewer_id, input };
        pub async fn find_template_by_name(owner_id: i64, name: &str) -> Result<Option<i64>> { owner_id, name };
        pub async fn export_data() -> Result<serde_json::Value> {  };
        pub async fn import_data(backup: &serde_json::Value) -> Result<()> { backup };
    }
}

fn validate_plugin(name: &str, command: &str, config: &serde_json::Value) -> Result<()> {
    ensure!(!name.trim().is_empty(), "plugin name cannot be empty");
    ensure!(!command.trim().is_empty(), "plugin command cannot be empty");
    ensure!(
        !command
            .chars()
            .any(|c| matches!(c, '|' | '&' | ';' | '>' | '<' | '\n' | '\r')),
        "plugin command must not contain shell operators"
    );
    ensure!(config.is_object(), "plugin config must be an object");
    // Reject unknown capability names here so a typo fails at save time; the
    // scheduler and the invoke route would otherwise reject every
    // capability-reporting call at run time.
    crate::model::plugin_capabilities(config).map_err(|err| anyhow!(err))?;
    Ok(())
}

/// A cleared template field means "send the generic message", and the edit form
/// has no way to say `null` distinctly from "absent" — so treat blank as none.
fn blank_to_none(value: String) -> Option<String> {
    if value.trim().is_empty() {
        None
    } else {
        Some(value)
    }
}

/// A proxy address as it will be stored: trimmed, blank collapsed to none, and
/// checked for the shape a connection needs.
///
/// The shape check runs here — at save time, on both the create and the update
/// path — because a typo would otherwise surface as a failed scheduled run
/// hours later, attributed to the target and nowhere near the form that made
/// it. Resolution and the private-network classification stay at the point of
/// connection: both are facts about that moment, not about this address.
fn normalize_proxy(proxy: Option<String>) -> Result<Option<String>> {
    let Some(proxy) = proxy
        .map(|proxy| proxy.trim().to_string())
        .filter(|proxy| !proxy.is_empty())
    else {
        return Ok(None);
    };
    qdrust_core::executor::check_proxy_url(&proxy)
        .with_context(|| format!("invalid proxy {proxy}"))?;
    Ok(Some(proxy))
}

fn validate_notification(name: &str, kind: &str, config: &serde_json::Value) -> Result<()> {
    ensure!(
        !name.trim().is_empty(),
        "notification channel name cannot be empty"
    );
    ensure!(config.is_object(), "notification config must be an object");
    match kind {
        "webhook" => {
            let url = config
                .get("url")
                .and_then(|v| v.as_str())
                .context("webhook config requires url")?;
            let url = reqwest::Url::parse(url).context("invalid webhook URL")?;
            ensure!(url.scheme() == "https", "webhook URL must use HTTPS");
        }
        "custom_http" => {
            let url = config
                .get("url")
                .and_then(|v| v.as_str())
                .context("custom HTTP config requires url")?;
            let url = reqwest::Url::parse(url).context("invalid custom HTTP URL")?;
            // Unlike the generic `webhook` kind, custom HTTP exists to reach
            // self-hosted services (ntfy, Gotify, ...) which are commonly served
            // over plain HTTP on a LAN, so both schemes are accepted here.
            ensure!(
                matches!(url.scheme(), "http" | "https"),
                "custom HTTP URL must use http or https"
            );
            let method = config
                .get("method")
                .and_then(|v| v.as_str())
                .unwrap_or("POST");
            ensure!(
                method.parse::<reqwest::Method>().is_ok(),
                "invalid custom HTTP method"
            );
            if let Some(headers) = config.get("headers") {
                ensure!(headers.is_object(), "custom HTTP headers must be an object");
            }
        }
        "email" => ensure!(
            config.get("to").and_then(|v| v.as_str()).is_some(),
            "email config requires to"
        ),
        kind if crate::push_channels::is_push_channel(kind) => {}
        _ => anyhow::bail!("unsupported notification channel kind"),
    }
    Ok(())
}

/// Merge an optional update (`Some(v)` = set, `None` = leave unchanged) into
/// the current value. `v` itself may be `None` to clear the field.
fn merge_optional<T>(input: Option<Option<T>>, current: Option<T>) -> Option<T> {
    input.unwrap_or(current)
}

/// The request a task bound to a template mirrors: the template's first
/// request. QD HARs use the first enabled entry (falling back to the very first
/// entry when none is checked); native v1 definitions use the first `request`
/// step. `None` means the template carries no request to mirror.
fn template_mirror_request(template: &Template) -> Option<(String, String)> {
    let har = template
        .qd_har
        .as_ref()
        .and_then(|raw| QdHar::parse_qd(raw.clone()).ok());
    if let Some(har) = har {
        let entry = har
            .enabled_entries()
            .next()
            .or_else(|| har.entries().first())?;
        return Some((entry.request.method.clone(), entry.request.url.clone()));
    }
    let definition = template.definition.as_ref()?;
    definition.steps.iter().find_map(|step| match step {
        Step::Request(request) => Some((request.method.clone(), request.url.clone())),
        _ => None,
    })
}

/// `url` is `None` for a task bound to a template: the stored URL is then only a
/// mirror of the template's request and never used for execution, so it does not
/// have to parse on its own (an `api://util/...` step with `{{var}}` in the
/// query would not).
fn validate(name: &str, schedule: &str, url: Option<&str>, timezone: Option<&str>) -> Result<()> {
    if name.trim().is_empty() {
        return Err(anyhow!("name cannot be empty"));
    }
    // The parse error underneath only says the expression did not match the
    // grammar — nothing about the field count — and this message is the whole
    // of what a caller sees of the 422 body (`ApiError::Unprocessable` renders
    // the outer context only). A QD task migrated with its 5-field expression
    // lands here, so name the shape instead of leaving them to guess.
    schedule.parse::<cron::Schedule>().with_context(|| {
        // `:?` quotes the expression, which makes a stray trailing space or
        // newline (both easy to paste in) visible rather than invisible.
        format!(
            "invalid cron expression {schedule:?}: expected 6-7 fields \
             (sec min hour day-of-month month day-of-week [year]) or a shorthand like @daily"
        )
    })?;
    if let Some(url) = url {
        reqwest::Url::parse(url).context("invalid task URL")?;
    }
    if let Some(timezone) = timezone.filter(|tz| !tz.trim().is_empty()) {
        timezone
            .parse::<chrono_tz::Tz>()
            .context("invalid timezone")?;
    }
    Ok(())
}

fn validate_template_name(name: &str) -> Result<()> {
    ensure!(!name.trim().is_empty(), "template name cannot be empty");
    ensure!(name.chars().count() <= 100, "template name is too long");
    Ok(())
}

/// The rules a username has to satisfy.
///
/// `create_user` applies these itself, so this is not the only guard — but the
/// registration endpoint calls it *first*, on purpose. A name the rules refuse
/// is the caller's mistake and belongs in a 4xx of its own; leaving it to
/// `create_user` meant it arrived as whatever the caller mapped every database
/// error to, which is how "already registered or invalid" came to mean
/// "read-only database" as well.
pub(crate) fn validate_username(username: &str) -> Result<()> {
    let username = username.trim();
    ensure!(username.chars().count() >= 3, "username is too short");
    ensure!(username.chars().count() <= 64, "username is too long");
    ensure!(
        username
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-')),
        "username contains unsupported characters"
    );
    Ok(())
}

/// Where a `sqlite:` URL keeps its file, or `None` when there is no file — the
/// in-memory database the tests use, or an unparseable URL that the pool will
/// reject on its own terms.
fn sqlite_file_path(url: &str) -> Option<PathBuf> {
    let path = url.strip_prefix("sqlite://")?;
    // A `?mode=ro` style parameter addresses the file, it is not part of its
    // name. Nothing here understands the parameters themselves — the pool does.
    let path = path.split('?').next().unwrap_or(path);
    if path.is_empty() || path == ":memory:" {
        return None;
    }
    Some(PathBuf::from(path))
}

/// Make the database's location ready, and refuse the one arrangement SQLite
/// would otherwise let through.
///
/// The directory has to exist before `create_if_missing` can put a file in it.
/// More importantly, an existing file has to be writable *by this process*:
/// SQLite opens a read-only database without complaint and fails only at the
/// first write. That is exactly how a `/data` copied between containers ends up
/// looking like it restored fine — the server starts, `/ready` answers 200,
/// every read works, and the first INSERT reports something unrelated to
/// permissions. Better to stop here, where the message can still say why.
fn sqlite_preflight(url: &str) -> Result<()> {
    let Some(path) = sqlite_file_path(url) else {
        return Ok(());
    };
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    if !path.exists() {
        // `create_if_missing` will make it. An unwritable directory surfaces as
        // an open error on the pool a moment later, which is message enough.
        return Ok(());
    }
    // Opening for write rather than reading the mode bits: the kernel decides
    // this, so group ownership, an ACL and a read-only mount are all reflected
    // rather than guessed at.
    OpenOptions::new()
        .write(true)
        .open(&path)
        .map_err(|error| {
            anyhow::anyhow!(
                "database file {} is not writable by this process ({}): {error}. \
             SQLite opens a database it cannot write without complaint and fails at the first \
             write, so a server started on one looks healthy while every write is lost. \
             The image runs as uid 10001 — fix with `chown 10001:10001 {}` plus its -wal/-shm \
             files, or let the container entrypoint do it for you (see docs/deployment.md).",
                path.display(),
                describe_ownership(&path),
                path.display(),
            )
        })?;
    Ok(())
}

/// Ownership in the error above: "permission denied" alone sends people looking
/// at the mode when the mismatch is usually *which* user, not *what* mode.
fn describe_ownership(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(metadata) => ownership_of(&metadata),
        Err(error) => format!("ownership unreadable: {error}"),
    }
}

#[cfg(unix)]
fn ownership_of(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!(
        "owned by {}:{}, mode {:o}",
        metadata.uid(),
        metadata.gid(),
        metadata.mode() & 0o7777
    )
}

#[cfg(not(unix))]
fn ownership_of(_metadata: &std::fs::Metadata) -> String {
    "ownership not inspectable on this platform".to_string()
}

/// Dropping a table that is not there writes nothing; creating one always does.
/// Paired so the second statement cannot turn into a no-op and let a read-only
/// database through.
const SQLITE_WRITE_PROBE: [&str; 2] = [
    "DROP TABLE IF EXISTS _qdrust_write_probe",
    "CREATE TABLE _qdrust_write_probe(probe INTEGER)",
];

/// Ask the database whether it accepts writes, without leaving a mark.
///
/// The probe has to be an actual write. `BEGIN IMMEDIATE` looks like one and is
/// not: a read-only database takes it without complaint, because what it cannot
/// do is take the lock, and SQLite only finds that out when a statement writes.
/// A test that stopped at the transaction would have passed against a read-only
/// file forever.
///
/// So the write happens inside a transaction that is then rolled back — SQLite
/// rolls DDL back with everything else, so the schema ends up exactly as it was
/// even though the write really went through. A crash mid-probe rolls back too,
/// which is why no table can be left behind.
///
/// `sqlite_preflight` above catches the ordinary case first, with a message that
/// names the uids; this is the authority behind it, and it catches what a stat
/// cannot see — an ACL, a network filesystem, a mount this process may read.
async fn sqlite_write_probe(pool: &SqlitePool) -> Result<()> {
    let mut conn = pool.acquire().await?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
    let mut failure = None;
    for statement in SQLITE_WRITE_PROBE {
        if let Err(error) = sqlx::query(statement).execute(&mut *conn).await {
            failure = Some(error);
            break;
        }
    }
    // End the transaction whatever happened. A connection handed back to the
    // pool mid-transaction would carry it into the next caller's statements.
    sqlx::query("ROLLBACK").execute(&mut *conn).await?;
    if let Some(error) = failure {
        return Err(anyhow::anyhow!(
            "database is read-only: {error}. qdrust writes on almost every request — sessions, \
             runs, audit rows — so it stops here rather than serving reads and failing every \
             write. If this database was copied in from elsewhere, check that the process can \
             write the file and its -wal/-shm sidecars (see docs/deployment.md)."
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use crate::auth::{hash_password, token_hash};
    use qdrust_core::template::{RequestStep, Step, TemplateDefinition};

    /// A private directory under the system temp dir, removed on drop.
    ///
    /// The guards below are about file permissions, so `sqlite::memory:` cannot
    /// stand in for them — they need a real file. The name carries the process
    /// id and a counter so two tests cannot land in the same directory and
    /// delete each other's database.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};

            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "qdrust-store-{}-{label}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("create the temp dir");
            Self(path)
        }

        /// The URL the store is pointed at. `sqlite://` takes everything up to
        /// `?` as the filename verbatim, backslashes included, so the platform
        /// separator needs no translation.
        fn database_url(&self) -> String {
            format!("sqlite://{}", self.0.join("qdrust.db").display())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            // Best effort: on Windows a connection's file handle can outlive
            // this drop, and a leftover temp directory is not worth a panic.
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `expect_err` wants `Debug` on the store, which it has no reason to have.
    /// The panic message names the URL so a failure points at the guard.
    async fn connect_error(url: &str) -> anyhow::Error {
        match Store::connect(url, 1, 1).await {
            Ok(_) => panic!("connecting to {url} should have been refused"),
            Err(error) => error,
        }
    }

    /// Only a real file gets guarded. Getting this wrong is not cosmetic: if
    /// `?mode=ro` were taken to be part of the filename, `exists()` would say
    /// no and the preflight would quietly pass every read-only URL through.
    #[test]
    fn only_real_files_are_guarded() {
        assert!(sqlite_file_path("sqlite::memory:").is_none());
        assert!(sqlite_file_path("sqlite://:memory:").is_none());
        assert_eq!(
            sqlite_file_path("sqlite:///data/qdrust.db").unwrap(),
            PathBuf::from("/data/qdrust.db")
        );
        assert_eq!(
            sqlite_file_path("sqlite://data/qd.db").unwrap(),
            PathBuf::from("data/qd.db")
        );
        assert_eq!(
            sqlite_file_path("sqlite:///data/qdrust.db?mode=ro").unwrap(),
            PathBuf::from("/data/qdrust.db")
        );
    }

    /// The shape of the failure the reporter hit: a database that opens, reads
    /// and answers `/ready`, then fails every write. `?mode=ro` reproduces it
    /// without needing file modes, so this one runs on every platform.
    #[tokio::test]
    async fn a_read_only_database_is_refused_at_connect() {
        let dir = TempDir::new("read-only");
        let url = dir.database_url();
        // The first open is what creates the file and runs the migrations; the
        // second one has nothing left to migrate, which is the whole trick —
        // the migrator would otherwise be the thing that failed.
        Store::connect(&url, 1, 1)
            .await
            .expect("the first open writes the database");

        let error = connect_error(&format!("{url}?mode=ro")).await;
        let message = format!("{error:#}");
        assert!(message.contains("database is read-only"), "{message}");
    }

    /// The same mistake wearing ordinary permissions: nothing is flagged
    /// read-only inside the database, the file is simply not writable by this
    /// process. That is what a `/data` copied out of a container running as uid
    /// 10001 leaves behind.
    ///
    /// `set_readonly` rather than a Unix mode so this also runs on Windows,
    /// where the attribute is what stops the write.
    #[tokio::test]
    async fn a_database_file_this_process_cannot_write_is_refused() {
        let dir = TempDir::new("unwritable");
        let url = dir.database_url();
        let store = Store::connect(&url, 1, 1)
            .await
            .expect("the first open writes the database");
        // Closed first: an open handle would keep the file writable on Windows
        // and race the change on Unix.
        store.sqlite_pool().clone().close().await;

        let file = dir.0.join("qdrust.db");
        let mut permissions = std::fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&file, permissions).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&file).is_ok() {
            // Root, or a filesystem that ignores the attribute: there is no
            // mismatch left to observe.
            return;
        }

        let error = connect_error(&url).await;
        let message = format!("{error:#}");
        // The message has to name the owner — "permission denied" alone sends
        // people looking at the mode when the problem is the uid.
        assert!(
            message.contains("not writable by this process"),
            "{message}"
        );
        assert!(message.contains("chown 10001:10001"), "{message}");
    }

    /// The other half, and the reason the two tests above are not enough on
    /// their own: every other test in this file uses `sqlite::memory:`, which
    /// skips both guards. A preflight that rejected *every* file-backed
    /// database would keep all of them green.
    #[tokio::test]
    async fn an_ordinary_file_database_still_connects() {
        let dir = TempDir::new("writable");
        let url = dir.database_url();

        let store = Store::connect(&url, 1, 1)
            .await
            .expect("a writable file must connect");
        // A write has to land, so this is not a pool that merely opened.
        store
            .create_user("probe-user", UNUSABLE_PASSWORD_HASH, "user")
            .await
            .expect("write through the probed pool");

        // Reopened: no migrations left to run, so the guards are the only thing
        // standing between the file and a working store.
        let again = Store::connect(&url, 1, 1).await.expect("reopen");
        assert!(
            again
                .credentials_by_username("probe-user")
                .await
                .unwrap()
                .is_some(),
            "the row written before the reopen is still there"
        );
    }

    /// The probe really writes, so the rollback is the only thing keeping it
    /// invisible. Without this test, deleting the `ROLLBACK` would leave a probe
    /// table in every deployment and nothing would report it.
    #[tokio::test]
    async fn the_write_probe_leaves_no_trace() {
        let dir = TempDir::new("no-trace");
        let store = Store::connect(&dir.database_url(), 1, 1)
            .await
            .expect("connect");

        let leftover: Option<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_qdrust_write_probe'",
        )
        .fetch_optional(store.sqlite_pool())
        .await
        .unwrap();
        assert!(
            leftover.is_none(),
            "the probe table outlived its transaction"
        );
    }

    fn input(name: &str) -> CreateTask {
        CreateTask {
            proxy: None,
            name: name.into(),
            cron: "0 * * * * * *".into(),
            method: Some("GET".into()),
            url: "https://example.com/health".into(),
            headers: serde_json::Map::new(),
            body: None,
            disabled: false,
            template_id: None,
            grp: None,
            timeout_seconds: None,
            retry_count: None,
            retry_interval_seconds: None,
            priority: None,
            timezone: None,
            random_delay_max_seconds: None,
            variables: None,
        }
    }

    fn template_definition(name: &str) -> TemplateDefinition {
        TemplateDefinition {
            version: TEMPLATE_SCHEMA_VERSION,
            name: name.into(),
            variables: BTreeMap::new(),
            steps: vec![Step::Request(RequestStep {
                name: "request".into(),
                method: "GET".into(),
                url: "https://example.invalid/health".into(),
                headers: BTreeMap::new(),
                query: BTreeMap::new(),
                body: None,
            })],
        }
    }

    /// A cron rejected here is reported to the caller as this one line, so the
    /// hint has to carry the field count on its own: the cron crate's own error
    /// says only that the expression did not match, which is exactly the
    /// message a QD task migrated with its 5-field expression would have
    /// gotten with no way to tell why.
    #[test]
    fn a_rejected_cron_says_which_shape_was_expected() {
        let error = validate("task", "0 9 * * *", None, None)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "expected 6-7 fields (sec min hour day-of-month month day-of-week [year])"
            ),
            "{error}"
        );
        // Quoted, so the expression that was rejected is identifiable even when
        // it differs from the intended one only by whitespace.
        assert!(
            error.starts_with("invalid cron expression \"0 9 * * *\":"),
            "{error}"
        );
    }

    #[test]
    fn a_six_or_seven_field_cron_and_the_shorthands_are_accepted() {
        validate("task", "0 0 9 * * *", None, None).unwrap();
        validate("task", "0 0 9 * * * 2027", None, None).unwrap();
        validate("task", "@daily", None, None).unwrap();
    }

    /// QD's notepad, one row per (account, slot).
    ///
    /// The point of the test is the distinction the route depends on: "no row"
    /// is not "a row holding NULL", because QD auto-creates slot 1 and refuses
    /// every other missing slot, and because `append` joins with a CRLF only
    /// when something is already stored.
    #[tokio::test]
    async fn a_notepad_keeps_no_row_and_null_content_apart() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        store.ready().await.unwrap();
        // A literal hash: this test never logs in, and argon2 would put a
        // hundred-millisecond hash in front of a five-line assertion.
        let owner = store
            .create_user("notepad_owner", "$argon2id$test", "user")
            .await
            .unwrap();
        let other = store
            .create_user("notepad_other", "$argon2id$test", "user")
            .await
            .unwrap();

        assert_eq!(
            store.notepad_slot(owner.id, 1).await.unwrap(),
            NotepadSlot::Missing
        );
        assert!(store.notepad_slots(owner.id).await.unwrap().is_empty());

        // What QD creates for a template that reads slot 1 first: a row, NULL
        // content.
        store.notepad_write(owner.id, 1, None).await.unwrap();
        assert_eq!(
            store.notepad_slot(owner.id, 1).await.unwrap(),
            NotepadSlot::Stored(None)
        );

        // Writing the same slot replaces it. UNIQUE (owner_id, notepad_id) plus
        // the upsert is what keeps two rows from sharing one slot the way QD's
        // unconstrained table allows.
        store
            .notepad_write(owner.id, 1, Some("cookie=a"))
            .await
            .unwrap();
        assert_eq!(
            store.notepad_slot(owner.id, 1).await.unwrap(),
            NotepadSlot::Stored(Some("cookie=a".into()))
        );

        // An empty value is stored as an empty string, which is not the NULL
        // above — this is the difference `append` reads.
        store.notepad_write(owner.id, 1, Some("")).await.unwrap();
        assert_eq!(
            store.notepad_slot(owner.id, 1).await.unwrap(),
            NotepadSlot::Stored(Some(String::new()))
        );

        // Slots belong to one account: the same number on another account is its
        // own cell, and a slot that account never wrote stays missing.
        store
            .notepad_write(other.id, 1, Some("other"))
            .await
            .unwrap();
        store
            .notepad_write(owner.id, 2, Some("second"))
            .await
            .unwrap();
        assert_eq!(store.notepad_slots(owner.id).await.unwrap(), vec![1, 2]);
        assert_eq!(
            store.notepad_slot(other.id, 1).await.unwrap(),
            NotepadSlot::Stored(Some("other".into()))
        );
        assert_eq!(
            store.notepad_slot(other.id, 2).await.unwrap(),
            NotepadSlot::Missing
        );

        store.notepad_remove(owner.id, 1).await.unwrap();
        assert_eq!(
            store.notepad_slot(owner.id, 1).await.unwrap(),
            NotepadSlot::Missing
        );
        assert_eq!(store.notepad_slots(owner.id).await.unwrap(), vec![2]);
    }

    #[tokio::test]
    async fn lists_enabled_plugins_for_the_task_owner_only() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        store.ready().await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let owner = store
            .create_user("plugin-owner", &password_hash, "user")
            .await
            .unwrap();
        let other = store
            .create_user("plugin-other", &password_hash, "user")
            .await
            .unwrap();
        let enabled = store
            .create_plugin(
                owner.id,
                CreatePluginManifest {
                    name: "on".into(),
                    command: "plugin-runner".into(),
                    config: serde_json::json!({}),
                    enabled: true,
                },
            )
            .await
            .unwrap();
        let disabled = store
            .create_plugin(
                owner.id,
                CreatePluginManifest {
                    name: "off".into(),
                    command: "plugin-runner".into(),
                    config: serde_json::json!({}),
                    enabled: false,
                },
            )
            .await
            .unwrap();
        // A different owner's enabled plugin must never reach another user's run.
        store
            .create_plugin(
                other.id,
                CreatePluginManifest {
                    name: "foreign".into(),
                    command: "plugin-runner".into(),
                    config: serde_json::json!({}),
                    enabled: true,
                },
            )
            .await
            .unwrap();

        let ids = store
            .list_enabled_plugins(owner.id)
            .await
            .unwrap()
            .into_iter()
            .map(|plugin| plugin.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec![enabled.id]);
        assert!(!ids.contains(&disabled.id));
        // list_plugins (admin surface) still sees everything the owner has.
        assert_eq!(store.list_plugins(owner.id).await.unwrap().len(), 2);

        // task_owner_id is how the scheduler scopes plugin loading.
        let task = store
            .create_for_owner(owner.id, input("plugin-scoped"))
            .await
            .unwrap();
        assert_eq!(store.task_owner_id(task.id).await.unwrap(), Some(owner.id));
        // Tasks without an owner (created before multi-user support) yield no
        // plugins instead of an error.
        let legacy = store.create(input("legacy")).await.unwrap();
        assert_eq!(store.task_owner_id(legacy.id).await.unwrap(), None);
        assert_eq!(store.task_owner_id(424_242).await.unwrap(), None);
    }

    #[tokio::test]
    async fn migrates_and_runs_task_crud() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        store.ready().await.unwrap();

        let created = store.create(input("first")).await.unwrap();
        assert_eq!(created.name, "first");
        assert_eq!(store.list().await.unwrap().len(), 1);

        let updated = store
            .update(
                created.id,
                UpdateTask {
                    proxy: None,
                    name: Some("renamed".into()),
                    cron: None,
                    method: None,
                    url: None,
                    headers: None,
                    body: None,
                    disabled: Some(true),
                    template_id: None,
                    grp: None,
                    timeout_seconds: None,
                    retry_count: None,
                    retry_interval_seconds: None,
                    priority: None,
                    timezone: None,
                    random_delay_max_seconds: Some(Some(120)),
                    variables: None,
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.name, "renamed");
        assert!(updated.disabled);
        assert_eq!(updated.random_delay_max_seconds, Some(120));
        assert!(store.delete(created.id).await.unwrap());
        assert!(store.get(created.id).await.unwrap().is_none());
    }

    /// The order the tasks page renders: newest first inside each group, groups
    /// in name order. This was the one list that came back oldest-first, which
    /// is what made it look inconsistent next to the template list — both are
    /// read the same way, "what I just added should be where I can see it".
    #[tokio::test]
    async fn lists_tasks_newest_first_inside_each_group() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        store.ready().await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("list_alice", &password_hash, "user")
            .await
            .unwrap();

        let mut ids = Vec::new();
        for (name, grp) in [
            ("a-first", None),
            ("a-second", None),
            ("b-first", Some("zeta")),
            ("b-second", Some("zeta")),
            ("c-only", Some("alpha")),
        ] {
            let task = CreateTask {
                grp: grp.map(str::to_string),
                ..input(name)
            };
            ids.push(store.create_for_owner(alice.id, task).await.unwrap().id);
        }

        let listed = store
            .list_for_owner_with_group(alice.id, None)
            .await
            .unwrap();
        let names: Vec<&str> = listed.iter().map(|task| task.name.as_str()).collect();
        // Ungrouped rows sort before any group name (NULL is the smallest
        // value in SQLite), then `alpha`, then `zeta`; inside every cluster the
        // later insert comes first.
        assert_eq!(
            names,
            ["a-second", "a-first", "c-only", "b-second", "b-first"]
        );
        // The insertion order this used to return, for contrast: the oldest
        // task is no longer the first row, and the newest ungrouped one is.
        assert_eq!(ids[0], listed[1].id);
        assert_eq!(ids[1], listed[0].id);

        // Filtering to one group is the same order with the others removed.
        let zeta = store
            .list_for_owner_with_group(alice.id, Some("zeta"))
            .await
            .unwrap();
        let zeta_names: Vec<&str> = zeta.iter().map(|task| task.name.as_str()).collect();
        assert_eq!(zeta_names, ["b-second", "b-first"]);
    }

    #[tokio::test]
    async fn creates_users_and_enforces_normalized_unique_names() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let user = store
            .create_user("alice_1", &password_hash, "admin")
            .await
            .unwrap();
        assert_eq!(user.username, "alice_1");
        assert_eq!(user.role, "admin");

        let credentials = store
            .credentials_by_username("ALICE_1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(credentials.user.id, user.id);
        assert_eq!(credentials.password_hash, password_hash);
        assert!(
            store
                .create_user("Alice_1", &password_hash, "user")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn owner_scoped_resources_cannot_cross_user_boundaries() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("owner_alice", &password_hash, "user")
            .await
            .unwrap();
        let bob = store
            .create_user("owner_bob", &password_hash, "user")
            .await
            .unwrap();

        let task = store
            .create_for_owner(alice.id, input("alice task"))
            .await
            .unwrap();
        assert_eq!(store.list_for_owner(alice.id).await.unwrap().len(), 1);
        assert!(
            store
                .get_for_owner(task.id, bob.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .update_for_owner(
                    task.id,
                    bob.id,
                    UpdateTask {
                        proxy: None,
                        name: Some("hijacked".into()),
                        cron: None,
                        method: None,
                        url: None,
                        headers: None,
                        body: None,
                        disabled: None,
                        template_id: None,
                        grp: None,
                        timeout_seconds: None,
                        retry_count: None,
                        retry_interval_seconds: None,
                        priority: None,
                        timezone: None,
                        random_delay_max_seconds: None,
                        variables: None,
                    },
                )
                .await
                .unwrap()
                .is_none()
        );
        assert!(!store.delete_for_owner(task.id, bob.id).await.unwrap());
        let run = store.start_run(task.id).await.unwrap();
        assert!(
            store
                .list_task_runs_for_owner(task.id, bob.id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .list_task_runs_for_owner(task.id, alice.id)
                .await
                .unwrap()
                .unwrap()
                .len(),
            1
        );
        store
            .finish_run(run.id, None, Some("test cleanup"))
            .await
            .unwrap();

        let template = store
            .create_template_for_owner(
                alice.id,
                CreateTemplate {
                    name: "alice template".into(),
                    description: None,
                    definition: template_definition("alice template"),
                    grp: None,
                },
            )
            .await
            .unwrap();
        assert!(
            store
                .get_template_for_owner(template.id, bob.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !store
                .delete_template_for_owner(template.id, bob.id)
                .await
                .unwrap()
        );
        assert!(
            store
                .get_template_for_owner(template.id, alice.id)
                .await
                .unwrap()
                .is_some()
        );

        // Binding a task to a template is an owner-scoped read: a bound task
        // executes the template, so knowing an id is not enough to run someone
        // else's HAR. The URL sent alongside the id must not skip the lookup —
        // a bound task's URL is only the mirror shown in listings.
        let stolen = store
            .create_for_owner(
                bob.id,
                CreateTask {
                    template_id: Some(template.id),
                    ..input("bob bound task")
                },
            )
            .await;
        assert!(
            stolen.is_err(),
            "bob must not be able to bind alice's template"
        );

        // Rebinding an existing task onto a foreign template is refused too.
        let bob_task = store
            .create_for_owner(bob.id, input("bob own task"))
            .await
            .unwrap();
        let swapped = store
            .update_for_owner(
                bob_task.id,
                bob.id,
                UpdateTask {
                    proxy: None,
                    name: None,
                    cron: None,
                    method: None,
                    url: None,
                    headers: None,
                    body: None,
                    disabled: None,
                    template_id: Some(template.id),
                    grp: None,
                    timeout_seconds: None,
                    retry_count: None,
                    retry_interval_seconds: None,
                    priority: None,
                    timezone: None,
                    random_delay_max_seconds: None,
                    variables: None,
                },
            )
            .await;
        assert!(
            swapped.is_err(),
            "bob must not be able to rebind his task onto alice's template"
        );

        // The owner can still bind it.
        let owned = store
            .create_for_owner(
                alice.id,
                CreateTask {
                    template_id: Some(template.id),
                    ..input("alice bound task")
                },
            )
            .await
            .unwrap();
        assert_eq!(owned.template_id, Some(template.id));
    }

    #[tokio::test]
    async fn creates_authenticates_and_revokes_sessions() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let user = store
            .create_user("session_user", &password_hash, "user")
            .await
            .unwrap();
        let first = store
            .create_session(user.id, Duration::from_secs(3600))
            .await
            .unwrap();
        let second = store
            .create_session(user.id, Duration::from_secs(3600))
            .await
            .unwrap();

        let authenticated = store
            .authenticate_session(&first.session_token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(authenticated.user.id, user.id);
        assert_eq!(authenticated.csrf_token_hash, token_hash(&first.csrf_token));
        let stored: String =
            sqlx::query_scalar("SELECT token_hash FROM sessions WHERE token_hash=?")
                .bind(token_hash(&first.session_token))
                .fetch_one(store.sqlite_pool())
                .await
                .unwrap();
        assert_ne!(stored, first.session_token);

        assert!(store.revoke_session(&first.session_token).await.unwrap());
        assert!(
            store
                .authenticate_session(&first.session_token)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .authenticate_session(&second.session_token)
                .await
                .unwrap()
                .is_some()
        );

        store.revoke_all_sessions(user.id).await.unwrap();
        assert!(
            store
                .authenticate_session(&second.session_token)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn users_start_with_and_can_change_a_builtin_avatar() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let user = store
            .create_user("avatar_user", &password_hash, "user")
            .await
            .unwrap();
        assert_eq!(user.avatar_id, "avatar-01");

        let changed = store
            .change_avatar(user.id, "avatar-09")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(changed.avatar_id, "avatar-09");
        assert_eq!(
            store
                .credentials_by_username("avatar_user")
                .await
                .unwrap()
                .unwrap()
                .user
                .avatar_id,
            "avatar-09"
        );
    }

    /// Personal access tokens (issue #41): the plaintext is returned once, only
    /// its hash is stored, and a revoked token stops authenticating.
    #[tokio::test]
    async fn issues_authenticates_and_revokes_api_tokens() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("token_alice", &password_hash, "user")
            .await
            .unwrap();

        let issued = store
            .create_api_token(
                alice.id,
                CreateApiToken {
                    name: "mcp".into(),
                    expires_in_days: None,
                },
            )
            .await
            .unwrap();
        assert!(issued.token.starts_with("qd_"));
        // The stored row keeps no plaintext and no hash of the plaintext that
        // could be replayed: the list only ever carries metadata.
        let listed = store.list_api_tokens(alice.id).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "mcp");
        assert_eq!(listed[0].expires_at, None);

        let session = store
            .authenticate_api_token(&issued.token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.user.id, alice.id);
        assert!(
            store
                .authenticate_api_token("qd_not-a-real-token")
                .await
                .unwrap()
                .is_none()
        );
        // Authentication stamps last use, best-effort.
        assert!(
            store.list_api_tokens(alice.id).await.unwrap()[0]
                .last_used_at
                .is_some()
        );

        assert!(
            store
                .delete_api_token(issued.api_token.id, alice.id)
                .await
                .unwrap()
        );
        assert!(
            store
                .authenticate_api_token(&issued.token)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Expiry and ownership are both enforced: an expired token and another
    /// user's token id are refused.
    #[tokio::test]
    async fn api_token_expiry_and_ownership_are_enforced() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let alice = store
            .create_user("token_exp_alice", "$argon2id$test", "user")
            .await
            .unwrap();
        let bob = store
            .create_user("token_exp_bob", "$argon2id$test", "user")
            .await
            .unwrap();

        // A non-positive expiry is rejected at creation rather than stored.
        assert!(
            store
                .create_api_token(
                    alice.id,
                    CreateApiToken {
                        name: "bad".into(),
                        expires_in_days: Some(0),
                    },
                )
                .await
                .is_err()
        );

        let issued = store
            .create_api_token(
                alice.id,
                CreateApiToken {
                    name: "short".into(),
                    expires_in_days: Some(1),
                },
            )
            .await
            .unwrap();
        // Force it into the past so the expiry check runs without waiting a day.
        sqlx::query("UPDATE api_tokens SET expires_at=? WHERE id=?")
            .bind(Utc::now().timestamp() - 1)
            .bind(issued.api_token.id)
            .execute(store.sqlite_pool())
            .await
            .unwrap();
        assert!(
            store
                .authenticate_api_token(&issued.token)
                .await
                .unwrap()
                .is_none()
        );

        // Bob cannot revoke a token that is not his.
        assert!(
            !store
                .delete_api_token(issued.api_token.id, bob.id)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn changing_password_revokes_sessions_and_records_audit() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let old_hash = hash_password("correct horse battery staple").unwrap();
        let user = store
            .create_user("password_user", &old_hash, "user")
            .await
            .unwrap();
        let session = store
            .create_session(user.id, Duration::from_secs(3600))
            .await
            .unwrap();
        let new_hash = hash_password("new correct horse battery").unwrap();
        assert!(store.change_password(user.id, &new_hash).await.unwrap());
        assert!(
            store
                .authenticate_session(&session.session_token)
                .await
                .unwrap()
                .is_none()
        );
        let credentials = store
            .credentials_by_username("password_user")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(credentials.password_hash, new_hash);

        store
            .record_audit(
                Some(user.id),
                "auth.password_changed",
                Some("user"),
                Some(user.id),
                Some("req-test"),
                &serde_json::json!({"source":"test"}),
            )
            .await
            .unwrap();
        let action: String =
            sqlx::query_scalar("SELECT action FROM audit_logs WHERE actor_user_id=?")
                .bind(user.id)
                .fetch_one(store.sqlite_pool())
                .await
                .unwrap();
        assert_eq!(action, "auth.password_changed");
    }

    #[tokio::test]
    async fn persists_and_scopes_run_steps() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("steps_alice", &password_hash, "user")
            .await
            .unwrap();
        let bob = store
            .create_user("steps_bob", &password_hash, "user")
            .await
            .unwrap();
        let task = store
            .create_for_owner(alice.id, input("step task"))
            .await
            .unwrap();
        let run = store.start_run(task.id).await.unwrap();
        store
            .record_run_step(&RunStep {
                id: 0,
                run_id: run.id,
                step_index: 0,
                name: "request".into(),
                status: "succeeded".into(),
                http_status: Some(200),
                body_size: 12,
                error: None,
                started_at: 1,
                finished_at: 2,
            })
            .await
            .unwrap();
        assert_eq!(store.list_run_steps(run.id).await.unwrap().len(), 1);
        assert!(
            store
                .list_run_steps_for_owner(run.id, bob.id)
                .await
                .unwrap()
                .is_none()
        );
        let steps = store
            .list_run_steps_for_owner(run.id, alice.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(steps[0].http_status, Some(200));
        assert_eq!(steps[0].body_size, 12);
    }

    #[tokio::test]
    async fn keeps_only_the_latest_failure_trace_per_task() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("trace_alice", &password_hash, "user")
            .await
            .unwrap();
        let bob = store
            .create_user("trace_bob", &password_hash, "user")
            .await
            .unwrap();
        let task = store
            .create_for_owner(alice.id, input("trace task"))
            .await
            .unwrap();
        let first = store.start_run(task.id).await.unwrap();
        store
            .record_run(task.id, None, Some("first failed"))
            .await
            .unwrap();
        store
            .finish_run(first.id, None, Some("first failed"))
            .await
            .unwrap();
        store
            .record_latest_failed_run_trace(task.id, first.id, "first trace")
            .await
            .unwrap();
        let second = store.start_run(task.id).await.unwrap();
        store
            .record_run(task.id, None, Some("second failed"))
            .await
            .unwrap();
        store
            .finish_run(second.id, None, Some("second failed"))
            .await
            .unwrap();
        store
            .record_latest_failed_run_trace(task.id, second.id, "second trace")
            .await
            .unwrap();

        let latest = store
            .latest_failed_run_trace_for_owner(task.id, alice.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(latest.id, second.id);
        assert_eq!(latest.failure_trace.as_deref(), Some("second trace"));
        assert_eq!(latest.log, None);
        assert_eq!(
            store
                .get_run(first.id)
                .await
                .unwrap()
                .unwrap()
                .failure_trace,
            None
        );
        assert_eq!(
            store
                .get_run(first.id)
                .await
                .unwrap()
                .unwrap()
                .error
                .as_deref(),
            Some("first failed")
        );
        assert!(
            store
                .latest_failed_run_trace_for_owner(task.id, bob.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn purges_expired_sessions() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let user = store
            .create_user("expiry_user", &password_hash, "user")
            .await
            .unwrap();
        let session = store
            .create_session(user.id, Duration::from_secs(3600))
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET expires_at=0 WHERE token_hash=?")
            .bind(token_hash(&session.session_token))
            .execute(store.sqlite_pool())
            .await
            .unwrap();

        assert_eq!(store.purge_expired_sessions().await.unwrap(), 1);
        assert!(
            store
                .authenticate_session(&session.session_token)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn records_task_run_history() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let task = store.create(input("run history")).await.unwrap();

        let run = store.start_run(task.id).await.unwrap();
        assert_eq!(run.status, "running");
        store.finish_run(run.id, Some(204), None).await.unwrap();

        let runs = store.list_task_runs(task.id).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "succeeded");
        assert_eq!(runs[0].http_status, Some(204));
        assert!(runs[0].finished_at.is_some());
    }

    #[tokio::test]
    async fn aggregated_runs_filter_by_owner_task_and_status() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("runs_alice", &password_hash, "user")
            .await
            .unwrap();
        let bob = store
            .create_user("runs_bob", &password_hash, "user")
            .await
            .unwrap();
        let first = store
            .create_for_owner(alice.id, input("alice one"))
            .await
            .unwrap();
        let second = store
            .create_for_owner(alice.id, input("alice two"))
            .await
            .unwrap();
        let stranger = store
            .create_for_owner(bob.id, input("bob one"))
            .await
            .unwrap();

        // two green runs on `first`, one red run on `second`, one on bob's task.
        // `finish_run` derives the status from the error, not the HTTP code.
        for (task, error) in [
            (&first, None),
            (&first, None),
            (&second, Some("boom")),
            (&stranger, Some("boom")),
        ] {
            let run = store.start_run(task.id).await.unwrap();
            store.finish_run(run.id, Some(200), error).await.unwrap();
        }

        let all = store
            .search_runs_for_owner(alice.id, &RunFilter::default())
            .await
            .unwrap();
        assert_eq!(all.len(), 3, "bob's run must not leak into alice's log");

        let failed = store
            .search_runs_for_owner(
                alice.id,
                &RunFilter {
                    status: Some("failed".into()),
                    ..RunFilter::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].task_id, second.id);

        let scoped = store
            .search_runs_for_owner(
                alice.id,
                &RunFilter {
                    task_id: Some(first.id),
                    ..RunFilter::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(scoped.len(), 2);
        assert!(scoped.iter().all(|run| run.task_id == first.id));

        // Keyset cursor: ask for the page after the newest run, which is the
        // older of the two runs on `first`.
        let page = store
            .search_runs_for_owner(
                alice.id,
                &RunFilter {
                    before_id: Some(all[0].id),
                    limit: 1,
                    ..RunFilter::default()
                },
            )
            .await
            .unwrap();
        // limit+1 rows are fetched so the caller can detect "has_more".
        assert_eq!(page.len(), 2);
        assert!(page.iter().all(|run| run.id < all[0].id));
    }

    /// The calendar groups by the *reader's* day, not by UTC: 00:30 in UTC+8 is
    /// the 6th to them and still the 5th to a UTC reader, and the same rows have
    /// to answer both questions.
    #[tokio::test]
    async fn run_calendar_buckets_by_the_readers_timezone() {
        use chrono::TimeZone;

        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("calendar_alice", &password_hash, "user")
            .await
            .unwrap();
        let bob = store
            .create_user("calendar_bob", &password_hash, "user")
            .await
            .unwrap();
        let task = store
            .create_for_owner(alice.id, input("morning check-in"))
            .await
            .unwrap();
        let other = store
            .create_for_owner(bob.id, input("not alice's"))
            .await
            .unwrap();

        // Three of alice's runs on one local day, one of bob's on the same
        // instant: bob's must not count towards alice's squares.
        let after_midnight = chrono_tz::Asia::Shanghai
            .with_ymd_and_hms(2026, 1, 6, 0, 30, 0)
            .unwrap()
            .timestamp();
        for (task_id, at, error) in [
            (task.id, after_midnight, None),
            (task.id, after_midnight + 6 * 3600, None),
            (task.id, after_midnight + 8 * 3600, Some("boom")),
            (other.id, after_midnight, Some("boom")),
        ] {
            let run = store.start_run(task_id).await.unwrap();
            // `start_run` stamps "now"; the point of the test is the day a run
            // was recorded on, so move the row to the instant under test.
            sqlx::query("UPDATE runs SET created_at=? WHERE id=?")
                .bind(at)
                .bind(run.id)
                .execute(store.sqlite_pool())
                .await
                .unwrap();
            // Every run is closed: `idx_runs_active_task` allows only one active
            // run per task, so leaving the successful ones open would make the
            // next `start_run` a UNIQUE violation.
            store.finish_run(run.id, Some(200), error).await.unwrap();
        }

        let from = chrono::Utc
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .unwrap()
            .timestamp();
        let to = chrono::Utc
            .with_ymd_and_hms(2026, 1, 8, 0, 0, 0)
            .unwrap()
            .timestamp();

        let shanghai = store
            .run_calendar_for_owner(alice.id, from, to, chrono_tz::Asia::Shanghai)
            .await
            .unwrap();
        assert_eq!(shanghai.len(), 1, "all three runs land on one local day");
        assert_eq!(shanghai[0].date, "2026-01-06");
        assert_eq!(shanghai[0].total, 3);
        assert_eq!(shanghai[0].failed, 1);

        let utc = store
            .run_calendar_for_owner(alice.id, from, to, chrono_tz::UTC)
            .await
            .unwrap();
        assert_eq!(utc.len(), 2);
        assert_eq!(utc[0].date, "2026-01-05");
        assert_eq!(utc[0].total, 2);
        assert_eq!(utc[0].failed, 0);
        assert_eq!(utc[1].date, "2026-01-06");
        assert_eq!(utc[1].total, 1);
        assert_eq!(utc[1].failed, 1);
    }

    #[tokio::test]
    async fn runs_template_crud_and_validates_definitions() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();

        let created = store
            .create_template(CreateTemplate {
                name: "health check".into(),
                description: Some("initial description".into()),
                definition: template_definition("health check"),
                grp: None,
            })
            .await
            .unwrap();
        assert_eq!(created.schema_version, i64::from(TEMPLATE_SCHEMA_VERSION));
        assert_eq!(store.list_templates().await.unwrap().len(), 1);

        let updated = store
            .update_template(
                created.id,
                UpdateTemplate {
                    name: Some("renamed".into()),
                    description: Some("updated description".into()),
                    definition: None,
                    grp: None,
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.name, "renamed");
        assert_eq!(updated.description.as_deref(), Some("updated description"));

        let mut invalid = template_definition("invalid");
        invalid.version = TEMPLATE_SCHEMA_VERSION + 1;
        assert!(
            store
                .create_template(CreateTemplate {
                    name: "invalid".into(),
                    description: None,
                    definition: invalid,
                    grp: None,
                })
                .await
                .is_err()
        );

        assert!(store.delete_template(created.id).await.unwrap());
        assert!(store.get_template(created.id).await.unwrap().is_none());
    }

    /// `task_count` is derived on read, so binding and removing tasks moves it
    /// without any write to the template row. The create-task dropdown's
    /// "unused first" rule and the templates table's count read this one
    /// number; a count that only existed in the client could disagree with the
    /// server and hide a template that is actually in use.
    #[tokio::test]
    async fn template_listing_counts_bound_tasks() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        store.ready().await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("counts_alice", &password_hash, "user")
            .await
            .unwrap();

        let bound = store
            .create_template_for_owner(
                alice.id,
                CreateTemplate {
                    name: "bound".into(),
                    description: None,
                    definition: template_definition("bound"),
                    grp: None,
                },
            )
            .await
            .unwrap();
        let unused = store
            .create_template_for_owner(
                alice.id,
                CreateTemplate {
                    name: "unused".into(),
                    description: None,
                    definition: template_definition("unused"),
                    grp: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(bound.task_count, 0);
        assert_eq!(unused.task_count, 0);

        // Two tasks on the same template: the count is a count, not a flag.
        for name in ["first", "second"] {
            store
                .create_for_owner(
                    alice.id,
                    CreateTask {
                        template_id: Some(bound.id),
                        ..input(name)
                    },
                )
                .await
                .unwrap();
        }

        let listed = store
            .search_templates_for_owner(alice.id, None, None, None, 50)
            .await
            .unwrap();
        let count_of = |id: i64| listed.iter().find(|t| t.id == id).unwrap().task_count;
        assert_eq!(count_of(bound.id), 2);
        assert_eq!(count_of(unused.id), 0);

        // Removing a task drops the count again, with no template write.
        let tasks = store
            .list_for_owner_with_group(alice.id, None)
            .await
            .unwrap();
        store.delete(tasks[0].id).await.unwrap();
        let relisted = store
            .search_templates_for_owner(alice.id, None, None, None, 50)
            .await
            .unwrap();
        assert_eq!(
            relisted
                .iter()
                .find(|t| t.id == bound.id)
                .unwrap()
                .task_count,
            1
        );
    }

    /// Templates page newest first, and the cursor walks down the ids.
    ///
    /// The direction is not cosmetic: with ascending ids the first page was the
    /// *oldest* templates, so on a library larger than a page every later
    /// import fell off the end of the only page the UI read — present in the
    /// database, absent from the table and from its search.
    #[tokio::test]
    async fn pages_templates_newest_first() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        store.ready().await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("pages_alice", &password_hash, "user")
            .await
            .unwrap();

        let mut ids = Vec::new();
        for name in ["a", "b", "c"] {
            ids.push(
                store
                    .create_template_for_owner(
                        alice.id,
                        CreateTemplate {
                            name: name.into(),
                            description: None,
                            definition: template_definition(name),
                            grp: None,
                        },
                    )
                    .await
                    .unwrap()
                    .id,
            );
        }

        // `limit` rows plus one, so the caller can tell "has_more".
        let first = store
            .search_templates_for_owner(alice.id, None, None, None, 2)
            .await
            .unwrap();
        let page: Vec<i64> = first.iter().take(2).map(|t| t.id).collect();
        assert_eq!(page, vec![ids[2], ids[1]]);

        // The cursor is the last id of the previous page; the next page holds
        // what is older than it.
        let second = store
            .search_templates_for_owner(alice.id, None, None, Some(ids[1]), 2)
            .await
            .unwrap();
        assert_eq!(
            second.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![ids[0]]
        );
    }

    #[tokio::test]
    async fn imports_qd_har_without_losing_json() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let har = serde_json::json!({
            "log": {
                "version": "1.2",
                "creator": {"name": "binux", "version": "QD"},
                "custom": [1, 2, 3],
                "entries": [{
                    "checked": true,
                    "request": {"method": "GET", "url": "https://example.invalid", "headers": [], "cookies": []},
                    "success_asserts": [{"re": "200", "from": "status"}],
                    "failed_asserts": [],
                    "extract_variables": []
                }]
            }
        });

        let imported = store
            .import_qd_har(ImportQdHarTemplate {
                name: "legacy QD HAR".into(),
                description: None,
                har: har.clone(),
            })
            .await
            .unwrap();
        assert_eq!(imported.source_format, "qd_har");
        assert_eq!(imported.qd_har, Some(har));
        assert!(imported.definition.is_none());
    }

    #[tokio::test]
    async fn exposes_qd_template_input_variables() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let imported = store
            .import_qd_har(ImportQdHarTemplate {
                name: "issue 9 har".into(),
                description: None,
                har: serde_json::json!([
                    {
                        "request": {
                            "method": "POST",
                            "url": "https://example.invalid/login.php",
                            "headers": [],
                            "cookies": [],
                            "mimeType": "application/x-www-form-urlencoded",
                            "data": "username={{username|default(\"bob\")|urlencode}}&password={{password|urlencode}}"
                        },
                        "rule": {
                            "success_asserts": [],
                            "failed_asserts": [],
                            "extract_variables": [{"name": "token", "re": "token=(\\w+)", "from": "content"}]
                        }
                    },
                    {
                        "request": {
                            "method": "GET",
                            "url": "https://example.invalid/api?t={{token}}",
                            "headers": [],
                            "cookies": []
                        },
                        "rule": {"success_asserts": [], "failed_asserts": [], "extract_variables": []}
                    }
                ]),
            })
            .await
            .unwrap();

        // Reads behind a filter are still inputs; the `token` produced by the
        // first entry's extract_variables is not offered to the user.
        assert_eq!(imported.variables, ["username", "password"]);
        // `{{username|default("bob")}}` seeds the form with `bob`; `password`
        // declares no default, so it stays blank.
        assert_eq!(
            imported
                .variable_defaults
                .get("username")
                .map(String::as_str),
            Some("bob")
        );
        assert!(!imported.variable_defaults.contains_key("password"));

        let listed = store.list_templates().await.unwrap();
        assert_eq!(listed[0].variables, ["username", "password"]);
        assert_eq!(
            listed[0]
                .variable_defaults
                .get("username")
                .map(String::as_str),
            Some("bob")
        );
    }

    #[tokio::test]
    async fn mirrors_template_request_onto_bound_task() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let imported = store
            .import_qd_har(ImportQdHarTemplate {
                name: "bound har".into(),
                description: None,
                har: serde_json::json!({
                    "log": {
                        "version": "1.2",
                        "entries": [
                            {
                                "checked": false,
                                "request": {"method": "GET", "url": "https://example.invalid/skipped", "headers": [], "cookies": []},
                                "success_asserts": [], "failed_asserts": [], "extract_variables": []
                            },
                            {
                                "checked": true,
                                "request": {"method": "POST", "url": "api://util/delay/0?t={{token}}", "headers": [], "cookies": []},
                                "success_asserts": [], "failed_asserts": [], "extract_variables": []
                            }
                        ]
                    }
                }),
            })
            .await
            .unwrap();

        // The task form no longer asks for a request, so a bound task is created
        // without a URL and mirrors the template's first *enabled* entry. That
        // entry's URL would not parse standalone (braces in the query), which is
        // exactly why a bound task skips URL validation.
        let mut bound_input = CreateTask {
            proxy: None,
            name: "bound".into(),
            cron: "0 0 8 * * * *".into(),
            method: None,
            url: String::new(),
            headers: Default::default(),
            body: None,
            disabled: false,
            template_id: Some(imported.id),
            grp: None,
            timeout_seconds: None,
            retry_count: None,
            retry_interval_seconds: None,
            priority: None,
            timezone: None,
            random_delay_max_seconds: None,
            variables: None,
        };
        let bound = store.create(bound_input.clone()).await.unwrap();
        assert_eq!(bound.method, "POST");
        assert_eq!(bound.url, "api://util/delay/0?t={{token}}");

        // Pointing the task at another template re-mirrors it, without the
        // client having to send a URL at all.
        let native = store
            .create_template(CreateTemplate {
                name: "native".into(),
                description: None,
                definition: template_definition("native"),
                grp: None,
            })
            .await
            .unwrap();
        let swapped = store
            .update(
                bound.id,
                UpdateTask {
                    proxy: None,
                    name: None,
                    cron: None,
                    method: None,
                    url: None,
                    headers: None,
                    body: None,
                    disabled: None,
                    template_id: Some(native.id),
                    grp: None,
                    timeout_seconds: None,
                    retry_count: None,
                    retry_interval_seconds: None,
                    priority: None,
                    timezone: None,
                    random_delay_max_seconds: None,
                    variables: None,
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(swapped.method, "GET");
        assert_eq!(swapped.url, "https://example.invalid/health");

        // A plain task still needs its own request.
        bound_input.name = "bare".into();
        bound_input.template_id = None;
        assert!(store.create(bound_input).await.is_err());
    }

    #[tokio::test]
    async fn notification_channels_validate_and_scope_owners() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let alice = store
            .create_user("alice-notify", "$argon2id$test", "user")
            .await
            .unwrap();
        let bob = store
            .create_user("bob-notify", "$argon2id$test", "user")
            .await
            .unwrap();
        assert!(
            store
                .create_notification_channel(
                    alice.id,
                    CreateNotificationChannel {
                        name: "unsafe".into(),
                        kind: "webhook".into(),
                        config: serde_json::json!({"url":"http://example.com"}),
                        enabled: true
                    }
                )
                .await
                .is_err()
        );
        let channel = store
            .create_notification_channel(
                alice.id,
                CreateNotificationChannel {
                    name: "deploy".into(),
                    kind: "webhook".into(),
                    config: serde_json::json!({"url":"https://example.com/hook"}),
                    enabled: true,
                },
            )
            .await
            .unwrap();
        assert!(
            store
                .get_notification_channel(channel.id, bob.id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .update_notification_channel(
                    channel.id,
                    bob.id,
                    UpdateNotificationChannel {
                        name: Some("stolen".into()),
                        config: None,
                        enabled: None
                    }
                )
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !store
                .delete_notification_channel(channel.id, bob.id)
                .await
                .unwrap()
        );
        let updated = store
            .update_notification_channel(
                channel.id,
                alice.id,
                UpdateNotificationChannel {
                    name: None,
                    config: None,
                    enabled: Some(false),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!updated.enabled);
        assert!(
            store
                .delete_notification_channel(channel.id, alice.id)
                .await
                .unwrap()
        );
    }

    /// An edit is a partial merge: every field the body omits keeps its stored
    /// value, a blank template clears it, and the channel it points at has to
    /// belong to the same account as the task.
    #[tokio::test]
    async fn notification_action_edits_merge_and_respect_ownership() {
        fn blank() -> UpdateNotificationAction {
            UpdateNotificationAction {
                channel_id: None,
                event: None,
                failure_threshold: None,
                automatic_only: None,
                title_template: None,
                body_template: None,
            }
        }
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let alice = store
            .create_user("alice-action", "$argon2id$test", "user")
            .await
            .unwrap();
        let bob = store
            .create_user("bob-action", "$argon2id$test", "user")
            .await
            .unwrap();
        let task = store
            .create_for_owner(alice.id, input("notify-me"))
            .await
            .unwrap();
        let webhook = |name: &str| CreateNotificationChannel {
            name: name.into(),
            kind: "webhook".into(),
            config: serde_json::json!({"url":"https://example.com/hook"}),
            enabled: true,
        };
        let first = store
            .create_notification_channel(alice.id, webhook("first"))
            .await
            .unwrap();
        let second = store
            .create_notification_channel(alice.id, webhook("second"))
            .await
            .unwrap();
        let bobs = store
            .create_notification_channel(bob.id, webhook("bobs"))
            .await
            .unwrap();
        let action = store
            .create_notification_action(
                task.id,
                alice.id,
                CreateNotificationAction {
                    channel_id: first.id,
                    event: "failure".into(),
                    failure_threshold: 3,
                    automatic_only: false,
                    title_template: Some("keep {task}".into()),
                    body_template: None,
                },
            )
            .await
            .unwrap()
            .unwrap();

        // A whitespace-only template clears it; everything else is untouched.
        let cleared = store
            .update_notification_action(
                action.id,
                alice.id,
                UpdateNotificationAction {
                    title_template: Some("   ".into()),
                    ..blank()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cleared.title_template, None);
        assert_eq!(cleared.channel_id, first.id);
        assert_eq!(cleared.event, "failure");
        assert_eq!(cleared.failure_threshold, 3);
        assert!(!cleared.automatic_only);

        // Neither another account's channel nor another account's action.
        assert!(
            store
                .update_notification_action(
                    action.id,
                    alice.id,
                    UpdateNotificationAction {
                        channel_id: Some(bobs.id),
                        ..blank()
                    },
                )
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .update_notification_action(
                    action.id,
                    bob.id,
                    UpdateNotificationAction {
                        event: Some("always".into()),
                        ..blank()
                    },
                )
                .await
                .unwrap()
                .is_none()
        );

        let rebound = store
            .update_notification_action(
                action.id,
                alice.id,
                UpdateNotificationAction {
                    channel_id: Some(second.id),
                    event: Some("always".into()),
                    failure_threshold: Some(1),
                    automatic_only: Some(true),
                    body_template: Some("hi".into()),
                    ..blank()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rebound.channel_id, second.id);
        assert_eq!(rebound.event, "always");
        assert_eq!(rebound.failure_threshold, 1);
        assert!(rebound.automatic_only);
        assert_eq!(rebound.body_template.as_deref(), Some("hi"));

        // Rejected before anything is written, so the row keeps the last good
        // values.
        assert!(
            store
                .update_notification_action(
                    action.id,
                    alice.id,
                    UpdateNotificationAction {
                        event: Some("maybe".into()),
                        ..blank()
                    },
                )
                .await
                .is_err()
        );
        assert!(
            store
                .update_notification_action(
                    action.id,
                    alice.id,
                    UpdateNotificationAction {
                        failure_threshold: Some(0),
                        ..blank()
                    },
                )
                .await
                .is_err()
        );
        // `get_notification_action` is internal to the backend impls (it is not
        // delegated onto `Store`), so read the row back through the task list.
        let listed = store
            .list_notification_actions(task.id, alice.id)
            .await
            .unwrap()
            .unwrap();
        let intact = listed.iter().find(|row| row.id == action.id).unwrap();
        assert_eq!(intact.event, "always");
        assert_eq!(intact.failure_threshold, 1);
    }

    /// The notify page lists every binding an account owns in one request, so
    /// the listing has to span all of that account's tasks — the point being
    /// that a saved rule is visible even when nothing is selected — while
    /// still stopping at the account boundary.
    #[tokio::test]
    async fn all_notification_actions_span_tasks_and_scope_owners() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let alice = store
            .create_user("alice-all-actions", "$argon2id$test", "user")
            .await
            .unwrap();
        let bob = store
            .create_user("bob-all-actions", "$argon2id$test", "user")
            .await
            .unwrap();
        let webhook = |name: &str| CreateNotificationChannel {
            name: name.into(),
            kind: "webhook".into(),
            config: serde_json::json!({"url":"https://example.com/hook"}),
            enabled: true,
        };
        let alice_channel = store
            .create_notification_channel(alice.id, webhook("alice-hook"))
            .await
            .unwrap();
        let bob_channel = store
            .create_notification_channel(bob.id, webhook("bob-hook"))
            .await
            .unwrap();
        let binding = |channel_id: i64| CreateNotificationAction {
            channel_id,
            event: "failure".into(),
            failure_threshold: 1,
            automatic_only: false,
            title_template: None,
            body_template: None,
        };
        // Deliberately out of alphabetical order, and one task each for the
        // second account, whose rows must not leak in.
        let mut alice_tasks = Vec::new();
        for name in ["zeta", "alpha"] {
            let task = store.create_for_owner(alice.id, input(name)).await.unwrap();
            store
                .create_notification_action(task.id, alice.id, binding(alice_channel.id))
                .await
                .unwrap()
                .unwrap();
            alice_tasks.push((name, task.id));
        }
        let bobs_task = store
            .create_for_owner(bob.id, input("bob-task"))
            .await
            .unwrap();
        store
            .create_notification_action(bobs_task.id, bob.id, binding(bob_channel.id))
            .await
            .unwrap()
            .unwrap();

        let listed = store.list_all_notification_actions(alice.id).await.unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|row| row.task_id != bobs_task.id));
        // Sorted by task name so the page can render them grouped without
        // re-sorting, and the task ids are both of alice's.
        let by_task: Vec<i64> = listed.iter().map(|row| row.task_id).collect();
        assert_eq!(by_task, vec![alice_tasks[1].1, alice_tasks[0].1]);
        // Bob only ever sees his own.
        let bobs = store.list_all_notification_actions(bob.id).await.unwrap();
        assert_eq!(bobs.len(), 1);
        assert_eq!(bobs[0].task_id, bobs_task.id);
    }

    /// The task list's bell (issue #40) reads a derived count and toggles it off
    /// by clearing every binding of that task. Both are owner-scoped: a foreign
    /// task reports nothing and clears nothing.
    #[tokio::test]
    async fn notification_binding_count_and_clear_are_owner_scoped() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let alice = store
            .create_user("alice-bell", "$argon2id$test", "user")
            .await
            .unwrap();
        let bob = store
            .create_user("bob-bell", "$argon2id$test", "user")
            .await
            .unwrap();
        let channel = store
            .create_notification_channel(
                alice.id,
                CreateNotificationChannel {
                    name: "hook".into(),
                    kind: "webhook".into(),
                    config: serde_json::json!({"url":"https://example.com/hook"}),
                    enabled: true,
                },
            )
            .await
            .unwrap();
        let task = store
            .create_for_owner(alice.id, input("bell"))
            .await
            .unwrap();
        assert_eq!(
            store
                .get_for_owner(task.id, alice.id)
                .await
                .unwrap()
                .unwrap()
                .notification_action_count,
            0
        );

        store
            .create_notification_action(
                task.id,
                alice.id,
                CreateNotificationAction {
                    channel_id: channel.id,
                    event: "failure".into(),
                    failure_threshold: 1,
                    automatic_only: false,
                    title_template: None,
                    body_template: None,
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .get_for_owner(task.id, alice.id)
                .await
                .unwrap()
                .unwrap()
                .notification_action_count,
            1
        );

        // Bob cannot clear a task that is not his, and the count is unchanged.
        assert_eq!(
            store
                .delete_notification_actions_for_task(task.id, bob.id)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .get_for_owner(task.id, alice.id)
                .await
                .unwrap()
                .unwrap()
                .notification_action_count,
            1
        );

        assert_eq!(
            store
                .delete_notification_actions_for_task(task.id, alice.id)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .get_for_owner(task.id, alice.id)
                .await
                .unwrap()
                .unwrap()
                .notification_action_count,
            0
        );
    }

    #[tokio::test]
    async fn plugins_reject_shell_operators_and_scope_owners() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let alice = store
            .create_user("alice-plugin", "$argon2id$test", "user")
            .await
            .unwrap();
        let bob = store
            .create_user("bob-plugin", "$argon2id$test", "user")
            .await
            .unwrap();
        assert!(
            store
                .create_plugin(
                    alice.id,
                    CreatePluginManifest {
                        name: "bad".into(),
                        command: "echo | sh".into(),
                        config: serde_json::json!({}),
                        enabled: true
                    }
                )
                .await
                .is_err()
        );
        // Unknown capability names are rejected at save time so typos surface
        // immediately instead of failing every capability-reporting call later.
        assert!(
            store
                .create_plugin(
                    alice.id,
                    CreatePluginManifest {
                        name: "typo".into(),
                        command: "qdrust-plugin-echo".into(),
                        config: serde_json::json!({"capabilities": ["netwrok"]}),
                        enabled: true
                    }
                )
                .await
                .is_err()
        );
        let plugin = store
            .create_plugin(
                alice.id,
                CreatePluginManifest {
                    name: "echo".into(),
                    command: "qdrust-plugin-echo".into(),
                    config: serde_json::json!({}),
                    enabled: true,
                },
            )
            .await
            .unwrap();
        assert!(store.get_plugin(plugin.id, bob.id).await.unwrap().is_none());
        assert!(!store.delete_plugin(plugin.id, bob.id).await.unwrap());
        let updated = store
            .update_plugin(
                plugin.id,
                alice.id,
                UpdatePluginManifest {
                    name: None,
                    command: None,
                    config: None,
                    enabled: Some(false),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!updated.enabled);
        assert!(store.delete_plugin(plugin.id, alice.id).await.unwrap());
    }

    #[tokio::test]
    async fn public_templates_publish_and_copy_as_private_snapshots() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let alice = store
            .create_user("alice-public", "$argon2id$test", "user")
            .await
            .unwrap();
        let bob = store
            .create_user("bob-public", "$argon2id$test", "user")
            .await
            .unwrap();
        let template = store
            .create_template_for_owner(
                alice.id,
                CreateTemplate {
                    name: "shared".into(),
                    description: None,
                    definition: template_definition("shared"),
                    grp: None,
                },
            )
            .await
            .unwrap();
        assert!(store.list_public_templates().await.unwrap().is_empty());
        assert!(
            !store
                .set_template_published(template.id, bob.id, true)
                .await
                .unwrap()
        );
        assert!(
            store
                .set_template_published(template.id, alice.id, true)
                .await
                .unwrap()
        );
        assert_eq!(store.list_public_templates().await.unwrap().len(), 1);
        let copied = store
            .copy_public_template(template.id, bob.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(copied.name, "shared (copy)");
        assert!(
            store
                .get_template_for_owner(copied.id, bob.id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .set_template_published(template.id, alice.id, false)
                .await
                .unwrap()
        );
        assert!(
            store
                .copy_public_template(template.id, bob.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// One ledger row, with the columns a delivery actually uses. Action and
    /// channel ids are plain numbers here: the table deliberately has no foreign
    /// keys pointing at them, so a test needs no bindings to exist.
    async fn record_delivery(
        store: &Store,
        run_id: i64,
        task_id: i64,
        action: i64,
        channel: i64,
        attempt: i64,
        status: &str,
    ) {
        store
            .record_notification_delivery(
                run_id,
                task_id,
                Some(action),
                Some(channel),
                "webhook",
                "failure",
                attempt,
                status,
                None,
                None,
            )
            .await
            .unwrap();
    }

    /// A delivery error is a transport error, and a transport error quotes its
    /// URL. For a webhook that URL can carry the channel's own token, and this
    /// string is rendered in the UI and shipped in every backup.
    #[tokio::test]
    async fn delivery_errors_are_masked_before_they_are_recorded() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let task = store
            .create(CreateTask {
                proxy: None,
                name: "masked".into(),
                cron: "0/5 * * * * * *".into(),
                method: None,
                url: "https://example.invalid".into(),
                headers: Default::default(),
                body: None,
                disabled: false,
                template_id: None,
                grp: None,
                timeout_seconds: None,
                retry_count: None,
                retry_interval_seconds: None,
                priority: None,
                timezone: None,
                random_delay_max_seconds: None,
                variables: None,
            })
            .await
            .unwrap();
        let run = store.enqueue_run(task.id).await.unwrap().unwrap();
        store
            .record_notification_delivery(
                run.id,
                task.id,
                Some(1),
                Some(2),
                "webhook",
                "failure",
                1,
                "failed",
                None,
                Some(
                    "error sending request for url \
                     (https://hooks.example/notify?token=abc123&chat=7)",
                ),
            )
            .await
            .unwrap();
        let rows = store
            .list_notification_deliveries_for_run(run.id)
            .await
            .unwrap();
        let error = rows[0].error.as_deref().unwrap_or_default();
        assert!(error.contains("token=***"), "{error}");
        assert!(!error.contains("abc123"), "{error}");
        // The harmless neighbours survive, or the message stops being usable.
        assert!(error.contains("chat=7"), "{error}");
    }

    /// The sweep's queue is "the newest attempt of each delivery, still failed,
    /// still under the limit". Anything looser re-sends a notification that has
    /// already gone through, or one that has run out of attempts.
    #[tokio::test]
    async fn only_the_newest_failed_attempt_of_a_delivery_is_retryable() {
        let store = Store::connect("sqlite::memory:", 1, 4).await.unwrap();
        let task = store
            .create(CreateTask {
                proxy: None,
                name: "retry".into(),
                cron: "0/5 * * * * * *".into(),
                method: None,
                url: "https://example.invalid".into(),
                headers: Default::default(),
                body: None,
                disabled: false,
                template_id: None,
                grp: None,
                timeout_seconds: None,
                retry_count: None,
                retry_interval_seconds: None,
                priority: None,
                timezone: None,
                random_delay_max_seconds: None,
                variables: None,
            })
            .await
            .unwrap();
        let run = store.enqueue_run(task.id).await.unwrap().unwrap();
        let max = 4;

        // A first failure is retryable.
        record_delivery(&store, run.id, task.id, 7, 11, 1, "failed").await;
        let due = store
            .list_retryable_deliveries(max, i64::MAX)
            .await
            .unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!((due[0].attempt, due[0].action_id), (1, Some(7)));

        // Once a newer attempt exists, the older failure is history: re-sending
        // it would duplicate a notification that has already been delivered.
        record_delivery(&store, run.id, task.id, 7, 11, 2, "succeeded").await;
        assert!(
            store
                .list_retryable_deliveries(max, i64::MAX)
                .await
                .unwrap()
                .is_empty(),
            "a delivery that later succeeded must not be re-sent"
        );

        // Out of attempts: the row stays as evidence, but is no longer queued.
        record_delivery(&store, run.id, task.id, 8, 11, max, "failed").await;
        assert!(
            store
                .list_retryable_deliveries(max, i64::MAX)
                .await
                .unwrap()
                .is_empty()
        );

        // A different binding on the same run is its own delivery.
        record_delivery(&store, run.id, task.id, 9, 12, 1, "failed").await;
        let due = store
            .list_retryable_deliveries(max, i64::MAX)
            .await
            .unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].action_id, Some(9));

        // A row with no binding cannot be re-rendered, so it is never queued.
        store
            .record_notification_delivery(
                run.id, task.id, None, None, "webhook", "failure", 1, "failed", None, None,
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .list_retryable_deliveries(max, i64::MAX)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn delivery_retry_claim_is_exclusive_and_checks_the_latest_attempt() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let task = store.create(input("one delivery")).await.unwrap();
        let run = store.enqueue_run(task.id).await.unwrap().unwrap();
        record_delivery(&store, run.id, task.id, 1, 1, 1, "failed").await;
        let delivery = store
            .list_retryable_deliveries(4, i64::MAX)
            .await
            .unwrap()
            .pop()
            .unwrap();
        let (manual, sweep) = tokio::join!(
            store.claim_delivery_retry(&delivery, "manual"),
            store.claim_delivery_retry(&delivery, "sweep")
        );
        let (manual, sweep) = (manual.unwrap(), sweep.unwrap());
        assert_ne!(manual, sweep);
        let (winner, loser) = if manual {
            ("manual", "sweep")
        } else {
            ("sweep", "manual")
        };
        assert!(
            store
                .list_retryable_deliveries(4, delivery.created_at + 90)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !store
                .finish_delivery_retry(&delivery, loser, None)
                .await
                .unwrap()
        );
        assert!(
            store
                .finish_delivery_retry(&delivery, winner, None)
                .await
                .unwrap()
        );
        assert!(!store.claim_delivery_retry(&delivery, loser).await.unwrap());
        let attempts = store
            .list_notification_deliveries_for_run(run.id)
            .await
            .unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[1].status, "succeeded");
    }

    #[tokio::test]
    async fn retry_batch_filters_backoff_before_applying_its_limit() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let task = store.create(input("retry backlog")).await.unwrap();
        let run = store.enqueue_run(task.id).await.unwrap().unwrap();
        for action in 1..=200 {
            record_delivery(&store, run.id, task.id, action, 1, 3, "failed").await;
        }
        record_delivery(&store, run.id, task.id, 201, 1, 1, "failed").await;
        let rows = store
            .list_notification_deliveries_for_run(run.id)
            .await
            .unwrap();
        let latest = rows.last().unwrap();
        let due = store
            .list_retryable_deliveries(4, latest.created_at + 60)
            .await
            .unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, latest.id);
    }

    async fn owned_task(store: &Store, owner: i64, name: &str) -> Task {
        store
            .create_for_owner(
                owner,
                CreateTask {
                    proxy: None,
                    name: name.into(),
                    cron: "0/5 * * * * * *".into(),
                    method: None,
                    url: "https://example.invalid".into(),
                    headers: Default::default(),
                    body: None,
                    disabled: false,
                    template_id: None,
                    grp: None,
                    timeout_seconds: None,
                    retry_count: None,
                    retry_interval_seconds: None,
                    priority: None,
                    timezone: None,
                    random_delay_max_seconds: None,
                    variables: None,
                },
            )
            .await
            .unwrap()
    }

    /// The per-account ceiling is what keeps one backlog from occupying every
    /// worker. It has to be enforced inside the claim, because the caller cannot
    /// count what the other workers are holding.
    #[tokio::test]
    async fn claim_run_skips_an_account_that_is_at_its_ceiling() {
        let store = Store::connect("sqlite::memory:", 1, 4).await.unwrap();
        let password = hash_password("cap-password").unwrap();
        let alice = store
            .create_user("cap-alice", &password, "user")
            .await
            .unwrap();
        let bob = store
            .create_user("cap-bob", &password, "user")
            .await
            .unwrap();
        // Alice has a backlog; Bob has one task behind her. Ordering is by
        // creation, so every claim would go to Alice without a ceiling.
        let a1 = owned_task(&store, alice.id, "a1").await;
        let a2 = owned_task(&store, alice.id, "a2").await;
        let b1 = owned_task(&store, bob.id, "b1").await;
        for task in [&a1, &a2, &b1] {
            store.enqueue_run(task.id).await.unwrap().unwrap();
        }

        let first = store
            .claim_run_limited("w0", 300, 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.task_id, a1.id);
        // Alice is at her ceiling, so the next claim has to reach past her.
        let second = store
            .claim_run_limited("w1", 300, 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            second.task_id, b1.id,
            "the claim should skip the account that already has one running"
        );
        assert!(
            store
                .claim_run_limited("w2", 300, 1)
                .await
                .unwrap()
                .is_none(),
            "both accounts are at the ceiling; nothing may be claimed"
        );

        // Once Alice's run finishes she is eligible again.
        store.start_leased_run(first.id, "w0").await.unwrap();
        store.finish_run(first.id, Some(200), None).await.unwrap();
        let third = store
            .claim_run_limited("w2", 300, 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(third.task_id, a2.id);
    }

    /// ADR-0004's promise, end to end: a worker that dies mid-run must not leave
    /// a run stuck forever, and recovering it must not need anything that lived
    /// in that process.
    ///
    /// Two `Store` handles over one file is what a restart looks like from the
    /// database's side: the first one is closed the way a killed process would
    /// close it, and the second knows nothing but what is on disk.
    #[tokio::test]
    async fn a_run_survives_its_worker_dying_and_is_recovered_after_a_restart() {
        let dir = TempDir::new("crash-recovery");
        let url = dir.database_url();
        let run_id;
        {
            let store = Store::connect(&url, 1, 2).await.unwrap();
            let task = store
                .create(CreateTask {
                    proxy: None,
                    name: "doomed".into(),
                    cron: "0/5 * * * * * *".into(),
                    method: None,
                    url: "https://example.invalid".into(),
                    headers: Default::default(),
                    body: None,
                    disabled: false,
                    template_id: None,
                    grp: None,
                    timeout_seconds: None,
                    retry_count: None,
                    retry_interval_seconds: None,
                    priority: None,
                    timezone: None,
                    random_delay_max_seconds: None,
                    variables: None,
                })
                .await
                .unwrap();
            let run = store.enqueue_run(task.id).await.unwrap().unwrap();
            run_id = run.id;
            let claimed = store
                .claim_run("doomed-worker", 300)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(claimed.id, run_id);
            assert!(
                store
                    .start_leased_run(run_id, "doomed-worker")
                    .await
                    .unwrap()
            );
            // Killed here: the run is `running` under a lease, with no
            // `finish_run` on the way.
            store.sqlite_pool().clone().close().await;
        }

        let store = Store::connect(&url, 1, 2).await.unwrap();
        let interrupted = store.get_run(run_id).await.unwrap().unwrap();
        assert_eq!(interrupted.status, "running");
        assert_eq!(interrupted.lease_owner.as_deref(), Some("doomed-worker"));

        // A lease is a wall-clock deadline, so the test moves it rather than
        // sleeping for its duration.
        sqlx::query("UPDATE runs SET lease_expires_at=? WHERE id=?")
            .bind(0_i64)
            .bind(run_id)
            .execute(store.sqlite_pool())
            .await
            .unwrap();
        assert_eq!(store.recover_expired_runs().await.unwrap(), 1);
        let recovered = store.get_run(run_id).await.unwrap().unwrap();
        assert_eq!(recovered.status, "pending");
        assert_eq!(recovered.lease_owner, None);
        assert_eq!(recovered.lease_expires_at, None);

        // And the restarted server can simply run it.
        let reclaimed = store.claim_run("new-worker", 300).await.unwrap().unwrap();
        assert_eq!(reclaimed.id, run_id);
        assert!(store.start_leased_run(run_id, "new-worker").await.unwrap());
        store.finish_run(run_id, Some(200), None).await.unwrap();
        assert_eq!(
            store.get_run(run_id).await.unwrap().unwrap().status,
            "succeeded"
        );
    }

    #[tokio::test]
    async fn reclaimed_run_rejects_the_previous_workers_writes() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let task = store.create(input("fenced run")).await.unwrap();
        let run = store.enqueue_run(task.id).await.unwrap().unwrap();
        store.claim_run("old", 300).await.unwrap().unwrap();
        assert!(store.start_leased_run(run.id, "old").await.unwrap());
        let step = RunStep {
            id: 0,
            run_id: run.id,
            step_index: 0,
            name: "old step".into(),
            status: "succeeded".into(),
            http_status: Some(200),
            body_size: 0,
            error: None,
            started_at: 1,
            finished_at: 2,
        };
        assert!(store.record_leased_run_step(&step, "old").await.unwrap());
        sqlx::query("UPDATE runs SET lease_expires_at=0 WHERE id=?")
            .bind(run.id)
            .execute(store.sqlite_pool())
            .await
            .unwrap();
        assert!(!store.renew_run(run.id, "old", 300).await.unwrap());
        store.claim_run("new", 300).await.unwrap().unwrap();
        assert!(store.start_leased_run(run.id, "new").await.unwrap());
        assert!(store.list_run_steps(run.id).await.unwrap().is_empty());
        assert!(!store.record_leased_run_step(&step, "old").await.unwrap());
        let stale = RunCompletion {
            http_status: None,
            error: Some("old error"),
            log: None,
            failure_trace: Some("old trace"),
        };
        assert_eq!(
            store.finish_leased_run(run.id, "old", stale).await.unwrap(),
            None
        );
        assert_eq!(
            store.get_run(run.id).await.unwrap().unwrap().status,
            "running"
        );
        assert!(
            store
                .get(task.id)
                .await
                .unwrap()
                .unwrap()
                .last_run_at
                .is_none()
        );
        let fresh = RunCompletion {
            http_status: Some(204),
            error: None,
            log: Some("new log"),
            failure_trace: None,
        };
        assert_eq!(
            store
                .finish_leased_run(run.id, "new", fresh)
                .await
                .unwrap()
                .as_deref(),
            Some("succeeded")
        );
        let result = store.get_run(run.id).await.unwrap().unwrap();
        assert_eq!(result.log.as_deref(), Some("new log"));
        assert_eq!(result.http_status, Some(204));

        let next = store.enqueue_run(task.id).await.unwrap().unwrap();
        store.claim_run("next", 300).await.unwrap().unwrap();
        assert!(store.start_leased_run(next.id, "next").await.unwrap());
        assert!(store.cancel_run(next.id).await.unwrap());
        assert_eq!(
            store
                .finish_leased_run(next.id, "next", stale)
                .await
                .unwrap()
                .as_deref(),
            Some("cancelled")
        );
        assert!(
            store
                .get_run(next.id)
                .await
                .unwrap()
                .unwrap()
                .error
                .is_none()
        );
        assert_eq!(
            store.get(task.id).await.unwrap().unwrap().last_status,
            Some(204)
        );
    }

    /// The other half of recovery: a run whose cancellation was requested while
    /// its worker was dying must come back cancelled, not pending — otherwise a
    /// cancelled run would be re-executed after every crash.
    #[tokio::test]
    async fn recovery_honours_a_cancellation_requested_before_the_crash() {
        let store = Store::connect("sqlite::memory:", 1, 2).await.unwrap();
        let task = owned_task(
            &store,
            store
                .create_user(
                    "cancel-cara",
                    &hash_password("cancel-cara-password").unwrap(),
                    "user",
                )
                .await
                .unwrap()
                .id,
            "cancellable",
        )
        .await;
        let run = store.enqueue_run(task.id).await.unwrap().unwrap();
        store.claim_run("dying-worker", 300).await.unwrap().unwrap();
        store
            .start_leased_run(run.id, "dying-worker")
            .await
            .unwrap();
        // The user pressed cancel; the worker never got to act on it.
        assert!(store.cancel_run(run.id).await.unwrap());
        sqlx::query("UPDATE runs SET lease_expires_at=? WHERE id=?")
            .bind(0_i64)
            .bind(run.id)
            .execute(store.sqlite_pool())
            .await
            .unwrap();
        assert_eq!(store.recover_expired_runs().await.unwrap(), 1);
        let recovered = store.get_run(run.id).await.unwrap().unwrap();
        assert_eq!(recovered.status, "cancelled");
        assert!(
            recovered.finished_at.is_some(),
            "a cancelled run is finished"
        );
    }

    #[tokio::test]
    async fn run_leases_are_competitive_and_recoverable() {
        let store = Store::connect("sqlite::memory:", 1, 4).await.unwrap();
        let task = store
            .create(CreateTask {
                proxy: None,
                name: "lease".into(),
                cron: "0/5 * * * * * *".into(),
                method: None,
                url: "https://example.invalid".into(),
                headers: Default::default(),
                body: None,
                disabled: false,
                template_id: None,
                grp: None,
                timeout_seconds: None,
                retry_count: None,
                retry_interval_seconds: None,
                priority: None,
                timezone: None,
                random_delay_max_seconds: None,
                variables: None,
            })
            .await
            .unwrap();
        let first = store.enqueue_run(task.id).await.unwrap().unwrap();
        assert!(store.enqueue_run(task.id).await.unwrap().is_none());
        let a = store.claim_run("a", 1).await.unwrap();
        let b = store.claim_run("b", 1).await.unwrap();
        assert_eq!(a.is_some() as u8 + b.is_some() as u8, 1);
        sqlx::query("UPDATE runs SET lease_expires_at=? WHERE id=?")
            .bind(0_i64)
            .bind(first.id)
            .execute(store.sqlite_pool())
            .await
            .unwrap();
        assert_eq!(store.recover_expired_runs().await.unwrap(), 1);
        let recovered = store.get_run(first.id).await.unwrap().unwrap();
        assert_eq!(recovered.status, "pending");
        assert!(store.cancel_run(first.id).await.unwrap());
        assert_eq!(
            store.get_run(first.id).await.unwrap().unwrap().status,
            "cancelled"
        );
    }

    #[tokio::test]
    async fn email_verification_flow_marks_users_verified() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let user = store
            .create_user("verify_me", "$argon2id$test", "user")
            .await
            .unwrap();
        assert!(!user.email_verified);
        assert!(
            store
                .set_user_email(user.id, "A@Example.COM")
                .await
                .unwrap()
        );
        let updated = store.get_user(user.id).await.unwrap().unwrap();
        assert_eq!(updated.email.as_deref(), Some("a@example.com"));
        let (token, _expires) = store
            .create_email_verification_token(user.id, 3600)
            .await
            .unwrap();
        assert!(
            store
                .consume_email_verification_token("bogus")
                .await
                .unwrap()
                .is_none()
        );
        let verified = store
            .consume_email_verification_token(&token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(verified, user.id);
        assert!(
            store
                .get_user(user.id)
                .await
                .unwrap()
                .unwrap()
                .email_verified
        );
    }

    #[tokio::test]
    async fn csrf_rotation_updates_session_hash() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let user = store
            .create_user("csrf_rotate", "$argon2id$test", "user")
            .await
            .unwrap();
        let session = store
            .create_session(user.id, Duration::from_secs(3600))
            .await
            .unwrap();
        let new_hash = "new-hash";
        assert!(
            store
                .rotate_csrf(&session.session_token, new_hash)
                .await
                .unwrap()
        );
        let authenticated = store
            .authenticate_session(&session.session_token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(authenticated.csrf_token_hash, new_hash);
    }

    #[tokio::test]
    async fn a_task_proxy_is_stored_trimmed_and_cleared_by_a_blank_address() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let mut request = input("proxied");
        request.proxy = Some("  http://proxy.test:8080  ".into());
        let task = store.create(request).await.unwrap();
        assert_eq!(
            task.proxy.as_deref(),
            Some("http://proxy.test:8080"),
            "the address is stored as the form meant it, not as it was typed"
        );

        // Omitted: untouched. Blank: removed. The edit form always sends the
        // field, so those are the two statements it has to be able to make.
        let kept = store
            .update(task.id, UpdateTask::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.proxy.as_deref(), Some("http://proxy.test:8080"));
        let cleared = store
            .update(
                task.id,
                UpdateTask {
                    proxy: Some("   ".into()),
                    ..UpdateTask::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(cleared.proxy.is_none(), "a blank address must clear it");
    }

    #[tokio::test]
    async fn a_proxy_that_could_never_be_dialled_is_refused_when_it_is_saved() {
        // Caught here rather than at the first run: that one is a scheduled
        // failure hours later, blamed on the target and nowhere near the form.
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        for refused in ["proxy.test:8080", "ftp://proxy.test:21"] {
            let mut request = input("bad proxy");
            request.proxy = Some(refused.into());
            let error = store.create(request).await.unwrap_err();
            let error = format!("{error:#}");
            assert!(
                error.contains("invalid proxy") || error.contains("unsupported proxy scheme"),
                "{refused} must be refused: {error}"
            );
        }
        // And nothing was written on the way to refusing it.
        assert!(store.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_subscription_proxy_is_stored_and_can_be_cleared() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let user = store
            .create_user("sub_proxy_owner", "$argon2id$test", "user")
            .await
            .unwrap();
        let created = store
            .create_subscription(
                user.id,
                CreateTemplateSubscription {
                    name: "mirrored".into(),
                    url: "https://github.com/qd-today/templates".into(),
                    proxy: Some("socks5://127.0.0.1:1080".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(created.proxy.as_deref(), Some("socks5://127.0.0.1:1080"));

        let cleared = store
            .update_subscription(
                created.id,
                user.id,
                UpdateTemplateSubscription {
                    name: None,
                    url: None,
                    enabled: None,
                    proxy: Some(String::new()),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(cleared.proxy.is_none());
        // A refused address never reaches the row either.
        let error = store
            .update_subscription(
                created.id,
                user.id,
                UpdateTemplateSubscription {
                    name: None,
                    url: None,
                    enabled: None,
                    proxy: Some("ftp://proxy.test:21".into()),
                },
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("unsupported proxy scheme"));
    }

    #[tokio::test]
    async fn subscriptions_crud_and_import_provenance() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let user = store
            .create_user("sub_owner", "$argon2id$test", "user")
            .await
            .unwrap();
        let created = store
            .create_subscription(
                user.id,
                CreateTemplateSubscription {
                    proxy: None,
                    name: "qd-templates".into(),
                    url: "https://github.com/qd-today/templates".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(created.name, "qd-templates");
        assert!(created.enabled);
        assert_eq!(store.list_subscriptions(user.id).await.unwrap().len(), 1);
        assert!(
            store
                .get_subscription(created.id, user.id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .get_subscription(created.id, user.id + 999)
                .await
                .unwrap()
                .is_none()
        );

        // Editing renames the source and disabling hides it from the
        // aggregate listing without deleting provenance.
        let updated = store
            .update_subscription(
                created.id,
                user.id,
                UpdateTemplateSubscription {
                    proxy: None,
                    name: Some("renamed".into()),
                    url: None,
                    enabled: Some(false),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.name, "renamed");
        assert!(!updated.enabled);

        // Import provenance: recorded per (subscription, entry) and refreshed
        // on re-import instead of stacking rows.
        let template = store
            .import_qd_har_for_owner(
                user.id,
                ImportQdHarTemplate {
                    name: "雨晨分享站".into(),
                    description: None,
                    har: serde_json::json!([{
                        "request": {
                            "method": "GET",
                            "url": "https://example.invalid/checkin",
                            "headers": [],
                            "cookies": []
                        }
                    }]),
                },
            )
            .await
            .unwrap();
        store
            .record_template_import(
                created.id,
                template.id,
                "雨晨分享站",
                Some("20230112"),
                Some("https://github.com/qd-today/templates/blob/HEAD/雨晨分享站.har"),
            )
            .await
            .unwrap();
        let imports = store.list_template_imports(created.id).await.unwrap();
        assert_eq!(imports.len(), 1);
        assert_eq!(imports[0].template_id, template.id);
        assert_eq!(imports[0].entry_version.as_deref(), Some("20230112"));

        store
            .record_template_import(
                created.id,
                template.id,
                "雨晨分享站",
                Some("20260425"),
                None,
            )
            .await
            .unwrap();
        let imports = store.list_template_imports(created.id).await.unwrap();
        assert_eq!(imports.len(), 1, "re-import must refresh, not duplicate");
        assert_eq!(imports[0].entry_version.as_deref(), Some("20260425"));
        // Provenance is scoped to the subscription that imported it.
        assert!(store.list_template_imports(created.id).await.unwrap().len() == 1);

        assert!(
            store
                .delete_subscription(created.id, user.id)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn push_requests_require_approval_to_publish() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let alice = store
            .create_user("push_alice", "$argon2id$test", "user")
            .await
            .unwrap();
        let admin = store
            .create_user("push_admin", "$argon2id$test", "admin")
            .await
            .unwrap();
        let template = store
            .create_template_for_owner(
                alice.id,
                CreateTemplate {
                    name: "to-publish".into(),
                    description: None,
                    definition: template_definition("to-publish"),
                    grp: None,
                },
            )
            .await
            .unwrap();
        assert!(store.list_public_templates().await.unwrap().is_empty());
        let request = store
            .create_push_request(
                alice.id,
                CreatePushRequest {
                    template_id: template.id,
                    note: Some("please review".into()),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request.status, "pending");
        assert_eq!(
            store
                .list_push_requests_for_owner(alice.id)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .list_push_requests(Some("pending"))
                .await
                .unwrap()
                .len(),
            1
        );
        let decided = store
            .decide_push_request(
                request.id,
                admin.id,
                &DecidePushRequest {
                    approve: true,
                    note: None,
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(decided.status, "approved");
        assert!(store.list_public_templates().await.unwrap().len() == 1);
    }

    #[tokio::test]
    async fn delayed_enqueue_becomes_claimable_only_after_run_after() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let task = store.create(input("delayed")).await.unwrap();
        assert_eq!(
            store
                .get(task.id)
                .await
                .unwrap()
                .unwrap()
                .random_delay_max_seconds,
            Some(0)
        );

        let run = store
            .enqueue_delayed_run(task.id, 60)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(run.status, "pending");
        assert!(run.run_after.is_some());
        // The jitter has not elapsed yet: the worker must not claim the run.
        assert!(store.claim_run("worker", 300).await.unwrap().is_none());
        // Once run_after passes (simulated), the pending run is claimable.
        sqlx::query("UPDATE runs SET run_after=0 WHERE id=?")
            .bind(run.id)
            .execute(store.sqlite_pool())
            .await
            .unwrap();
        assert!(store.claim_run("worker", 300).await.unwrap().is_some());
        // The one-active-run guard still applies for delayed enqueues.
        assert!(
            store
                .enqueue_delayed_run(task.id, 60)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn backup_and_restore_round_trips_data() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let user = store
            .create_user("backup_user", "$argon2id$test", "user")
            .await
            .unwrap();
        let task = store
            .create_for_owner(
                user.id,
                CreateTask {
                    proxy: None,
                    name: "backup task".into(),
                    cron: "0 * * * * * *".into(),
                    method: Some("GET".into()),
                    url: "https://example.com".into(),
                    headers: Default::default(),
                    body: None,
                    disabled: false,
                    template_id: None,
                    grp: Some("prod".into()),
                    timeout_seconds: None,
                    retry_count: None,
                    retry_interval_seconds: None,
                    priority: None,
                    timezone: None,
                    random_delay_max_seconds: Some(30),
                    variables: None,
                },
            )
            .await
            .unwrap();
        let backup = store.export_data().await.unwrap();
        assert!(backup.get("users").is_some());
        assert!(backup.get("tasks").is_some());

        let target = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        target.import_data(&backup).await.unwrap();
        let restored = target
            .get_for_owner(task.id, user.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(restored.name, "backup task");
        assert_eq!(restored.grp.as_deref(), Some("prod"));
        assert_eq!(target.list().await.unwrap().len(), 1);
        assert_eq!(target.list_users().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn restore_preflight_preserves_data_and_accepts_legacy_tables() {
        use serde_json::json;
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let task = store.create(input("keep me")).await.unwrap();
        let backup = store.export_data().await.unwrap();
        let mut missing = backup.clone();
        missing.as_object_mut().unwrap().remove("tasks");
        let mut bad_table = backup.clone();
        bad_table["tasks"] = json!({});
        let mut bad_column = backup.clone();
        bad_column["tasks"][0]["not_a_column"] = json!(1);
        let mut bad_row = backup.clone();
        bad_row["tasks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id": 2}));
        for invalid in [missing, bad_table, bad_column, bad_row] {
            assert!(store.import_data(&invalid).await.is_err());
        }
        let mut duplicate = backup.clone();
        duplicate["tasks"]
            .as_array_mut()
            .unwrap()
            .push(backup["tasks"][0].clone());
        assert!(store.import_data(&duplicate).await.is_err());
        assert_eq!(store.get(task.id).await.unwrap().unwrap().name, "keep me");
        let mut legacy = backup;
        legacy.as_object_mut().unwrap().retain(|name, _| {
            matches!(name.as_str(), "schema_version" | "exported_at")
                || LEGACY_BACKUP_TABLES.contains(&name.as_str())
        });
        store.import_data(&legacy).await.unwrap();
        assert_eq!(store.get(task.id).await.unwrap().unwrap().name, "keep me");
    }

    /// The backup list has to name every table the migrations create.
    ///
    /// Checked against the live schema rather than against a second hand-kept
    /// list, because the drift this guards against *is* "a migration added a
    /// table and nobody updated the exporter". Six tables arrived after the
    /// exporter was last edited and every one of them was silently missing from
    /// every backup taken in between.
    #[tokio::test]
    async fn backup_covers_every_table() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let migrated: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
                .fetch_all(store.sqlite_pool())
                .await
                .unwrap();
        // sqlx's own bookkeeping is not application data.
        let mut actual: Vec<String> = migrated
            .into_iter()
            .filter(|name| !name.starts_with("sqlite_") && name != "_sqlx_migrations")
            .collect();
        actual.sort();

        let mut covered: Vec<String> = BACKUP_TABLES.iter().map(|t| t.to_string()).collect();
        covered.sort();
        assert_eq!(
            actual, covered,
            "BACKUP_TABLES and the migrated schema disagree: a table the backup \
             does not name is one a restore neither saves nor clears"
        );

        // The rows come from that same list, so a table named but never written
        // would fail exactly as one that was missing.
        let mut written: Vec<String> = store
            .export_data()
            .await
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| !matches!(key.as_str(), "schema_version" | "exported_at"))
            .cloned()
            .collect();
        written.sort();
        assert_eq!(written, covered, "the export and BACKUP_TABLES disagree");
    }

    /// A restore statement quotes every identifier it takes from the schema.
    ///
    /// Two of those identifiers are MySQL reserved words, and SQLite accepts
    /// both as bare column names — so the round-trip test below cannot tell a
    /// quoted statement from an unquoted one. The statement itself is the only
    /// place the difference is visible without a MySQL server.
    #[test]
    fn a_restore_statement_quotes_the_schema_identifiers() {
        assert_eq!(
            insert_statement("runs", &["id".to_string(), "trigger".to_string()]),
            "INSERT INTO `runs`(`id`,`trigger`) VALUES(?,?)"
        );
        assert_eq!(
            insert_statement("site_settings", &["key".to_string(), "value".to_string()]),
            "INSERT INTO `site_settings`(`key`,`value`) VALUES(?,?)"
        );
    }

    /// A restore carries the tables the exporter used to skip, and clears them.
    ///
    /// Cascades are off again, for the same reason as the delete test: SQLite
    /// would clean a leaked row up by itself and hand the importer credit it
    /// has not earned where MySQL, which declares no foreign keys at all, is
    /// the only thing deciding what survives.
    #[tokio::test]
    async fn a_restore_carries_and_clears_every_table() {
        /// One row in each of the tables the exporter used to skip, labelled so
        /// that a surviving row names its author: both databases number their
        /// first account 1, so the id cannot tell the two accounts apart.
        async fn seed_owned_rows(store: &Store, user: i64, label: &str) {
            store.notepad_write(user, 1, Some(label)).await.unwrap();
            store
                .create_api_token(
                    user,
                    CreateApiToken {
                        name: label.into(),
                        expires_in_days: None,
                    },
                )
                .await
                .unwrap();
            store
                .set_notification_default(user, "failure", Some(label.into()), Some(label.into()))
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO external_identities(user_id, provider, issuer, subject, email, created_at, last_login_at)
                 VALUES (?, 'github', ?, ?, NULL, 0, 0)",
            )
            .bind(user)
            .bind(label)
            .bind(label)
            .execute(store.sqlite_pool())
            .await
            .unwrap();
            store
                .record_audit(
                    Some(user),
                    "auth.password_changed",
                    Some("user"),
                    Some(user),
                    None,
                    &serde_json::json!({}),
                )
                .await
                .unwrap();
            let template = store
                .create_template_for_owner(
                    user,
                    CreateTemplate {
                        name: format!("{label} template"),
                        description: None,
                        definition: template_definition(&format!("{label} template")),
                        grp: None,
                    },
                )
                .await
                .unwrap();
            let subscription = store
                .create_subscription(
                    user,
                    CreateTemplateSubscription {
                        proxy: None,
                        name: format!("{label} feed"),
                        url: format!("https://example.invalid/{label}.json"),
                    },
                )
                .await
                .unwrap();
            store
                .record_template_import(subscription.id, template.id, label, None, None)
                .await
                .unwrap();
            // `runs.trigger` and `site_settings.key` are the two columns a
            // restore has to quote, so both are written here to make the
            // restore execute that statement rather than only build it.
            let task = store
                .create_for_owner(user, input(&format!("{label} task")))
                .await
                .unwrap();
            assert!(
                store
                    .enqueue_run_with_trigger(task.id, label)
                    .await
                    .unwrap()
                    .is_some(),
                "the run fixture did not enqueue"
            );
            store
                .set_setting(
                    label,
                    &SetSiteSetting {
                        value: serde_json::json!(label),
                    },
                )
                .await
                .unwrap();
        }

        let password_hash = hash_password("correct horse battery staple").unwrap();
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let owner = store
            .create_user("backup_owner", &password_hash, "user")
            .await
            .unwrap();
        seed_owned_rows(&store, owner.id, "restored").await;
        let backup = store.export_data().await.unwrap();

        // Into a database already holding a later account's rows in the very
        // tables the exporter used to leave out.
        let target = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(target.sqlite_pool())
            .await
            .unwrap();
        let later = target
            .create_user("later_owner", &password_hash, "user")
            .await
            .unwrap();
        seed_owned_rows(&target, later.id, "stale").await;

        target.import_data(&backup).await.unwrap();

        assert_eq!(target.list_users().await.unwrap().len(), 1);
        // Each table holds the backup's row and only the backup's row, so one
        // label per table says both halves at once.
        for (table, column, expected) in [
            ("notepads", "content", "restored"),
            ("api_tokens", "name", "restored"),
            ("external_identities", "subject", "restored"),
            (
                "notification_default_templates",
                "title_template",
                "restored",
            ),
            ("template_imports", "entry_name", "restored"),
            ("audit_logs", "action", "auth.password_changed"),
            // The two MySQL reserved words, written and read back through the
            // quoting.
            ("runs", "trigger", "restored"),
            ("site_settings", "key", "restored"),
        ] {
            let labels: Vec<String> = sqlx::query_scalar(&format!("SELECT {column} FROM {table}"))
                .fetch_all(target.sqlite_pool())
                .await
                .unwrap();
            assert_eq!(
                labels,
                vec![expected.to_string()],
                "{table} did not come back as exactly the backup's row"
            );
        }
    }

    fn oidc_claim(subject: &str, email: Option<&str>) -> ExternalIdentityClaim {
        ExternalIdentityClaim {
            provider: "oidc".into(),
            issuer: "https://issuer.example".into(),
            subject: subject.into(),
            email: email.map(Into::into),
            username_hint: Some(subject.into()),
            groups: vec![],
        }
    }

    #[tokio::test]
    async fn external_first_login_provisions_user_with_sentinel_hash() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let claim = oidc_claim("sub-abc", Some("a@example.com"));
        let resolution = store
            .resolve_external_identity(&claim, true, "user", &[])
            .await
            .unwrap();
        assert!(resolution.created);
        let user = resolution.user.unwrap();
        assert_eq!(user.username, "sub-abc");
        assert_eq!(user.role, "user");
        assert_eq!(user.email.as_deref(), Some("a@example.com"));
        assert!(!user.disabled);

        // Re-login reuses the same user (no duplicate), even if email changes.
        let changed = oidc_claim("sub-abc", Some("a@example.com"));
        let again = store
            .resolve_external_identity(&changed, true, "user", &[])
            .await
            .unwrap();
        assert!(!again.created);
        assert_eq!(again.user.unwrap().id, user.id);

        // The external user has an unusable (sentinel) password: local login
        // must fail against it.
        let creds = store
            .credentials_by_username("sub-abc")
            .await
            .unwrap()
            .unwrap();
        assert!(!crate::auth::verify_password(
            "whatever",
            &creds.password_hash
        ));
        // The stored hash is the sentinel, never a real argon2 derivation.
        assert_eq!(creds.password_hash, UNUSABLE_PASSWORD_HASH);
    }

    #[tokio::test]
    async fn external_identity_email_conflict_is_refused_not_merged() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        // A local user owns a@example.com.
        let owner = store
            .create_user(
                "localowner",
                &hash_password("correct horse battery").unwrap(),
                "user",
            )
            .await
            .unwrap();
        store
            .set_user_email(owner.id, "a@example.com")
            .await
            .unwrap();

        // A brand-new external subject claims the same email -> refuse, never
        // attach to the local account (account-takeover guard).
        let claim = oidc_claim("ext-new", Some("a@example.com"));
        let resolution = store
            .resolve_external_identity(&claim, true, "user", &[])
            .await
            .unwrap();
        assert!(resolution.user.is_none());
        assert_eq!(
            resolution.refusal.as_deref(),
            Some("external_identity_conflict")
        );
        // And no user was created.
        assert_eq!(store.list_users().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn external_provisioning_respects_auto_create_off_and_admin_groups() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        // auto_create=false -> refusal, no user.
        let claim = oidc_claim("sub-noauto", None);
        let resolution = store
            .resolve_external_identity(&claim, false, "user", &[])
            .await
            .unwrap();
        assert!(resolution.user.is_none());
        assert_eq!(resolution.refusal.as_deref(), Some("provisioning_disabled"));
        assert_eq!(store.list_users().await.unwrap().len(), 0);

        // admin group membership -> role admin (case-sensitive exact match).
        let mut admin_claim = oidc_claim("sub-admin", None);
        admin_claim.groups = vec!["qdrust-admins".into()];
        let resolution = store
            .resolve_external_identity(&admin_claim, true, "user", &["qdrust-admins"])
            .await
            .unwrap();
        assert_eq!(resolution.user.unwrap().role, "admin");

        // Non-member with default role user.
        let resolution = store
            .resolve_external_identity(
                &oidc_claim("sub-user", None),
                true,
                "user",
                &["qdrust-admins"],
            )
            .await
            .unwrap();
        assert_eq!(resolution.user.unwrap().role, "user");
    }

    #[tokio::test]
    async fn external_role_is_pinned_at_first_login_not_refreshed_by_later_groups() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        // First login provisions with the default (non-admin) role.
        let claim = oidc_claim("sub-groupshift", None);
        let first = store
            .resolve_external_identity(&claim, true, "user", &["qdrust-admins"])
            .await
            .unwrap();
        let user = first.user.unwrap();
        assert_eq!(user.role, "user");

        // On a later login the IdP now reports the user inside the admin group.
        // Phase 2 semantics ("role pinned at first login") mean we must NOT
        // silently promote the existing user — an admin decides role changes.
        let mut promoted = oidc_claim("sub-groupshift", None);
        promoted.groups = vec!["qdrust-admins".into()];
        let again = store
            .resolve_external_identity(&promoted, true, "user", &["qdrust-admins"])
            .await
            .unwrap();
        assert!(!again.created);
        let user_after = again.user.unwrap();
        assert_eq!(user_after.id, user.id);
        assert_eq!(
            user_after.role, "user",
            "role must stay pinned at first login"
        );
    }

    #[tokio::test]
    async fn disabled_external_user_is_refused() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let claim = oidc_claim("sub-disabled", None);
        let user = store
            .resolve_external_identity(&claim, true, "user", &[])
            .await
            .unwrap()
            .user
            .unwrap();
        store
            .update_user(
                user.id,
                &AdminUserUpdate {
                    disabled: Some(true),
                    role: None,
                },
            )
            .await
            .unwrap()
            .unwrap();
        let resolution = store
            .resolve_external_identity(&claim, true, "user", &[])
            .await
            .unwrap();
        assert!(resolution.user.is_none());
        assert_eq!(resolution.refusal.as_deref(), Some("user_disabled"));
    }

    #[tokio::test]
    async fn oidc_login_states_are_single_use_and_expire() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let now = chrono::Utc::now().timestamp();
        store
            .insert_oidc_login_state(
                "state-hash-1",
                "nonce-hash-1",
                "encrypted-verifier",
                "https://qd.example/api/v1/auth/oidc/callback",
                now + 300,
            )
            .await
            .unwrap();
        // First take returns the row.
        let state = store
            .take_oidc_login_state("state-hash-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.nonce_hash, "nonce-hash-1");
        // Second take is None (single use).
        assert!(
            store
                .take_oidc_login_state("state-hash-1")
                .await
                .unwrap()
                .is_none()
        );

        // Expired state -> take returns None and purges.
        store
            .insert_oidc_login_state("state-hash-2", "n2", "v2", "https://qd.example/cb", now - 1)
            .await
            .unwrap();
        assert!(
            store
                .take_oidc_login_state("state-hash-2")
                .await
                .unwrap()
                .is_none()
        );
        // purge removes nothing now since take already consumed; add a stale row.
        store
            .insert_oidc_login_state("state-hash-3", "n3", "v3", "https://qd.example/cb", now - 5)
            .await
            .unwrap();
        let purged = store.purge_expired_oidc_login_states().await.unwrap();
        assert_eq!(purged, 1);
    }

    /// Deleting an account has to leave nothing of it behind on either backend.
    ///
    /// MySQL enforces no foreign keys, so a row reaches its account only if
    /// `delete_user` deletes it itself; SQLite's cascades would cover a missing
    /// statement. This test turns the cascades off on its own connection, so it
    /// asks the question MySQL answers, and checks in the same breath that a
    /// second account keeps everything it owns.
    #[tokio::test]
    async fn deleting_a_user_leaves_none_of_its_rows_behind() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("purge_alice", &password_hash, "user")
            .await
            .unwrap();
        let bob = store
            .create_user("purge_bob", &password_hash, "user")
            .await
            .unwrap();

        for user in [alice.id, bob.id] {
            store.notepad_write(user, 1, Some("cookie")).await.unwrap();
            store
                .create_api_token(
                    user,
                    CreateApiToken {
                        name: "ci".into(),
                        expires_in_days: None,
                    },
                )
                .await
                .unwrap();
            store
                .set_notification_default(user, "failure", Some("t".into()), Some("b".into()))
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO external_identities(user_id, provider, issuer, subject, email, created_at, last_login_at)
                 VALUES (?, 'github', 'issuer', ?, NULL, 0, 0)",
            )
            .bind(user)
            .bind(format!("subject-{user}"))
            .execute(store.sqlite_pool())
            .await
            .unwrap();
            let name = format!("purge template {user}");
            let template = store
                .create_template_for_owner(
                    user,
                    CreateTemplate {
                        name: name.clone(),
                        description: None,
                        definition: template_definition(&name),
                        grp: None,
                    },
                )
                .await
                .unwrap();
            let subscription = store
                .create_subscription(
                    user,
                    CreateTemplateSubscription {
                        proxy: None,
                        name: format!("feed {user}"),
                        url: format!("https://example.invalid/{user}.json"),
                    },
                )
                .await
                .unwrap();
            store
                .record_template_import(subscription.id, template.id, "entry", None, None)
                .await
                .unwrap();
        }
        store
            .record_audit(
                Some(alice.id),
                "auth.password_changed",
                Some("user"),
                Some(alice.id),
                Some("req-test"),
                &serde_json::json!({"source":"test"}),
            )
            .await
            .unwrap();

        // Cascades off: whatever is not deleted here by name stays, which is the
        // situation MySQL is always in.
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(store.sqlite_pool())
            .await
            .unwrap();

        assert!(store.delete_user(alice.id).await.unwrap());
        assert!(store.get_user(alice.id).await.unwrap().is_none());
        assert!(store.get_user(bob.id).await.unwrap().is_some());

        // Named by the account in a column of their own.
        for (table, column) in [
            ("notepads", "owner_id"),
            ("api_tokens", "user_id"),
            ("external_identities", "user_id"),
            ("notification_default_templates", "owner_id"),
        ] {
            assert_eq!(
                count_where(&store, table, column, alice.id).await,
                0,
                "{table} kept the deleted account's row"
            );
            assert_eq!(
                count_where(&store, table, column, bob.id).await,
                1,
                "{table} lost the surviving account's row"
            );
        }

        // Reached through a subscription the account owned.
        let import_counts = |owner: i64| {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM template_imports WHERE subscription_id IN (SELECT id FROM template_subscriptions WHERE owner_id=?)",
            )
            .bind(owner)
        };
        let alice_imports = import_counts(alice.id)
            .fetch_one(store.sqlite_pool())
            .await
            .unwrap();
        assert_eq!(alice_imports, 0, "the import outlived its account");
        let bob_imports = import_counts(bob.id)
            .fetch_one(store.sqlite_pool())
            .await
            .unwrap();
        assert_eq!(bob_imports, 1, "the surviving account lost its import");

        // The audit entry outlives the account but stops naming it.
        let attributed: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM audit_logs WHERE actor_user_id=?")
                .bind(alice.id)
                .fetch_one(store.sqlite_pool())
                .await
                .unwrap();
        assert_eq!(
            attributed, 0,
            "the audit entry still names the deleted account"
        );
        let entries: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_logs")
            .fetch_one(store.sqlite_pool())
            .await
            .unwrap();
        assert_eq!(entries, 1, "the audit entry itself should have survived");
    }

    /// `SELECT COUNT(*) WHERE <column>=?`, for a test that walks a fixed list.
    async fn count_where(store: &Store, table: &str, column: &str, id: i64) -> i64 {
        sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table} WHERE {column}=?"))
            .bind(id)
            .fetch_one(store.sqlite_pool())
            .await
            .unwrap()
    }

    /// Turn the cascades off, which is the situation MySQL is permanently in:
    /// no foreign keys at all. Whatever the explicit deletes miss stays behind,
    /// so a test that still passes here proves the deletes are the reason.
    async fn disable_cascades(store: &Store) {
        sqlx::query("PRAGMA foreign_keys=OFF")
            .execute(store.sqlite_pool())
            .await
            .unwrap();
    }

    /// A finished run with one persisted step; returns the run id.
    ///
    /// It is finished on the way out because `idx_runs_active_task` allows one
    /// live run per task, and these fixtures are not about liveness.
    async fn seed_run(store: &Store, task_id: i64) -> i64 {
        let run = store.start_run(task_id).await.unwrap();
        store
            .record_run_step(&RunStep {
                id: 0,
                run_id: run.id,
                step_index: 0,
                name: "request".into(),
                status: "succeeded".into(),
                http_status: Some(200),
                body_size: 2,
                error: None,
                started_at: 1,
                finished_at: 2,
            })
            .await
            .unwrap();
        store.finish_run(run.id, Some(200), None).await.unwrap();
        run.id
    }

    #[tokio::test]
    async fn deleting_a_task_takes_its_runs_steps_and_bindings_with_it() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("graph_alice", &password_hash, "user")
            .await
            .unwrap();
        let bob = store
            .create_user("graph_bob", &password_hash, "user")
            .await
            .unwrap();
        let alice_task = store
            .create_for_owner(alice.id, input("graph alice"))
            .await
            .unwrap();
        let bob_task = store
            .create_for_owner(bob.id, input("graph bob"))
            .await
            .unwrap();
        let alice_run = seed_run(&store, alice_task.id).await;
        let bob_run = seed_run(&store, bob_task.id).await;

        let channel = store
            .create_notification_channel(
                alice.id,
                CreateNotificationChannel {
                    name: "hook".into(),
                    kind: "webhook".into(),
                    config: serde_json::json!({"url": "https://example.invalid/hook"}),
                    enabled: true,
                },
            )
            .await
            .unwrap();
        assert!(
            store
                .create_notification_action(
                    alice_task.id,
                    alice.id,
                    CreateNotificationAction {
                        channel_id: channel.id,
                        event: "failure".into(),
                        failure_threshold: 1,
                        automatic_only: false,
                        title_template: None,
                        body_template: None,
                    },
                )
                .await
                .unwrap()
                .is_some()
        );

        disable_cascades(&store).await;
        assert!(
            store
                .delete_for_owner(alice_task.id, alice.id)
                .await
                .unwrap()
        );

        assert_eq!(
            count_where(&store, "runs", "task_id", alice_task.id).await,
            0,
            "the run outlived its task"
        );
        assert_eq!(
            count_where(&store, "run_steps", "run_id", alice_run).await,
            0,
            "the step outlived its run"
        );
        assert_eq!(
            count_where(&store, "notification_actions", "task_id", alice_task.id).await,
            0,
            "the binding outlived its task"
        );
        // Nothing scoped to one owner reaches the other account's graph.
        assert_eq!(count_where(&store, "runs", "task_id", bob_task.id).await, 1);
        assert_eq!(count_where(&store, "run_steps", "run_id", bob_run).await, 1);
        assert!(
            store
                .get_for_owner(bob_task.id, bob.id)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn batch_delete_removes_the_same_rows_as_a_single_delete() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("batch_alice", &password_hash, "user")
            .await
            .unwrap();
        let first = store
            .create_for_owner(alice.id, input("batch one"))
            .await
            .unwrap();
        let second = store
            .create_for_owner(alice.id, input("batch two"))
            .await
            .unwrap();
        let mut runs = Vec::new();
        for task in [&first, &second] {
            runs.push(seed_run(&store, task.id).await);
        }
        let channel = store
            .create_notification_channel(
                alice.id,
                CreateNotificationChannel {
                    name: "hook".into(),
                    kind: "webhook".into(),
                    config: serde_json::json!({"url": "https://example.invalid/hook"}),
                    enabled: true,
                },
            )
            .await
            .unwrap();
        store
            .create_notification_action(
                first.id,
                alice.id,
                CreateNotificationAction {
                    channel_id: channel.id,
                    event: "failure".into(),
                    failure_threshold: 1,
                    automatic_only: false,
                    title_template: None,
                    body_template: None,
                },
            )
            .await
            .unwrap();

        disable_cascades(&store).await;
        let deleted = store
            .batch_operations_for_owner(
                alice.id,
                &BatchTaskOperation {
                    ids: vec![first.id, second.id],
                    action: "delete".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(deleted, 2);
        for (task, run) in [(&first, runs[0]), (&second, runs[1])] {
            assert_eq!(count_where(&store, "runs", "task_id", task.id).await, 0);
            assert_eq!(count_where(&store, "run_steps", "run_id", run).await, 0);
        }
        assert_eq!(
            count_where(&store, "notification_actions", "task_id", first.id).await,
            0
        );
    }

    #[tokio::test]
    async fn run_deletes_and_pruning_remove_steps_without_cascades() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("prune_alice", &password_hash, "user")
            .await
            .unwrap();
        let task = store
            .create_for_owner(alice.id, input("prune task"))
            .await
            .unwrap();
        let single = seed_run(&store, task.id).await;
        let owned = seed_run(&store, task.id).await;
        let later = seed_run(&store, task.id).await;

        disable_cascades(&store).await;
        assert!(store.delete_run(single).await.unwrap());
        assert_eq!(count_where(&store, "run_steps", "run_id", single).await, 0);
        assert_eq!(count_where(&store, "runs", "id", single).await, 0);

        assert_eq!(store.delete_runs_for_owner(alice.id).await.unwrap(), 2);
        for run_id in [owned, later] {
            assert_eq!(count_where(&store, "run_steps", "run_id", run_id).await, 0);
        }

        let prunable = seed_run(&store, task.id).await;
        assert_eq!(store.prune_run_logs(i64::MAX).await.unwrap(), 1);
        assert_eq!(
            count_where(&store, "run_steps", "run_id", prunable).await,
            0,
            "pruning left the steps of the pruned run"
        );
    }

    #[tokio::test]
    async fn channel_subscription_and_template_deletes_remove_their_children() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let alice = store
            .create_user("child_alice", &password_hash, "user")
            .await
            .unwrap();
        let task = store
            .create_for_owner(alice.id, input("child task"))
            .await
            .unwrap();
        let channel = store
            .create_notification_channel(
                alice.id,
                CreateNotificationChannel {
                    name: "hook".into(),
                    kind: "webhook".into(),
                    config: serde_json::json!({"url": "https://example.invalid/hook"}),
                    enabled: true,
                },
            )
            .await
            .unwrap();
        store
            .create_notification_action(
                task.id,
                alice.id,
                CreateNotificationAction {
                    channel_id: channel.id,
                    event: "failure".into(),
                    failure_threshold: 1,
                    automatic_only: false,
                    title_template: None,
                    body_template: None,
                },
            )
            .await
            .unwrap();

        let subscription = store
            .create_subscription(
                alice.id,
                CreateTemplateSubscription {
                    proxy: None,
                    name: "feed".into(),
                    url: "https://example.invalid/feed.json".into(),
                },
            )
            .await
            .unwrap();
        let imported = store
            .create_template_for_owner(
                alice.id,
                CreateTemplate {
                    name: "imported".into(),
                    description: None,
                    definition: template_definition("imported"),
                    grp: None,
                },
            )
            .await
            .unwrap();
        store
            .record_template_import(subscription.id, imported.id, "entry", None, None)
            .await
            .unwrap();
        let pushed = store
            .create_template_for_owner(
                alice.id,
                CreateTemplate {
                    name: "pushed".into(),
                    description: None,
                    definition: template_definition("pushed"),
                    grp: None,
                },
            )
            .await
            .unwrap();
        store
            .create_push_request(
                alice.id,
                CreatePushRequest {
                    template_id: pushed.id,
                    note: None,
                },
            )
            .await
            .unwrap()
            .expect("the push request fixture was not created");

        disable_cascades(&store).await;
        assert!(
            store
                .delete_notification_channel(channel.id, alice.id)
                .await
                .unwrap()
        );
        assert_eq!(
            count_where(&store, "notification_actions", "channel_id", channel.id).await,
            0
        );

        assert!(
            store
                .delete_subscription(subscription.id, alice.id)
                .await
                .unwrap()
        );
        assert_eq!(
            count_where(
                &store,
                "template_imports",
                "subscription_id",
                subscription.id
            )
            .await,
            0
        );

        assert!(
            store
                .delete_template_for_owner(pushed.id, alice.id)
                .await
                .unwrap()
        );
        assert_eq!(
            count_where(&store, "push_requests", "template_id", pushed.id).await,
            0
        );
        assert!(
            store
                .delete_template_for_owner(imported.id, alice.id)
                .await
                .unwrap()
        );
        assert_eq!(
            count_where(&store, "template_imports", "template_id", imported.id).await,
            0
        );
    }

    /// Enrolment is two steps on purpose: staging a secret must not turn the
    /// factor on, otherwise a user who never got the QR code into their app is
    /// locked out by their own unfinished setup.
    #[tokio::test]
    async fn totp_enrolment_is_staged_until_a_code_confirms_it() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let user = store
            .create_user("totp_alice", &password_hash, "user")
            .await
            .unwrap();

        let fresh = store.user_totp(user.id).await.unwrap().unwrap();
        assert!(fresh.secret.is_none());
        assert!(!fresh.enabled);

        assert!(
            store
                .set_user_totp_secret(user.id, "ABCDEF234567")
                .await
                .unwrap()
        );
        let staged = store.user_totp(user.id).await.unwrap().unwrap();
        assert_eq!(staged.secret.as_deref(), Some("ABCDEF234567"));
        assert!(
            !staged.enabled,
            "staging a secret must not enable the factor"
        );

        assert!(store.enable_user_totp(user.id).await.unwrap());
        assert!(store.user_totp(user.id).await.unwrap().unwrap().enabled);

        // Disabling forgets the secret, so re-enrolling mints a new one instead
        // of quietly reusing the old key.
        assert!(store.disable_user_totp(user.id).await.unwrap());
        let off = store.user_totp(user.id).await.unwrap().unwrap();
        assert!(off.secret.is_none());
        assert!(!off.enabled);
    }

    /// `enable` without a staged secret must do nothing: it is the last line
    /// between a half-finished setup and an account nobody can log into.
    #[tokio::test]
    async fn enabling_without_a_secret_changes_nothing() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let user = store
            .create_user("totp_bob", &password_hash, "user")
            .await
            .unwrap();
        assert!(!store.enable_user_totp(user.id).await.unwrap());
        assert!(!store.user_totp(user.id).await.unwrap().unwrap().enabled);
    }

    #[tokio::test]
    async fn totp_challenges_are_looked_up_by_hash_and_count_their_attempts() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let user = store
            .create_user("totp_carol", &password_hash, "user")
            .await
            .unwrap();

        store
            .create_totp_challenge(user.id, "hash-one", 4_000_000_000)
            .await
            .unwrap();
        let challenge = store
            .totp_challenge_by_hash("hash-one")
            .await
            .unwrap()
            .expect("challenge should exist");
        assert_eq!(challenge.user_id, user.id);
        assert_eq!(challenge.attempts, 0);

        assert_eq!(store.record_totp_attempt(challenge.id).await.unwrap(), 1);
        assert_eq!(store.record_totp_attempt(challenge.id).await.unwrap(), 2);

        // Deleting is what makes a used challenge unreplayable.
        assert!(store.delete_totp_challenge(challenge.id).await.unwrap());
        assert!(
            store
                .totp_challenge_by_hash("hash-one")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .totp_challenge_by_hash("never-existed")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// The sweep must only drop challenges whose window has closed, so a login
    /// in progress is never cancelled by the hourly maintenance.
    #[tokio::test]
    async fn purge_drops_only_expired_totp_challenges() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let user = store
            .create_user("totp_dave", &password_hash, "user")
            .await
            .unwrap();
        store
            .create_totp_challenge(user.id, "expired", 1_000)
            .await
            .unwrap();
        store
            .create_totp_challenge(user.id, "live", 4_000_000_000)
            .await
            .unwrap();

        assert_eq!(store.purge_expired_totp_challenges(2_000).await.unwrap(), 1);
        assert!(
            store
                .totp_challenge_by_hash("expired")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .totp_challenge_by_hash("live")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            count_where(&store, "totp_login_challenges", "user_id", user.id).await,
            1
        );
    }

    /// MySQL has no cascade here, so deleting an account has to name its
    /// challenges itself -- otherwise a deleted user leaves half-logins behind.
    #[tokio::test]
    async fn deleting_an_account_removes_its_totp_state() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let user = store
            .create_user("totp_erin", &password_hash, "user")
            .await
            .unwrap();
        store
            .set_user_totp_secret(user.id, "ABCDEF234567")
            .await
            .unwrap();
        store
            .create_totp_challenge(user.id, "hash", 4_000_000_000)
            .await
            .unwrap();

        disable_cascades(&store).await;
        assert!(store.delete_user(user.id).await.unwrap());
        assert_eq!(
            count_where(&store, "totp_login_challenges", "user_id", user.id).await,
            0
        );
    }

    /// Redaction has to happen on the way into the database: everything below is
    /// rendered in the UI, shipped in an export and pasted into issue reports,
    /// while the executor keeps the real value for the template's own use.
    #[tokio::test]
    async fn credentials_are_masked_before_a_run_is_persisted() {
        let store = Store::connect("sqlite::memory:", 1, 1).await.unwrap();
        let password_hash = hash_password("correct horse battery staple").unwrap();
        let user = store
            .create_user("redact_frank", &password_hash, "user")
            .await
            .unwrap();
        let task = store
            .create_for_owner(user.id, input("redact task"))
            .await
            .unwrap();
        let run = store.start_run(task.id).await.unwrap();
        store
            .record_run_step(&RunStep {
                id: 0,
                run_id: run.id,
                step_index: 0,
                name: "request".into(),
                status: "failed".into(),
                http_status: Some(401),
                body_size: 0,
                error: Some("GET https://example.com/checkin?token=abc123&page=2 refused".into()),
                started_at: 1,
                finished_at: 2,
            })
            .await
            .unwrap();
        store
            .finish_run(
                run.id,
                Some(401),
                Some("Authorization: Bearer sekrit.value rejected"),
            )
            .await
            .unwrap();
        store
            .record_run_log(run.id, "https://example.com/p?sign=deadbeef")
            .await
            .unwrap();

        let steps = store.list_run_steps(run.id).await.unwrap();
        assert_eq!(
            steps[0].error.as_deref(),
            Some("GET https://example.com/checkin?token=***&page=2 refused")
        );
        let run = store.get_run(run.id).await.unwrap().unwrap();
        assert_eq!(
            run.error.as_deref(),
            Some("Authorization: Bearer *** rejected")
        );
        assert_eq!(run.log.as_deref(), Some("https://example.com/p?sign=***"));
    }
}
