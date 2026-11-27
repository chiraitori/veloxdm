use crate::models::{
    DownloadStatus, DownloadTask, GlobalSettings, HostRule, QueueConfig, SiteCredential,
};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::sync::Mutex;

/// Portable SQLite WAL-mode state store replacing IDM's Windows Registry + `.dat` state.
pub struct StateStore {
    conn: Mutex<Connection>,
}

impl StateStore {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)
            .with_context(|| format!("failed to open SQLite database {}", db_path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )?;
        Self::init_schema(&conn)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.ensure_defaults()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init_schema(&conn)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.ensure_defaults()?;
        Ok(store)
    }

    fn init_schema(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS tasks (
                id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                json_data TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS queues (
                name TEXT PRIMARY KEY,
                json_data TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS host_rules (
                host TEXT PRIMARY KEY,
                json_data TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS site_credentials (
                host_pattern TEXT PRIMARY KEY,
                json_data TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS quota_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts_epoch INTEGER NOT NULL,
                bytes INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS kv_settings (
                key TEXT PRIMARY KEY,
                json_data TEXT NOT NULL
            );",
        )?;
        Ok(())
    }

    fn ensure_defaults(&self) -> Result<()> {
        if self.list_queues()?.is_empty() {
            for q in [
                QueueConfig {
                    name: "Main".to_string(),
                    max_concurrent: 4,
                    start_at_utc: None,
                    stop_at_utc: None,
                    paused: false,
                    retry_interval_secs: 30,
                    max_retries: 5,
                    on_complete: Default::default(),
                },
                QueueConfig {
                    name: "Video".to_string(),
                    max_concurrent: 2,
                    start_at_utc: None,
                    stop_at_utc: None,
                    paused: false,
                    retry_interval_secs: 30,
                    max_retries: 5,
                    on_complete: Default::default(),
                },
                QueueConfig {
                    name: "Overnight".to_string(),
                    max_concurrent: 3,
                    start_at_utc: Some("01:00".to_string()),
                    stop_at_utc: Some("06:00".to_string()),
                    paused: false,
                    retry_interval_secs: 30,
                    max_retries: 8,
                    on_complete: Default::default(),
                },
            ] {
                self.upsert_queue(&q)?;
            }
        }
        if self.load_settings_raw()?.is_none() {
            self.save_settings(&GlobalSettings::default())?;
        }
        Ok(())
    }

    pub fn upsert_task(&self, task: &DownloadTask) -> Result<()> {
        let json_data = serde_json::to_string(task)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO tasks (id, status, updated_at, json_data)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               status = excluded.status,
               updated_at = excluded.updated_at,
               json_data = excluded.json_data",
            params![
                task.id,
                task.status.as_str(),
                task.updated_at.to_rfc3339(),
                json_data
            ],
        )?;
        Ok(())
    }

    pub fn delete_task(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM tasks WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn load_all_tasks_recovering(&self) -> Result<Vec<DownloadTask>> {
        let mut tasks = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare("SELECT json_data FROM tasks ORDER BY updated_at DESC")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                let raw = row?;
                let task: DownloadTask = serde_json::from_str(&raw)?;
                out.push(task);
            }
            out
        };

        for task in &mut tasks {
            if task.status.is_active() {
                task.status = DownloadStatus::Paused;
                task.speed_bps = 0.0;
                task.eta_seconds = None;
                for seg in &mut task.segments {
                    if seg.status == crate::models::SegmentStatus::Active {
                        seg.status = crate::models::SegmentStatus::Pending;
                        seg.worker_id = None;
                    }
                }
                self.upsert_task(task)?;
            }
        }
        Ok(tasks)
    }

    pub fn upsert_queue(&self, queue: &QueueConfig) -> Result<()> {
        let json_data = serde_json::to_string(queue)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO queues (name, json_data) VALUES (?1, ?2)
             ON CONFLICT(name) DO UPDATE SET json_data = excluded.json_data",
            params![queue.name, json_data],
        )?;
        Ok(())
    }

    pub fn list_queues(&self) -> Result<Vec<QueueConfig>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT json_data FROM queues ORDER BY name ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for raw in rows {
            out.push(serde_json::from_str(&raw?)?);
        }
        Ok(out)
    }

    pub fn delete_queue(&self, name: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM queues WHERE name = ?1", params![name])?;
        Ok(())
    }

    pub fn upsert_host_rule(&self, rule: &HostRule) -> Result<()> {
        let json_data = serde_json::to_string(rule)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO host_rules (host, json_data) VALUES (?1, ?2)
             ON CONFLICT(host) DO UPDATE SET json_data = excluded.json_data",
            params![rule.host.to_ascii_lowercase(), json_data],
        )?;
        Ok(())
    }

    pub fn delete_host_rule(&self, host: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM host_rules WHERE host = ?1",
            params![host.to_ascii_lowercase()],
        )?;
        Ok(())
    }

    pub fn list_host_rules(&self) -> Result<Vec<HostRule>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT json_data FROM host_rules ORDER BY host ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for raw in rows {
            out.push(serde_json::from_str(&raw?)?);
        }
        Ok(out)
    }

    pub fn upsert_site_credential(&self, cred: &SiteCredential) -> Result<()> {
        let json_data = serde_json::to_string(cred)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO site_credentials (host_pattern, json_data) VALUES (?1, ?2)
             ON CONFLICT(host_pattern) DO UPDATE SET json_data = excluded.json_data",
            params![cred.host_pattern.to_ascii_lowercase(), json_data],
        )?;
        Ok(())
    }

    pub fn delete_site_credential(&self, host_pattern: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM site_credentials WHERE host_pattern = ?1",
            params![host_pattern.to_ascii_lowercase()],
        )?;
        Ok(())
    }

    pub fn list_site_credentials(&self) -> Result<Vec<SiteCredential>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT json_data FROM site_credentials ORDER BY host_pattern ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for raw in rows {
            out.push(serde_json::from_str(&raw?)?);
        }
        Ok(out)
    }

    pub fn record_quota_bytes(&self, bytes: u64) -> Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        let now = chrono::Utc::now().timestamp();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO quota_events (ts_epoch, bytes) VALUES (?1, ?2)",
            params![now, bytes as i64],
        )?;
        Ok(())
    }

    pub fn sum_quota_bytes_since(&self, hours: u32) -> Result<u64> {
        let cutoff = chrono::Utc::now().timestamp() - (hours as i64 * 3600);
        let conn = self.conn.lock().unwrap();
        // Prune events older than 7 days opportunistically.
        let prune_cutoff = chrono::Utc::now().timestamp() - (7 * 86400);
        let _ = conn.execute(
            "DELETE FROM quota_events WHERE ts_epoch < ?1",
            params![prune_cutoff],
        );
        let sum: Option<i64> = conn.query_row(
            "SELECT SUM(bytes) FROM quota_events WHERE ts_epoch >= ?1",
            params![cutoff],
            |row| row.get(0),
        )?;
        Ok(sum.unwrap_or(0).max(0) as u64)
    }

    fn load_settings_raw(&self) -> Result<Option<GlobalSettings>> {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row(
                "SELECT json_data FROM kv_settings WHERE key = 'global'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn load_settings(&self) -> Result<GlobalSettings> {
        Ok(self.load_settings_raw()?.unwrap_or_default())
    }

    pub fn save_settings(&self, settings: &GlobalSettings) -> Result<()> {
        let json_data = serde_json::to_string(settings)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO kv_settings (key, json_data) VALUES ('global', ?1)
             ON CONFLICT(key) DO UPDATE SET json_data = excluded.json_data",
            params![json_data],
        )?;
        Ok(())
    }
}
