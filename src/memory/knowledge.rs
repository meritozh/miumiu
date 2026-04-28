use std::fs;
use std::path::Path;

pub fn write_knowledge(dir: &str, filename: &str, content: &str) -> anyhow::Result<()> {
    let dir_path = Path::new(dir);
    fs::create_dir_all(dir_path)?;
    let file_path = dir_path.join(filename);
    fs::write(file_path, content)?;
    Ok(())
}

pub fn read_knowledge(dir: &str, filename: &str) -> anyhow::Result<String> {
    let file_path = Path::new(dir).join(filename);
    let content = fs::read_to_string(file_path)?;
    Ok(content)
}

pub fn list_knowledge(dir: &str) -> anyhow::Result<Vec<String>> {
    let dir_path = Path::new(dir);
    if !dir_path.exists() {
        return Ok(vec![]);
    }
    let mut entries: Vec<String> = fs::read_dir(dir_path)?
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_type()
                .map(|ft| ft.is_file())
                .unwrap_or(false)
                && entry.file_name().to_string_lossy().ends_with(".md")
        })
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    entries.sort();
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_write_and_read() {
        let dir = TempDir::new().unwrap();
        let p = dir.path().to_string_lossy().to_string();
        write_knowledge(&p, "test.md", "# Hello\nWorld").unwrap();
        let content = read_knowledge(&p, "test.md").unwrap();
        assert_eq!(content, "# Hello\nWorld");
    }

    #[test]
    fn test_read_nonexistent() {
        let dir = TempDir::new().unwrap();
        let p = dir.path().to_string_lossy().to_string();
        assert!(read_knowledge(&p, "nope.md").is_err());
    }

    #[test]
    fn test_list_filters_md_only() {
        let dir = TempDir::new().unwrap();
        let p = dir.path().to_string_lossy().to_string();
        write_knowledge(&p, "b.md", "b").unwrap();
        write_knowledge(&p, "a.md", "a").unwrap();
        write_knowledge(&p, "c.txt", "c").unwrap();
        let files = list_knowledge(&p).unwrap();
        assert_eq!(files, vec!["a.md", "b.md"]);
    }

    #[test]
    fn test_list_empty_dir() {
        let dir = TempDir::new().unwrap();
        let p = dir.path().to_string_lossy().to_string();
        assert!(list_knowledge(&p).unwrap().is_empty());
    }

    #[test]
    fn test_list_nonexistent_dir() {
        assert!(list_knowledge("/nonexistent/path/xyz").unwrap().is_empty());
    }

    #[test]
    fn test_write_creates_nested_dirs() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("sub").join("dir");
        let p = nested.to_string_lossy().to_string();
        write_knowledge(&p, "test.md", "content").unwrap();
        assert_eq!(read_knowledge(&p, "test.md").unwrap(), "content");
    }
}
