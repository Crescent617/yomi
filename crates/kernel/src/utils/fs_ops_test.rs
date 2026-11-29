use super::*;
use base64::Engine as _;

fn b64(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
}

#[tokio::test]
async fn list_dir_sorts_dirs_first_and_marks_kinds() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join("zdir")).unwrap();
    std::fs::write(root.join("afile.txt"), "x").unwrap();

    let listing = list_dir(Some(root.to_str().unwrap())).await.unwrap();
    assert!(!listing.truncated);
    assert_eq!(listing.entries.len(), 2);
    // 目录在前，即使名称序靠后。
    assert_eq!(listing.entries[0].name, "zdir");
    assert_eq!(listing.entries[0].kind, EntryKind::Dir);
    assert_eq!(listing.entries[1].name, "afile.txt");
    assert_eq!(listing.entries[1].kind, EntryKind::File);
    assert_eq!(listing.sep, std::path::MAIN_SEPARATOR.to_string());
    // 返回的是规范化绝对路径，parent 可用。
    assert!(Path::new(&listing.path).is_absolute());
    assert!(listing.parent.is_some());
}

#[tokio::test]
async fn list_dir_rejects_file_and_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("f.txt");
    std::fs::write(&f, "x").unwrap();

    let err = list_dir(Some(f.to_str().unwrap())).await.unwrap_err();
    assert_eq!(err.code(), "fs_not_a_directory");

    let err = list_dir(Some(tmp.path().join("nope").to_str().unwrap()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "fs_not_found");
}

#[tokio::test]
async fn stat_missing_is_not_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("nope").to_string_lossy().into_owned();
    let s = stat(&missing).await.unwrap();
    assert!(!s.exists);
    assert!(s.kind.is_none());

    let f = tmp.path().join("f.txt");
    std::fs::write(&f, "hello").unwrap();
    let s = stat(f.to_str().unwrap()).await.unwrap();
    assert!(s.exists);
    assert_eq!(s.kind, Some(EntryKind::File));
    assert_eq!(s.size, 5);
    assert!(s.mtime_ms > 0);
}

#[tokio::test]
async fn read_file_chunks_match_file_read_rules() {
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("f.bin");
    std::fs::write(&f, b"0123456789").unwrap();
    let path = f.to_string_lossy().into_owned();

    // limit=0 → 只有元数据。
    let meta = read_file(&path, None, Some(0)).await.unwrap();
    assert_eq!(meta.file_size, 10);
    assert!(meta.data_base64.is_empty());

    // 区间读。
    let chunk = read_file(&path, Some(2), Some(3)).await.unwrap();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&chunk.data_base64)
        .unwrap();
    assert_eq!(bytes, b"234");
    assert_eq!((chunk.start_offset, chunk.end_offset), (2, 5));
}

#[tokio::test]
async fn write_file_roundtrip_and_create_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("sub/dir/out.txt");
    let path = target.to_string_lossy().into_owned();

    // 父目录不存在且未给 create_dirs → NotFound。
    let err = write_file(&path, &b64("x"), false, None).await.unwrap_err();
    assert_eq!(err.code(), "fs_not_found");

    let out = write_file(&path, &b64("hello"), true, None).await.unwrap();
    assert_eq!(out.size, 5);
    assert!(out.mtime_ms > 0);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello");
}

#[tokio::test]
async fn write_file_mtime_optimistic_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("f.txt");
    std::fs::write(&f, "v1").unwrap();
    let path = f.to_string_lossy().into_owned();

    // 显式把 mtime 拨到一个已知值——「创建与写入落在同一毫秒」的计时
    // 巧合会让旧 mtime 依然匹配，测试就失去意义。
    let fh = std::fs::OpenOptions::new().write(true).open(&f).unwrap();
    fh.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
        .unwrap();
    drop(fh);
    let s = stat(&path).await.unwrap();
    assert_eq!(s.mtime_ms, 1_000_000_000);

    // 匹配的期望 mtime → 写入成功（写后 mtime 变为当前时间）。
    write_file(&path, &b64("v2"), false, Some(s.mtime_ms))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2");

    // 过期的期望 mtime → 冲突，内容不被覆盖。
    let err = write_file(&path, &b64("v3"), false, Some(s.mtime_ms))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "fs_mtime_conflict");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2");

    // 期望 0（"文件应不存在"）而文件存在 → 冲突。
    let err = write_file(&path, &b64("v3"), false, Some(0))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "fs_mtime_conflict");
}

#[tokio::test]
async fn list_dir_defaults_to_home_and_expands_tilde() {
    let home = crate::utils::path::expand_tilde("~");
    let canon = std::fs::canonicalize(&home).unwrap();

    // 缺省、空串、纯空白、裸 `~` 都解析到 daemon 的 home——裸 `~` 是
    // 曾经漏处理、解析成 `<cwd>/~` 的回归点。
    for input in [None, Some(""), Some("  "), Some("~")] {
        let listing = list_dir(input).await.unwrap();
        assert_eq!(listing.path, canon.display().to_string(), "input {input:?}");
    }
}

#[test]
fn absolutize_keeps_relative_paths_under_cwd() {
    let resolved = absolutize(Some("some/relative/path")).unwrap();
    assert!(resolved.is_absolute());
    assert!(resolved.starts_with(std::env::current_dir().unwrap()));
    assert!(resolved.ends_with("some/relative/path"));

    // 绝对路径原样通过（不做 canonicalize，存在性由操作自己判定）。
    let abs = absolutize(Some("/tmp/yomi-nonexistent")).unwrap();
    assert_eq!(abs, PathBuf::from("/tmp/yomi-nonexistent"));
}

#[cfg(unix)]
#[tokio::test]
async fn list_marks_symlink_without_following_stat_follows() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("target.txt");
    std::fs::write(&target, "hello").unwrap();
    let link = tmp.path().join("link.txt");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    // 列举只标注不跟随（防目录环）。
    let listing = list_dir(Some(tmp.path().to_str().unwrap())).await.unwrap();
    let entry = listing
        .entries
        .iter()
        .find(|e| e.name == "link.txt")
        .unwrap();
    assert_eq!(entry.kind, EntryKind::Symlink);

    // stat 跟随 symlink，报目标的真实类型与大小。
    let s = stat(link.to_str().unwrap()).await.unwrap();
    assert_eq!(s.kind, Some(EntryKind::File));
    assert_eq!(s.size, 5);
}

#[tokio::test]
async fn list_dir_truncates_past_entry_limit() {
    let tmp = tempfile::tempdir().unwrap();
    for i in 0..MAX_LIST_ENTRIES + 5 {
        std::fs::write(tmp.path().join(format!("f{i:04}.txt")), "x").unwrap();
    }

    let listing = list_dir(Some(tmp.path().to_str().unwrap())).await.unwrap();
    assert!(listing.truncated);
    assert_eq!(listing.entries.len(), MAX_LIST_ENTRIES);
}

#[tokio::test]
async fn read_file_offset_past_end_yields_empty_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("f.bin");
    std::fs::write(&f, b"0123456789").unwrap();

    let chunk = read_file(f.to_str().unwrap(), Some(100), Some(10))
        .await
        .unwrap();
    assert!(chunk.data_base64.is_empty());
    assert_eq!((chunk.start_offset, chunk.end_offset), (10, 10));
    assert_eq!(chunk.file_size, 10);
}

#[tokio::test]
async fn read_file_classifies_not_found_and_directory() {
    let tmp = tempfile::tempdir().unwrap();

    let err = read_file(tmp.path().join("nope").to_str().unwrap(), None, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "fs_not_found");

    let err = read_file(tmp.path().to_str().unwrap(), None, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "fs_is_directory");
}

#[tokio::test]
async fn create_dir_existing_is_already_exists_unless_recursive() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("d").to_string_lossy().into_owned();
    create_dir(&path, false).await.unwrap();

    let err = create_dir(&path, false).await.unwrap_err();
    assert_eq!(err.code(), "fs_already_exists");

    // recursive（mkdir -p 语义）对已存在的目录幂等。
    create_dir(&path, true).await.unwrap();
}

#[tokio::test]
async fn write_file_rejects_oversize_and_bad_base64() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("f.bin").to_string_lossy().into_owned();

    let err = write_file(&path, "!!!not-base64!!!", false, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "fs_error");

    // 超限：MAX_WRITE_BYTES+1 字节的 base64 开销不大，直接真编一个。
    let big =
        base64::engine::general_purpose::STANDARD.encode(vec![0u8; (MAX_WRITE_BYTES + 1) as usize]);
    let err = write_file(&path, &big, false, None).await.unwrap_err();
    assert_eq!(err.code(), "fs_too_large");
}

#[tokio::test]
async fn create_dir_recursive_and_single() {
    let tmp = tempfile::tempdir().unwrap();
    let nested = tmp.path().join("a/b/c").to_string_lossy().into_owned();

    let err = create_dir(&nested, false).await.unwrap_err();
    assert_eq!(err.code(), "fs_not_found");

    let made = create_dir(&nested, true).await.unwrap();
    assert!(Path::new(&made).is_dir());

    // 单级：父存在则成。
    let single = tmp.path().join("a/b/d").to_string_lossy().into_owned();
    create_dir(&single, false).await.unwrap();
    assert!(Path::new(&single).is_dir());
}

#[tokio::test]
async fn write_file_rejects_directory_target() {
    let tmp = tempfile::tempdir().unwrap();
    let err = write_file(tmp.path().to_str().unwrap(), &b64("x"), false, None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "fs_is_directory");
}

#[tokio::test]
async fn write_file_atomic_leaves_no_tmp_residue() {
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("a.txt");
    let outcome = write_file(f.to_str().unwrap(), &b64("hello"), false, None)
        .await
        .unwrap();
    assert_eq!(outcome.size, 5);
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "hello");
    let residue: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".yomi-tmp"))
        .collect();
    assert!(residue.is_empty(), "tmp residue: {residue:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn write_file_writes_through_symlink() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("real.txt");
    std::fs::write(&target, "old").unwrap();
    let link = tmp.path().join("link.txt");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    write_file(link.to_str().unwrap(), &b64("new"), false, None)
        .await
        .unwrap();
    // 写穿：目标内容更新，链接本体原样（rename 会替换链接，故走写穿）。
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
}
