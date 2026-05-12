pub struct Database {
    path: String,
    conn: turso::Connection,
}

impl Database {
    pub async fn open(path: &str) -> anyhow::Result<Self> {
        if let Some(parent) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(parent)?;
        }

        let db = turso::Builder::new_local(path)
            .experimental_triggers(true)
            .experimental_index_method(true)
            .build()
            .await?;
        let conn = db.connect()?;

        let _ = conn.query("PRAGMA journal_mode = WAL", ()).await?;
        conn.execute_batch("PRAGMA foreign_keys = ON;").await?;
        conn.execute_batch("PRAGMA busy_timeout = 5000;").await?;

        Ok(Self {
            path: path.to_string(),
            conn,
        })
    }

    pub fn connection(&self) -> &turso::Connection {
        &self.conn
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub async fn close(self) -> anyhow::Result<()> {
        drop(self);
        Ok(())
    }
}
