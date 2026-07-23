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

        // Fully consume query results before calling execute_batch; otherwise
        // the live prepared statement can make Turso's prepare_first (used by
        // execute_batch) silently skip the DDL.
        let mut rows = conn.query("PRAGMA journal_mode = WAL", ()).await?;
        while rows.next().await?.is_some() {}
        drop(rows);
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
