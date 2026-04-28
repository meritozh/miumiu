use crate::memory::knowledge;
use crate::memory::paths::RuntimePaths;
use crate::memory::types::MemoryRecord;

pub fn promote_to_knowledge(
    paths: &RuntimePaths,
    record: &MemoryRecord,
) -> anyhow::Result<()> {
    let filename = format!("{}.md", &record.memory_id[..8]);
    let content = format!(
        "# {}\n\n{}",
        record.summary.as_deref().unwrap_or("Knowledge"),
        record.content
    );
    knowledge::write_knowledge(&paths.knowledge_dir, &filename, &content)
}

pub fn remove_knowledge_file(
    paths: &RuntimePaths,
    memory_id: &str,
) -> anyhow::Result<()> {
    let filename = format!("{}.md", &memory_id[..8]);
    let path = std::path::Path::new(&paths.knowledge_dir).join(&filename);
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}
