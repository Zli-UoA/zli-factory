use crate::error::ControlPlaneError;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;
use zli_factory_worker::TaskFile;

/// 制御盤の状態とタスクファイルを永続化する境界。
pub trait Persistence: Send + Sync {
    fn load_state(&self) -> Result<Option<String>, ControlPlaneError>;
    fn save_state(&self, state_json: &str) -> Result<(), ControlPlaneError>;
    fn save_task_files(&self, task_id: &str, files: &[TaskFile]) -> Result<(), ControlPlaneError>;
    fn load_task_files(&self, task_id: &str) -> Result<Vec<TaskFile>, ControlPlaneError>;
}

/// ローカル・単体運用向けの SQLite 永続化。
pub struct SqlitePersistence {
    conn: Mutex<Connection>,
}

impl SqlitePersistence {
    pub fn open(path: &Path) -> Result<Self, ControlPlaneError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|err| {
                    ControlPlaneError::Config(format!("cannot create state directory: {err}"))
                })?;
            }
        }
        let conn = Connection::open(path).map_err(|err| {
            ControlPlaneError::Internal(format!("cannot open state database: {err}"))
        })?;
        Self::from_connection(conn, true)
    }

    pub fn open_in_memory() -> Result<Self, ControlPlaneError> {
        let conn = Connection::open_in_memory().map_err(|err| {
            ControlPlaneError::Internal(format!("cannot open in-memory state database: {err}"))
        })?;
        Self::from_connection(conn, false)
    }

    fn from_connection(conn: Connection, file_backed: bool) -> Result<Self, ControlPlaneError> {
        conn.busy_timeout(Duration::from_secs(5)).map_err(|err| {
            ControlPlaneError::Internal(format!("cannot configure state database: {err}"))
        })?;
        if file_backed {
            let _ = conn.pragma_update(None, "journal_mode", "WAL");
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS snapshot (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS task_files (
                task_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                path TEXT NOT NULL,
                content BLOB NOT NULL,
                PRIMARY KEY (task_id, seq)
            );",
        )
        .map_err(|err| {
            ControlPlaneError::Internal(format!("cannot initialize state database: {err}"))
        })?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, ControlPlaneError> {
        self.conn
            .lock()
            .map_err(|_| ControlPlaneError::Internal("state database lock poisoned".to_string()))
    }
}

fn store_error(err: rusqlite::Error) -> ControlPlaneError {
    ControlPlaneError::Internal(format!("state store error: {err}"))
}

impl Persistence for SqlitePersistence {
    fn load_state(&self) -> Result<Option<String>, ControlPlaneError> {
        let conn = self.lock()?;
        conn.query_row("SELECT json FROM snapshot WHERE id = 1", [], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .map_err(store_error)
    }

    fn save_state(&self, state_json: &str) -> Result<(), ControlPlaneError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO snapshot (id, json) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET json = excluded.json",
            params![state_json],
        )
        .map_err(store_error)?;
        Ok(())
    }

    fn save_task_files(&self, task_id: &str, files: &[TaskFile]) -> Result<(), ControlPlaneError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(store_error)?;
        tx.execute(
            "DELETE FROM task_files WHERE task_id = ?1",
            params![task_id],
        )
        .map_err(store_error)?;
        for (seq, file) in files.iter().enumerate() {
            tx.execute(
                "INSERT INTO task_files (task_id, seq, path, content) VALUES (?1, ?2, ?3, ?4)",
                params![task_id, seq as i64, &file.path, &file.content],
            )
            .map_err(store_error)?;
        }
        tx.commit().map_err(store_error)?;
        Ok(())
    }

    fn load_task_files(&self, task_id: &str) -> Result<Vec<TaskFile>, ControlPlaneError> {
        let conn = self.lock()?;
        let mut statement = conn
            .prepare("SELECT path, content FROM task_files WHERE task_id = ?1 ORDER BY seq")
            .map_err(store_error)?;
        let rows = statement
            .query_map(params![task_id], |row| {
                Ok(TaskFile {
                    path: row.get(0)?,
                    content: row.get(1)?,
                })
            })
            .map_err(store_error)?;
        let mut files = Vec::new();
        for row in rows {
            files.push(row.map_err(store_error)?);
        }
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_in_memory_roundtrips_state_and_files() {
        let store = SqlitePersistence::open_in_memory().unwrap();
        assert!(store.load_state().unwrap().is_none());
        store.save_state(r#"{"ok":true}"#).unwrap();
        assert_eq!(
            store.load_state().unwrap().as_deref(),
            Some(r#"{"ok":true}"#)
        );

        let files = vec![
            TaskFile {
                path: "task.md".to_string(),
                content: b"hello".to_vec(),
            },
            TaskFile {
                path: "repo/a.bin".to_string(),
                content: vec![0, 1, 2, 255],
            },
        ];
        store.save_task_files("task-1", &files).unwrap();
        let loaded = store.load_task_files("task-1").unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].path, "task.md");
        assert_eq!(loaded[1].content, vec![0, 1, 2, 255]);
        // 上書き保存で旧ファイルが残らない
        store
            .save_task_files(
                "task-1",
                &[TaskFile {
                    path: "task.md".to_string(),
                    content: b"updated".to_vec(),
                }],
            )
            .unwrap();
        let loaded = store.load_task_files("task-1").unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].content, b"updated");
    }

    #[test]
    fn sqlite_file_persists_across_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("nested/state.db");
        {
            let store = SqlitePersistence::open(&path).unwrap();
            store.save_state(r#"{"counter":1}"#).unwrap();
            store
                .save_task_files(
                    "t",
                    &[TaskFile {
                        path: "task.md".to_string(),
                        content: b"x".to_vec(),
                    }],
                )
                .unwrap();
        }
        let reopened = SqlitePersistence::open(&path).unwrap();
        assert_eq!(
            reopened.load_state().unwrap().as_deref(),
            Some(r#"{"counter":1}"#)
        );
        assert_eq!(reopened.load_task_files("t").unwrap()[0].content, b"x");
    }
}
