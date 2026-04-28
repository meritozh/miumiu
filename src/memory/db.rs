pub struct Database {
    conn: libsql::Connection,
}

impl Database {
    pub async fn open(path: &str) -> anyhow::Result<Self> {
        let db = libsql::Builder::new_local(path).build().await?;
        let conn = db.connect()?;

        conn.execute_batch("PRAGMA journal_mode = WAL;").await?;
        conn.execute_batch("PRAGMA foreign_keys = ON;").await?;
        conn.execute_batch("PRAGMA busy_timeout = 5000;").await?;

        Ok(Self { conn })
    }

    pub fn connection(&self) -> &libsql::Connection {
        &self.conn
    }

    pub async fn close(self) -> anyhow::Result<()> {
        drop(self);
        Ok(())
    }
}
