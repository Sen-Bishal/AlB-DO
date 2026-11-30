use dom_render_compiler::*;
use std::fs;
use tempfile::TempDir;

#[test]
fn test_incremental_cache_basic() {
    let temp_dir = TempDir::new().unwrap();
    let mut compiler = RenderCompiler::with_cache(temp_dir.path().to_path_buf());
    let app_file = temp_dir.path().join("app.tsx");
    let header_file = temp_dir.path().join("header.tsx");
    fs::write(&app_file, "export default function App() { return null; }").unwrap();
    fs::write(
        &header_file,
        "export default function Header() { return null; }",
    )
    .unwrap();

    // Add components
    let mut app = types::Component::new(types::ComponentId::new(1), "App".to_string());
    app.weight = 100.0;
    app.file_path = app_file.to_string_lossy().to_string();

    let mut header = types::Component::new(types::ComponentId::new(2), "Header".to_string());
    header.weight = 50.0;
    header.file_path = header_file.to_string_lossy().to_string();

    let app_id = compiler.add_component(app);
    let header_id = compiler.add_component(header);
    compiler.add_dependency(app_id, header_id).unwrap();

    // First optimization
    let files = vec![app_file.clone(), header_file.clone()];
    let result1 = compiler.optimize_incremental(&files).unwrap();

    assert_eq!(result1.metrics.total_components, 2);

    // Save cache
    compiler.save_cache().unwrap();

    // Create new compiler with same cache
    let mut compiler2 = RenderCompiler::with_cache(temp_dir.path().to_path_buf());

    // Rebuild graph
    let mut app = types::Component::new(types::ComponentId::new(1), "App".to_string());
    app.weight = 100.0;
    app.file_path = app_file.to_string_lossy().to_string();

    let mut header = types::Component::new(types::ComponentId::new(2), "Header".to_string());
    header.weight = 50.0;
    header.file_path = header_file.to_string_lossy().to_string();

    let app_id = compiler2.add_component(app);
    let header_id = compiler2.add_component(header);
    compiler2.add_dependency(app_id, header_id).unwrap();

    // Second optimization should be cached
    let result2 = compiler2.optimize_incremental(&files).unwrap();

    assert_eq!(result2.metrics.total_components, 2);

    // Check cache was used
    if let Some(stats) = compiler2.cache_stats() {
        assert!(stats.cache_hit_rate > 0.0);
    }
}

#[test]
fn test_incremental_invalidation() {
    let temp_dir = TempDir::new().unwrap();

    // Setup cache with dependency chain: A -> B -> C
    let cache = incremental::IncrementalCache::new(temp_dir.path());

    let id_a = types::ComponentId::new(1);
    let id_b = types::ComponentId::new(2);
    let id_c = types::ComponentId::new(3);

    cache
        .dependency_graph
        .insert(id_b, vec![id_a].into_iter().collect());
    cache
        .dependency_graph
        .insert(id_c, vec![id_b].into_iter().collect());

    // Invalidate A
    cache.invalidate_component(id_a, incremental::InvalidationReason::FileChanged);

    // B and C should also be invalidated (cascade)
    assert!(cache.is_invalidated(id_a));
    assert!(cache.is_invalidated(id_b));
    assert!(cache.is_invalidated(id_c));
}

#[test]
fn test_cache_persistence() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join(".dom-compiler-cache.bin");

    // Create and populate cache
    {
        let cache = incremental::IncrementalCache::new(temp_dir.path());
        let file_path = temp_dir.path().join("test.tsx");
        fs::write(
            &file_path,
            "export default function Test() { return null; }",
        )
        .unwrap();

        let comp = types::Component::new(types::ComponentId::new(1), "Test".to_string());
        let analysis = types::ComponentAnalysis::new(types::ComponentId::new(1));

        cache.cache_analysis(comp, analysis, file_path).unwrap();
        cache.save().unwrap();
    }

    // Verify cache file exists
    assert!(cache_path.exists());

    // Load cache in new instance
    {
        let cache = incremental::IncrementalCache::new(temp_dir.path());
        cache.load().unwrap();

        assert!(cache.has_cached_component(types::ComponentId::new(1)));
    }
}

/// T-0110 · the saved cache is bincode, which is positional. Two fields skipped
/// when empty made every saved graph unreadable; both shapes must round-trip.
#[test]
fn component_links_round_trip_through_the_saved_cache_empty_and_filled() {
    let temp_dir = TempDir::new().unwrap();
    let file_path = temp_dir.path().join("test.tsx");
    std::fs::write(&file_path, "export default function T() { return null; }").unwrap();

    let (empty, filled) = (types::ComponentId::new(1), types::ComponentId::new(2));
    {
        let cache = incremental::IncrementalCache::new(temp_dir.path());
        let plain = types::Component::new(empty, "Empty".to_string());
        let mut linked = types::Component::new(filled, "Filled".to_string());
        linked.same_file_children = vec![empty];
        linked.load_only_dependencies = vec![empty];
        for component in [plain, linked] {
            let analysis = types::ComponentAnalysis::new(component.id);
            cache
                .cache_analysis(component, analysis, file_path.clone())
                .unwrap();
        }
        cache.save().unwrap();
    }

    let cache = incremental::IncrementalCache::new(temp_dir.path());
    cache.load().unwrap();
    assert!(cache.has_cached_component(empty));
    assert!(cache.has_cached_component(filled));
}

#[test]
fn saved_cache_preserves_each_link_shape_and_values_on_concurrent_restart() {
    let temp_dir = TempDir::new().unwrap();
    let file_path = temp_dir.path().join("component links with spaces.tsx");
    fs::write(
        &file_path,
        "export default function T() { return null; }\r\n",
    )
    .unwrap();
    let links = vec![
        types::ComponentId::new(251),
        types::ComponentId::new(65_536),
        types::ComponentId::new(u64::MAX),
        types::ComponentId::new(251),
    ];
    let shapes = [
        (Vec::new(), Vec::new()),
        (links.clone(), Vec::new()),
        (Vec::new(), links.clone()),
        (links.clone(), links.iter().rev().copied().collect()),
    ];
    let cache = incremental::IncrementalCache::new(temp_dir.path());
    for (index, (children, dependencies)) in shapes.iter().enumerate() {
        let id = types::ComponentId::new(index as u64);
        let mut component = types::Component::new(id, format!("Shape{index}"));
        component.same_file_children = children.clone();
        component.load_only_dependencies = dependencies.clone();
        cache
            .cache_analysis(
                component,
                types::ComponentAnalysis::new(id),
                file_path.clone(),
            )
            .unwrap();
    }
    cache.save().unwrap();
    drop(cache);

    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let cache = incremental::IncrementalCache::new(temp_dir.path());
                // Exercise the lazy load path, not only explicit load().
                for (index, (children, dependencies)) in shapes.iter().enumerate() {
                    let saved = cache
                        .get_cached_analysis(types::ComponentId::new(index as u64))
                        .expect("saved component survives restart");
                    assert_eq!(saved.component.name, format!("Shape{index}"));
                    assert_eq!(&saved.component.same_file_children, children);
                    assert_eq!(&saved.component.load_only_dependencies, dependencies);
                }
            });
        }
    });
}

#[test]
fn truncated_cache_starts_empty_and_can_be_replaced_after_restart() {
    let temp_dir = TempDir::new().unwrap();
    let file_path = temp_dir.path().join("test.tsx");
    let cache_path = temp_dir.path().join(".dom-compiler-cache.bin");
    fs::write(&file_path, "export default function T() { return null; }").unwrap();
    let id = types::ComponentId::new(1);
    let cache = incremental::IncrementalCache::new(temp_dir.path());
    let mut component = types::Component::new(id, "Original".to_string());
    component.same_file_children = vec![types::ComponentId::new(2)];
    cache
        .cache_analysis(
            component,
            types::ComponentAnalysis::new(id),
            file_path.clone(),
        )
        .unwrap();
    cache.save().unwrap();
    drop(cache);
    let bytes = fs::read(&cache_path).unwrap();

    for length in [0, 1, bytes.len() / 2, bytes.len() - 1] {
        fs::write(&cache_path, &bytes[..length]).unwrap();
        let cache = incremental::IncrementalCache::new(temp_dir.path());
        cache.load().unwrap();
        assert!(cache.get_cached_analysis(id).is_none(), "prefix {length}");
        assert_eq!(cache.get_stats().total_cached, 0);
        cache
            .cache_analysis(
                types::Component::new(id, "Recovered".to_string()),
                types::ComponentAnalysis::new(id),
                file_path.clone(),
            )
            .unwrap();
        cache.save().unwrap();
        drop(cache);

        let restarted = incremental::IncrementalCache::new(temp_dir.path());
        let saved = restarted.get_cached_analysis(id).unwrap();
        assert_eq!(saved.component.name, "Recovered");
        assert!(saved.component.same_file_children.is_empty());
        assert!(saved.component.load_only_dependencies.is_empty());
    }
}

#[test]
fn review_large_component_links_survive_verbatim_path_cache_restart() {
    let temp_dir = TempDir::new().unwrap();
    // canonicalize produces a verbatim (\\?\) path on Windows.
    let directory = temp_dir.path().canonicalize().unwrap();
    let file_path = directory.join("component links with spaces.tsx");
    fs::write(
        &file_path,
        "export default function T() { return null; }\r\n",
    )
    .unwrap();
    let id = types::ComponentId::new(u64::MAX);
    let children: Vec<_> = (0..65_536).map(types::ComponentId::new).collect();
    let dependencies: Vec<_> = children.iter().rev().copied().collect();
    let mut component = types::Component::new(id, "Large".to_string());
    component.same_file_children = children.clone();
    component.load_only_dependencies = dependencies.clone();
    let cache = incremental::IncrementalCache::new(&directory);
    cache
        .cache_analysis(component, types::ComponentAnalysis::new(id), file_path)
        .unwrap();
    cache.save().unwrap();
    drop(cache);

    let restarted = incremental::IncrementalCache::new(&directory);
    let saved = restarted.get_cached_analysis(id).unwrap();
    assert_eq!(saved.component.same_file_children, children);
    assert_eq!(saved.component.load_only_dependencies, dependencies);
}

#[cfg(windows)]
#[test]
fn review_windows_sharing_violation_preserves_saved_links_and_recovers() {
    use std::os::windows::fs::OpenOptionsExt;

    let temp_dir = TempDir::new().unwrap();
    let file_path = temp_dir.path().join("test.tsx");
    fs::write(&file_path, "export default function T() { return null; }").unwrap();
    let id = types::ComponentId::new(1);
    let cache = incremental::IncrementalCache::new(temp_dir.path());
    let mut original = types::Component::new(id, "Original".to_string());
    original.same_file_children = vec![types::ComponentId::new(2)];
    cache
        .cache_analysis(
            original,
            types::ComponentAnalysis::new(id),
            file_path.clone(),
        )
        .unwrap();
    cache.save().unwrap();
    let cache_path = temp_dir.path().join(".dom-compiler-cache.bin");
    let previous_bytes = fs::read(&cache_path).unwrap();
    // Permit readers, but prevent replacement while the old cache is open.
    let reader = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&cache_path)
        .unwrap();
    let mut replacement = types::Component::new(id, "Replacement".to_string());
    replacement.load_only_dependencies = vec![types::ComponentId::new(3)];
    cache
        .cache_analysis(replacement, types::ComponentAnalysis::new(id), file_path)
        .unwrap();
    assert!(cache.save().is_err());
    assert_eq!(fs::read(&cache_path).unwrap(), previous_bytes);
    let old = incremental::IncrementalCache::new(temp_dir.path())
        .get_cached_analysis(id)
        .unwrap();
    assert_eq!(old.component.name, "Original");
    assert_eq!(
        old.component.same_file_children,
        vec![types::ComponentId::new(2)]
    );
    drop(reader);

    cache.save().unwrap();
    let recovered = incremental::IncrementalCache::new(temp_dir.path())
        .get_cached_analysis(id)
        .unwrap();
    assert_eq!(recovered.component.name, "Replacement");
    assert!(recovered.component.same_file_children.is_empty());
    assert_eq!(
        recovered.component.load_only_dependencies,
        vec![types::ComponentId::new(3)]
    );
}

#[test]
fn test_change_detection() {
    use std::fs;

    let temp_dir = TempDir::new().unwrap();
    let cache = incremental::IncrementalCache::new(temp_dir.path());

    // Create test files
    let file1 = temp_dir.path().join("file1.tsx");
    let file2 = temp_dir.path().join("file2.tsx");

    fs::write(&file1, b"content1").unwrap();
    fs::write(&file2, b"content2").unwrap();

    // First scan - all new
    let changes = cache.detect_changes(&[file1.clone(), file2.clone()]);
    assert_eq!(changes.new_files.len(), 2);

    // Cache hashes
    cache.prime_file_hash(&file1).unwrap();
    cache.prime_file_hash(&file2).unwrap();

    // No changes
    let changes = cache.detect_changes(&[file1.clone(), file2.clone()]);
    assert!(changes.is_empty());

    // Modify file1
    fs::write(&file1, b"modified").unwrap();
    let changes = cache.detect_changes(&[file1.clone(), file2.clone()]);
    assert_eq!(changes.changed_files.len(), 1);

    // Delete file2
    let changes = cache.detect_changes(std::slice::from_ref(&file1));
    assert_eq!(changes.deleted_files.len(), 1);
}

#[test]
fn test_cache_stats() {
    let temp_dir = TempDir::new().unwrap();
    let cache = incremental::IncrementalCache::new(temp_dir.path());

    // Add some cached components
    for i in 0..10 {
        let file_path = temp_dir.path().join(format!("comp{i}.tsx"));
        fs::write(
            &file_path,
            format!("export default function Component{i}() {{ return null; }}"),
        )
        .unwrap();

        let comp = types::Component::new(types::ComponentId::new(i), format!("Component{i}"));
        let analysis = types::ComponentAnalysis::new(types::ComponentId::new(i));

        cache.cache_analysis(comp, analysis, file_path).unwrap();
    }

    // Invalidate some
    cache.invalidate_component(
        types::ComponentId::new(0),
        incremental::InvalidationReason::FileChanged,
    );
    cache.invalidate_component(
        types::ComponentId::new(1),
        incremental::InvalidationReason::FileChanged,
    );

    let stats = cache.get_stats();
    assert_eq!(stats.total_cached, 8);
    assert_eq!(stats.invalidated, 2);
    assert_eq!(stats.files_tracked, 10);
    assert!(stats.cache_hit_rate > 0.0 && stats.cache_hit_rate < 1.0);
}
