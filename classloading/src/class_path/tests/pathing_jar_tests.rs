// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;


    fn jmod_temp_path(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("cratonvm_lazy_jmod_{}_{}", std::process::id(), tag));
        let _ = fs::create_dir_all(&dir);
        dir.join(format!("{tag}.jmod"))
    }

    /// A class body big enough that its deflate stream spans many bytes, so
    /// the corruption test below has payload to damage. Deterministic so a
    /// failure is reproducible.
    fn synthetic_class_bytes(seed: u8, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(&[0xCA, 0xFE, 0xBA, 0xBE]);
        let mut x = seed as u32 | 1;
        while out.len() < len {
            // xorshift — pseudo-random so the entry does not compress to
            // nothing, but fully reproducible.
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            out.push((x & 0xFF) as u8);
        }
        out
    }

    /// Equivalence with the eager implementation this replaced: for every
    /// `classes/` entry, `find_class` must return exactly the bytes that
    /// pre-extracting the whole archive would have cached.
    ///
    /// The reference side is computed here by replicating the old eager loop
    /// against the same archive, so this compares the two strategies rather
    /// than comparing the new one against a hand-written expectation.
    #[test]
    fn jmod_lazy_lookup_matches_eager_extraction_byte_for_byte() {
        let entries: Vec<(&str, Vec<u8>)> = vec![
            (
                "classes/java/lang/Object.class",
                synthetic_class_bytes(1, 3000),
            ),
            (
                "classes/java/lang/String.class",
                synthetic_class_bytes(2, 5000),
            ),
            (
                "classes/java/util/List.class",
                synthetic_class_bytes(3, 700),
            ),
            ("classes/module-info.class", synthetic_class_bytes(4, 400)),
            (
                "classes/META-INF/services/example.Service",
                b"example.ServiceImpl\n".to_vec(),
            ),
            // Not under `classes/` — a JMOD's build-time payload. Must not be
            // indexed as a class and must not be counted.
            ("legal/java.base/LICENSE", b"license text".to_vec()),
            ("lib/libjava.so", vec![0u8; 64]),
        ];
        let path = jmod_temp_path("equivalence");
        fs::write(&path, build_test_jmod_bytes(&entries)).unwrap();

        // --- reference: what the old eager pre-extraction would have cached
        let raw = fs::read(&path).unwrap();
        let mut reference: HashMap<String, Vec<u8>> = HashMap::new();
        {
            let mut archive = ZipArchive::new(Cursor::new(raw[4..].to_vec())).unwrap();
            for i in 0..archive.len() {
                let name = archive
                    .by_index_raw(i)
                    .unwrap()
                    .name()
                    .unwrap()
                    .into_owned();
                if let Some(relative) = name.strip_prefix("classes/") {
                    if relative.is_empty() || relative.ends_with('/') {
                        continue;
                    }
                    let mut entry = archive.by_name(&name).unwrap();
                    let mut buf = Vec::new();
                    entry.read_to_end(&mut buf).unwrap();
                    reference.insert(relative.to_string(), buf);
                }
            }
        }
        assert_eq!(reference.len(), 5, "five entries live under classes/");

        let cp = ClassPath::new(&[path.to_string_lossy().into_owned()]);

        // The index must agree with the eager cache on membership...
        assert_eq!(
            cp.jmod_class_count(),
            reference.len(),
            "index must cover exactly the classes/ subtree"
        );

        // ...and on bytes, for every class the eager cache would have held.
        for name in ["java/lang/Object", "java/lang/String", "java/util/List"] {
            let got = cp.find_class(name).expect("class must resolve");
            let want = reference
                .get(&format!("{name}.class"))
                .expect("reference entry");
            assert_eq!(
                got.as_ref(),
                want.as_slice(),
                "lazy bytes for {name} must equal eagerly-extracted bytes"
            );
        }

        // Non-class resources under `classes/` come back too.
        assert_eq!(
            cp.find_resource("META-INF/services/example.Service"),
            Some(b"example.ServiceImpl\n".to_vec())
        );

        // A second lookup returns the same bytes — inflating on demand must
        // be idempotent, not stateful.
        let first = cp.find_class("java/lang/String").unwrap();
        let second = cp.find_class("java/lang/String").unwrap();
        assert_eq!(first.as_ref(), second.as_ref());

        // Entries outside `classes/` are not classes.
        assert!(cp.find_class("legal/java.base/LICENSE").is_err());
        assert!(cp.find_class("java/lang/Missing").is_err());

        // The code source still points at the JMOD, and answering that
        // question never needs the bytes.
        assert_eq!(
            cp.find_class_source_path("java/lang/Object"),
            Some(path.to_string_lossy().into_owned())
        );
        assert_eq!(cp.find_class_source_path("java/lang/Missing"), None);

        let _ = fs::remove_file(&path);
    }

    /// A JMOD and a jimage on the same classpath: a class only the JMOD has
    /// must still resolve. This is the case that makes the "just prefer
    /// `lib/modules`" alternative unsafe, and it is what the fall-through in
    /// `find_class` exists for.
    #[test]
    fn class_only_in_jmod_resolves_when_jimage_is_also_on_the_path() {
        let jimage_data =
            cratonvm_reader::jimage::test_builder::build_simple(&sample_jimage_resources());
        let jimage_path = jimage_temp_path("jmod_fallthrough");
        fs::write(&jimage_path, &jimage_data).unwrap();

        let jmod_only = synthetic_class_bytes(9, 2048);
        let jmod_path = jmod_temp_path("fallthrough");
        fs::write(
            &jmod_path,
            build_test_jmod_bytes(&[("classes/com/example/OnlyInJmod.class", jmod_only.clone())]),
        )
        .unwrap();

        // jimage first, JMOD second — the ordering a `lib/modules`-preferring
        // boot classpath would produce.
        let mut cp = ClassPath::new(&[]);
        cp.add_jimage(&jimage_path).expect("add_jimage");
        cp.add_path(&jmod_path.to_string_lossy());
        assert_eq!(cp.entry_count(), 2, "both entries must be on the classpath");

        // The jimage-only class resolves through the jimage reader...
        assert_eq!(
            cp.find_class("java/lang/String").unwrap().as_ref(),
            b"\xCA\xFE\xBA\xBE_jimage_string".as_ref()
        );
        // ...and the JMOD-only class resolves through the lazy JMOD path,
        // after the jimage arm has declined it.
        assert_eq!(
            cp.find_class("com/example/OnlyInJmod").unwrap().as_ref(),
            jmod_only.as_slice()
        );

        let _ = fs::remove_file(&jimage_path);
        let _ = fs::remove_file(&jmod_path);
    }

    /// Malformed and truncated JMODs must produce errors, never panics.
    /// `load_jmod` is reached from `ClassPath::new` on any host-supplied
    /// `JAVA_HOME`, so a damaged install must degrade to "class not found".
    #[test]
    fn malformed_jmod_errors_instead_of_panicking() {
        let good = build_test_jmod_bytes(&[(
            "classes/java/lang/Object.class",
            synthetic_class_bytes(7, 4096),
        )]);

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty", Vec::new()),
            ("shorter_than_header", vec![0x4A, 0x4D, 0x01]),
            ("bad_magic", {
                let mut v = good.clone();
                v[0] = 0x50;
                v[1] = 0x4B;
                v
            }),
            ("future_major_version", {
                let mut v = good.clone();
                v[2] = 0x02;
                v
            }),
            ("header_only", TEST_JMOD_HEADER.to_vec()),
            ("garbage_after_header", {
                let mut v = TEST_JMOD_HEADER.to_vec();
                v.extend_from_slice(&[0xFFu8; 512]);
                v
            }),
            // Valid header, ZIP truncated mid-way: the central directory is
            // gone, so the archive cannot be opened at all.
            ("truncated_zip", good[..good.len() / 2].to_vec()),
        ];

        for (tag, bytes) in cases {
            let path = jmod_temp_path(tag);
            fs::write(&path, &bytes).unwrap();

            // Direct: `load_jmod` reports an error string.
            assert!(
                ClassPath::load_jmod(&path).is_err(),
                "load_jmod({tag}) must return Err, not succeed or panic"
            );

            // Through the public entry point: the damaged file is skipped and
            // lookups fail cleanly.
            let cp = ClassPath::new(&[path.to_string_lossy().into_owned()]);
            assert!(
                cp.find_class("java/lang/Object").is_err(),
                "find_class on damaged JMOD ({tag}) must return Err"
            );

            let _ = fs::remove_file(&path);
        }
    }

    /// Corruption that the *eager* loader would have absorbed at load time
    /// (the entry simply never entered the cache) now surfaces at lookup
    /// time. It must surface as `ClassNotFound`, not as a panic and not as
    /// silently truncated class bytes.
    ///
    /// The archive itself stays well-formed — only the last entry's
    /// compressed payload is damaged — so `load_jmod` succeeds and the name
    /// is in the index, which is precisely the new lazy-path-only case.
    #[test]
    fn jmod_with_corrupt_entry_payload_reports_class_not_found() {
        let mut bytes = build_test_jmod_bytes(&[(
            "classes/java/lang/Object.class",
            synthetic_class_bytes(11, 65536),
        )]);

        // Locate the central directory via the end-of-central-directory
        // record (no ZIP comment is written, so it is the final 22 bytes).
        let eocd = bytes.len() - 22;
        assert_eq!(
            &bytes[eocd..eocd + 4],
            &[0x50, 0x4B, 0x05, 0x06],
            "expected EOCD signature at end of synthesized JMOD"
        );
        let cd_offset = u32::from_le_bytes([
            bytes[eocd + 16],
            bytes[eocd + 17],
            bytes[eocd + 18],
            bytes[eocd + 19],
        ]) as usize
            + TEST_JMOD_HEADER.len(); // offsets are relative to the ZIP, not the JMOD

        // Damage 256 bytes of the compressed stream, ending just before the
        // central directory. Well clear of the local file header.
        let end = cd_offset;
        let start = end - 256;
        for b in &mut bytes[start..end] {
            *b ^= 0xFF;
        }

        let path = jmod_temp_path("corrupt_payload");
        fs::write(&path, &bytes).unwrap();

        // The archive still parses: the index is built from the central
        // directory, which we did not touch.
        let entry = ClassPath::load_jmod(&path).expect("central directory is intact");
        match &entry {
            ClassPathEntry::JmodFile {
                class_entry_index, ..
            } => assert!(
                class_entry_index.contains("java/lang/Object.class"),
                "the damaged entry is still indexed"
            ),
            other => panic!("expected JmodFile, got {other:?}"),
        }

        // But serving it fails cleanly rather than panicking or returning
        // a partially-inflated class file.
        let cp = ClassPath::new(&[path.to_string_lossy().into_owned()]);
        match cp.find_class("java/lang/Object") {
            Err(ClassFileError::ClassNotFound { .. }) => {}
            Err(other) => panic!("expected ClassNotFound, got {other:?}"),
            Ok(bytes) => panic!(
                "corrupt entry must not resolve; got {} bytes",
                bytes.as_ref().len()
            ),
        }

        let _ = fs::remove_file(&path);
    }

    /// HotSpot's URLClassPath answers `getResources(name)` with `base + name`:
    /// a package directory queried without a trailing slash gets no slash, in
    /// a directory entry and in a jar (matched via its `pkg/sub/` entry) alike.
    /// Spring Boot's test `Resources` derives file names from these URLs.
    #[test]
    fn package_resource_urls_spell_the_name_as_requested() {
        let dir = std::env::temp_dir().join(format!("cratonvm_pkg_url_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("classes");
        fs::create_dir_all(root.join("pkg/sub")).unwrap();
        fs::write(root.join("pkg/sub/a.txt"), b"a").unwrap();
        let jar_path = dir.join("p.jar");
        {
            let mut zip = zip::ZipWriter::new(fs::File::create(&jar_path).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            zip.add_directory("pkg/sub/", options).unwrap();
            zip.start_file("pkg/sub/a.txt", options).unwrap();
            zip.write_all(b"a").unwrap();
            zip.finish().unwrap();
        }
        let cp = ClassPath::new(&[
            root.to_string_lossy().into_owned(),
            jar_path.to_string_lossy().into_owned(),
        ]);

        let bare = cp.find_all_resource_urls("pkg/sub");
        assert_eq!(bare.len(), 2, "{bare:?}");
        assert!(bare.iter().all(|u| u.ends_with("pkg/sub")), "{bare:?}");
        let slashed = cp.find_all_resource_urls("pkg/sub/");
        assert_eq!(slashed.len(), 2, "{slashed:?}");
        assert!(slashed.iter().all(|u| u.ends_with("pkg/sub/")), "{slashed:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// `--jar <pathing-jar>` hands `ClassPath::new` the jar plus its expanded
    /// manifest, and opening the jar expands it again. With 3+ paths the
    /// parallel merge must still keep one copy of each directory, as HotSpot's
    /// `URLClassPath` does (Spring Boot's `@WithPackageResources` copied the
    /// second hit onto the first: `FileAlreadyExistsException`).
    #[test]
    fn parallel_build_enumerates_a_manifest_directory_once() {
        let dir = std::env::temp_dir().join(format!("cratonvm_cp_dup_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("classes/pkg")).unwrap();
        fs::write(dir.join("classes/pkg/a.txt"), b"a").unwrap();
        fs::create_dir_all(dir.join("other")).unwrap();
        let jar_path = dir.join("pathing.jar");
        {
            let mut zip = zip::ZipWriter::new(fs::File::create(&jar_path).unwrap());
            zip.start_file("META-INF/MANIFEST.MF", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"Manifest-Version: 1.0\r\nClass-Path: classes/\r\n\r\n").unwrap();
            zip.finish().unwrap();
        }
        let cp = ClassPath::new(&[
            jar_path.to_string_lossy().into_owned(),
            dir.join("classes").to_string_lossy().into_owned(),
            dir.join("other").to_string_lossy().into_owned(),
        ]);

        let urls = cp.find_all_resource_urls("pkg");
        assert_eq!(urls.len(), 1, "{urls:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_class_finds_class_written_after_dir_index_built() {
        let dir = std::env::temp_dir().join(format!("cratonvm_cp_dyn_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("pkg")).unwrap();
        let cp = ClassPath::new(&[dir.to_string_lossy().into_owned()]);

        // Populate dir_index with a miss before the class exists on disk.
        assert!(cp.find_class("pkg/Late").is_err());
        assert!(cp.find_class_source_path("pkg/Late").is_none());
        assert!(cp.find_class_code_source_info("pkg/Late").is_none());

        fs::write(dir.join("pkg/Late.class"), b"\xCA\xFE\xBA\xBE").unwrap();
        assert_eq!(
            cp.find_class("pkg/Late").unwrap().as_ref(),
            b"\xCA\xFE\xBA\xBE"
        );
        assert!(cp.find_class_source_path("pkg/Late").is_some());
        assert!(cp.find_class_code_source_info("pkg/Late").is_some());

        let _ = fs::remove_dir_all(&dir);
    }
