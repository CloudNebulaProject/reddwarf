use crate::error::{Result, RuntimeError};
use reddwarf_storage::KVStore;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::debug;

/// Type of image stored locally
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageType {
    /// A tarball archive (e.g., .tar.gz for LX brand zones)
    Tarball,
    /// A ZFS snapshot that can be cloned for fast provisioning
    ZfsSnapshot,
}

/// A locally registered image entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageEntry {
    /// Image name (e.g., "ubuntu", "alpine")
    pub name: String,
    /// Image tag (e.g., "latest", "22.04")
    pub tag: String,
    /// Type of the image
    pub image_type: ImageType,
    /// Local path to the image (tarball path or ZFS snapshot name)
    pub path: String,
    /// When the image was registered (RFC 3339)
    pub created_at: String,
}

impl ImageEntry {
    /// The canonical reference string for this image (e.g., "ubuntu:latest")
    pub fn reference(&self) -> String {
        format!("{}:{}", self.name, self.tag)
    }
}

/// Image catalog backed by a KVStore
///
/// Storage keys:
/// - `images/{name}:{tag}` → JSON-serialized `ImageEntry`
pub struct ImageCatalog {
    storage: Arc<dyn KVStore>,
    prefix: Vec<u8>,
}

impl ImageCatalog {
    /// Create a new image catalog
    pub fn new(storage: Arc<dyn KVStore>) -> Self {
        Self {
            storage,
            prefix: b"images/".to_vec(),
        }
    }

    /// Register an image in the catalog. Overwrites if already exists.
    pub fn register(&self, entry: ImageEntry) -> Result<()> {
        let key = self.entry_key(&entry.name, &entry.tag);
        let data = serde_json::to_vec(&entry).map_err(|e| {
            RuntimeError::internal_error(format!("Failed to serialize image entry: {}", e))
        })?;
        self.storage.put(key.as_bytes(), &data)?;
        debug!("Registered image {}:{} at {}", entry.name, entry.tag, entry.path);
        Ok(())
    }

    /// Look up an image by name and tag
    pub fn get(&self, name: &str, tag: &str) -> Result<Option<ImageEntry>> {
        let key = self.entry_key(name, tag);
        match self.storage.get(key.as_bytes())? {
            Some(data) => {
                let entry: ImageEntry = serde_json::from_slice(&data).map_err(|e| {
                    RuntimeError::internal_error(format!(
                        "Failed to deserialize image entry: {}",
                        e
                    ))
                })?;
                Ok(Some(entry))
            }
            None => Ok(None),
        }
    }

    /// Resolve an image reference string (e.g., "ubuntu:22.04" or "ubuntu") to an entry.
    /// If no tag is specified, defaults to "latest".
    pub fn resolve(&self, image_ref: &str) -> Result<Option<ImageEntry>> {
        let (name, tag) = parse_image_ref(image_ref);
        self.get(name, tag)
    }

    /// List all registered images
    pub fn list(&self) -> Result<Vec<ImageEntry>> {
        let entries = self.storage.scan(&self.prefix)?;
        let mut images = Vec::new();
        for (_key, data) in &entries {
            match serde_json::from_slice::<ImageEntry>(data) {
                Ok(entry) => images.push(entry),
                Err(e) => {
                    debug!("Skipping malformed image entry: {}", e);
                }
            }
        }
        images.sort_by(|a, b| a.reference().cmp(&b.reference()));
        Ok(images)
    }

    /// Remove an image from the catalog
    pub fn delete(&self, name: &str, tag: &str) -> Result<bool> {
        let key = self.entry_key(name, tag);
        match self.storage.get(key.as_bytes())? {
            Some(_) => {
                self.storage.delete(key.as_bytes())?;
                debug!("Deleted image {}:{}", name, tag);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn entry_key(&self, name: &str, tag: &str) -> String {
        format!("images/{}:{}", name, tag)
    }
}

/// Parse an image reference like "ubuntu:22.04" or "ubuntu" into (name, tag).
/// Defaults tag to "latest" if not specified.
fn parse_image_ref(image_ref: &str) -> (&str, &str) {
    match image_ref.rsplit_once(':') {
        Some((name, tag)) if !name.is_empty() && !tag.is_empty() => (name, tag),
        _ => (image_ref, "latest"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reddwarf_storage::RedbBackend;
    use tempfile::tempdir;

    fn make_catalog() -> (ImageCatalog, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test-images.redb");
        let storage = Arc::new(RedbBackend::new(&db_path).unwrap());
        (ImageCatalog::new(storage), dir)
    }

    fn make_entry(name: &str, tag: &str, image_type: ImageType, path: &str) -> ImageEntry {
        ImageEntry {
            name: name.to_string(),
            tag: tag.to_string(),
            image_type,
            path: path.to_string(),
            created_at: "2026-03-19T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn test_register_and_get() {
        let (catalog, _dir) = make_catalog();
        let entry = make_entry("ubuntu", "22.04", ImageType::Tarball, "/images/ubuntu.tar.gz");
        catalog.register(entry.clone()).unwrap();

        let found = catalog.get("ubuntu", "22.04").unwrap().unwrap();
        assert_eq!(found.name, "ubuntu");
        assert_eq!(found.tag, "22.04");
        assert_eq!(found.image_type, ImageType::Tarball);
        assert_eq!(found.path, "/images/ubuntu.tar.gz");
    }

    #[test]
    fn test_get_nonexistent() {
        let (catalog, _dir) = make_catalog();
        let found = catalog.get("nonexistent", "latest").unwrap();
        assert!(found.is_none());
    }

    #[test]
    fn test_resolve_with_tag() {
        let (catalog, _dir) = make_catalog();
        let entry = make_entry("alpine", "3.18", ImageType::ZfsSnapshot, "rpool/images/alpine@base");
        catalog.register(entry).unwrap();

        let found = catalog.resolve("alpine:3.18").unwrap().unwrap();
        assert_eq!(found.name, "alpine");
        assert_eq!(found.tag, "3.18");
    }

    #[test]
    fn test_resolve_without_tag_defaults_to_latest() {
        let (catalog, _dir) = make_catalog();
        let entry = make_entry("alpine", "latest", ImageType::Tarball, "/images/alpine.tar.gz");
        catalog.register(entry).unwrap();

        let found = catalog.resolve("alpine").unwrap().unwrap();
        assert_eq!(found.tag, "latest");
    }

    #[test]
    fn test_list() {
        let (catalog, _dir) = make_catalog();
        catalog
            .register(make_entry("ubuntu", "22.04", ImageType::Tarball, "/a"))
            .unwrap();
        catalog
            .register(make_entry("alpine", "3.18", ImageType::ZfsSnapshot, "/b"))
            .unwrap();
        catalog
            .register(make_entry("alpine", "latest", ImageType::Tarball, "/c"))
            .unwrap();

        let images = catalog.list().unwrap();
        assert_eq!(images.len(), 3);
        // Sorted by reference
        assert_eq!(images[0].reference(), "alpine:3.18");
        assert_eq!(images[1].reference(), "alpine:latest");
        assert_eq!(images[2].reference(), "ubuntu:22.04");
    }

    #[test]
    fn test_delete() {
        let (catalog, _dir) = make_catalog();
        catalog
            .register(make_entry("ubuntu", "22.04", ImageType::Tarball, "/a"))
            .unwrap();

        assert!(catalog.delete("ubuntu", "22.04").unwrap());
        assert!(catalog.get("ubuntu", "22.04").unwrap().is_none());
    }

    #[test]
    fn test_delete_nonexistent() {
        let (catalog, _dir) = make_catalog();
        assert!(!catalog.delete("nonexistent", "latest").unwrap());
    }

    #[test]
    fn test_register_overwrites() {
        let (catalog, _dir) = make_catalog();
        catalog
            .register(make_entry("ubuntu", "22.04", ImageType::Tarball, "/old"))
            .unwrap();
        catalog
            .register(make_entry("ubuntu", "22.04", ImageType::ZfsSnapshot, "/new"))
            .unwrap();

        let found = catalog.get("ubuntu", "22.04").unwrap().unwrap();
        assert_eq!(found.path, "/new");
        assert_eq!(found.image_type, ImageType::ZfsSnapshot);
    }

    #[test]
    fn test_parse_image_ref() {
        assert_eq!(parse_image_ref("ubuntu:22.04"), ("ubuntu", "22.04"));
        assert_eq!(parse_image_ref("ubuntu"), ("ubuntu", "latest"));
        assert_eq!(parse_image_ref("my-registry.io/ubuntu:v1"), ("my-registry.io/ubuntu", "v1"));
        assert_eq!(parse_image_ref(""), ("", "latest"));
    }

    #[test]
    fn test_image_entry_reference() {
        let entry = make_entry("ubuntu", "22.04", ImageType::Tarball, "/a");
        assert_eq!(entry.reference(), "ubuntu:22.04");
    }
}
