// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

impl ClassPath {
    /// [`Self::load_jmod`] with the `CRATONVM_JMOD_LAZY_INDEX` decision made
    /// by the caller (`lazy_index`), so a test can open one file both ways.
    pub(super) fn load_jmod_with(path: &Path, lazy_index: bool) -> Result<ClassPathEntry, String> {
        // JMOD files are ordinary classpath archives here; read them through
        // the same owned, mutation-detecting helper as JARs.
        let data = read_archive_for_classpath(path).map_err(|e| format!("failed to read: {e}"))?;
        if data.len() < 4 {
            return Err("file too small to be a valid JMOD".to_string());
        }
        // Validate magic prefix
        if data[..2] != Self::JMOD_MAGIC_PREFIX {
            return Err(format!(
                "not a valid JMOD file (expected magic 0x4A4D, got 0x{:02X}{:02X})",
                data[0], data[1]
            ));
        }
        // Validate major version
        let major = data[2];
        let minor = data[3];
        if major != Self::JMOD_SUPPORTED_MAJOR {
            return Err(format!(
                "unsupported JMOD major version {major} (expected {}); \
                 this may be from a future JDK",
                Self::JMOD_SUPPORTED_MAJOR
            ));
        }
        if minor > Self::JMOD_MAX_MINOR {
            return Err(format!(
                "unsupported JMOD minor version {minor} (max {})",
                Self::JMOD_MAX_MINOR
            ));
        }
        debug!("JMOD {} version {}.{}", path.display(), major, minor);
        // Strip the 4-byte JMOD magic prefix to get standard ZIP data
        let zip_bytes = SharedBytes::from_external(ArchiveSlice {
            backing: data.clone(),
            start: 4,
            end: data.as_ref().len(),
        });
        let zip_data = ArchiveBacking::Shared(zip_bytes);

        // zr z8/fm: index from the central directory alone, so the open
        // touches only the directory's pages (`crate::jmod_index`). The
        // `ZipArchive` below reads every entry's local header at open -- one
        // page fault per entry on a mapped file. Kill: CRATONVM_JMOD_LAZY_INDEX=0.
        if lazy_index {
            if let Some(index) = crate::jmod_index::JmodCentralIndex::parse(zip_data.as_ref()) {
                // One copy of the names, shared by both views and the index.
                let class_entry_index =
                    crate::jmod_index::JmodClassNames(Arc::clone(index.names()));
                let all_entry_names = crate::jmod_index::JmodAllNames(Arc::clone(index.names()));
                debug!(
                    "Loaded JMOD {} ({} entries, {} classes indexed, central directory only)",
                    path.display(),
                    index.len(),
                    class_entry_index.len()
                );
                return Ok(ClassPathEntry::JmodFile {
                    path: path.to_path_buf(),
                    class_entry_index,
                    all_entry_names,
                    archive: JmodArchive::Central(index),
                    backing: zip_data,
                });
            }
        }

        let cursor = Cursor::new(zip_data.clone());
        let mut archive =
            ZipArchive::new(cursor).map_err(|e| format!("failed to parse ZIP inside JMOD: {e}"))?;

        let total_entries = archive.len();

        // Index every entry name from the central directory. `by_index_raw`
        // builds the entry reader without touching compressed data, so this
        // loop reads no payload bytes at all (`ZipArchive::new` above has
        // already read every LOCAL HEADER, though: see `JmodArchive`).
        let mut all_entry_names = Vec::with_capacity(total_entries);
        for i in 0..total_entries {
            let name = match archive.by_index_raw(i) {
                Ok(entry) => match entry.name() {
                    Ok(name) => name.into_owned(),
                    Err(_) => continue,
                },
                Err(_) => continue,
            };
            all_entry_names.push(name);
        }
        let names = Arc::new(
            crate::jmod_index::JmodNames::build(&all_entry_names)
                .ok_or_else(|| "JMOD entry names too large".to_string())?,
        );
        drop(all_entry_names);
        let class_entry_index = crate::jmod_index::JmodClassNames(Arc::clone(&names));
        let all_entry_names = crate::jmod_index::JmodAllNames(names);

        debug!(
            "Loaded JMOD {} ({} entries, {} classes indexed, none inflated)",
            path.display(),
            total_entries,
            class_entry_index.len()
        );

        Ok(ClassPathEntry::JmodFile {
            path: path.to_path_buf(),
            class_entry_index,
            all_entry_names,
            archive: JmodArchive::Zip(Mutex::new(archive)),
            backing: zip_data,
        })
    }
}
